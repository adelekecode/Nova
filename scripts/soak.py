#!/usr/bin/env python3
"""Runs Nova for hours or days under a steady load, checks every answer against what was written, and watches memory,
open files, and disk space for growth.

    cargo build --release -p nova-server
    python3 scripts/soak.py target/release/nova-server --hours 24 --work /var/tmp/soak

Writers send batches of points at a steady rate, with the time of sending as their timestamps, and keep what Nova
confirmed. Points expire after `--retention`, so once that has passed the database should stop growing. Readers ask all
the time for points that are still kept: every point that Nova confirmed must be in the answer with its value, nothing
that wasn't written may be, a count and a sum over a time must be exact, and points older than the limit must be gone.
Every `--restart-minutes`, Nova is stopped, by turns with SIGTERM and SIGKILL, and started again, and then every series
is read back whole.

Each `--sample-seconds`, it notes Nova's memory, open files, the size and number of its files, the points that it deleted,
and how long writes took, in `samples.csv` in the work directory. Once the first expiry is over, the first and the last
third of these samples are compared, and the test fails if memory, files, or disk space grew by more than `--growth`
percent and a little more, or if writes became much slower.

It fails at once on a wrong answer, and at the end if Nova refused a write, stopped confirming writes for
`--max-stall` seconds, ended by itself, or started much slower than at first. It needs Python 3.9. It runs on Linux and
macOS, and its measurements of memory and files only matter on the machine that Nova runs on in production.
"""

import argparse
import collections
import contextlib
import csv
import os
import pathlib
import random
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

MIB = 1 << 20
METRIC = "soak.value"
# A range is read in parts of this many seconds, so that no answer has more points than Nova allows.
PART_POINTS = 50_000
# Points this close to the limit of the retention may expire while a read runs, so reads keep away from it: a minute, or a
# quarter of a short retention.
EXPIRY_MARGIN_MS = 60_000
# Points this much older than the limit must be gone.
EXPIRED_MARGIN_MS = 5_000


def free_port():
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def now_ms():
    return time.time_ns() // 1_000_000


def series(writer, item):
    return f'{METRIC}{{writer="{writer}",item="{item}"}}'


def value(batch, item):
    """Whole numbers below a million, so that sums of an hour of points are exact."""
    return (batch % 10_000) * 100 + item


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

    def __init__(self, number, timestamp, confirmed):
        self.number, self.timestamp, self.confirmed = number, timestamp, confirmed


class Nova:
    """The server, started and stopped again and again on the same data."""

    def __init__(self, program, work, retention, expiry_delay_ms, extra):
        self.program, self.work, self.extra = program, work, extra
        self.data = work / "data"
        self.retention, self.expiry_delay_ms = retention, expiry_delay_ms
        self.address = ("127.0.0.1", free_port())
        self.status = f"127.0.0.1:{free_port()}"
        self.process = None
        self.starts = []

    def start(self):
        environment = os.environ | {"NOVA_ALLOW_WITHOUT_PASSWORD": "true"}
        log = open(self.work / "nova.log", "ab")
        arguments = [
            str(self.program), "--listen", f"{self.address[0]}:{self.address[1]}", "--status-listen", self.status,
            "--data-dir", str(self.data), "--retention", self.retention,
            "--expiry-delay-ms", str(self.expiry_delay_ms), *self.extra,
        ]
        started = time.monotonic()
        self.process = subprocess.Popen(arguments, env=environment, stdout=log, stderr=log)
        log.close()
        deadline = started + 600
        while True:
            if self.process.poll() is not None:
                sys.exit(f"Nova ended with {self.process.returncode} as it started; see {self.work / 'nova.log'}")
            try:
                Client(self.address, timeout=5).close()
                break
            except OSError:
                if time.monotonic() > deadline:
                    sys.exit("Nova didn't accept connections within 10 minutes of its start")
                time.sleep(0.05)
        self.starts.append(time.monotonic() - started)

    def stop(self, kill=False):
        if self.process.poll() is None:
            self.process.send_signal(signal.SIGKILL if kill else signal.SIGTERM)
        try:
            self.process.wait(300)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait()
            sys.exit("Nova didn't end within 5 minutes of SIGTERM")

    def resident_bytes(self):
        """Physical memory in use, from the system."""
        pid = self.process.pid
        if sys.platform == "linux":
            with contextlib.suppress(OSError):
                for line in pathlib.Path(f"/proc/{pid}/status").read_text().splitlines():
                    if line.startswith("VmRSS:"):
                        return int(line.split()[1]) * 1024
            return None
        with contextlib.suppress(OSError, ValueError, subprocess.SubprocessError):
            return int(subprocess.run(["ps", "-o", "rss=", "-p", str(pid)], capture_output=True, text=True,
                                      check=True).stdout) * 1024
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
        """The bytes and the number of Nova's files."""
        size = count = 0
        for root, _, names in os.walk(self.data):
            for name in names:
                with contextlib.suppress(OSError):
                    size += os.lstat(os.path.join(root, name)).st_size
                    count += 1
        return size, count

    def metrics(self, names):
        found = dict.fromkeys(names)
        with contextlib.suppress(OSError, ValueError):
            with urllib.request.urlopen(f"http://{self.status}/metrics", timeout=5) as response:
                for line in response.read().decode().splitlines():
                    name, _, number = line.partition(" ")
                    if name in found:
                        found[name] = float(number)
        return found


class Load:
    """Writers and readers, what Nova confirmed, and every answer that was wrong."""

    def __init__(self, nova, options):
        self.nova, self.options = nova, options
        self.retention_ms = options.retention_ms
        self.margin_ms = min(EXPIRY_MARGIN_MS, options.retention_ms // 4)
        self.stop = threading.Event()
        # While Nova restarts, lost connections and a pause in confirmed writes are expected.
        self.restarting = threading.Event()
        self.lock = threading.Lock()
        self.batches = {writer: collections.deque() for writer in range(options.writers)}
        self.next_batch = dict.fromkeys(range(options.writers), 0)
        self.answers = collections.Counter()
        self.wrong = []
        self.latencies = []
        self.confirmed_total = 0
        self.last_confirmed = time.monotonic()
        self.longest_without = 0.0
        self.checks = collections.Counter()

    def fail(self, text):
        with self.lock:
            self.wrong.append(text)
        print(f"WRONG: {text}", flush=True)
        self.stop.set()

    def count(self, kind, answer):
        words = answer.split(" ")
        code = words[1] if answer.startswith("ERR") and len(words) > 1 else words[0]
        with self.lock:
            self.answers[kind, code] = self.answers[kind, code] + 1

    def run(self, kind, work):
        """Calls `work` with a connection again and again, and opens it again when it is lost."""
        client = None
        while not self.stop.is_set():
            try:
                client = client or Client(self.nova.address)
                work(client)
            except OSError as error:
                if not self.restarting.is_set():
                    self.count(kind, f"lost: {type(error).__name__}")
                if client:
                    client.close()
                client = None
                time.sleep(0.1)
            except ValueError as error:
                self.fail(f"{kind}: an answer that can't be read: {error}")

    def trim(self, writer):
        """Forgets batches that have expired, with a margin, so that memory stays flat for days."""
        oldest = now_ms() - self.retention_ms - 10 * EXPIRY_MARGIN_MS
        batches = self.batches[writer]
        while batches and batches[0].timestamp < oldest:
            batches.popleft()

    def writer(self, writer):
        interval = 1 / self.options.rate
        due = time.monotonic()
        last_timestamp = 0

        def work(client):
            nonlocal due, last_timestamp
            pause = due - time.monotonic()
            if pause > 0:
                time.sleep(pause)
            # A writer that fell behind, while Nova restarted, goes on from now instead of catching up at once.
            due = max(due + interval, time.monotonic() - 1)
            number = self.next_batch[writer]
            timestamp = max(now_ms(), last_timestamp + 1)
            last_timestamp = timestamp
            # A batch whose answer is lost is never sent again: it may be stored or not, and both are right.
            batch = Batch(number, timestamp, False)
            with self.lock:
                self.next_batch[writer] = number + 1
                self.batches[writer].append(batch)
            points = " ".join(f"{series(writer, item)} {timestamp} {value(number, item)}"
                              for item in range(self.options.series))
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

    def check_range(self, client, writer, item, start, end, batches):
        """Reads one series from `start` to `end` and compares it with the batches sent in that time."""
        sent = {batch.timestamp: batch for batch in batches if start <= batch.timestamp <= end}
        step = max(1, int(PART_POINTS / self.options.rate * 1000))
        found = {}
        for first in range(start, end + 1, step):
            last = min(first + step - 1, end)
            answer = client.send(f"RANGE {series(writer, item)} {first} {last}")
            self.count("read", answer[:20])
            found.update(parse_points(answer))
        for timestamp, number in found.items():
            batch = sent.get(timestamp)
            if batch is None:
                return self.fail(f"{series(writer, item)} has a point at {timestamp} that wasn't written")
            if number != value(batch.number, item):
                return self.fail(f"{series(writer, item)} at {timestamp} is {number}, but "
                                 f"{value(batch.number, item)} was written")
        missing = [batch.timestamp for batch in sent.values() if batch.confirmed and batch.timestamp not in found]
        if missing:
            return self.fail(f"{series(writer, item)} lacks {len(missing)} confirmed points between {start} and {end}, "
                             f"the first at {min(missing)}")
        self.checks["range"] += 1
        return None

    def check_sums(self, client, writer, start, end, batches):
        """Compares an exact count and sum of all series of a writer with what was written, where every batch in the
        time was confirmed."""
        inside = [batch for batch in batches if start <= batch.timestamp <= end]
        if not inside or not all(batch.confirmed for batch in inside):
            return
        items = self.options.series
        expected_count = len(inside) * items
        expected_sum = sum(value(batch.number, 0) * items for batch in inside) + len(inside) * sum(range(items))
        selector = f'{METRIC}{{writer="{writer}"}}'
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
        answer = client.send(f"RANGE {series(writer, 0)} 0 {end}")
        self.count("read expired", answer[:20])
        if parse_points(answer):
            self.fail(f"{series(writer, 0)} returned points older than the limit of {self.options.retention}")
        self.checks["expired"] += 1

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
            elif turn % 50 == 0:
                self.check_expired(client, writer)
            else:
                self.check_range(client, writer, chance.randrange(self.options.series), start, last, batches)

        self.run(f"read {number}", work)

    def check_all(self):
        """Reads back every series whole, after a restart."""
        client = Client(self.nova.address)
        try:
            for writer in range(self.options.writers):
                batches, start, last = self.window(writer)
                if not batches:
                    continue
                for item in range(self.options.series):
                    self.check_range(client, writer, item, start, last, batches)
                    if self.wrong:
                        return
        finally:
            client.close()


def median_of(rows, key):
    numbers = [row[key] for row in rows if row[key] is not None]
    return statistics.median(numbers) if numbers else None


def judge_growth(samples, options):
    """Compares the first and the last third of the samples after the first expiry."""
    settled = [row for row in samples if row["seconds"] >= options.settle_seconds]
    if len(settled) < 9:
        return [], f"too short to judge growth: {len(settled)} samples after the first expiry, 9 needed"
    third = len(settled) // 3
    early, late = settled[:third], settled[-third:]
    growth = 1 + options.growth / 100
    limits = [
        ("memory", "resident_mib", 64),
        ("open files", "open_files", 32),
        ("disk space", "disk_mib", 64),
        ("files", "file_count", 64),
    ]
    failures, notes = [], []
    for name, key, slack in limits:
        before, after = median_of(early, key), median_of(late, key)
        if before is None or after is None:
            notes.append(f"{name} unknown")
            continue
        notes.append(f"{name} {before:g} -> {after:g}")
        if after > before * growth + slack:
            failures.append(f"{name} grew from {before:g} to {after:g}")
    before, after = median_of(early, "p99_ms"), median_of(late, "p99_ms")
    if before is not None and after is not None:
        notes.append(f"p99 of writes {before:g} -> {after:g} ms")
        if after > before * 3 + 20:
            failures.append(f"writes became slower: p99 {before:g} ms -> {after:g} ms")
    return failures, ", ".join(notes)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("nova_server", type=pathlib.Path)
    length = parser.add_mutually_exclusive_group()
    length.add_argument("--hours", type=float, help="how long to run (default 1)")
    length.add_argument("--minutes", type=float, help="how long to run, to try the script")
    parser.add_argument("--writers", type=int, default=4)
    parser.add_argument("--series", type=int, default=50, help="series of each writer, at most 100")
    parser.add_argument("--rate", type=float, default=20, help="batches each writer sends per second")
    parser.add_argument("--readers", type=int, default=4)
    parser.add_argument("--retention", default="1h", help="how long Nova keeps points: ms, s, m, or h")
    parser.add_argument("--expiry-delay-ms", type=int, default=60_000)
    parser.add_argument("--restart-minutes", type=float, default=60, help="0 for none")
    parser.add_argument("--sample-seconds", type=float, default=60)
    parser.add_argument("--growth", type=float, default=25, help="percent that memory, files, and disk may grow")
    parser.add_argument("--max-stall", type=float, default=30, help="the longest time without a confirmed write")
    parser.add_argument("--work", type=pathlib.Path, help="an empty directory for the data, the log, and samples")
    parser.add_argument("nova_arguments", nargs="*", help="more options for Nova, after --")
    options = parser.parse_args()
    if not 1 <= options.series <= 100:
        sys.exit("--series must be from 1 to 100.")
    units = {"ms": 1, "s": 1000, "m": 60_000, "h": 3_600_000}
    unit = next((unit for unit in ("ms", "s", "m", "h") if options.retention.endswith(unit)), None)
    if unit is None or not options.retention[: -len(unit)].isdigit():
        sys.exit("--retention must be a whole number with ms, s, m, or h.")
    options.retention_ms = int(options.retention[: -len(unit)]) * units[unit]
    seconds = 60 * options.minutes if options.minutes else 3600 * (options.hours or 1)
    # Growth is judged once points have expired and been deleted for a while.
    options.settle_seconds = options.retention_ms / 1000 + options.expiry_delay_ms / 1000 + 600

    work = options.work or pathlib.Path(tempfile.mkdtemp(prefix="nova-soak-"))
    work.mkdir(parents=True, exist_ok=True)
    if any(work.iterdir()):
        sys.exit(f"{work} isn't empty.")
    nova = Nova(options.nova_server.resolve(), work, options.retention, options.expiry_delay_ms,
                options.nova_arguments)
    nova.start()
    load = Load(nova, options)
    threads = [threading.Thread(target=load.writer, args=(writer,), daemon=True) for writer in range(options.writers)]
    threads += [threading.Thread(target=load.reader, args=(number,), daemon=True) for number in range(options.readers)]
    for thread in threads:
        thread.start()

    started = time.monotonic()
    next_restart = started + 60 * options.restart_minutes if options.restart_minutes else float("inf")
    restarts = 0
    ended_by_itself = None
    samples = []
    columns = ["seconds", "resident_mib", "open_files", "disk_mib", "file_count", "nova_memory_mib",
               "points_expired", "confirmed_batches", "p99_ms", "slowest_ms"]
    with open(work / "samples.csv", "w", newline="") as file:
        table = csv.DictWriter(file, columns)
        table.writeheader()
        next_sample = started + options.sample_seconds
        while time.monotonic() < started + seconds and not load.stop.is_set():
            time.sleep(max(0.0, min(next_sample, next_restart) - time.monotonic()))
            if nova.process.poll() is not None:
                ended_by_itself = nova.process.returncode
                break
            if time.monotonic() >= next_restart:
                kill = restarts % 2 == 1
                load.restarting.set()
                nova.stop(kill=kill)
                nova.start()
                load.restarting.clear()
                with load.lock:
                    load.last_confirmed = time.monotonic()
                restarts += 1
                print(f"{time.monotonic() - started:7.0f} s restart {restarts} with "
                      f"{'SIGKILL' if kill else 'SIGTERM'}, started in {nova.starts[-1]:.2f} s", flush=True)
                load.check_all()
                next_restart = time.monotonic() + 60 * options.restart_minutes
                continue
            next_sample += options.sample_seconds
            with load.lock:
                latencies, load.latencies = sorted(load.latencies), []
                confirmed = load.confirmed_total
            resident, open_files = nova.resident_bytes(), nova.open_files()
            size, count = nova.files()
            found = nova.metrics(["nova_memory_bytes", "nova_points_expired_total"])
            row = {
                "seconds": round(time.monotonic() - started),
                "resident_mib": None if resident is None else round(resident / MIB, 1),
                "open_files": open_files,
                "disk_mib": round(size / MIB, 1),
                "file_count": count,
                "nova_memory_mib": None if found["nova_memory_bytes"] is None else
                round(found["nova_memory_bytes"] / MIB, 1),
                "points_expired": found["nova_points_expired_total"],
                "confirmed_batches": confirmed,
                "p99_ms": round(latencies[int(len(latencies) * 0.99)] * 1000, 2) if latencies else None,
                "slowest_ms": round(latencies[-1] * 1000, 2) if latencies else None,
            }
            samples.append(row)
            table.writerow(row)
            file.flush()
            print(f"{row['seconds']:7d} s memory {row['resident_mib']} MiB (counts {row['nova_memory_mib']}), "
                  f"{row['open_files']} open files, {row['disk_mib']} MiB in {row['file_count']} files, "
                  f"{row['points_expired']} points deleted, {confirmed} batches, p99 {row['p99_ms']} ms, "
                  f"checks {dict(load.checks)}", flush=True)

    load.stop.set()
    for thread in threads:
        thread.join(150)
    failures = list(load.wrong)
    if ended_by_itself is not None:
        failures.append(f"Nova ended by itself with {ended_by_itself}")
    else:
        nova.stop()
        if not failures:
            # Every series read back once more after a last clean start.
            nova.start()
            load.check_all()
            nova.stop()
            failures += load.wrong[len(failures):]

    print("\nAnswers:")
    for (kind, code), number in sorted(load.answers.items()):
        print(f"  {kind:<16}{code:<36}{number:>12}")
    print(f"Checks: {dict(load.checks)}")
    print(f"Starts: {', '.join(f'{taken:.2f} s' for taken in nova.starts)}")
    refused = {code: number for (kind, code), number in load.answers.items() if kind == "write" and code != "OK"}
    if refused:
        failures.append(f"writes weren't confirmed: {refused}")
    if load.longest_without > options.max_stall:
        failures.append(f"Nova confirmed no write for {load.longest_without:.0f} seconds")
    if len(nova.starts) > 2 and nova.starts[-1] > nova.starts[0] * 3 + 2:
        failures.append(f"Nova started in {nova.starts[-1]:.1f} s at last, against {nova.starts[0]:.1f} s at first")
    growth_failures, growth = judge_growth(samples, options)
    print(f"Growth: {growth}")
    failures += growth_failures
    print(f"Work: {work}")
    if failures:
        sys.exit("FAILED: " + "; ".join(failures))
    print("Passed")


if __name__ == "__main__":
    main()
