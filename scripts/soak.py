#!/usr/bin/env python3
"""Runs Nova for hours or days under a steady load, checks every answer against what was written, and watches memory,
open files, disk space, and the index for growth.

    cargo build --release -p nova-server
    python3 scripts/soak.py target/release/nova-server --hours 5 --work /var/tmp/soak
    python3 scripts/soak.py --check

Writers send batches at a steady rate, with the time of sending as their timestamps. Every value follows from its series
and its timestamp, so a read checks the content and not only the count. Each writer has series that stay, and series
that come and go all the time, as containers do: one of them stops and a new one starts, with new label values, so that
a leak in the index, the labels, or the descriptions would show. Points expire after `--retention`, so once that has
passed, nothing should grow anymore.

Readers keep asking for points that are still kept: every point that Nova confirmed must be in the answer with its value,
nothing that wasn't written may be, counts and sums over a time must be exact, and points older than the limit must be
gone. At a low rate, the program also makes backups, deletes points, changes the limit of a rollup and a rule of
retention, and lets Redis clients connect and leave. Nova is restarted `--restarts` times during the run, by turns with
SIGKILL and SIGTERM, and once at the end, and each time every series is read back whole.

Every `--sample-seconds`, it notes Nova's memory, open files, the size and number of its files, its series, the merges
that wait, and whether something fails, in `samples.csv` in the work directory. Growth is judged once the first expiry
has settled: a line is fitted through the samples of each stretch without a restart, and the run fails if the slope per
hour is clearly above zero and above the limit. The table at the end gives each slope with its uncertainty, and the
smallest leak that this run could have seen. Too few samples mean that growth wasn't judged, which isn't a pass: the
program then exits with 2. The run also fails at once on a wrong answer, and at the end if a write or a chore was
refused, Nova stopped confirming writes for `--max-stall` seconds, merges waited during the whole last half, Nova said
that something fails, or a segment or a log became unusable without a cause.

`--check` tries the judging of growth with made-up samples, without a server. It needs Python 3.9, and runs on Linux
and macOS. Runs of days work the same way, with `--hours 72`, on a machine of their own.
"""

import argparse
import collections
import contextlib
import csv
import math
import os
import pathlib
import random
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
import zlib

MIB = 1 << 20
STEADY = "soak.value"
CHURN = "soak.churn"
# A range is read in parts of at most this many points, so that no answer has more than Nova allows.
PART_POINTS = 50_000
# Points this close to the limit of the retention may expire while a read runs, so reads keep away from it: a minute, or
# a quarter of a short retention.
EXPIRY_MARGIN_MS = 60_000
# Points this much older than the limit must be gone.
EXPIRED_MARGIN_MS = 5_000
# What may grow, and by how much per hour by default, before the growth counts as a leak. Each can be set with an option.
# They come from the first run of 5 hours on a GitHub runner, with restarts every hour: memory varied between 23 and
# 29 MiB at +1.4 ± 0.8 MiB per hour, open files by one, the disk between 15 and 19 MiB at +0.2 ± 0.3 MiB per hour, and
# the files by ±2.5 per hour. Twice that leaves room for a busy runner, and a leak of 2 MiB per hour, 10 MiB in 5 hours,
# still fails.
#
# What the allocator says about the memory, on builds that have jemalloc: the bytes in use growing are a leak, and only
# the bytes it holds growing are the allocator keeping freed pages. Their limits come from a run of 5 hours without
# restarts, fitted over the last 3: the bytes in use changed by -0.09 ± 0.07 MiB per hour, those it holds by
# -0.16 ± 0.19, and the memory of the process by +0.02 ± 0.16. A leak of 1 MiB per hour in use, 5 MiB in 5 hours, fails.
LIMITS = {
    "resident_mib": 2.0,
    "allocated_mib": 1.0,
    "allocator_resident_mib": 2.0,
    "open_files": 1.0,
    "disk_mib": 4.0,
    "file_count": 8.0,
    "series": 50.0,
}
# Measures that only builds with jemalloc have. Without them, they aren't measured, which doesn't stop a pass.
ALLOCATOR = ["allocated_mib", "allocator_resident_mib"]
COLUMNS = [
    "seconds", "process", "uptime", "resident_mib", *ALLOCATOR, "open_files", "disk_mib", "file_count", "series",
    "nova_memory_mib", "points_expired", "merges_waiting", "merge_waiting_mib", "failing", "unusable_segments",
    "damaged_logs", "confirmed_batches", "p99_ms", "slowest_ms",
]
METRICS = [
    "nova_memory_bytes", "nova_points_expired_total", "nova_series", "nova_merges_waiting", "nova_merge_waiting_bytes",
    "nova_failing", "nova_unusable_segments", "nova_damaged_logs", "nova_allocator_allocated_bytes",
    "nova_allocator_resident_bytes",
]


def free_ports(count):
    """Returns ports that nothing uses. All are held until the last is found, so that none comes twice."""
    listeners = [socket.create_server(("127.0.0.1", 0)) for _ in range(count)]
    ports = [listener.getsockname()[1] for listener in listeners]
    for listener in listeners:
        listener.close()
    return ports


def now_ms():
    return time.time_ns() // 1_000_000


def value(name, timestamp):
    """The value of a point, from its series and its timestamp: a whole number below a million, so that sums are exact."""
    return (zlib.crc32(name.encode()) + timestamp) % 1_000_000


def steady_series(writer, item):
    return f'{STEADY}{{writer="{writer}",item="{item}"}}'


def churn_series(writer, number):
    return f'{CHURN}{{writer="{writer}",id="{number}",zone="z{number % 13}"}}'


class Client:
    """One connection with Nova's text protocol. Every answer is one line."""

    def __init__(self, address, timeout=120):
        self.socket = socket.create_connection(address, timeout=timeout)
        self.file = self.socket.makefile("rb")

    def send(self, command):
        self.socket.sendall(command.encode() + b"\n")
        line = self.file.readline()
        if not line:
            raise ConnectionError("Nova closed the connection")
        return line.decode().rstrip("\r\n")

    def close(self):
        with contextlib.suppress(OSError):
            self.socket.close()


def parse_points(answer):
    """The points of an answer to RANGE, by timestamp."""
    if not answer.startswith("POINTS "):
        raise ValueError(answer[:200])
    head, _, rest = answer.partition(" ")[2].partition(" ")
    if int(head) == 0:
        return {}
    points = {}
    for point in rest.split(";"):
        timestamp, number = point.split(" ")
        points[int(timestamp)] = float(number)
    if len(points) != int(head):
        raise ValueError(f"{head} points announced, {len(points)} found")
    return points


def parse_single(answer):
    """The one value of an answer to QUERY ... COMBINED, or None without points."""
    if not answer.startswith("SERIES "):
        raise ValueError(answer[:200])
    words = answer.split(" ")
    if words[1] == "0":
        return None
    if words[1] != "1" or words[3] != "1" or len(words) != 6:
        raise ValueError(answer[:200])
    return float(words[5])


class Batch:
    __slots__ = ("number", "timestamp", "confirmed")

    def __init__(self, number, timestamp):
        self.number, self.timestamp, self.confirmed = number, timestamp, False


class Churned:
    """A series that comes and goes: it is in the batches from `first` to `last`, or to the newest while it lives."""

    __slots__ = ("name", "first", "last", "last_timestamp")

    def __init__(self, name, first):
        self.name, self.first, self.last, self.last_timestamp = name, first, None, None


class Nova:
    """The server, started and stopped again on the same data. It is only ever stopped by its process ID."""

    def __init__(self, program, work, options):
        self.program, self.work, self.options = program, work, options
        self.data = work / "data"
        self.backups = work / "backups"
        port, status_port = free_ports(2)
        self.address = ("127.0.0.1", port)
        self.status = f"127.0.0.1:{status_port}"
        self.process = None
        self.starts = []
        self.started_at = time.monotonic()

    def start(self):
        environment = os.environ | {"NOVA_ALLOW_WITHOUT_PASSWORD": "true"}
        self.backups.mkdir(exist_ok=True)
        arguments = [
            str(self.program), "--listen", f"{self.address[0]}:{self.address[1]}", "--status-listen", self.status,
            "--data-dir", str(self.data), "--backup-dir", str(self.backups), "--retention", self.options.retention,
            "--expiry-delay-ms", str(self.options.expiry_delay_ms), *self.options.nova_arguments,
        ]
        started = time.monotonic()
        with open(self.work / "nova.log", "ab") as log:
            self.process = subprocess.Popen(arguments, env=environment, stdout=log, stderr=log)
        deadline = started + 600
        while True:
            if self.process.poll() is not None:
                raise RuntimeError(f"Nova ended with {self.process.returncode} as it started; see the log")
            try:
                Client(self.address, timeout=5).close()
                break
            except OSError:
                if time.monotonic() > deadline:
                    raise RuntimeError("Nova didn't accept connections within 10 minutes of its start") from None
                time.sleep(0.05)
        self.started_at = time.monotonic()
        self.starts.append(self.started_at - started)

    def stop(self, kill=False):
        if self.process is None or self.process.poll() is not None:
            return
        os.kill(self.process.pid, signal.SIGKILL if kill else signal.SIGTERM)
        try:
            self.process.wait(300)
        except subprocess.TimeoutExpired:
            os.kill(self.process.pid, signal.SIGKILL)
            self.process.wait()
            raise RuntimeError("Nova didn't end within 5 minutes of SIGTERM") from None

    def resident_bytes(self):
        pid = self.process.pid
        if sys.platform == "linux":
            with contextlib.suppress(OSError):
                for line in pathlib.Path(f"/proc/{pid}/status").read_text().splitlines():
                    if line.startswith("VmRSS:"):
                        return int(line.split()[1]) * 1024
            return None
        with contextlib.suppress(OSError, ValueError, subprocess.SubprocessError):
            output = subprocess.run(["ps", "-o", "rss=", "-p", str(pid)], capture_output=True, text=True, check=True)
            return int(output.stdout) * 1024
        return None

    def open_files(self):
        pid = self.process.pid
        if sys.platform == "linux":
            with contextlib.suppress(OSError):
                return len(os.listdir(f"/proc/{pid}/fd"))
            return None
        with contextlib.suppress(OSError, subprocess.SubprocessError):
            output = subprocess.run(["lsof", "-n", "-P", "-p", str(pid), "-F", "f"], capture_output=True, text=True,
                                    check=False).stdout
            return sum(1 for line in output.splitlines() if line[1:2].isdigit())
        return None

    def files(self):
        """The bytes and the number of Nova's files, without backups."""
        size = count = 0
        for root, _, names in os.walk(self.data):
            for name in names:
                with contextlib.suppress(OSError):
                    size += os.lstat(os.path.join(root, name)).st_size
                    count += 1
        return size, count

    def metrics(self):
        found = dict.fromkeys(METRICS)
        with contextlib.suppress(OSError, ValueError):
            with urllib.request.urlopen(f"http://{self.status}/metrics", timeout=5) as response:
                for line in response.read().decode().splitlines():
                    name, _, number = line.partition(" ")
                    if name in found:
                        found[name] = float(number)
        return found


class Load:
    """Writers, readers, and chores, what Nova confirmed, and every answer that was wrong."""

    def __init__(self, nova, options):
        self.nova, self.options = nova, options
        self.retention_ms = options.retention_ms
        self.margin_ms = min(EXPIRY_MARGIN_MS, options.retention_ms // 4)
        self.stop = threading.Event()
        # While Nova restarts, lost connections and a pause in confirmed writes are expected.
        self.restarting = threading.Event()
        self.lock = threading.Lock()
        self.batches = {writer: collections.deque() for writer in range(options.writers)}
        self.churned = {writer: collections.deque() for writer in range(options.writers)}
        self.answers = collections.Counter()
        self.wrong = []
        self.latencies = []
        self.confirmed_total = 0
        self.last_confirmed = time.monotonic()
        self.longest_without = 0.0
        self.checks = collections.Counter()
        self.next_churn = 0

    def fail(self, text):
        with self.lock:
            self.wrong.append(text)
        print(f"WRONG: {text}", flush=True)
        self.stop.set()

    def count(self, kind, answer):
        words = answer.split(" ")
        if answer.startswith("lost"):
            code = answer
        elif answer.startswith("ERR") and len(words) > 1:
            code = f"ERR {words[1]}"
        else:
            code = words[0]
        with self.lock:
            self.answers[kind, code] += 1

    def run(self, kind, work, timeout=120):
        """Calls `work` with a connection again and again, and opens it again when it is lost."""
        client, opened_in = None, 0
        while not self.stop.is_set():
            try:
                if client is None:
                    client, opened_in = Client(self.nova.address, timeout), len(self.nova.starts)
                work(client)
            except OSError as error:
                # A connection to a Nova that was restarted since is expected to be lost.
                if not self.restarting.is_set() and opened_in == len(self.nova.starts):
                    self.count(kind, f"lost: {type(error).__name__}")
                if client:
                    client.close()
                client = None
                time.sleep(0.1)
            except ValueError as error:
                self.fail(f"{kind}: an answer that can't be read: {error}")

    def trim(self, writer):
        """Forgets what has expired, with a margin, so that the program's own memory stays flat for days."""
        oldest = now_ms() - self.retention_ms - 10 * EXPIRY_MARGIN_MS
        batches, churned = self.batches[writer], self.churned[writer]
        while batches and batches[0].timestamp < oldest:
            batches.popleft()
        while churned and churned[0].last_timestamp is not None and churned[0].last_timestamp < oldest:
            churned.popleft()

    def writer(self, writer):
        interval = 1 / self.options.rate
        due = time.monotonic()
        state = {"number": 0, "last_timestamp": 0, "credit": 0.0}
        # Series that come and go. One is replaced each time the credit adds up to one.
        live = collections.deque()
        churn_step = self.options.churn_per_minute / 60 / self.options.rate

        def work(client):
            nonlocal due
            pause = due - time.monotonic()
            if pause > 0:
                time.sleep(pause)
            # A writer that fell behind, while Nova restarted, goes on from now instead of catching up at once.
            due = max(due + interval, time.monotonic() - 1)
            number, previous = state["number"], state["last_timestamp"]
            timestamp = max(now_ms(), previous + 1)
            # A batch whose answer is lost is never sent again: it may be stored or not, and both are right.
            batch = Batch(number, timestamp)
            with self.lock:
                state["credit"] += churn_step
                while len(live) < self.options.churn or state["credit"] >= 1:
                    if len(live) >= self.options.churn:
                        state["credit"] -= 1
                        gone = live.popleft()
                        gone.last, gone.last_timestamp = number - 1, previous
                    self.next_churn += 1
                    new = Churned(churn_series(writer, self.next_churn), number)
                    live.append(new)
                    self.churned[writer].append(new)
                names = [steady_series(writer, item) for item in range(self.options.series)]
                names += [series.name for series in live]
                self.batches[writer].append(batch)
            state["number"], state["last_timestamp"] = number + 1, timestamp
            points = " ".join(f"{name} {timestamp} {value(name, timestamp)}" for name in names)
            sent = time.monotonic()
            answer = client.send(f"BATCH {points}")
            took = time.monotonic() - sent
            self.count("write", answer)
            if answer == "OK":
                confirmed = time.monotonic()
                with self.lock:
                    batch.confirmed = True
                    self.confirmed_total += 1
                    self.latencies.append(took)
                    if not self.restarting.is_set():
                        self.longest_without = max(self.longest_without, confirmed - self.last_confirmed)
                    self.last_confirmed = confirmed
                    self.trim(writer)
            else:
                time.sleep(0.05)

        self.run("write", work)

    def window(self, writer, seconds=None):
        """The batches of a writer that a read may count on: from `seconds` before its last confirmed batch, or all that
        are still kept, up to that batch. Returns them with the start and the end of that time."""
        first_kept = now_ms() - self.retention_ms + self.margin_ms
        picked = []
        with self.lock:
            batches = self.batches[writer]
            last = next((batch.timestamp for batch in reversed(batches) if batch.confirmed), None)
            if last is None:
                return [], None, None
            start = first_kept if seconds is None else max(first_kept, last - seconds * 1000)
            for batch in reversed(batches):
                if batch.timestamp < start:
                    break
                if batch.timestamp <= last:
                    picked.append(batch)
        picked.reverse()
        return picked, start, last

    def check_range(self, client, name, start, end, batches, numbers=None):
        """Reads one series from `start` to `end`, and compares it with the batches that had it in that time."""
        sent = {batch.timestamp: batch for batch in batches if start <= batch.timestamp <= end
                and (numbers is None or numbers[0] <= batch.number <= numbers[1])}
        step = max(1, int(PART_POINTS / self.options.rate * 1000))
        found = {}
        for first in range(start, end + 1, step):
            last = min(first + step - 1, end)
            answer = client.send(f"RANGE {name} {first} {last}")
            self.count("read", answer[:20])
            found.update(parse_points(answer))
        for timestamp, number in found.items():
            if timestamp not in sent:
                return self.fail(f"{name} has a point at {timestamp} that wasn't written")
            if number != value(name, timestamp):
                return self.fail(f"{name} at {timestamp} is {number}, but {value(name, timestamp)} was written")
        missing = [batch.timestamp for batch in sent.values() if batch.confirmed and batch.timestamp not in found]
        if missing:
            return self.fail(f"{name} lacks {len(missing)} confirmed points between {start} and {end}, the first at "
                             f"{min(missing)}")
        self.checks["range"] += 1
        return None

    def check_sums(self, client, writer, start, end, batches):
        """Compares an exact count and sum of the steady series of a writer with what was written, over a time in which
        every batch was confirmed."""
        inside = [batch for batch in batches if start <= batch.timestamp <= end]
        if not inside or not all(batch.confirmed for batch in inside):
            return
        names = [steady_series(writer, item) for item in range(self.options.series)]
        expected_count = len(inside) * len(names)
        expected_sum = sum(value(name, batch.timestamp) for batch in inside for name in names)
        selector = f'{STEADY}{{writer="{writer}"}}'
        for function, expected in (("COUNT", expected_count), ("SUM", expected_sum)):
            answer = client.send(f"QUERY {selector} {start} {end} {function} COMBINED")
            self.count("query", answer[:20])
            found = parse_single(answer)
            if found != expected:
                self.fail(f"{function} of {selector} from {start} to {end} is {found}, but {expected} were written")
                return
        self.checks["count and sum"] += 1

    def check_expired(self, client, writer):
        """Points older than the limit are never returned."""
        end = now_ms() - self.retention_ms - EXPIRED_MARGIN_MS
        answer = client.send(f"RANGE {steady_series(writer, 0)} 0 {end}")
        self.count("read expired", answer[:20])
        if parse_points(answer):
            self.fail(f"{steady_series(writer, 0)} returned points older than the limit of {self.options.retention}")
        self.checks["expired"] += 1

    def churned_copy(self, writer, chance=None):
        """One series that comes and goes, at random, or all of them, as (name, first, last)."""
        with self.lock:
            churned = self.churned[writer]
            if not churned:
                return []
            chosen = [churned[chance.randrange(len(churned))]] if chance else list(churned)
            return [(series.name, series.first, series.last if series.last is not None else 1 << 62)
                    for series in chosen]

    def reader(self, number):
        chance = random.Random(number)
        turn = 0

        def work(client):
            nonlocal turn
            turn += 1
            writer = chance.randrange(self.options.writers)
            # Mostly the last minutes, as a dashboard asks, and now and then all that is kept.
            seconds = None if turn % 10 == 0 else chance.randrange(1, 600)
            batches, start, last = self.window(writer, seconds)
            if not batches:
                time.sleep(0.2)
                return
            if turn % 3 == 0:
                self.check_sums(client, writer, start, last, batches)
            elif turn % 50 == 1:
                self.check_expired(client, writer)
            elif turn % 3 == 1:
                for name, first, final in self.churned_copy(writer, chance):
                    self.check_range(client, name, start, last, batches, (first, final))
            else:
                name = steady_series(writer, chance.randrange(self.options.series))
                self.check_range(client, name, start, last, batches)

        self.run(f"read {number}", work)

    def check_all(self):
        """Reads back every series whole, after a restart: the steady ones and those that come and go, up to the newest
        confirmed write."""
        client = Client(self.nova.address)
        try:
            for writer in range(self.options.writers):
                batches, start, last = self.window(writer)
                if not batches:
                    continue
                for item in range(self.options.series):
                    self.check_range(client, steady_series(writer, item), start, last, batches)
                for name, first, final in self.churned_copy(writer):
                    self.check_range(client, name, start, last, batches, (first, final))
                    if self.wrong:
                        return
        finally:
            client.close()

    # Work that people do now and then. Every answer must be right, and any refusal is a failure.

    def chore_answer(self, kind, answer, good):
        if not good(answer):
            self.count(kind, answer[:30])
            self.fail(f"{kind} was answered {answer[:200]}")
        else:
            self.count(kind, "right")
            self.checks[kind] += 1

    def backup(self, client, round_number):
        name = f"soak-{round_number}"
        answer = client.send(f"BACKUP START {name}")
        # The name, the points, the bytes, then damaged blocks, damaged files, and missing segments, which must be 0.
        self.chore_answer("backup", answer, lambda text: text.startswith(f"BACKUP {name} ")
                          and all(word == "0" for word in text.split(" ")[4:7]))
        # Only the last two are kept.
        kept = sorted((entry for entry in self.nova.backups.iterdir() if entry.name.startswith("soak-")),
                      key=lambda entry: entry.stat().st_mtime)
        for entry in kept[:-2]:
            if entry.is_dir():
                shutil.rmtree(entry, ignore_errors=True)
            else:
                with contextlib.suppress(OSError):
                    entry.unlink()

    def deletion(self, client, round_number):
        name = f'soak.doomed{{round="{round_number}"}}'
        # Just now, so that no retention can take them before the check.
        first = now_ms() - 20
        points = " ".join(f"{name} {first + step} {value(name, first + step)}" for step in range(20))
        self.chore_answer("deletion", client.send(f"BATCH {points}"), lambda text: text == "OK")
        self.chore_answer("deletion", client.send(f"DELETE {name} {first + 5} {first + 9}"),
                          lambda text: not text.startswith("ERR"))
        found = parse_points(client.send(f"RANGE {name} {first} {first + 19}"))
        expected = {first + step: value(name, first + step) for step in range(20) if not 5 <= step <= 9}
        if found != expected:
            self.fail(f"{name} has {sorted(found)} after a deletion, not {sorted(expected)}")
        self.chore_answer("deletion", client.send(f'DELETE MATCHING soak.doomed{{round="{round_number}"}} ALL'),
                          lambda text: not text.startswith("ERR"))
        if parse_points(client.send(f"RANGE {name} {first} {first + 19}")):
            self.fail(f"{name} still has points after DELETE MATCHING ... ALL")

    def rollup(self, client, round_number):
        keep = "2h" if round_number % 2 else "3h"
        command = f'ROLLUP SET {STEADY}{{writer="0"}} EVERY 1m KEEP {keep} AS soak.minutes'
        self.chore_answer("rollup", client.send(command), lambda text: not text.startswith("ERR"))

    def retention_rule(self, client, round_number):
        command = "RETENTION SET soak.rule 30m" if round_number % 2 else "RETENTION REMOVE soak.rule"
        self.chore_answer("retention rule", client.send(command), lambda text: not text.startswith("ERR"))

    def redis_clients(self, _client, round_number):
        for number in range(5):
            with socket.create_connection(self.nova.address, timeout=30) as connection:
                file = connection.makefile("rb")
                connection.sendall(b"*1\r\n$4\r\nPING\r\n")
                self.chore_answer("redis", file.readline().decode().strip(), lambda text: text == "+PONG")
                timestamp, name = now_ms() - number, f"soak.redis.c{number}"
                words = ["TS.ADD", name, str(timestamp), str(round_number)]
                request = f"*{len(words)}\r\n" + "".join(f"${len(word)}\r\n{word}\r\n" for word in words)
                connection.sendall(request.encode())
                self.chore_answer("redis", file.readline().decode().strip(), lambda text: text == f":{timestamp}")

    def chores(self):
        work = [self.backup, self.deletion, self.rollup, self.retention_rule, self.redis_clients]
        state = {"round": 0}

        def do(client):
            if self.stop.wait(self.options.chore_seconds) or self.restarting.is_set():
                return
            work[state["round"] % len(work)](client, state["round"])
            state["round"] += 1

        # A backup is answered once it is complete.
        self.run("chore", do, timeout=3600)


def judge_growth(samples, settle_seconds, restart_settle_seconds, limits, expect_allocator=False):
    """Fits a line through the samples of each stretch without a restart, after the first expiry and a while after each
    restart, with one slope for all stretches. Returns a row for each measure: its slope per hour, the standard error of
    the slope, the limit, the smallest leak that the samples could show, and the verdict, which is "pass", "fail", or
    "not judged". A slope fails if it is above the limit and more than three standard errors above zero. A measure
    without a limit is only shown, and one of the allocator that the build doesn't have is "not measured", or "missing"
    if the build should have it."""
    rows = []
    for key, limit in limits.items():
        by_process = collections.defaultdict(list)
        for sample in samples:
            number = sample.get(key)
            if number is None or sample["seconds"] < settle_seconds:
                continue
            if sample["process"] > 0 and sample["uptime"] < restart_settle_seconds:
                continue
            by_process[sample["process"]].append((sample["seconds"] / 3600, float(number)))
        stretches = [points for points in by_process.values() if len(points) >= 2]
        count = sum(len(points) for points in stretches)
        freedom = count - len(stretches) - 1
        row = {"measure": key, "samples": count, "slope": None, "error": None, "limit": limit, "smallest": None}
        if count == 0 and key in ALLOCATOR and all(sample.get(key) is None for sample in samples):
            rows.append(row | {"verdict": "missing" if expect_allocator else "not measured"})
            continue
        sxx = sxy = 0.0
        means = []
        for points in stretches:
            mean_t = statistics.fmean(t for t, _ in points)
            mean_y = statistics.fmean(y for _, y in points)
            means.append((mean_t, mean_y))
            sxx += sum((t - mean_t) ** 2 for t, _ in points)
            sxy += sum((t - mean_t) * (y - mean_y) for t, y in points)
        if freedom < 8 or sxx <= 0:
            rows.append(row | {"verdict": "not judged"})
            continue
        slope = sxy / sxx
        residuals = sum((y - mean_y - slope * (t - mean_t)) ** 2
                        for points, (mean_t, mean_y) in zip(stretches, means) for t, y in points)
        error = math.sqrt(residuals / freedom / sxx)
        if limit is None:
            rows.append(row | {"slope": slope, "error": error, "verdict": "shown"})
            continue
        failed = slope > limit and slope > 3 * error
        # A leak of this size would be above the limit and three standard errors, with two more to spare.
        smallest = max(limit, 3 * error) + 2 * error
        rows.append(row | {"slope": slope, "error": error, "smallest": smallest,
                           "verdict": "fail" if failed else "pass"})
    return rows


def overall(rows):
    verdicts = {row["verdict"] for row in rows if row["limit"] is not None and row["verdict"] != "not measured"}
    if "fail" in verdicts or "missing" in verdicts:
        return "fail"
    if "not judged" in verdicts:
        return "not judged"
    return "pass"


def made_up(hours, level, leak_per_hour=0.0, rise_until=0.0, noise=3.0, restart_at=None, seed=1):
    """Samples of memory, one a minute, as a run would note them, for the self-check: a level with noise, a leak, a rise
    until the first expiry, and a restart, after which the memory starts low again."""
    chance = random.Random(seed)
    samples, process, started = [], 0, 0
    for second in range(60, int(hours * 3600) + 1, 60):
        if restart_at is not None and process == 0 and second >= restart_at * 3600:
            process, started = 1, second
        uptime = second - started
        hour = second / 3600
        base = level * min(1.0, hour / rise_until) if rise_until else level
        if process:
            base *= min(1.0, uptime / 900)
        memory = base + leak_per_hour * uptime / 3600 + chance.gauss(0, noise)
        sample = dict.fromkeys(COLUMNS)
        sample.update(seconds=second, process=process, uptime=uptime, resident_mib=memory)
        samples.append(sample)
    return samples


def self_check():
    """Tries the judging of growth with made-up samples. Returns whether it judged each of them right."""
    limits = {"resident_mib": LIMITS["resident_mib"]}
    settle, restart_settle = 4200, 1200
    cases = [
        ("flat with noise", made_up(5, 200, restart_at=2.5), "pass"),
        ("a leak of 4 MiB per hour with the same noise", made_up(5, 200, 4, restart_at=2.5), "fail"),
        ("a rise until the first expiry, then flat", made_up(5, 200, rise_until=1.1, restart_at=2.5), "pass"),
        ("too few samples", made_up(0.1, 200), "not judged"),
        ("flat with noise, no restart", made_up(5, 200, seed=2), "pass"),
        ("a leak of 3 MiB per hour, no restart", made_up(5, 200, 3, seed=3), "fail"),
    ]
    right = True
    for name, samples, expected in cases:
        rows = judge_growth(samples, settle, restart_settle, limits)
        verdict = overall(rows)
        row = rows[0]
        slope = "-" if row["slope"] is None else f"{row['slope']:+.2f} ± {row['error']:.2f} MiB/h"
        print(f"{'ok' if verdict == expected else 'WRONG':5} {name}: {verdict} ({slope}), expected {expected}")
        right &= verdict == expected
    # A measure that is only shown never decides, however it grows.
    samples = [sample | {"allocated_mib": sample["resident_mib"]} for sample in made_up(5, 200, 4, seed=4)]
    rows = judge_growth(samples, settle, restart_settle, {"allocated_mib": None})
    verdict, expected = overall(rows), "pass"
    print(f"{'ok' if verdict == expected else 'WRONG':5} a leak in a measure that is only shown: {verdict} "
          f"({rows[0]['slope']:+.2f} MiB/h, {rows[0]['verdict']}), expected {expected}")
    right &= verdict == expected
    # A build without jemalloc has no samples of the allocator, which doesn't stop a pass. One that has them is judged.
    samples = made_up(5, 200, seed=5)
    allocator = {"resident_mib": LIMITS["resident_mib"], "allocated_mib": LIMITS["allocated_mib"]}
    # A build that should have them, such as one on Linux, fails without them, so that a renamed metric is noticed.
    for name, with_allocator, expect, leak, expected in [
        ("a build without the allocator's measures", False, False, 0, "pass"),
        ("a build that should have the allocator's measures, without them", False, True, 0, "fail"),
        ("a leak of 3 MiB per hour in use, which only the allocator shows", True, False, 3, "fail"),
    ]:
        made = made_up(5, 200, leak, seed=6)
        given = [sample | {"allocated_mib": leaking["resident_mib"]} for sample, leaking in zip(samples, made)]
        rows = judge_growth(given if with_allocator else samples, settle, restart_settle, allocator, expect)
        verdict = overall(rows)
        print(f"{'ok' if verdict == expected else 'WRONG':5} {name}: {verdict} ({rows[1]['verdict']}), "
              f"expected {expected}")
        right &= verdict == expected
    return right


def table(rows):
    lines = [f"{'measure':<24}{'samples':>8}{'slope per hour':>22}{'limit':>9}{'smallest leak seen':>20}  verdict"]
    for row in rows:
        slope = "-" if row["slope"] is None else f"{row['slope']:+.3f} ± {row['error']:.3f}"
        smallest = "-" if row["smallest"] is None else f"{row['smallest']:.3f}"
        limit = "-" if row["limit"] is None else f"{row['limit']:g}"
        lines.append(f"{row['measure']:<24}{row['samples']:>8}{slope:>22}{limit:>9}{smallest:>20}  "
                     f"{row['verdict']}")
    return "\n".join(lines)


def sample_now(nova, load, started):
    with load.lock:
        latencies, load.latencies = sorted(load.latencies), []
        confirmed = load.confirmed_total
    resident, open_files = nova.resident_bytes(), nova.open_files()
    size, count = nova.files()
    found = nova.metrics()

    def mib(name):
        return None if found[name] is None else round(found[name] / MIB, 2)

    return {
        "seconds": round(time.monotonic() - started),
        "process": len(nova.starts) - 1,
        "uptime": round(time.monotonic() - nova.started_at),
        "resident_mib": None if resident is None else round(resident / MIB, 2),
        "open_files": open_files,
        "disk_mib": round(size / MIB, 2),
        "file_count": count,
        "series": found["nova_series"],
        "allocated_mib": mib("nova_allocator_allocated_bytes"),
        "allocator_resident_mib": mib("nova_allocator_resident_bytes"),
        "nova_memory_mib": mib("nova_memory_bytes"),
        "points_expired": found["nova_points_expired_total"],
        "merges_waiting": found["nova_merges_waiting"],
        "merge_waiting_mib": mib("nova_merge_waiting_bytes"),
        "failing": found["nova_failing"],
        "unusable_segments": found["nova_unusable_segments"],
        "damaged_logs": found["nova_damaged_logs"],
        "confirmed_batches": confirmed,
        "p99_ms": round(latencies[int(len(latencies) * 0.99)] * 1000, 2) if latencies else None,
        "slowest_ms": round(latencies[-1] * 1000, 2) if latencies else None,
    }


def faults(samples, settle_seconds):
    """What Nova said fails, and merges that waited during the whole last half."""
    found = []
    for key, what in (("failing", "Nova said that something fails"), ("unusable_segments", "segments were unusable"),
                      ("damaged_logs", "logs were damaged")):
        bad = [sample["seconds"] for sample in samples if (sample[key] or 0) > 0]
        if bad:
            found.append(f"{what} at {bad[0]} s and in {len(bad)} samples")
    settled = [sample for sample in samples if sample["seconds"] >= settle_seconds]
    late = settled[len(settled) // 2:]
    if len(late) >= 3 and all((sample["merges_waiting"] or 0) > 0 for sample in late):
        found.append(f"merges waited during the whole last half, {late[-1]['merges_waiting']:g} at the end")
    return found


def parse_arguments():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("nova_server", type=pathlib.Path, nargs="?")
    parser.add_argument("--check", action="store_true", help="try the judging of growth with made-up samples")
    length = parser.add_mutually_exclusive_group()
    length.add_argument("--hours", type=float, help="how long to run (default 1)")
    length.add_argument("--minutes", type=float, help="how long to run, to try the script")
    parser.add_argument("--writers", type=int, default=4)
    parser.add_argument("--series", type=int, default=50, help="series of each writer that stay")
    parser.add_argument("--churn", type=int, default=20, help="series of each writer that come and go")
    parser.add_argument("--churn-per-minute", type=float, default=30, help="of each writer, replaced every minute")
    parser.add_argument("--rate", type=float, default=20, help="batches each writer sends per second")
    parser.add_argument("--readers", type=int, default=4)
    parser.add_argument("--retention", default="1h", help="how long Nova keeps points: ms, s, m, or h")
    parser.add_argument("--expiry-delay-ms", type=int, default=60_000)
    parser.add_argument("--restarts", type=int, default=1, help="during the run, spread evenly; one more at the end")
    parser.add_argument("--chore-seconds", type=float, default=60, help="between two chores")
    parser.add_argument("--sample-seconds", type=float, default=60)
    parser.add_argument("--settle-minutes", type=float,
                        help="before growth is judged (default: the retention, the expiry delay, and 10 minutes)")
    parser.add_argument("--restart-settle-minutes", type=float, default=20,
                        help="after a restart, before its samples count for growth")
    for key, limit in LIMITS.items():
        parser.add_argument(f"--limit-{key.replace('_', '-')}", type=float, default=limit,
                            help=f"the growth per hour that counts as a leak (default {limit:g})")
    parser.add_argument("--expect-allocator", action="store_true",
                        help="fail if Nova doesn't report the allocator's bytes, as builds with jemalloc do")
    parser.add_argument("--max-stall", type=float, default=30, help="the longest time without a confirmed write")
    parser.add_argument("--work", type=pathlib.Path, help="an empty directory for the data, the log, and the samples")
    parser.add_argument("nova_arguments", nargs="*", help="more options for Nova, after --")
    options = parser.parse_args()
    if not options.check and options.nova_server is None:
        parser.error("the path of nova-server is needed, or --check")
    return options


def interrupt(*_):
    raise KeyboardInterrupt


def main():
    options = parse_arguments()
    if options.check:
        sys.exit(0 if self_check() else 1)
    units = {"ms": 1, "s": 1000, "m": 60_000, "h": 3_600_000}
    unit = next((unit for unit in ("ms", "s", "m", "h") if options.retention.endswith(unit)), None)
    if unit is None or not options.retention[: -len(unit)].isdigit():
        sys.exit("--retention must be a whole number with ms, s, m, or h.")
    options.retention_ms = int(options.retention[: -len(unit)]) * units[unit]
    seconds = 60 * options.minutes if options.minutes else 3600 * (options.hours or 1)
    settle_seconds = (60 * options.settle_minutes if options.settle_minutes is not None
                      else options.retention_ms / 1000 + options.expiry_delay_ms / 1000 + 600)
    limits = {key: getattr(options, f"limit_{key}") for key in LIMITS}

    work = options.work or pathlib.Path(tempfile.mkdtemp(prefix="nova-soak-"))
    work.mkdir(parents=True, exist_ok=True)
    if any(work.iterdir()):
        sys.exit(f"{work} isn't empty.")
    # SIGTERM ends the run as an interruption does, with the table and the samples.
    signal.signal(signal.SIGTERM, interrupt)
    nova = Nova(options.nova_server.resolve(), work, options)
    load = Load(nova, options)
    samples, failures, threads = [], [], []
    started = time.monotonic()
    restart_times = [started + seconds * (number + 1) / (options.restarts + 1) for number in range(options.restarts)]
    interrupted = False
    with open(work / "samples.csv", "w", newline="") as file:
        samples_file = csv.DictWriter(file, COLUMNS)
        samples_file.writeheader()
        try:
            nova.start()
            threads = [threading.Thread(target=load.writer, args=(writer,), daemon=True)
                       for writer in range(options.writers)]
            threads += [threading.Thread(target=load.reader, args=(number,), daemon=True)
                        for number in range(options.readers)]
            threads.append(threading.Thread(target=load.chores, daemon=True))
            for thread in threads:
                thread.start()
            next_sample = started + options.sample_seconds
            while time.monotonic() < started + seconds and not load.stop.is_set():
                next_restart = restart_times[0] if restart_times else float("inf")
                time.sleep(max(0.0, min(next_sample, next_restart) - time.monotonic()))
                if nova.process.poll() is not None:
                    failures.append(f"Nova ended by itself with {nova.process.returncode}")
                    break
                if restart_times and time.monotonic() >= restart_times[0]:
                    restart_times.pop(0)
                    kill = len(nova.starts) % 2 == 1
                    load.restarting.set()
                    nova.stop(kill=kill)
                    nova.start()
                    load.restarting.clear()
                    with load.lock:
                        load.last_confirmed = time.monotonic()
                    print(f"{time.monotonic() - started:7.0f} s restart with {'SIGKILL' if kill else 'SIGTERM'}, "
                          f"started in {nova.starts[-1]:.2f} s", flush=True)
                    load.check_all()
                    continue
                next_sample += options.sample_seconds
                row = sample_now(nova, load, started)
                samples.append(row)
                samples_file.writerow(row)
                file.flush()
                print(f"{row['seconds']:7d} s memory {row['resident_mib']} MiB, {row['open_files']} open files, "
                      f"{row['disk_mib']} MiB in {row['file_count']} files, {row['series']} series, "
                      f"{row['merges_waiting']} merges waiting, {row['points_expired']} points deleted, "
                      f"p99 {row['p99_ms']} ms, checks {sum(load.checks.values())}", flush=True)
        except KeyboardInterrupt:
            interrupted = True
            failures.append("the run was interrupted")
        except RuntimeError as error:
            failures.append(str(error))
        finally:
            load.stop.set()
            for thread in threads:
                thread.join(150)
            # The last stop is clean, and a last start reads every series back once more.
            try:
                nova.stop()
                if not interrupted and not failures and not load.wrong:
                    nova.start()
                    load.check_all()
                    nova.stop()
            except (RuntimeError, OSError, ValueError) as error:
                failures.append(f"the last start and read failed: {error}")
            finally:
                if nova.process is not None and nova.process.poll() is None:
                    os.kill(nova.process.pid, signal.SIGKILL)
                    nova.process.wait()

    print("\nAnswers:")
    for (kind, code), number in sorted(load.answers.items()):
        print(f"  {kind:<16}{code:<36}{number:>12}")
    print(f"Checks: {dict(load.checks)}")
    print(f"Starts: {', '.join(f'{taken:.2f} s' for taken in nova.starts)}")
    failures = list(load.wrong) + failures
    refused = {f"{kind} {code}": number for (kind, code), number in load.answers.items()
               if code.startswith(("ERR", "lost")) or (kind == "write" and code != "OK")}
    if refused:
        failures.append(f"answers that weren't right: {refused}")
    if load.longest_without > options.max_stall:
        failures.append(f"Nova confirmed no write for {load.longest_without:.0f} seconds")
    if len(nova.starts) > 2 and nova.starts[-1] > nova.starts[0] * 3 + 2:
        failures.append(f"Nova started in {nova.starts[-1]:.1f} s at last, against {nova.starts[0]:.1f} s at first")
    failures += faults(samples, settle_seconds)
    rows = judge_growth(samples, settle_seconds, 60 * options.restart_settle_minutes, limits, options.expect_allocator)
    print(f"\nGrowth after {settle_seconds / 60:.0f} minutes, per hour:\n{table(rows)}")
    verdict = overall(rows)
    if verdict == "fail":
        grew = [row["measure"] for row in rows if row["verdict"] == "fail"]
        missing = [row["measure"] for row in rows if row["verdict"] == "missing"]
        if grew:
            failures.append("something grew: " + ", ".join(grew))
        if missing:
            failures.append("Nova didn't report " + ", ".join(missing))
    print(f"Samples: {work / 'samples.csv'}")
    if failures:
        sys.exit("FAILED: " + "; ".join(failures))
    if verdict == "not judged":
        print("Every answer was right, but growth wasn't judged: the run was too short.")
        sys.exit(2)
    print("Passed")


if __name__ == "__main__":
    main()
