#!/usr/bin/env python3
"""Measures how much writes and reads wait while Nova's background thread works, next to when it doesn't.

    cargo build --release --locked -p nova-server
    python3 scripts/background_latency.py target/release/nova-server --work /var/tmp/background

Nova runs with points kept for 3 minutes, expired points deleted after 1 second, segments moved to disk after 2 seconds
and a rollup of every 10 seconds, so that its background threads move points to disk, merge segments, remove expired
points and calculate the rollup again and again. It first writes nearly 3 minutes of points into the past, so that
they expire during the run, from about 10 seconds in. Then for `--seconds`, writers send a batch of 10 points of 2,000
series on a fixed schedule, and readers ask for the last 10 seconds of a random series, also on a schedule. Each
request's wait counts from when it was due, so a stall can't hide the requests that had to wait for it.

Nova's log says when each piece of background work ended and how long it took: a segment moved to disk, a merge (an
expiry if it removed expired points), and each turn of the thread `nova-rollup` that did something, from calculating
and storing the values to recording the round and telling replicas. A request falls into a kind of work if it was due
while one of that kind ran, and into `none` if nothing ran within 50 ms of it.

The criterion was set before the first run. For writes and for reads, and for each kind of work, the 99th percentile
while it runs may be at most one and a half times that with none running, or 1 ms more, whichever is more. The run fails
if a kind has fewer than 200 requests of either sort, since then it didn't test that kind.

It writes `requests.csv`, `windows.csv`, `table.md` and Nova's log into `--work`, and exits with 0 if the criterion
holds, 1 if it doesn't, and 2 if the run itself failed.
"""

import argparse
import bisect
import contextlib
import csv
import datetime
import multiprocessing
import os
import pathlib
import platform
import random
import re
import socket
import subprocess
import sys
import time

ADDRESS = ("127.0.0.1", 7469)
STATUS = "127.0.0.1:7468"
SERIES = 2000
BATCH = 10
METRIC = "bg"
RETENTION = "3m"
PAST_SECONDS = 170
# How close to a piece of work a request may be and still not count as being free of it.
MARGIN = 0.05
LEAST_REQUESTS = 200
KINDS = ["moved to disk", "merge", "expiry", "rollup"]
LOG = re.compile(
    r"^(?P<time>\d{4}-\d\d-\d\dT[\d:.]+Z)\s+DEBUG\s+\S+: (?P<what>merged segments|wrote a segment|"
    r"the rollup thread worked)\b(?P<rest>.*)$")
BUSY = re.compile(r"\bbusy=(true|false)\b")
# A turn of the rollup thread that found nothing to do and took less than this did nothing that could hold up others.
IDLE_TURN = 0.001
TOOK = re.compile(r"\btook=(?P<number>[\d.]+)(?P<unit>ns|µs|us|ms|s)\b")
EXPIRED = re.compile(r"\bexpired=(\d+)")
UNITS = {"ns": 1e-9, "µs": 1e-6, "us": 1e-6, "ms": 1e-3, "s": 1.0}
# Each time the rollup stored values, which holds the log that writes need.
STORED = re.compile(
    r"^(?P<time>\d{4}-\d\d-\d\dT[\d:.]+Z)\s+DEBUG\s+\S+: stored values of a rollup\b.*\bseries=(?P<series>\d+)"
    r".*\bvalues=(?P<values>\d+).*\bheld=(?P<number>[\d.]+)(?P<unit>ns|µs|us|ms|s)\b")


def series(number):
    return f'{METRIC}{{series="{number}"}}'


class Line:
    def __init__(self, deadline=None):
        deadline = deadline or time.monotonic() + 60
        while True:
            try:
                self.socket = socket.create_connection(ADDRESS, timeout=60)
                break
            except OSError:
                if time.monotonic() > deadline:
                    raise
                time.sleep(0.1)
        self.socket.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.file = self.socket.makefile("rb")

    def send(self, command):
        self.socket.sendall(command.encode() + b"\n")
        line = self.file.readline()
        if not line:
            raise ConnectionError("Nova closed the connection")
        return line.decode().rstrip("\r\n")


def fill_past():
    """Writes one point a second for the last `PAST_SECONDS` seconds to every series."""
    line = Line()
    now = int(time.time() * 1000)
    for second in range(PAST_SECONDS, 0, -1):
        stamp = now - second * 1000
        for first in range(0, SERIES, 200):
            points = " ".join(f"{series(number)} {stamp} {second}" for number in range(first, first + 200))
            answer = line.send("BATCH " + points)
            if answer != "OK":
                raise RuntimeError(f"a write was answered {answer}")


def client(kind, number, rate, seconds, start_at, path):
    """Sends requests on a fixed schedule from `start_at`, and notes when each was due and how long it waited."""
    line = Line()
    chooser = random.Random(number)
    interval = 1 / rate
    position = number * 997
    with open(path, "w", newline="") as file:
        out = csv.writer(file)
        due = start_at
        while due < start_at + seconds:
            pause = due - time.time()
            if pause > 0:
                time.sleep(pause)
            if kind == "write":
                stamp = int(time.time() * 1000)
                names = [series((position + index) % SERIES) for index in range(BATCH)]
                position = (position + BATCH) % SERIES
                command = "BATCH " + " ".join(f"{name} {stamp} 1" for name in names)
            else:
                stamp = int(time.time() * 1000)
                command = f"RANGE {series(chooser.randrange(SERIES))} {stamp - 10_000} {stamp}"
            answer = line.send(command)
            waited = time.time() - due
            out.writerow([kind, f"{due:.6f}", f"{waited:.6f}", answer.split(" ", 1)[0]])
            due += interval


def windows(log_path):
    """The pieces of background work from Nova's log, as (kind, start, end) in seconds since the epoch."""
    found = []
    for text in log_path.read_text(errors="replace").splitlines():
        match = LOG.match(text)
        took = TOOK.search(text)
        if not match or not took:
            continue
        end = datetime.datetime.fromisoformat(match["time"].replace("Z", "+00:00")).timestamp()
        length = float(took["number"]) * UNITS[took["unit"]]
        what = match["what"]
        if what == "wrote a segment":
            kind = "moved to disk"
        elif what == "merged segments":
            expired = EXPIRED.search(text)
            kind = "expiry" if expired and int(expired.group(1)) > 0 else "merge"
        else:
            kind = "rollup"
            busy = BUSY.search(text)
            if busy and busy.group(1) == "false" and length < IDLE_TURN:
                continue
        found.append((kind, end - length, end))
    return sorted(found, key=lambda window: window[1])


def stores(log_path):
    """Each time the rollup held the log to store values, as (start, end, series, values)."""
    found = []
    for text in log_path.read_text(errors="replace").splitlines():
        match = STORED.match(text)
        if match:
            end = datetime.datetime.fromisoformat(match["time"].replace("Z", "+00:00")).timestamp()
            held = float(match["number"]) * UNITS[match["unit"]]
            found.append((end - held, end, int(match["series"]), int(match["values"])))
    return found


def store_summary(requests, held):
    """How long the rollup held the log to store values, and how many of the slowest writes it covered."""
    if not held:
        return "The rollup's log doesn't say how long it held the log to store values."
    lengths = sorted(end - start for start, end, _, _ in held)
    values = sorted(count for _, _, _, count in held)
    writes = sorted((waited, due) for kind, due, waited in requests if kind == "write")
    slowest = writes[-max(1, len(writes) // 1000):]
    starts = sorted(held)
    covered = sum(any(start - MARGIN <= due <= end for start, end, _, _ in starts) for _, due in slowest)
    return (f"The rollup stored values {len(held):,} times, {values[len(values) // 2]:,} values each in the median and "
            f"{values[-1]:,} at most, and held the log for {milliseconds(lengths[len(lengths) // 2])} in the median "
            f"and {milliseconds(lengths[-1])} at most. Of the {len(slowest):,} slowest writes, the 0.1% of all, "
            f"{covered:,} were due while it held the log or up to {MARGIN * 1000:.0f} ms before.")


def classify(requests, found):
    """Puts each request into the kinds of work that ran when it was due, or into `none`."""
    starts = [start for _, start, _ in found]
    longest = max((end - start for _, start, end in found), default=0)
    classes = {kind: {"write": [], "read": []} for kind in [*KINDS, "none"]}
    for kind, due, waited in requests:
        # Only those that may overlap: starting before the request, and not more than the longest ago.
        low = bisect.bisect_left(starts, due - longest - MARGIN)
        high = bisect.bisect_right(starts, due + MARGIN)
        running = set()
        near = False
        for work, start, end in found[low:high]:
            if start - MARGIN <= due <= end + MARGIN:
                near = True
                if start <= due <= end:
                    running.add(work)
        for work in running:
            classes[work][kind].append(waited)
        if not near:
            classes["none"][kind].append(waited)
    return classes


def percentile(values, share):
    if not values:
        return None
    ordered = sorted(values)
    return ordered[min(len(ordered) - 1, int(share * len(ordered)))]


def milliseconds(value):
    return "–" if value is None else f"{value * 1000:,.2f} ms"


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("nova_server", type=pathlib.Path)
    # Long enough for at least 2,000 writes during the turns of the rollup thread, and 200 writes and reads while
    # expired points are removed. In a run of 360 s on Linux, the rollup's turns took 1 s in all, with 622 writes, and
    # removing expired points 0.4 s, with 228 writes and 150 reads. Points of the run itself expire from 3 minutes on,
    # so a run of 1,500 s has about 7 times as long for that.
    parser.add_argument("--seconds", type=int, default=1500)
    parser.add_argument("--writers", type=int, default=2)
    parser.add_argument("--write-rate", type=float, default=300, help="requests per second of each writer")
    parser.add_argument("--readers", type=int, default=2)
    parser.add_argument("--read-rate", type=float, default=200, help="requests per second of each reader")
    parser.add_argument("--machine", default=os.environ.get("BACKGROUND_MACHINE", platform.node()))
    parser.add_argument("--work", type=pathlib.Path, required=True)
    options = parser.parse_args()
    work = options.work
    work.mkdir(parents=True, exist_ok=True)
    if any(work.iterdir()):
        sys.exit(f"{work} isn't empty.")
    log_path = work / "nova.log"
    environment = os.environ | {"NOVA_ALLOW_WITHOUT_PASSWORD": "true", "RUST_LOG": "nova=info,nova_engine=debug",
                                "NO_COLOR": "1"}
    arguments = [options.nova_server.resolve(), "--listen", f"{ADDRESS[0]}:{ADDRESS[1]}", "--status-listen", STATUS,
                 "--data-dir", str(work / "data"), "--retention", RETENTION, "--expiry-delay-ms", "1000",
                 "--max-segment-age-ms", "2000"]
    with open(log_path, "wb") as log:
        nova = subprocess.Popen(arguments, env=environment, stdout=log, stderr=log)
    try:
        line = Line(time.monotonic() + 120)
        answer = line.send(f"ROLLUP SET {METRIC} EVERY 10s")
        if answer.startswith("ERR"):
            raise RuntimeError(f"the rollup was refused: {answer}")
        fill_past()
        start_at = time.time() + 2
        parts = []
        processes = []
        for kind, count, rate in (("write", options.writers, options.write_rate),
                                  ("read", options.readers, options.read_rate)):
            for number in range(count):
                path = work / f"{kind}-{number}.csv"
                parts.append(path)
                process = multiprocessing.Process(target=client,
                                                  args=(kind, number, rate, options.seconds, start_at, path))
                process.start()
                processes.append(process)
        for process in processes:
            process.join()
        if any(process.exitcode for process in processes):
            raise RuntimeError("a client failed")
        alive = nova.poll() is None
    except Exception as error:  # noqa: BLE001
        print(f"The run failed: {error!r}", file=sys.stderr)
        return 2
    finally:
        if nova.poll() is None:
            nova.terminate()
            with contextlib.suppress(subprocess.TimeoutExpired):
                nova.wait(60)
            if nova.poll() is None:
                nova.kill()
                nova.wait()

    requests = []
    refused = 0
    with open(work / "requests.csv", "w", newline="") as merged:
        out = csv.writer(merged)
        out.writerow(["kind", "due", "waited", "answer"])
        for path in parts:
            with open(path, newline="") as file:
                for kind, due, waited, answer in csv.reader(file):
                    out.writerow([kind, due, waited, answer])
                    requests.append((kind, float(due), float(waited)))
                    refused += answer.startswith("ERR")
            path.unlink()
    found = [window for window in windows(log_path) if window[2] >= start_at]
    with open(work / "windows.csv", "w", newline="") as file:
        out = csv.writer(file)
        out.writerow(["kind", "start", "end"])
        out.writerows((kind, f"{start:.6f}", f"{end:.6f}") for kind, start, end in found)
    classes = classify(requests, found)

    lines = [
        f"Machine: {options.machine}, {os.cpu_count()} processors, {platform.platform()}.",
        f"{options.writers} writers at {options.write_rate:g} batches of {BATCH} points a second each, "
        f"{options.readers} readers at {options.read_rate:g} reads of 10 seconds a second each, "
        f"for {options.seconds} s. Waits count from when a request was due.",
        "",
        "| While | Pieces of work | Their time | Writes | p50 | p99 | p99.9 | Longest | Reads | p50 | p99 | p99.9 "
        "| Longest |",
        "| --- |" + " --- |" * 12,
    ]
    for kind in [*KINDS, "none"]:
        pieces = [end - start for work, start, end in found if work == kind]
        cells = [kind, f"{len(pieces):,}" if kind != "none" else "–",
                 f"{sum(pieces):,.1f} s" if kind != "none" else "–"]
        for sort in ("write", "read"):
            values = classes[kind][sort]
            cells += [f"{len(values):,}", milliseconds(percentile(values, 0.5)), milliseconds(percentile(values, 0.99)),
                      milliseconds(percentile(values, 0.999)), milliseconds(max(values, default=None))]
        lines.append("| " + " | ".join(cells) + " |")

    failures = []
    for kind in KINDS:
        for sort in ("write", "read"):
            values = classes[kind][sort]
            base = percentile(classes["none"][sort], 0.99)
            if len(values) < LEAST_REQUESTS or base is None:
                failures.append(f"too few {sort}s while {kind} ran ({len(values)}) to judge it")
                continue
            during = percentile(values, 0.99)
            allowed = max(1.5 * base, base + 0.001)
            if during > allowed:
                failures.append(f"p99 of {sort}s while {kind} ran is {during * 1000:.2f} ms, more than the "
                                f"{allowed * 1000:.2f} ms allowed")
    if refused:
        failures.append(f"{refused} requests were refused")
    if not alive:
        failures.append("Nova ended during the run")
    lines += ["", store_summary(requests, [held for held in stores(log_path) if held[1] >= start_at])]
    lines += ["", "Passed." if not failures else "Failed: " + "; ".join(failures) + "."]
    text = "\n".join(lines) + "\n"
    (work / "table.md").write_text(text)
    print(text)
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
