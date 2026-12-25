"""Collecting points, and writing them in batches."""

from __future__ import annotations

import functools
import operator
import threading
import time
from collections import deque
from types import TracebackType
from typing import NamedTuple

import redis

from ._answers import parse_series, to_text

# What a batch can take in the server's log, and what it takes there without points.
_MAX_LOG_BYTES = 16 * 1024
_EMPTY_LOG_BYTES = 4
# The most that the header of a request and the word BATCH take.
_REQUEST_START_BYTES = 32
# Batches that are sent before their answers are read. Nova stores such batches together, which is faster.
_MAX_BATCHES = 64
# Pauses in seconds after a failure, each twice as long as the one before.
_FIRST_PAUSE = 0.1
_LAST_PAUSE = 5.0
# Reasons for which everything waits, because they can go away by themselves. MEMORY_SHORT can too, but it only concerns new
# series, and may take long. Points of all others would have to wait with them.
_TEMPORARY = ("MEMORY_LIMIT", "DISK_FULL", "IO")
# The server isn't the primary, or can't be sure that it still is. Another server can take over within seconds.
_NOT_PRIMARY = ("READ_ONLY", "REPLACED", "NO_MAJORITY")
# Points with this answer may have been stored.
_MAY_BE_STORED = "NO_MAJORITY"
# Prometheus uses this label for the name of the metric, so Nova doesn't store it.
_RESERVED_LABEL = "__name__"


class NewPoint(NamedTuple):
    """A point to write."""

    series: str
    timestamp: int
    value: float


class NotStored(Exception):
    """Nova didn't confirm that some points are stored. ``__cause__`` says why, if the server or the connection did.

    If the connection was lost, or a server answered ``NO_MAJORITY``, they can be stored anyway. Writing them again is
    safe.
    """

    def __init__(
        self, message: str, points: list[NewPoint], still_waiting: bool, may_be_stored: bool = False
    ) -> None:
        super().__init__(message)
        self.points = points
        """The points without a confirmation."""
        self.still_waiting = still_waiting
        """Whether the writer keeps them and goes on trying. If not, they are only here."""
        self.may_be_stored = may_be_stored
        """Whether a server answered ``NO_MAJORITY`` to some of them, so that they may have been stored."""


class _Waiting(NamedTuple):
    point: NewPoint
    words: tuple[bytes, bytes, bytes]
    request_bytes: int
    log_bytes: int


class Writer:
    """Collects points and writes them in batches, from a thread of its own.

    **A point is stored once** ``flush`` **or** ``close`` **has returned.** Nova has then confirmed every point that was
    written before. After ``write`` alone, it is only in the memory of this program. Use a ``with`` block, which calls
    ``close`` at its end. If the program ends without that, points that still wait are lost.

    While the server can't be reached, has no room, or isn't the primary, the points are kept and written again and
    again. After an answer that says that another server is or may become the primary, the connections that aren't in
    use are closed, so that new ones can reach it if the address follows the primary. This is safe,
    because a point with the same series and time replaces the one before. The only exception: if something else writes
    another value for the same series and time, or deletes it, in the meantime, then repeating brings back the value
    from here.

    Threads can share a writer. A process that was forked needs a new one.

    max_points: How many points a batch has at most. It has fewer if the server's log wouldn't take more.
    max_request_bytes: The setting of the server with the same name, if that was made smaller.
    max_delay: How many seconds a point waits for others. Points are written earlier once ``max_points`` of them wait.
    max_waiting: How many points wait in memory, at most.
    timeout: How many seconds ``write``, ``flush``, and ``close`` wait before they raise ``NotStored``.
    """

    def __init__(
        self,
        connections: redis.Redis,
        *,
        max_points: int = 1000,
        max_request_bytes: int = 256 * 1024,
        max_delay: float = 0.1,
        max_waiting: int = 100_000,
        timeout: float = 30.0,
    ) -> None:
        if max_points < 1 or max_waiting < 1:
            raise ValueError("max_points and max_waiting must be at least 1")
        self._redis = connections
        self._max_points = max_points
        self._max_request_bytes = max_request_bytes
        self._max_delay = max_delay
        self._max_waiting = max_waiting
        self._timeout = timeout
        # So many are written without waiting for more.
        self._enough = min(max_points, max_waiting)

        # Guards everything below, and is notified when any of it matters to somebody who waits.
        self._changed = threading.Condition()
        self._waiting: deque[_Waiting] = deque()
        # When the oldest of them has to be sent.
        self._due = 0.0
        # How many points were accepted, and how many of these were stored or refused.
        self._accepted = 0
        self._finished = 0
        # Everything up to this one is wanted now.
        self._wanted = 0
        self._refused: list[NewPoint] = []
        self._refusal: BaseException | None = None
        # How many of the points that wait, counted from the first, got NO_MAJORITY, so that they may be stored.
        self._may_be_stored = 0
        # Why the last attempt failed. The points of that attempt still wait.
        self._failure: BaseException | None = None
        self._is_closed = False
        # Set when there is nobody left who wants the points.
        self._given_up = threading.Event()
        self._thread = threading.Thread(target=self._run, name="nova-writer", daemon=True)
        self._thread.start()

    def write(self, series: str, timestamp: int, value: float) -> None:
        """Adds a point. It isn't stored yet when this returns.

        Raises ValueError or TypeError if this can't be a point. Waits if too many points wait already, and raises
        ``NotStored`` with this point if that doesn't change, or if earlier points were refused. These stay here until
        ``flush`` or ``close`` reports them.
        """
        waiting = _encode(series, timestamp, value)
        if _REQUEST_START_BYTES + waiting.request_bytes > self._max_request_bytes:
            raise ValueError("the point needs more than max_request_bytes")
        with self._changed:
            self._check_open()
            if len(self._waiting) >= self._max_waiting:
                # Nobody knows when a server that is away comes back.
                self._changed.wait_for(
                    lambda: len(self._waiting) < self._max_waiting
                    or self._failure or self._refused or self._is_closed,
                    self._timeout,
                )
                self._check_open()
            if self._refused:
                raise NotStored("earlier points were refused", [waiting.point], False) from self._refusal
            if len(self._waiting) >= self._max_waiting:
                raise NotStored("too many points wait to be stored", [waiting.point], False) from self._failure
            self._waiting.append(waiting)
            self._accepted += 1
            if len(self._waiting) == 1:
                self._due = time.monotonic() + self._max_delay
                self._changed.notify_all()
            elif len(self._waiting) == self._enough:
                self._changed.notify_all()

    def flush(self) -> None:
        """Writes what was added so far, and waits until it is stored.

        Raises ``NotStored`` if the server refused points. It has stored the others. Also raises it if the server didn't
        answer in time or needs another password. The points then still wait, and the writer goes on trying.
        """
        with self._changed:
            self._check_open()
            is_done = self._wait_until_finished()
            if self._refused:
                refused, self._refused = self._refused, []
                raise _refused(refused) from self._refusal
            if not is_done:
                points = [waiting.point for waiting in self._waiting]
                may_be_stored = self._may_be_stored > 0
                message = "still wait to be stored"
                if may_be_stored:
                    message = "still wait for a confirmation, and may have been stored"
                raise NotStored(f"{len(points)} points {message}", points, True, may_be_stored) from self._failure

    def close(self) -> None:
        """Does the same as ``flush``, and ends the writer. Points that aren't stored by then are only in the error."""
        with self._changed:
            if self._is_closed:
                return
            # Also if this is interrupted, such as with Ctrl-C.
            try:
                self._is_closed = True
                is_done = self._wait_until_finished()
            finally:
                self._given_up.set()
                self._changed.notify_all()
            points = self._refused + [waiting.point for waiting in self._waiting]
            may_be_stored = self._may_be_stored > 0
            self._refused = []
            self._waiting.clear()
            self._may_be_stored = 0
            if not is_done:
                message = "weren't confirmed, and may have been stored" if may_be_stored else "were not stored"
                raise NotStored(f"{len(points)} points {message}", points, False, may_be_stored) from self._failure
            if points:
                raise _refused(points) from self._refusal

    def __enter__(self) -> Writer:
        return self

    def __exit__(
        self, kind: type[BaseException] | None, error: BaseException | None, traceback: TracebackType | None
    ) -> None:
        self.close()

    def _check_open(self) -> None:
        if self._is_closed:
            raise ValueError("the writer is closed")

    def _wait_until_finished(self) -> bool:
        """Waits for all points that were accepted so far."""
        wanted = self._wanted = self._accepted
        self._changed.notify_all()
        self._changed.wait_for(
            # Trying the same password again and again only looks like somebody who guesses it.
            lambda: self._finished >= wanted or isinstance(self._failure, redis.AuthenticationError),
            self._timeout,
        )
        return self._finished >= wanted

    def _run(self) -> None:
        pause = 0.0
        while not self._given_up.wait(pause):
            with self._changed:
                while not self._is_due():
                    if self._given_up.is_set():
                        return
                    self._changed.wait(self._due - time.monotonic() if self._waiting else None)
                batches = self._batches()
            answers: list[object] = []
            failure: BaseException | None = None
            try:
                pipeline = self._redis.pipeline(transaction=False)
                for batch in batches:
                    pipeline.execute_command("BATCH", *(word for waiting in batch for word in waiting.words))
                answers = pipeline.execute(raise_on_error=False)
            # Whatever it is, the thread has to go on. Otherwise, nobody would learn about it.
            except Exception as error:
                failure = error
            if any(_code(answer) in _NOT_PRIMARY for answer in answers):
                # The connection that got it is back in the pool. New ones can reach the server that took over.
                self._redis.connection_pool.disconnect(inuse_connections=False)
            with self._changed:
                if self._given_up.is_set():
                    return
                failure = self._finish(batches, answers) or failure
                self._failure = failure
                self._due = time.monotonic() + (self._max_delay if failure is None else 0)
                self._changed.notify_all()
            if failure is None:
                pause = 0.0
            elif isinstance(failure, redis.AuthenticationError):
                pause = 60.0
            else:
                pause = min(max(2 * pause, _FIRST_PAUSE), _LAST_PAUSE)

    def _is_due(self) -> bool:
        return bool(self._waiting) and (
            self._wanted > self._finished
            or len(self._waiting) >= self._enough
            or time.monotonic() >= self._due
        )

    def _batches(self) -> list[list[_Waiting]]:
        """Divides the points that wait, without removing them."""
        batches: list[list[_Waiting]] = []
        request_bytes = log_bytes = 0
        for waiting in self._waiting:
            request_bytes += waiting.request_bytes
            log_bytes += waiting.log_bytes
            if (
                not batches
                or len(batches[-1]) >= self._max_points
                or request_bytes > self._max_request_bytes
                or log_bytes > _MAX_LOG_BYTES
            ):
                if len(batches) == _MAX_BATCHES:
                    break
                batches.append([])
                request_bytes = _REQUEST_START_BYTES + waiting.request_bytes
                log_bytes = _EMPTY_LOG_BYTES + waiting.log_bytes
            batches[-1].append(waiting)
        return batches

    def _finish(self, batches: list[list[_Waiting]], answers: list[object]) -> BaseException | None:
        """Removes the points that were stored or refused, and returns why the others have to wait."""
        for batch, answer in zip(batches, answers):
            if isinstance(answer, redis.ResponseError):
                code = _code(answer)
                if code in _TEMPORARY or code in _NOT_PRIMARY:
                    if code == _MAY_BE_STORED:
                        # These wait at the front, because the batches before were stored or refused.
                        self._may_be_stored = max(self._may_be_stored, len(batch))
                    # Later batches are written again too, even if they are stored. Otherwise, an older value could
                    # replace a newer one for the same time.
                    return answer
                self._refused += [waiting.point for waiting in batch]
                self._refusal = answer
            elif isinstance(answer, Exception) or to_text(answer) != "OK":
                return answer if isinstance(answer, Exception) else redis.InvalidResponse(str(answer)[:100])
            for _ in batch:
                self._waiting.popleft()
            self._finished += len(batch)
            self._may_be_stored = max(self._may_be_stored - len(batch), 0)
        return None


def _code(answer: object) -> str | None:
    """Returns the code of an error of the server, such as ``MEMORY_LIMIT``."""
    if not isinstance(answer, redis.ResponseError):
        return None
    # redis-py knows a replica's answer by its code READONLY, and leaves it out of the message.
    if isinstance(answer, redis.ReadOnlyError):
        return "READ_ONLY"
    return str(answer).split(" ", 1)[0]


def _refused(points: list[NewPoint]) -> NotStored:
    return NotStored(f"the server refused {len(points)} points", points, False)


def _encode(series: str, timestamp: int, value: float) -> _Waiting:
    """Checks a point here, because the server refuses a whole batch if one point in it is wrong."""
    name, name_bytes, log_bytes = _encode_name(series)
    timestamp = operator.index(timestamp)
    if not -(2**63) <= timestamp < 2**63:
        raise ValueError("a time is a number of milliseconds with 64 bits")
    value = float(value)
    words = (name, b"%d" % timestamp, repr(value).encode())
    request_bytes = name_bytes + _argument_bytes(words[1]) + _argument_bytes(words[2])
    return _Waiting(NewPoint(series, timestamp, value), words, request_bytes, log_bytes)


@functools.lru_cache(maxsize=16 * 1024)
def _encode_name(series: str) -> tuple[bytes, int, int]:
    """Returns the name, and what a point of this series takes: the name in a request, and all of it in the log."""
    metric, labels = parse_series(series)
    # Only for writing. Older databases can have such series, and reading them has to work.
    if _RESERVED_LABEL in labels:
        raise ValueError(f"the label {_RESERVED_LABEL} is reserved for the name of the metric")
    name = series.encode()
    log_bytes = 19 + len(metric) + sum(2 + len(label.encode()) + len(value.encode()) for label, value in labels.items())
    return name, _argument_bytes(name), log_bytes


def _argument_bytes(word: bytes) -> int:
    return len(b"$%d\r\n\r\n" % len(word)) + len(word)
