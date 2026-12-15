"""Nova's own commands, and their answers as simple types."""

from __future__ import annotations

import redis

from collections.abc import Iterable

from ._answers import (
    Backup,
    MalformedAnswer,
    Point,
    QueryAnswer,
    Retention,
    Rollup,
    Series,
    is_ok,
    parse_backup,
    parse_backup_status,
    parse_list,
    parse_points,
    parse_query,
    parse_retention,
    parse_rollups,
    quoted,
    to_text,
)
from ._writer import Writer


class Nova:
    """Nova's own commands, with the connections of a ``redis.Redis``.

    Apart from rollups and backups, it only reads. redis-py repeats a command whose answer was lost, so the commands
    that change something are those that can be sent twice. An error of the server is a ``redis.ResponseError``, and a
    lost connection a ``redis.ConnectionError``. Times are in milliseconds since 1970, and ranges include both ends.
    """

    def __init__(self, connections: redis.Redis) -> None:
        self._redis = connections

    def writer(
        self,
        *,
        max_points: int = 1000,
        max_request_bytes: int = 256 * 1024,
        max_delay: float = 0.1,
        max_waiting: int = 100_000,
        timeout: float = 30.0,
    ) -> Writer:
        """Returns a ``Writer``, which collects points and writes them in batches. It describes the settings."""
        return Writer(
            self._redis,
            max_points=max_points,
            max_request_bytes=max_request_bytes,
            max_delay=max_delay,
            max_waiting=max_waiting,
            timeout=timeout,
        )

    def range(self, series: str, start: int, end: int) -> list[Point]:
        """Returns the points of one series. There are none if it doesn't exist."""
        return parse_points(self._redis.execute_command("RANGE", series, start, end))

    def query(self, selector: str, start: int, end: int, *operation: str | int) -> QueryAnswer:
        """Returns every series that matches, or what the operation makes of them. If points that the answer needs
        can't be read on the server, it comes without them, and its ``incomplete`` says which.

        The operation is written as in COMMANDS.md, with each word as an argument:
        ``query("temperature", start, end, "MAX", "EVERY", 60_000, "BY", "room")``.
        """
        return parse_query(self._redis.execute_command("QUERY", selector, start, end, *operation))

    def metrics(self) -> list[str]:
        """Returns the names of all metrics."""
        return self._list("METRICS")

    def labels(self, selector: str | None = None) -> list[str]:
        """Returns the names of all labels, or only of those that matching series have."""
        return self._list("LABELS", *_optional(selector))

    def values(self, label: str, selector: str | None = None) -> list[str]:
        """Returns the values of a label, in all series or in those that match."""
        return self._list("VALUES", quoted(label), *_optional(selector))

    def series(self, selector: str) -> list[str]:
        """Returns the names of the series that match."""
        return self._list("SERIES", selector, quote=False)

    def retention(self) -> Retention:
        """Returns how long points are kept."""
        return parse_retention(self._redis.execute_command("RETENTION"))

    def rollups(self) -> list[Rollup]:
        """Returns every rollup, and how far it is."""
        return parse_rollups(self._redis.execute_command("ROLLUP"))

    def set_rollup(
        self,
        selector: str,
        every: str,
        *,
        functions: Iterable[str] = (),
        keep: str | None = None,
        name: str | None = None,
    ) -> None:
        """Adds a rollup, or changes how long the values of one are kept: ``set_rollup("cpu", "1m", keep="1y")``.

        The width is such as ``1m``, the functions are those of ``MIN``, ``MAX``, ``SUM``, and ``COUNT`` (all of them
        if there are none), and the limit is such as ``30d``. COMMANDS.md describes them. Needs the right ``admin``.
        """
        words = ["ROLLUP", "SET", selector, "EVERY", every]
        functions = list(functions)
        if functions:
            words += ["OF", ",".join(functions)]
        if keep is not None:
            words += ["KEEP", keep]
        if name is not None:
            words += ["AS", name]
        self._expect_ok(self._redis.execute_command(*words))

    def remove_rollup(self, name: str) -> None:
        """Stops a rollup. Its values stay, as ordinary series. Needs the right ``admin``."""
        self._expect_ok(self._redis.execute_command("ROLLUP", "REMOVE", name))

    def backup(self, name: str) -> Backup:
        """Makes a backup with this name in the server's directory for backups. Needs the right ``admin``.

        It returns once the backup is complete, which can take hours, so ``socket_timeout`` of the connections must be
        long enough, or ``None``. If the connection is lost, the backup goes on, and ``backup_status()`` tells how it
        ended. Since it has a name, a command that redis-py sends again can't make a second backup: it is refused.
        """
        return parse_backup(self._redis.execute_command("BACKUP", "START", name))

    def backup_status(self) -> dict[str, str]:
        """Returns whether a backup is being made, how the last one ended, and which is the newest, with the fields
        that COMMANDS.md lists. Needs the right ``admin``."""
        return parse_backup_status(self._redis.execute_command("BACKUP", "STATUS"))

    @staticmethod
    def _expect_ok(answer: object) -> None:
        if not is_ok(answer):
            raise MalformedAnswer(f"unexpected answer: {to_text(answer)[:100]!r}")

    def _list(self, *words: str, quote: bool = True) -> list[str]:
        """Reads a list to its end, in as many parts as the server makes of it."""
        names, has_more = parse_list(self._redis.execute_command("LIST", *words))
        while has_more:
            after = quoted(names[-1]) if quote else names[-1]
            more, has_more = parse_list(self._redis.execute_command("LIST", *words, "AFTER", after))
            # A list without an end would otherwise be read forever.
            has_more = has_more and bool(more)
            names += more
        return names


def _optional(selector: str | None) -> list[str]:
    if selector is None:
        return []
    # Without braces, such a metric would be taken for the option.
    return [selector + "{}"] if selector.upper() in ("AFTER", "LIMIT") else [selector]
