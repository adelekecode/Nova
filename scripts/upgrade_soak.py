#!/usr/bin/env python3
"""Upgrades a primary and its replica from an earlier build to today's, round after round, while a client writes and
reads without pause, and checks that no confirmed write is lost. See scripts/README.md.

    scripts/previous_main.sh /tmp/previous
    cargo build --release --locked --manifest-path /tmp/previous/Cargo.toml --target-dir /tmp/previous-target \\
        -p nova-server
    cargo build --release --locked -p nova-server
    python3 scripts/upgrade_soak.py --old /tmp/previous-target/release/nova-server --new target/release/nova-server \\
        --minutes 5 --work /var/tmp/upgrade-soak

Every round starts with a fresh pair of the earlier build on 127.0.0.1, in directories of its own: a primary, and a
replica of it. A writer sends numbered points to whichever server is the primary, and keeps those that were confirmed.
After a few seconds, the pair is upgraded once, without pausing the writer:

- **Replica first**, as the guide to upgrades says, in odd rounds. The replica starts with today's build on its data and
  catches up. `REPLICA PROMOTE` makes it the primary, and the writer follows it. The old primary starts with today's
  build, and follows the new one with `REPLICA OF`.
- **Primary first** in even rounds. The primary starts with today's build. Its replica of the earlier build may be
  refused with `REPLICA_TOO_OLD` then, which is right, until it runs today's build too, and then it has to follow
  without losing anything. If it isn't refused, it has to follow correctly. A planned switch ends the round.

With `--kill-chance`, a round ends one server with SIGKILL at one of these moments: while the upgraded server catches
up, during `REPLICA PROMOTE` (the old primary, which may make the promotion fail, so that `REPLICA PROMOTE FORCE`
follows once it is off), right after a promotion (the new primary), or while the old primary begins to follow. Each
killed server starts again with the same build. An old primary that ended during the promotion has to refuse writes by
itself within seconds of its start, if both servers speak version 2 of replication, since the new primary calls it.

Then the round is checked in full, and deleted if everything was right. A failed round keeps its directories and logs.
The last `--long-share` of the time goes to one pair that stays on today's build, with switches, restarts and kills,
so that something also runs for long.

The checks, for each pair:

- Every confirmed point is on the primary, with its number. Only in a pair where a kill hit `REPLICA PROMOTE` may a
  point be missing there instead, if a file in `replaced/` names it with its number, as `nova-server changes` prints it.
  The table counts these.
- Both servers hold the same points, and the primary none that wasn't sent.
- A query of the rollup by its name has the sum and the count of each period, on both servers, as the points give
  them, read once. Before half of the checks, the replica starts again. In rounds that upgrade the replica first, the
  upgraded replica is also asked while its primary is still the earlier build: each period that has ended has to be
  right by the replica's own points, unless they changed during the read. A wrong period says whether all confirmed
  points of it were there.
- A second metric has a retention of `--retention`, and the first none, so that a missing point and an expired one
  don't look the same: points of the second that are older than the retention by a margin are gone on both, and its
  confirmed points that are younger by a margin are there.
- In the long pair, short ranges of the metric with a retention are deleted now and then, about as old as the
  retention, so that deletions, expiry and a rollup meet. That metric has two series and a rollup of its own: a query
  of it by its name has the sum and the count of each period of both, as the confirmed points give them less those
  that a deletion took, also for periods whose points have expired since. A deletion refused with `ROLLUP_FROZEN`, since
  points of the period are gone already, changes nothing. The rollup may take a little while to show what a deletion
  left. A period at an end of a deletion may have no value, but never a different one, if a replica logged that the
  deletion cut periods whose points it had partly removed, and became the primary shortly after, before the value of
  its primary came. The output counts these.
- No write goes without a confirmation for longer than `--max-wait` seconds, and none is refused for a reason that isn't
  expected: a server that is stopped, hands over, was replaced, or is a replica. The table counts refusals by reason.

A pair that passed is deleted, but keeps the last lines of each server's log in `logs/`, and the table counts the
warnings and errors in them by message. It also counts how often a server restarted itself to put a new copy from its
primary in place, which isn't a failure, with the warning that came before each.

A pair during which the machine slept is dropped, neither passed nor failed, since a server that sleeps keeps none of
the times that the checks expect. The steady clock stops during a sleep and the wall clock doesn't, so the script notices
it by itself. The table shows such pairs as slept, and a run in which every pair slept fails.

`--break` breaks one check on purpose, such as deleting one confirmed point, to show that it notices: the run must
fail. `--trial` runs both builds from one program, to try the script itself without a second build. It needs Python
3.9, and runs on Linux and macOS.
"""

import argparse
import array
import bisect
import collections
import contextlib
import datetime
import os
import pathlib
import random
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

POINTS = 'upgrade.points{client="writer"}'
EXPIRING = 'upgrade.expiring{client="writer"}'
# A second series of the metric with a retention, whose expired points go while those of the first wait.
EXPIRING_OTHER = 'upgrade.expiring{client="other"}'
ROLLUP = "upgrade.rollup"
ROLLUP_SERIES = 'upgrade.rollup{client="writer"}'
EXPIRING_ROLLUP = "upgrade.expiring_rollup"
ROLLUP_MS = 5_000
# A range is read in parts of at most this many milliseconds, so that no answer has more points than Nova allows.
READ_PART_MS = 30_000
# Points this close to the retention's limit may expire while they are read, so the check of those that are kept keeps
# away from it. Points this far beyond it must be gone.
KEPT_MARGIN_MS = 10_000
GONE_MARGIN_MS = 30_000
EXPIRY_DELAY_MS = 1_000
CATCH_UP_SECONDS = 120
START_SECONDS = 120
# Refusals of a write that a planned upgrade brings: the server is stopped or stopping, hands over, was replaced, or is
# a replica. Any other reason fails the run.
EXPECTED_REFUSALS = {"no connection", "no answer", "READ_ONLY", "REPLACED", "SHUTTING_DOWN", "NOT_PRIMARY"}
# Answers after which a change may have been carried out: none came, or a primary with automatic failover lost its
# majority while the change waited.
MAYBE_DONE = {"no answer", "NO_MAJORITY"}
KILLS = ["catching up", "promoting", "promoted", "following"]
# A pair is dropped if the wall clock went this much further than the steady clock: the machine slept, or the wall
# clock was set.
SLEEP_SECONDS = 2.0
# How long an old primary that stopped during a promotion may take to step aside by itself, once it runs again, on top
# of the time it was off: the new primary calls it with pauses that double from a second to a minute.
STEP_ASIDE_SECONDS = 10
# Refusals of a deletion that are expected: those of a write, and a period whose points are partly gone already.
EXPECTED_DELETE_REFUSALS = EXPECTED_REFUSALS | {"ROLLUP_FROZEN"}
# In the long pair, points move to disk at least this often, so that segments end while the pair runs, and expired points
# leave them: whole segments, or those of one series while those of another wait for a deletion's rollup.
SEGMENT_AGE_MS = 5_000
# Seconds between two deletions in the long pair, at most.
DELETE_SECONDS = 4.0
# How long the rollup may take to show what a deletion left, once the writes have stopped.
ROLLUP_SETTLE_SECONDS = 30
# Lines of each server's log that a pair keeps when it passed, besides the warnings that it counts.
LOG_TAIL_LINES = 200
BREAKS = ["missing", "extra", "differ", "excused", "rollup", "kept", "gone", "wait", "refusal", "cut", "short"]


class Failure(Exception):
    """A check failed, or a server didn't do what the run needs."""


def free_ports(count):
    """Returns ports that nothing uses. All are held until the last is found, so that none comes twice."""
    listeners = [socket.create_server(("127.0.0.1", 0)) for _ in range(count)]
    ports = [listener.getsockname()[1] for listener in listeners]
    for listener in listeners:
        listener.close()
    return ports


def now_ms():
    return time.time_ns() // 1_000_000


def clock_gap():
    """How far the wall clock is ahead of the steady clock, in seconds. It grows by the length of each sleep."""
    return time.time() - time.monotonic()


class Connection:
    """One connection to a server that stays open, as a client's does. It is opened again only after an error, or when
    the server was stopped. Each thread that talks to a server has one of its own."""

    def __init__(self, address):
        self.address = address
        self.socket = None
        self.file = None

    def ask(self, command, timeout=10.0):
        """Sends one command, and returns the answer's line, or None if the server doesn't answer. A command that got
        no answer isn't sent again: it may have been carried out."""
        try:
            if self.socket is None:
                self.socket = socket.create_connection(self.address, timeout=timeout)
                self.file = self.socket.makefile("rwb")
            self.socket.settimeout(timeout)
            self.file.write(command.encode() + b"\n")
            self.file.flush()
            line = self.file.readline()
        except OSError:
            line = b""
        if not line:
            self.close()
            return None
        return line.decode().rstrip("\r\n")

    def close(self):
        for part in (self.file, self.socket):
            if part is not None:
                with contextlib.suppress(OSError):
                    part.close()
        self.socket = self.file = None


def parse_report(answer):
    """The facts of an answer to `REPLICA` as a dictionary, empty if there is none."""
    if not answer or not answer.startswith("REPLICA "):
        return {}
    text = answer[len("REPLICA "):]
    facts = {}
    if " failure=" in text:
        text, facts["failure"] = text.split(" failure=", 1)
    for word in text.split():
        name, _, value = word.partition("=")
        facts[name] = value
    return facts


def tells_successors(server):
    """Whether a server speaks version 2 of replication, in which a new primary tells the old one with SUCCESSOR."""
    connection = Connection(server.address)
    answer = connection.ask("REPLICATE 2 2", timeout=5.0)
    connection.close()
    return bool(answer) and "REPLICATION_VERSION" not in answer


def host_port(address):
    return f"{address[0]}:{address[1]}"


def wait_until(what, condition, seconds):
    deadline = time.monotonic() + seconds
    while not condition():
        if time.monotonic() > deadline:
            raise Failure(f"waited {seconds} seconds for: {what}")
        time.sleep(0.2)


def ok(answer, what):
    if answer is None or not answer.startswith("OK"):
        raise Failure(f"{what} answered {answer!r}")
    return answer


def milliseconds(text):
    """A duration such as 90s, 2m or 1h, in milliseconds."""
    units = {"ms": 1, "s": 1_000, "m": 60_000, "h": 3_600_000}
    match = re.fullmatch(r"(\d+)(ms|s|m|h)", text)
    if not match:
        raise argparse.ArgumentTypeError(f"{text} isn't a duration such as 90s, 2m or 1h")
    return int(match[1]) * units[match[2]]


def log_message(line):
    """The level and message of a warning or error in a server's log, without its fields and numbers, or None."""
    match = re.match(r"\S+\s+(WARN|ERROR)\s+(.*)", line)
    if not match:
        return None
    message = re.sub(r"\d+", "N", re.split(r" \w+=", match[2], maxsplit=1)[0])
    return f"{match[1]} {message[:150]}"


# What a replica logs when a deletion cuts periods whose points it has removed in part: it takes their values from its
# primary, and has none until they come.
CUT_WITHOUT_VALUES = "a deletion cut periods of rollups whose points have expired here in part"
# How long before it becomes the primary a server may have logged that, for such a period to stay without a value.
EXCUSE_SECONDS = 15.0


def log_time(line):
    """The moment of a line of a server's log, in seconds of the wall clock, or None."""
    try:
        return datetime.datetime.fromisoformat(line.split(" ", 1)[0].rstrip("Z")).replace(
            tzinfo=datetime.timezone.utc).timestamp()
    except ValueError:
        return None


def periods_without_values(paths):
    """The periods of the rollup of the metric with a retention, for its first series, that may have no value for good:
    a deletion cut them on a replica that had removed some of their points, and the replica became the primary within
    EXCUSE_SECONDS, or was the primary already, before the value of its primary came. Only the two periods at the ends
    of such a deletion are meant; those wholly inside it have no value anyway."""
    periods = set()
    for path in paths:
        role, waiting = None, []
        for line in path.read_text(errors="replace").splitlines() if path.exists() else []:
            at = log_time(line)
            found = re.search(r'replication is on role="(\w+)"', line)
            if found:
                role = found[1]
            elif "this server is the primary now" in line:
                role = "primary"
                periods.update(cut for began, cut in waiting if at is not None and at - began <= EXCUSE_SECONDS)
                waiting = []
            elif "follows another primary" in line or "following the primary" in line:
                role = "replica"
            if CUT_WITHOUT_VALUES in line and EXPIRING in line and EXPIRING_ROLLUP in line:
                start, end = int(re.search(r" start=(-?\d+)", line)[1]), int(re.search(r" end=(-?\d+)", line)[1])
                cut = {start - start % ROLLUP_MS, end - end % ROLLUP_MS}
                if role == "primary":
                    periods.update(cut)
                elif at is not None:
                    waiting.extend((at, period) for period in cut)
    return periods


def judge(found, must, maybe, read=None):
    """Why a period's sum and count, `found`, can't be what its points give, or None if they can: every point of `must`
    counts, and any choice of those of `maybe`, each with its number. `read` are the points of the period as the same
    server reads them, if they haven't expired: then the period has their values exactly."""
    if read is not None:
        lost = sorted(timestamp for timestamp, number in must.items() if read.get(timestamp) != number)
        foreign = sorted(
            timestamp for timestamp, number in read.items()
            if must.get(timestamp, maybe.get(timestamp)) != number
        )
        if lost or foreign:
            return f"the points read lack the confirmed ones at {lost[:5]} or have others at {foreign[:5]}"
        expected = (sum(read.values()), len(read)) if read else (None, None)
        return None if found == expected else f"the points read give {expected[0]:g} and {expected[1]}" if read else (
            "the points read are none")
    total, count = found
    numbers = sorted(maybe.values())
    if found == (None, None):
        return f"{len(must)} confirmed points give a value" if must else None
    floor = sum(must.values())
    if total is None or count is None or not 0 <= count - len(must) <= len(numbers):
        return (f"the {len(must)} confirmed points give {floor:g} and {len(must)}, with up to {len(numbers)} more of "
                f"writes without a clear answer")
    chosen, rest = int(count) - len(must), total - floor
    if chosen == 0 or rest != int(rest):
        return None if rest == 0 else f"the {len(must)} confirmed points give {floor:g} and {len(must)}"
    # Which sums a choice of `chosen` of the numbers gives, as bits of an integer, counted from `chosen` times the least.
    least = int(numbers[0])
    reach = [1] + [0] * chosen
    for index, number in enumerate(numbers):
        step = int(number) - least
        for size in range(min(index + 1, chosen), 0, -1):
            reach[size] |= reach[size - 1] << step
    shifted = int(rest) - chosen * least
    if shifted >= 0 and reach[chosen] >> shifted & 1:
        return None
    return (f"the {len(must)} confirmed points give {floor:g} and {len(must)}, and no choice of {chosen} of the "
            f"{len(numbers)} writes without a clear answer makes up the rest, {rest:g}")


# What a server logs when it restarts itself to put a new copy from its primary in place.
SELF_COPY = "the copy from the primary goes in place of the data when Nova starts again"


class Server:
    """One data directory, run by one build or the other, as the primary or as a replica."""

    def __init__(self, name, directory):
        self.name = name
        self.directory = directory / name
        self.data = self.directory / "data"
        port, status_port = free_ports(2)
        self.address = ("127.0.0.1", port)
        self.status = f"127.0.0.1:{status_port}"
        self.process = None
        self.program = None
        self.options = []
        self.connection = Connection(self.address)

    def ask(self, command, timeout=10.0):
        return self.connection.ask(command, timeout)

    def ask_fresh(self, command, timeout=60.0):
        """Sends a command on a new connection: a server that restarted itself, as a replica does to put a new copy in
        place, has closed the one that stays open, and a command sent there would get no answer."""
        connection = Connection(self.address)
        try:
            return connection.ask(command, timeout)
        finally:
            connection.close()

    def report(self):
        return parse_report(self.ask("REPLICA", timeout=2.0))

    def running(self):
        return self.process is not None and self.process.poll() is None

    def start(self, program, primary=None):
        """Starts with `program`, as a replica of `primary`, or as a primary without one."""
        self.directory.mkdir(parents=True, exist_ok=True)
        settings = self.directory / "nova.toml"
        if primary is None:
            settings.write_text("replication = true\n")
        else:
            settings.write_text(f'replica_of = "{host_port(primary.address)}"\nreplica_name = "{self.name}"\n')
        environment = os.environ | {"NOVA_ALLOW_WITHOUT_PASSWORD": "true"}
        command = [
            str(program), "--listen", host_port(self.address), "--status-listen", self.status, "--config",
            str(settings), "--data-dir", str(self.data), "--expiry-delay-ms", str(EXPIRY_DELAY_MS), "--no-banner",
            *self.options,
        ]
        with open(self.directory / "nova.log", "ab") as log:
            log.write(f"\n==== {time.strftime('%H:%M:%S')} start with {program}\n".encode())
            log.flush()
            self.process = subprocess.Popen(command, env=environment, stdout=log, stderr=log)
        self.program = program
        deadline = time.monotonic() + START_SECONDS
        self.connection.close()
        while self.ask("PING", timeout=1.0) != "PONG":
            if self.process.poll() is not None or time.monotonic() > deadline:
                raise Failure(f"{self.name} didn't start; see {self.directory / 'nova.log'}")
            time.sleep(0.05)

    def stop(self, kill=False):
        """Ends the process, with SIGKILL or SIGTERM. It is only ever ended by its process ID."""
        self.connection.close()
        if not self.running():
            return
        os.kill(self.process.pid, signal.SIGKILL if kill else signal.SIGTERM)
        try:
            self.process.wait(120)
        except subprocess.TimeoutExpired:
            os.kill(self.process.pid, signal.SIGKILL)
            self.process.wait()
            raise Failure(f"{self.name} didn't end within 2 minutes of SIGTERM") from None

    def position(self):
        facts = self.report()
        return int(facts["position"]) if "position" in facts else None

    def query(self, command):
        answer = self.ask(command, timeout=60.0)
        if answer is None or answer.startswith("ERR"):
            raise Failure(f"{self.name} answered {command} with {answer!r}")
        return answer

    def points(self, series, first, last):
        """The points of a series between two timestamps, by timestamp."""
        found = {}
        start = first
        while start <= last:
            end = min(start + READ_PART_MS - 1, last)
            answer = self.query(f"RANGE {series} {start} {end}")
            if not answer.startswith("POINTS ") or "INCOMPLETE" in answer:
                raise Failure(f"{self.name} answered a read with {answer[:200]!r}")
            body = answer.split(" ", 2)[2] if answer.count(" ") >= 2 else ""
            for point in filter(None, body.split(";")):
                timestamp, number = point.split(" ")
                found[int(timestamp)] = float(number)
            start = end + 1
        return found

    def periods(self, function, first, last, series=ROLLUP_SERIES):
        """The values of a rollup per period, by the time that each starts, as a query by its name gives them."""
        answer = self.query(f"QUERY {series} {first} {last} {function} EVERY {ROLLUP_MS}")
        words = answer.split(" ")
        if words[0] != "SERIES" or "INCOMPLETE" in words:
            raise Failure(f"{self.name} answered a query of the rollup with {answer[:200]!r}")
        if words[1] == "0":
            return {}
        values = words[4:4 + 2 * int(words[3])]
        return {int(values[i]): float(values[i + 1]) for i in range(0, len(values), 2)}

    def rollup_status(self, name=ROLLUP):
        """How far a rollup is, as `/status` describes it."""
        try:
            with urllib.request.urlopen(f"http://{self.status}/status", timeout=5.0) as response:
                text = response.read().decode()
        except OSError as error:
            return f"no status: {error}"
        match = re.search(rf"{re.escape(name)} (complete=\S+ frozen=\S+ waiting_segments=\S+)", text)
        return match[1] if match else "no rollup in the status"

    def set_aside(self, program):
        """The points that files in `replaced/` name, by series and timestamp, as `nova-server changes` prints them, and
        the deletions that they name, by ("DELETE", series, start, end)."""
        named = {}
        for path in sorted((self.data / "replaced").glob("*.changes")):
            printed = subprocess.run(
                [str(program), "changes", str(path)], capture_output=True, text=True, check=False, timeout=300,
            )
            for line in printed.stdout.splitlines():
                match = re.fullmatch(r"WRITE (\S+) (-?\d+) (\S+)", line)
                if match:
                    named[(match[1], int(match[2]))] = float(match[3])
                match = re.fullmatch(r"DELETE (\S+) (-?\d+) (-?\d+)", line)
                if match:
                    named[("DELETE", match[1], int(match[2]), int(match[3]))] = True
        return named

    def log_lines(self):
        path = self.directory / "nova.log"
        return path.read_text(errors="replace").splitlines() if path.exists() else []


class Confirmed:
    """The points that the primary confirmed, in the order of their timestamps, in arrays, so that hours of them take
    little memory."""

    def __init__(self):
        self.timestamps = array.array("q")
        self.numbers = array.array("q")

    def add(self, timestamp, number):
        self.timestamps.append(timestamp)
        self.numbers.append(number)

    def between(self, first, last):
        """The confirmed points from `first` to `last`, by timestamp."""
        start = bisect.bisect_left(self.timestamps, first)
        end = bisect.bisect_right(self.timestamps, last)
        return {self.timestamps[i]: float(self.numbers[i]) for i in range(start, end)}


class Writer:
    """Writes numbered points to the primary of the moment, each to the three series with the same timestamp, and keeps those
    that were confirmed. The number is the value. A write that was sent and not answered may have been stored, so it is
    kept apart: the primary may have such points, and none other that wasn't confirmed."""

    def __init__(self, primary, options):
        self.primary = primary
        self.options = options
        self.lock = threading.Lock()
        self.confirmed = {POINTS: Confirmed(), EXPIRING: Confirmed(), EXPIRING_OTHER: Confirmed()}
        self.uncertain = {}
        self.refusals = collections.Counter()
        self.last_timestamp = 0
        self.last_confirmed = time.monotonic()
        self.longest_wait = 0.0
        self.break_refusal = options.break_check == "refusal"
        self.stopping = threading.Event()
        self.thread = threading.Thread(target=self.run, daemon=True)

    def start(self):
        self.last_confirmed = time.monotonic()
        self.thread.start()

    def stop(self):
        if self.stopping.is_set():
            return
        self.stopping.set()
        self.thread.join(60)
        with self.lock:
            self.longest_wait = max(self.longest_wait, time.monotonic() - self.last_confirmed)

    def send(self, connection, command):
        """Sends one write. Returns the answer, and the reason if it wasn't confirmed."""
        try:
            connection.write(command.encode() + b"\n")
            connection.flush()
            line = connection.readline()
        except OSError:
            return "no answer"
        if not line:
            return "no answer"
        answer = line.decode().rstrip("\r\n")
        if answer == "OK":
            return None
        words = answer.split(" ")
        return words[1] if words[0] == "ERR" and len(words) > 1 else words[0]

    def run(self):
        number = 0
        connection = connected_to = None
        pace = 1.0 / self.options.rate
        while not self.stopping.is_set():
            primary = self.primary
            if connection is not None and connected_to is not primary:
                with contextlib.suppress(OSError):
                    connection.close()
                connection = None
            number += 1
            timestamp = max(now_ms(), self.last_timestamp + 1)
            self.last_timestamp = timestamp
            for series in (POINTS, EXPIRING, EXPIRING_OTHER):
                command = f"WRITE {series} {timestamp} {number}"
                if self.break_refusal and number > 100:
                    self.break_refusal = False
                    command = f"WRITE {series} {timestamp}"
                if connection is None:
                    try:
                        connection = socket.create_connection(primary.address, timeout=5.0).makefile("rwb")
                        connected_to = primary
                    except OSError:
                        connection = None
                if connection is None:
                    reason = "no connection"
                    time.sleep(0.05)
                else:
                    reason = self.send(connection, command)
                    if reason == "no answer":
                        with contextlib.suppress(OSError):
                            connection.close()
                        connection = None
                with self.lock:
                    if reason is None:
                        self.confirmed[series].add(timestamp, number)
                        if series == POINTS:
                            now = time.monotonic()
                            self.longest_wait = max(self.longest_wait, now - self.last_confirmed)
                            self.last_confirmed = now
                    else:
                        self.refusals[reason] += 1
                        if reason in MAYBE_DONE:
                            self.uncertain[(series, timestamp)] = float(number)
            time.sleep(pace)
        if connection is not None:
            with contextlib.suppress(OSError):
                connection.close()


class Deleter:
    """Deletes short ranges of the first series of the metric with a retention, now and then, on the primary of the
    moment: ranges about as old as the retention, so that some cut periods whose points have expired while the rollup
    still waits for them, and others periods whose points are partly gone, which is refused with ROLLUP_FROZEN. It
    keeps each range with what came of it: done, refused, or unknown when the answer didn't come."""

    def __init__(self, pair):
        self.pair = pair
        self.random = random.Random(pair.random.random())
        self.retention_ms = milliseconds(pair.options.retention)
        self.deletions = []
        self.refusals = collections.Counter()
        self.stopping = threading.Event()
        self.thread = threading.Thread(target=self.run, daemon=True)

    def start(self):
        self.thread.start()

    def stop(self):
        self.stopping.set()
        self.thread.join(60)

    def delete(self, start, end):
        """Sends one deletion on a connection of its own. Returns None if it was done, else the reason."""
        try:
            connection = socket.create_connection(self.pair.primary.address, timeout=5.0)
        except OSError:
            return "no connection"
        try:
            connection.settimeout(30.0)
            file = connection.makefile("rwb")
            file.write(f"DELETE {EXPIRING} {start} {end}\n".encode())
            file.flush()
            line = file.readline()
        except OSError:
            line = b""
        finally:
            with contextlib.suppress(OSError):
                connection.close()
        if not line:
            return "no answer"
        answer = line.decode().rstrip("\r\n")
        if answer == "OK":
            return None
        words = answer.split(" ")
        return words[1] if words[0] == "ERR" and len(words) > 1 else answer

    def run(self):
        began = now_ms()
        # Until the first points come close to the retention, a deletion here would only cut young periods.
        while not self.stopping.wait(1.0) and now_ms() - began < self.retention_ms - 20_000:
            pass
        while not self.stopping.wait(self.random.uniform(0.5, DELETE_SECONDS)):
            start = now_ms() - self.random.randint(self.retention_ms - 20_000, self.retention_ms + 25_000)
            end = start + self.random.randint(300, 8_000)
            if start < began:
                continue
            reason = self.delete(start, end)
            outcome = "done" if reason is None else "unknown" if reason in MAYBE_DONE else "refused"
            # The time before which the rollup's values can't change anymore, right after: once it passed the start of
            # a deletion that was done, points of other series in its periods went while its values waited.
            status = self.pair.primary.rollup_status(EXPIRING_ROLLUP) if reason is None else ""
            frozen = re.search(r"frozen=(\d+)", status)
            self.deletions.append((start, end, outcome, time.monotonic(), int(frozen[1]) if frozen else None))
            if reason is not None:
                self.refusals[reason] += 1


class Pair:
    """Two servers in directories of their own, with a writer, and what happened to them."""

    def __init__(self, run, name, directory):
        self.run = run
        self.options = run.options
        self.random = run.random
        self.name = name
        self.directory = run.work / directory
        self.a = Server("a", self.directory)
        self.b = Server("b", self.directory)
        self.primary, self.replica = self.a, self.b
        self.writer = None
        self.deleter = None
        self.order = "-"
        self.kills = collections.Counter()
        # The longest time that an old primary took to step aside by itself once it ran again.
        self.longest_step_aside = 0.0
        self.promote_killed = False
        self.old_replica = "-"
        self.excused = 0
        self.started = time.monotonic()
        self.gap = clock_gap()

    def slept(self):
        """The seconds that the machine slept, or the wall clock was set, since the pair began; 0 if hardly any."""
        seconds = clock_gap() - self.gap
        return seconds if abs(seconds) > SLEEP_SECONDS else 0.0

    def begin(self, program):
        retention = self.options.retention
        if self.options.break_check == "gone":
            # The servers keep the points for longer than the checks expect.
            retention = f"{milliseconds(retention) + 2 * GONE_MARGIN_MS}ms"
        self.a.start(program)
        self.b.start(program, self.a)
        ok(self.a.ask(f"RETENTION SET upgrade.expiring {retention}"), "RETENTION SET")
        ok(self.a.ask(f"ROLLUP SET upgrade.points EVERY {ROLLUP_MS // 1000}s OF SUM,COUNT AS {ROLLUP}"),
           "ROLLUP SET")
        ok(self.a.ask(f"ROLLUP SET upgrade.expiring EVERY {ROLLUP_MS // 1000}s OF SUM,COUNT AS {EXPIRING_ROLLUP}"),
           "ROLLUP SET")
        self.writer = Writer(self.a, self.options)
        self.writer.start()

    def stop(self):
        if self.deleter:
            self.deleter.stop()
        if self.writer:
            self.writer.stop()
        for server in (self.a, self.b):
            with contextlib.suppress(Failure):
                server.stop()

    def catch_up(self, replica, primary):
        """Waits until the replica follows the primary and has every change that the primary had when the wait began.
        The writer doesn't pause, so the two don't meet while it writes."""
        wait_until(f"{primary.name} answers", lambda: primary.position() is not None, CATCH_UP_SECONDS)
        target = primary.position()

        def reached():
            facts = replica.report()
            return facts.get("connected") == "true" and int(facts.get("position", -1)) >= target

        wait_until(f"{replica.name} catches up with {primary.name}", reached, CATCH_UP_SECONDS)

    def kill_soon(self, server, primary=None):
        """Ends a server that has just started with SIGKILL at a random moment of its first half second, and starts it
        again with the same build."""
        time.sleep(self.random.uniform(0, 0.5))
        self.kills["catching up" if primary else "primary"] += 1
        server.stop(kill=True)
        server.start(server.program, primary)

    def upgrade_replica(self, program, kill):
        replica, primary = self.replica, self.primary
        replica.stop()
        replica.start(program, primary)
        if kill == "catching up":
            self.kill_soon(replica, primary)
        self.catch_up(replica, primary)

    def switch(self, program, kill):
        """A planned switch: the replica becomes the primary, the writer follows it, and the old primary, with
        `program`, follows it."""
        old, new = self.primary, self.replica
        if kill == "promoting":
            # The old primary ends during the promotion, at a random moment: before, during or after its handover.
            answers = []

            def promote():
                # On a connection of its own, since this thread goes on meanwhile.
                connection = Connection(new.address)
                answers.append(connection.ask("REPLICA PROMOTE", timeout=60.0))
                connection.close()

            promotion = threading.Thread(target=promote)
            promotion.start()
            time.sleep(self.random.uniform(0, 0.1))
            old.stop(kill=True)
            killed_at = time.monotonic()
            promotion.join(90)
            self.kills[kill] += 1
            self.promote_killed = True
            answer = answers[0] if answers else None
            if answer is None or not answer.startswith("OK"):
                # The old primary is off, so nothing takes writes there: the replica takes over with what it has.
                ok(new.ask_fresh("REPLICA PROMOTE FORCE"), f"REPLICA PROMOTE FORCE on {new.name}")
        else:
            ok(new.ask_fresh("REPLICA PROMOTE"), f"REPLICA PROMOTE on {new.name}")
        self.primary, self.replica = new, old
        self.writer.primary = new
        if kill == "promoted":
            self.kills[kill] += 1
            new.stop(kill=True)
            new.start(new.program)
        if old.program != program or not old.running():
            old.stop()
            old.start(program, new)
        if kill == "promoting" and tells_successors(old) and tells_successors(new):
            self.steps_aside(old, new, time.monotonic() - killed_at)
        # Until its handover has ended, the old primary refuses REPLICA OF, as Redis refuses REPLICAOF during a FAILOVER.
        deadline = time.monotonic() + CATCH_UP_SECONDS
        while True:
            answer = old.ask_fresh(f"REPLICA OF {host_port(new.address)}")
            if answer is None or "hands over" not in answer or time.monotonic() > deadline:
                break
            time.sleep(0.2)
        ok(answer, f"REPLICA OF on {old.name}")
        if kill == "following":
            time.sleep(self.random.uniform(0, 0.5))
            self.kills[kill] += 1
            old.stop(kill=True)
            old.start(program, new)
        self.catch_up(old, new)

    def steps_aside(self, old, new, off_seconds):
        """Checks what the old primary, which stopped during the promotion, does once it runs again. The replica took
        over in the end, whatever moment the kill hit. If the old one had stored that it hands over, it refuses writes
        by itself once the new primary called it. If it hadn't, it is still the primary, and the new one says that two
        servers accept writes, until REPLICA OF, which the caller sends next."""
        started = time.monotonic()
        deadline = started + STEP_ASIDE_SECONDS + min(60.0, off_seconds)
        facts = old.report()
        if facts.get("role") == "primary":
            address = host_port(old.address)
            while new.report().get("old_primary_writes") != address:
                if time.monotonic() > deadline:
                    raise Failure(f"{new.name} doesn't say that {old.name} still accepts writes: {new.report()}")
                time.sleep(0.2)
            self.kills["still the primary, REPLICA OF sent"] += 1
            return
        while facts.get("role") not in ("replaced", "replica"):
            if time.monotonic() > deadline:
                raise Failure(f"{old.name} didn't step aside by itself after the promotion: {facts}")
            time.sleep(0.2)
            facts = old.report()
        self.kills["stepped aside by itself"] += 1
        self.longest_step_aside = max(self.longest_step_aside, time.monotonic() - started)

    def upgrade_primary_first(self, program, kill):
        """The primary starts with the new build first. Its replica of the earlier build is either refused with
        REPLICA_TOO_OLD, which is right, or follows correctly. Then the replica is upgraded too."""
        primary, replica = self.primary, self.replica
        primary.stop()
        primary.start(program)
        if kill == "catching up":
            self.kill_soon(primary)
        target = primary.position()
        deadline = time.monotonic() + CATCH_UP_SECONDS
        while True:
            facts = replica.report()
            if "REPLICA_TOO_OLD" in facts.get("failure", "") and facts.get("connected") != "true":
                self.old_replica = "refused"
                break
            if facts.get("connected") == "true" and int(facts.get("position", -1)) >= target:
                self.old_replica = "followed"
                break
            if time.monotonic() > deadline:
                raise Failure(f"the replica of the earlier build neither followed nor was refused: {facts}")
            time.sleep(0.2)
        self.upgrade_replica(program, None)

    def mid_check(self, server):
        """While the primary is the earlier build, a query of the rollup by its name on `server` has the sum and the
        count of each period that has ended, as its own points give them. A period whose points changed during the read
        isn't judged. Each wrong period says whether all confirmed points of it were on the server."""
        confirmed = self.writer.confirmed[POINTS]
        if not confirmed.timestamps:
            return
        first = confirmed.timestamps[0]
        start = first - first % ROLLUP_MS
        # At least three periods that have ended, while the writer goes on.
        while now_ms() < start + 4 * ROLLUP_MS:
            time.sleep(0.2)
        end = now_ms()
        end -= end % ROLLUP_MS
        before = server.points(POINTS, start, end - 1)
        sums, counts = server.periods("SUM", start, end - 1), server.periods("COUNT", start, end - 1)
        after = server.points(POINTS, start, end - 1)
        stable = collections.defaultdict(lambda: [0.0, 0, True])
        for points in (before, after):
            for timestamp in points:
                stable[timestamp - timestamp % ROLLUP_MS]
        for timestamp in set(before) | set(after):
            period = stable[timestamp - timestamp % ROLLUP_MS]
            if before.get(timestamp) != after.get(timestamp):
                period[2] = False
            elif timestamp in before:
                period[0] += before[timestamp]
                period[1] += 1
        wrong, judged = [], 0
        for period in sorted(set(stable) | set(sums) | set(counts)):
            total, count, is_stable = stable.get(period, (0.0, 0, True))
            if not is_stable:
                continue
            judged += 1
            # A period without points has no value.
            if sums.get(period) == (total if count else None) and counts.get(period) == (count if count else None):
                continue
            wanted = confirmed.between(period, period + ROLLUP_MS - 1)
            all_there = all(before.get(timestamp) == number for timestamp, number in wanted.items())
            wrong.append(
                f"period {period}: the query has {sums.get(period)} and {counts.get(period)}, its points {total:g} and "
                f"{count}, {'all' if all_there else 'not all'} {len(wanted)} confirmed points of the period there"
            )
        print(f"{self.name}: while the primary is the earlier build, {judged} periods of the rollup on {server.name} "
              f"judged, {len(wrong)} wrong", flush=True)
        if wrong:
            raise Failure(f"the rollup on {server.name} is wrong while the primary is the earlier build: "
                          f"{'; '.join(wrong)}; its status: {server.rollup_status()}")

    def wrong_rollup(self, server, model, start, last):
        """What is wrong with the rollup on a server, or None."""
        sums, counts = server.periods("SUM", start, last), server.periods("COUNT", start, last)
        if self.options.break_check == "rollup":
            sums[next(iter(sums))] += 1
        wrong = [
            f"{sums.get(period)} and {counts.get(period)} for the period at {period}, and its points {total:g} and "
            f"{count}"
            for period, (total, count) in sorted(model.items())
            if sums.get(period) != total or counts.get(period) != count
        ]
        if wrong:
            # The check of the points came first: all points of every period are on both servers.
            return (f"the rollup on {server.name} has {'; '.join(wrong)}, with all points of these periods on both "
                    f"servers")
        if set(sums) - set(model) or set(counts) - set(model):
            return f"the rollup on {server.name} has periods without points"
        return None

    def check(self, program):
        """The checks of the module's description. Returns how many points were confirmed."""
        options, writer = self.options, self.writer
        if self.deleter:
            self.deleter.stop()
        writer.stop()
        primary, replica = self.primary, self.replica
        breaking = options.break_check
        confirmed = writer.confirmed[POINTS]
        if not confirmed.timestamps:
            raise Failure("no write was confirmed")
        first, last = confirmed.timestamps[0], confirmed.timestamps[-1]
        middle = confirmed.timestamps[len(confirmed.timestamps) // 2]
        if breaking in ("missing", "excused"):
            ok(primary.ask(f"DELETE {POINTS} {middle} {middle}"), "DELETE")
            # As if a kill had hit the promotion: the point still has to be named in replaced/, and isn't.
            self.promote_killed = self.promote_killed or breaking == "excused"
        if breaking == "extra":
            ok(primary.ask(f"WRITE {POINTS} {last + 1} 7"), "WRITE")
        if breaking == "kept":
            ok(primary.ask("RETENTION SET upgrade.expiring 1s"), "RETENTION SET")
        if self.random.random() < 0.5:
            self.kills["restart before the check"] += 1
            replica.stop()
            replica.start(replica.program, primary)
        # Once the writer has stopped, both servers come to the same position.
        wait_until(
            "both servers have the same position",
            lambda: replica.report().get("connected") == "true"
            and replica.position() == primary.position(),
            CATCH_UP_SECONDS,
        )
        if writer.longest_wait > options.max_wait or breaking == "wait":
            raise Failure(f"a write waited {writer.longest_wait:.1f} s for a confirmation, more than {options.max_wait}")
        unexpected = {reason: count for reason, count in writer.refusals.items() if reason not in EXPECTED_REFUSALS}
        if unexpected:
            raise Failure(f"writes were refused for reasons that aren't expected: {unexpected}")
        if self.deleter:
            unexpected = {
                reason: count for reason, count in self.deleter.refusals.items()
                if reason not in EXPECTED_DELETE_REFUSALS
            }
            if unexpected:
                raise Failure(f"deletions were refused for reasons that aren't expected: {unexpected}")

        # Every confirmed point is on the primary, or, after a kill during a promotion, named in replaced/.
        on_primary = primary.points(POINTS, first, last + 1)
        on_replica = replica.points(POINTS, first, last + 1)
        wanted = confirmed.between(first, last)
        missing = {timestamp: number for timestamp, number in wanted.items() if on_primary.get(timestamp) != number}
        # After a kill during a promotion, what the old primary confirmed and the new one lacks is in replaced/.
        named = {}
        if self.promote_killed:
            for server in (primary, replica):
                named.update(server.set_aside(program))
        if missing and self.promote_killed:
            excused = {timestamp for timestamp, number in missing.items() if named.get((POINTS, timestamp)) == number}
            self.excused = len(excused)
            missing = {timestamp: number for timestamp, number in missing.items() if timestamp not in excused}
        if missing:
            timestamp = min(missing)
            raise Failure(
                f"{len(missing)} confirmed points are missing or wrong on the primary, the first at {timestamp} with "
                f"{missing[timestamp]:g}, where it has {on_primary.get(timestamp)}"
            )
        # Nothing that wasn't sent.
        for timestamp, number in on_primary.items():
            if wanted.get(timestamp, writer.uncertain.get((POINTS, timestamp))) != number:
                raise Failure(f"the primary has a point that wasn't written: {timestamp} {number:g}")
        # Both servers hold the same points.
        if breaking == "differ":
            on_replica.pop(middle, None)
        if on_primary != on_replica:
            differing = sorted(set(on_primary.items()) ^ set(on_replica.items()))
            raise Failure(f"{len(differing)} points differ between the servers, the first {differing[0]}")

        # A query of the rollup by its name has the sum and the count of each period, as the points give them.
        model = collections.defaultdict(lambda: [0.0, 0])
        for timestamp, number in on_primary.items():
            period = model[timestamp - timestamp % ROLLUP_MS]
            period[0] += number
            period[1] += 1
        start = first - first % ROLLUP_MS
        for server in (primary, replica):
            wrong = self.wrong_rollup(server, model, start, last)
            if wrong is not None:
                raise Failure(f"{wrong}; its status: {server.rollup_status()}")

        # The points with a retention: the old ones are gone, the young ones there, on both.
        retention_ms = milliseconds(options.retention)
        expiring = writer.confirmed[EXPIRING]
        now = now_ms()
        kept_from = now - retention_ms + KEPT_MARGIN_MS
        gone_before = now - retention_ms - GONE_MARGIN_MS
        for server in (primary, replica):
            found = server.points(EXPIRING, first, now)
            old = [timestamp for timestamp in found if timestamp < gone_before]
            if old:
                raise Failure(f"{server.name} still has {len(old)} points that expired, the first at {min(old)}")
            young = expiring.between(max(first, kept_from), last)
            lost = [
                timestamp
                for timestamp, number in young.items()
                if found.get(timestamp) != number and named.get((EXPIRING, timestamp)) != number
                and not self.in_a_deletion(timestamp)
            ]
            if lost:
                raise Failure(
                    f"{server.name} lacks {len(lost)} confirmed points younger than the retention, the first at "
                    f"{min(lost)}"
                )
        if self.deleter:
            self.check_expiring_rollup(named, first, last)
        return len(wanted)

    def rollup_servers(self):
        """The servers whose rollups are checked, the primary first."""
        return [self.primary, self.replica]

    def in_a_deletion(self, timestamp):
        """Whether a deletion that may have been done covers the timestamp."""
        return self.deleter is not None and any(
            start <= timestamp <= end for start, end, outcome, *_ in self.deleter.deletions if outcome != "refused"
        )

    def check_expiring_rollup(self, named, first, last):
        """A query of the rollup of the metric with a retention by its name has the sum and the count of each period that
        has ended, for both series, as the points in it give them: also for periods whose points have expired since.

        A confirmed point that no done deletion covered has to count. A write without an answer, or with NO_MAJORITY,
        is there completely or not at all, and so is a point that `replaced/` names, or one that a deletion without an
        answer covered: of those, any choice may count. So the count has to lie between the two, and the sum has to be
        one that such a choice gives. For a period whose points haven't expired, the points themselves are read on the
        same server: they have to hold every confirmed one and nothing else, and the rollup has to have their values.
        The servers with data have to agree on such a period. A done deletion that `replaced/` names was set aside, so
        it didn't happen. The rollup may take a while to show what a deletion left. A period that
        `periods_without_values` names may have no value, but not a different one."""
        writer, deleter = self.writer, self.deleter
        done, unsure = [], []
        for start, end, outcome, *_ in deleter.deletions:
            if outcome == "unknown":
                unsure.append((start, end))
            elif outcome == "done" and ("DELETE", EXPIRING, start, end) not in named:
                done.append((start, end))
        if self.options.break_check == "cut":
            # As if the first deletion that took points hadn't happened: the rollup no longer has what it covered.
            expiring = writer.confirmed[EXPIRING]
            done = [deletion for deletion in done if not expiring.between(*deletion)] + [
                deletion for deletion in done if expiring.between(*deletion)][1:]
        start = first - first % ROLLUP_MS
        end = last - last % ROLLUP_MS
        servers = self.rollup_servers()
        # Missing, never different: periods that a deletion cut on a replica shortly before it became the primary.
        may_lack = periods_without_values(server.data.parent / "nova.log" for server in servers)
        lacking = set()
        judged = collections.Counter()
        settled_after = 0.0
        broken = []
        for series in (EXPIRING, EXPIRING_OTHER):
            rollup = f"{EXPIRING_ROLLUP}{series[series.index('{'):]}"
            must = collections.defaultdict(dict)
            maybe = collections.defaultdict(dict)

            def covered(timestamp, deletions):
                return series == EXPIRING and any(low <= timestamp <= high for low, high in deletions)

            for timestamp, number in writer.confirmed[series].between(start, end - 1).items():
                if not covered(timestamp, done):
                    sure = (series, timestamp) not in named and not covered(timestamp, unsure)
                    (must if sure else maybe)[timestamp - timestamp % ROLLUP_MS][timestamp] = number
            for key, number in list(writer.uncertain.items()) + [item for item in named.items() if len(item[0]) == 2]:
                if key[0] == series and start <= key[1] < end and not covered(key[1], done):
                    period = maybe[key[1] - key[1] % ROLLUP_MS]
                    period[key[1]] = float(number)
                    must[key[1] - key[1] % ROLLUP_MS].pop(key[1], None)
            values = {}
            for server in servers:
                # The points of periods with a choice in them that haven't expired, read before the rollup.
                young = now_ms() - deleter.retention_ms + KEPT_MARGIN_MS
                read = {
                    period: server.points(series, period, period + ROLLUP_MS - 1)
                    for period in maybe if period >= young
                }
                began = time.monotonic()
                while True:
                    sums = server.periods("SUM", start, end - 1, rollup)
                    counts = server.periods("COUNT", start, end - 1, rollup)
                    periods = set(must) | set(maybe) | set(sums) | set(counts)
                    found = {period: (sums.get(period), counts.get(period)) for period in periods}
                    lack = {
                        period for period in periods
                        if series == EXPIRING and period in may_lack and found[period] == (None, None)
                        and (must.get(period) or maybe.get(period))
                    }
                    wrong = [
                        f"{found[period][0]} and {found[period][1]} for the period at {period}, where {why}"
                        for period in sorted(periods - lack)
                        for why in [judge(found[period], must.get(period, {}), maybe.get(period, {}), read.get(period))]
                        if why
                    ]
                    if not wrong:
                        break
                    if time.monotonic() - began > ROLLUP_SETTLE_SECONDS:
                        raise Failure(
                            f"the rollup of {series} on {server.name}, with {len(done)} deletions done, has "
                            f"{'; '.join(wrong[:5])}{' and more' if len(wrong) > 5 else ''}; its status: "
                            f"{server.rollup_status(EXPIRING_ROLLUP)}"
                        )
                    time.sleep(1.0)
                settled_after = max(settled_after, time.monotonic() - began)
                for period in periods - lack:
                    judged["by the points read" if period in read else "by a choice" if maybe.get(period)
                           else "exactly"] += 1
                    if maybe.get(period):
                        values.setdefault(period, {})[server.name] = found[period]
                lacking.update((server.name, period) for period in lack)
                if self.options.break_check == "short" and server is servers[0]:
                    # As if the server had lost a confirmed point of each period with a choice in it.
                    for period in sorted(period for period in set(maybe) - lack if must.get(period)):
                        timestamp, number = next(iter(must[period].items()))
                        total, count = found[period]
                        less = (None, None) if count == 1 else (total - number, count - 1)
                        points = {key: value for key, value in read[period].items() if key != timestamp} if (
                            period in read) else None
                        broken.append(bool(judge(less, must[period], maybe[period], points)))
            differ = [
                f"the period at {period} has {found}" for period, found in sorted(values.items())
                if len(set(found.values())) > 1
            ]
            if differ:
                raise Failure(
                    f"the servers with data disagree on the rollup of {series} where writes without a clear answer "
                    f"fell: {'; '.join(differ[:5])}{' and more' if len(differ) > 5 else ''}"
                )
        refused = sum(1 for deletion in deleter.deletions if deletion[2] == "refused")
        passed = sum(1 for start, _, outcome, _, frozen in deleter.deletions if frozen is not None and frozen > start)
        print(
            f"{self.name}: {len(deleter.deletions)} deletions, {len(done)} done, {refused} refused "
            f"({dict(deleter.refusals)}), {len(unsure)} without answer, {passed} done where the rollup's final time "
            f"passed the start right after; periods of the rollup of the metric with a retention judged on the "
            f"servers with data: {dict(judged)}, none left out; {len(lacking)} without a value since a deletion cut "
            f"them on a replica shortly before it became the primary; it showed them right after "
            f"{settled_after:.1f} s; the rollup on {servers[0].name}: {servers[0].rollup_status(EXPIRING_ROLLUP)}",
            flush=True,
        )
        if broken:
            print(f"a confirmed point taken away from {len(broken)} periods with a choice in them: noticed in "
                  f"{sum(broken)}", flush=True)
            if any(broken):
                raise Failure(f"the rollup lacks a confirmed point in {sum(broken)} periods with a choice in them")


class Run:
    def __init__(self, options):
        self.options = options
        self.work = options.work
        self.random = random.Random(options.seed)
        self.rows = []
        self.refusals = collections.Counter()
        self.longest_wait = 0.0
        self.longest_step_aside = 0.0
        self.pairs = []
        self.slept = 0
        # Restarts of a replica by itself with a new copy, by the last warning before each.
        self.copies = collections.Counter()
        # Warnings and errors in the logs of the pairs that were deleted, by their message without numbers.
        self.warnings = collections.Counter()

    def kill_for_round(self):
        if self.random.random() < self.options.kill_chance:
            return self.random.choice(KILLS)
        return None

    def checked(self, pair, program, body):
        """Runs a pair, checks it, and deletes it if everything was right. A failed pair keeps its directories. A pair
        during which the machine slept is deleted whatever its checks found."""
        self.pairs.append(pair)
        confirmed = None
        try:
            body()
            time.sleep(1)
            confirmed = pair.check(program)
        except Failure as failure:
            if not pair.slept():
                raise
            print(f"{pair.name}: dropped, the machine slept; it would have failed: {failure}", file=sys.stderr)
        finally:
            pair.stop()
            self.note(pair, confirmed)
        self.keep_logs(pair)
        shutil.rmtree(pair.directory, ignore_errors=True)
        self.pairs.remove(pair)

    def upgrade_round(self, number):
        options = self.options
        pair = Pair(self, f"round {number}", f"round-{number}")
        pair.order = "replica first" if number % 2 else "primary first"
        kill = self.kill_for_round()

        writing = options.round_seconds
        if options.break_check == "gone" and number == 1:
            # Long enough for points that the check expects to be gone, and that the servers still keep.
            writing = max(writing, (milliseconds(options.retention) + GONE_MARGIN_MS) / 1000 + 5)

        def body():
            pair.begin(options.old)
            time.sleep(writing)
            if pair.order == "replica first":
                pair.upgrade_replica(options.new, kill)
                # The primary is still the earlier build: a query of the rollup on the replica has to be right too.
                pair.mid_check(pair.replica)
                pair.switch(options.new, kill)
            else:
                pair.upgrade_primary_first(options.new, kill)
                pair.switch(options.new, None if kill == "catching up" else kill)

        self.checked(pair, options.new, body)

    def long_pair(self, deadline):
        """One pair on today's build until the deadline, with switches, restarts and kills."""
        options = self.options
        pair = Pair(self, "long", "long")
        pair.order = "today's only"
        program = options.new

        def body():
            for server in (pair.a, pair.b):
                server.options = ["--max-segment-age-ms", str(SEGMENT_AGE_MS)]
            pair.begin(program)
            pair.deleter = Deleter(pair)
            pair.deleter.start()
            while time.monotonic() < deadline:
                time.sleep(options.round_seconds)
                action = self.random.choice(["switch", "restart replica", "restart primary", "kill", "quiet"])
                if action == "quiet":
                    # Long enough without a restart for expired points to leave the segments.
                    time.sleep(max(0.0, min(self.random.uniform(40, 80), deadline - time.monotonic())))
                elif action == "switch":
                    pair.switch(program, None)
                elif action == "restart replica":
                    pair.replica.stop()
                    pair.replica.start(program, pair.primary)
                    pair.catch_up(pair.replica, pair.primary)
                elif action == "restart primary":
                    pair.primary.stop()
                    pair.primary.start(program)
                    pair.catch_up(pair.replica, pair.primary)
                else:
                    kill = self.random.choice(KILLS)
                    if kill == "catching up":
                        pair.upgrade_replica(program, kill)
                    else:
                        pair.switch(program, kill)

        self.checked(pair, program, body)

    def keep_logs(self, pair):
        """Before a pair's directory goes: counts the warnings and errors in its servers' logs, and keeps the last lines
        of each in `logs/`."""
        kept = self.work / "logs"
        kept.mkdir(exist_ok=True)
        for server in (pair.a, pair.b):
            lines = server.log_lines()
            for line in lines:
                message = log_message(line)
                if message:
                    self.warnings[message] += 1
            (kept / f"{pair.directory.name}-{server.name}.log").write_text(
                "\n".join(lines[-LOG_TAIL_LINES:]) + "\n")

    def count_copies(self, pair):
        """How often a server of the pair restarted itself with a new copy; each counts by the warning before it."""
        count = 0
        for server in (pair.a, pair.b):
            reason = "no warning before it"
            for line in server.log_lines():
                if SELF_COPY in line:
                    count += 1
                    self.copies[reason] += 1
                    reason = "no warning before it"
                elif log_message(line):
                    code = re.search(r' code="(\w+)"', line)
                    reason = log_message(line) + (f" ({code[1]})" if code else "")
        return count

    def note(self, pair, confirmed):
        copies = self.count_copies(pair)
        if pair.writer:
            self.refusals.update(pair.writer.refusals)
            self.longest_wait = max(self.longest_wait, pair.writer.longest_wait)
        self.longest_step_aside = max(self.longest_step_aside, pair.longest_step_aside)
        kills = ", ".join(f"{count} {kill}" for kill, count in sorted(pair.kills.items())) or "-"
        slept = pair.slept()
        if slept:
            self.slept += 1
        self.rows.append(
            (pair.name, pair.order, kills, pair.old_replica, pair.excused, copies, time.monotonic() - pair.started,
             confirmed, slept),
        )

    def main(self):
        options = self.options
        end = time.monotonic() + options.minutes * 60
        long_from = end - options.minutes * 60 * options.long_share
        number = 0
        try:
            while number == 0 or time.monotonic() < long_from:
                number += 1
                self.upgrade_round(number)
            if options.long_share > 0:
                self.long_pair(end)
        except Failure as failure:
            self.table()
            directories = ", ".join(str(pair.directory) for pair in self.pairs)
            raise Failure(f"{failure}. Kept: {directories}") from None
        self.table()
        if self.slept == len(self.rows):
            raise Failure("the machine slept during every pair, so nothing was checked")

    def table(self):
        print(f"{'pair':<9} {'order':<14} {'kills and restarts':<36} {'old replica':<11} {'set aside':>9} {'copies':>6} "
              f"{'seconds':>8} {'confirmed':>10}")
        for name, order, kills, old_replica, excused, copies, seconds, confirmed, slept in self.rows:
            shown = f"slept {slept:.0f} s" if slept else "failed" if confirmed is None else str(confirmed)
            print(f"{name:<9} {order:<14} {kills:<36} {old_replica:<11} {excused:>9} {copies:>6} {seconds:>8.1f} "
                  f"{shown:>10}")
        if self.copies:
            print(f"a replica restarted itself with a new copy {sum(self.copies.values())} times, after:")
            for reason, count in self.copies.most_common():
                print(f"  {count:>6}  {reason}")
        if self.slept:
            print(f"dropped because the machine slept: {self.slept} of {len(self.rows)} pairs")
        print(f"longest wait for a confirmed write: {self.longest_wait:.1f} s, of at most {self.options.max_wait:g} s")
        if self.longest_step_aside:
            print(f"longest time an old primary took to step aside by itself: {self.longest_step_aside:.1f} s")
        if self.warnings:
            print(f"warnings and errors in the logs of passed pairs ({sum(self.warnings.values())}), by message:")
            for message, count in self.warnings.most_common(25):
                print(f"  {count:>6}  {message}")
        else:
            print("no warnings or errors in the logs of passed pairs")
        print("refused writes by reason:")
        for reason, count in sorted(self.refusals.items()):
            print(f"  {reason:<16} {count:>8}{'' if reason in EXPECTED_REFUSALS else '  not expected'}")


def parse_arguments():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--old", type=pathlib.Path, help="the earlier build of nova-server")
    parser.add_argument("--new", type=pathlib.Path, help="today's build of nova-server")
    parser.add_argument("--trial", type=pathlib.Path, help="one build for both, to try the script itself")
    parser.add_argument("--minutes", type=float, default=5.0)
    parser.add_argument("--hours", type=float, help="instead of --minutes")
    parser.add_argument("--long-share", type=float, default=0.4,
                        help="the share of the time for the pair that stays on today's build")
    parser.add_argument("--round-seconds", type=float, default=4.0, help="seconds of writes before each step")
    parser.add_argument("--kill-chance", type=float, default=0.4, help="how often a round has a SIGKILL")
    parser.add_argument("--max-wait", type=float, default=20.0,
                        help="seconds that a write may go without a confirmation")
    parser.add_argument("--rate", type=float, default=500.0, help="points per second at most, to each metric")
    parser.add_argument("--retention", default="1m", help="of the second metric, such as 90s or 2m")
    parser.add_argument("--work", type=pathlib.Path, help="where the data and logs go; a new one is made by default")
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--break", dest="break_check", choices=BREAKS,
                        help="break one check on purpose, to see that the run fails")
    options = parser.parse_args()
    if options.trial:
        options.old = options.new = options.trial
    if not options.old or not options.new:
        parser.error("give --old and --new, or --trial")
    options.old, options.new = options.old.resolve(), options.new.resolve()
    milliseconds(options.retention)
    if options.hours:
        options.minutes = options.hours * 60
    if options.work is None:
        options.work = pathlib.Path(tempfile.mkdtemp(prefix="upgrade-soak-"))
    elif options.work.exists() and any(options.work.iterdir()):
        parser.error(f"{options.work} isn't empty")
    options.work.mkdir(parents=True, exist_ok=True)
    return options


def main():
    options = parse_arguments()
    run = Run(options)
    previous = signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))
    try:
        run.main()
    except Failure as failure:
        print(f"FAILED: {failure}", file=sys.stderr)
        return 1
    finally:
        for pair in list(run.pairs):
            pair.stop()
        signal.signal(signal.SIGTERM, previous)
    print("every check passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
