#!/usr/bin/env python3
"""Fills a server once with many series and reads the numbers that the capacity guide gives, next to its sentences.

    cargo build --release -p nova-server
    python3 scripts/capacity.py target/release/nova-server --series 1000000 --memory-gib 4 --work /var/tmp/capacity

The series have 8 labels, as Kubernetes adds them. The run goes through these steps, each named in `samples.csv`:

1. `fill`: every series gets one point, as fast as the writers go.
2. `rate-10000`, `rate-66667`: writers send that many points per second for `--seconds` each, going round the series.
   With 1,000,000 series, 66,667 points per second is a point of each every 15 seconds, as in the guide's example.
3. `queries`: the last rate again for `--query-seconds`, while `--readers` clients ask what a dashboard asks, one query after
   another: the last 10 minutes of a series, and the average of a metric's series by namespace, over the last 10
   minutes and over the last hour. The guide says to plan memory for queries and answers too. Their processor time
   stays out of the numbers for writing, which come from the phases before.
4. `settle`: nothing is written. The points go to disk, and merges run until none waits and the number of segments
   hasn't changed for `--quiet-seconds`.
5. `restart`: Nova stops with SIGTERM and starts again. The time from its start until it takes connections is what
   rebuilding the index and reading the short log took.
6. `before-kill` and `kill`, with `--kill-seconds`: writers send the last rate again for that long, then Nova ends with
   SIGKILL and starts again. The table gives that start and the logs it replayed, which hold the points that hadn't
   moved to a segment yet. `--segment-age-ms` sets how long they may wait, for comparing that setting.

On Linux it also notes the bytes that Nova wrote to the disk in each phase, from `/proc`.

Every `--sample-seconds`, and four times as often while it settles, it notes the process's resident memory and
processor time, what the allocator says (with jemalloc, as the release build on Linux has it), `nova_memory_bytes`, and
the parts that `MEMORY` lists. The memory for writing and merging segments is `nova_memory_bytes` minus those parts; the
table gives its highest sample during `settle`, for each series.

At the end it prints a table: each number, the sentence of `docs/guides/capacity.md` that it checks, and whether the
sentence holds. It changes no document. It exits with 0 if every sentence holds, 1 if one doesn't, and 2 if the run
itself failed. Speeds and processor time depend on the machine, and on a shared one vary from run to run: the table
names the machine.
"""

import argparse
import contextlib
import csv
import json
import multiprocessing
import os
import pathlib
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import types
import urllib.request

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from soak import Client, Nova, now_ms  # noqa: E402

GIB = 1 << 30
MIB = 1 << 20
METRICS = [
    "nova_memory_bytes", "nova_memory_limit_bytes", "nova_series", "nova_segments", "nova_segments_waiting",
    "nova_merges_waiting", "nova_log_written_bytes_total", "nova_points_written_total", "nova_allocator_allocated_bytes",
    "nova_allocator_resident_bytes",
]
COLUMNS = [
    "seconds", "phase", "resident_mib", "cpu_seconds", "allocated_mib", "allocator_resident_mib", "memory_mib",
    "listed_mib", "working_mib", "index_mib", "point_mib", "segment_index_mib", "series", "segments", "merges_waiting",
    "log_written_mib", "points_written",
]
METRIC_NAMES = [
    "container_cpu_usage_seconds_total", "container_memory_working_set_bytes", "container_network_receive_bytes_total",
    "container_fs_reads_total", "kube_pod_container_status_restarts_total", "http_requests_total",
    "http_request_duration_seconds_sum", "process_open_fds", "go_goroutines", "node_cpu_seconds_total",
]
# Points in each request. A batch may take at most 32 KiB in the log, and a point with 8 labels about 210 bytes.
BATCH_POINTS = 120


def series_name(number):
    """A series with 8 labels such as Kubernetes adds. The pod makes each one different."""
    high, low = (number >> 8) % 256, number % 256
    return (
        f'{METRIC_NAMES[number % len(METRIC_NAMES)]}{{cluster="prod-eu-{number % 3}",'
        f'namespace="team-{(number // 1000) % 50}",pod="api-{(number * 2654435761) % 16**9:09x}-{number:06x}",'
        f'container="app",node="ip-10-0-{high}-{low}",instance="10.0.{high}.{low}:9100",job="kubernetes-pods",'
        f'zone="eu-west-1{"abc"[number % 3]}"}}'
    )


def write(address, first, last, rate, seconds, results):
    """Writes to the series from `first` to `last`, once each if `rate` is None, or else at `rate` points per second for
    `seconds`, going round them. Puts the points confirmed and refused, and the answers that weren't OK, in `results`."""
    names = [series_name(number) + " " for number in range(first, last)]
    client = Client(address, timeout=300)
    confirmed = refused = 0
    answers = {}
    position = 0
    started = time.monotonic()
    due = started
    interval = BATCH_POINTS / rate if rate else 0
    try:
        while True:
            if rate is None:
                if position >= len(names):
                    break
                part = names[position:position + BATCH_POINTS]
                position += len(part)
            else:
                if time.monotonic() - started >= seconds:
                    break
                pause = due - time.monotonic()
                if pause > 0:
                    time.sleep(pause)
                due += interval
                part = [names[(position + index) % len(names)] for index in range(BATCH_POINTS)]
                position = (position + BATCH_POINTS) % len(names)
            stamp = now_ms()
            answer = client.send("BATCH " + " ".join(f"{name}{stamp} 1" for name in part))
            if answer == "OK":
                confirmed += len(part)
            else:
                refused += len(part)
                kind = " ".join(answer.split(" ", 2)[:2])
                answers[kind] = answers.get(kind, 0) + 1
                time.sleep(0.05)
    finally:
        client.close()
    results.put((confirmed, refused, answers))


def read(address, series, seconds, number, results):
    """Asks what a dashboard asks, one query after another, for `seconds`. Puts the answers by query and by their first
    word in `results`, and the first answer of each query that was an error."""
    client = Client(address, timeout=300)
    answers = {}
    errors = {}
    turn = number
    started = time.monotonic()
    try:
        while time.monotonic() - started < seconds:
            now = now_ms()
            metric = METRIC_NAMES[turn % len(METRIC_NAMES)]
            queries = [
                ("recent range", f"RANGE {series_name((turn * 7_919) % series)} {now - 600_000} {now}"),
                ("recent average", f"QUERY {metric} {now - 600_000} {now} AVG EVERY 60000 BY namespace"),
                ("hour average", f"QUERY {metric} {now - 3_600_000} {now} AVG EVERY 60000 BY namespace"),
            ]
            kind, query = queries[turn % len(queries)]
            turn += 1
            answer = client.send(query)
            key = f"{kind} {answer.split(' ', 1)[0]}"
            answers[key] = answers.get(key, 0) + 1
            if answer.startswith("ERR") and kind not in errors:
                errors[kind] = answer[:300]
    finally:
        # Also after a failure, which the exit code tells: whoever waits for the answers would wait forever.
        results.put((answers, errors))
        client.close()


def run_readers(address, series, readers, seconds):
    """Starts `readers` processes that ask queries for `seconds`. Returns a function that waits for them and returns
    their answers by query and by first word, and the first error of each query."""
    context = multiprocessing.get_context("spawn")
    results = context.Queue()
    processes = [
        context.Process(target=read, args=(address, series, seconds, number, results)) for number in range(readers)
    ]
    for process in processes:
        process.start()

    def finish():
        answers, errors = {}, {}
        for _ in processes:
            found, failed = results.get()
            for key, count in found.items():
                answers[key] = answers.get(key, 0) + count
            for kind, text in failed.items():
                errors.setdefault(kind, text)
        for process in processes:
            process.join()
            if process.exitcode != 0:
                raise RuntimeError(f"a reader ended with {process.exitcode}")
        return answers, errors

    return finish


def run_writers(address, series, writers, rate, seconds):
    """Runs `writers` processes over the series, and returns the points confirmed and refused, and other answers."""
    context = multiprocessing.get_context("spawn")
    results = context.Queue()
    bounds = [series * index // writers for index in range(writers + 1)]
    processes = [
        context.Process(
            target=write,
            args=(address, bounds[index], bounds[index + 1], rate and rate / writers, seconds, results),
        )
        for index in range(writers)
    ]
    for process in processes:
        process.start()
    totals = [0, 0, {}]
    for _ in processes:
        confirmed, refused, answers = results.get()
        totals[0] += confirmed
        totals[1] += refused
        for kind, count in answers.items():
            totals[2][kind] = totals[2].get(kind, 0) + count
    for process in processes:
        process.join()
        if process.exitcode != 0:
            raise RuntimeError(f"a writer ended with {process.exitcode}")
    return totals


def cpu_seconds(pid):
    """The processor time that a process used so far, in seconds."""
    if sys.platform == "linux":
        with contextlib.suppress(OSError, ValueError, IndexError):
            fields = pathlib.Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
            return (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")
        return None
    with contextlib.suppress(OSError, ValueError, subprocess.SubprocessError):
        text = subprocess.run(["ps", "-o", "time=", "-p", str(pid)], capture_output=True, text=True,
                              check=True).stdout.strip()
        days, _, text = text.rpartition("-")
        parts = [float(part) for part in text.split(":")]
        seconds = sum(part * 60**index for index, part in enumerate(reversed(parts)))
        return seconds + (int(days) * 86_400 if days else 0)
    return None


def metrics(nova):
    found = dict.fromkeys(METRICS)
    with contextlib.suppress(OSError, ValueError):
        with urllib.request.urlopen(f"http://{nova.status}/metrics", timeout=10) as response:
            for line in response.read().decode().splitlines():
                name, _, number = line.partition(" ")
                if name in found:
                    found[name] = float(number)
    return found


def memory_parts(client):
    """The parts of the memory that `MEMORY` lists, in bytes."""
    answer = client.send("MEMORY")
    return {name: int(number) for name, number in re.findall(r"(\w+)=(\d+)", answer)}


class Sampler:
    """Takes samples in a thread of its own, faster while the run settles."""

    def __init__(self, nova, interval, path):
        self.nova, self.interval, self.path = nova, interval, path
        self.phase = "start"
        self.fast = False
        self.rows = []
        self.started = time.monotonic()
        self.stopped = threading.Event()
        self.thread = None
        self.client = None

    def sample(self):
        if self.client is None:
            self.client = Client(self.nova.address, timeout=60)
        try:
            parts = memory_parts(self.client)
        except OSError:
            self.client.close()
            self.client = None
            return None
        found = metrics(self.nova)
        pid = self.nova.process.pid
        resident, used = self.nova.resident_bytes(), cpu_seconds(pid)

        def mib(value):
            return None if value is None else round(value / MIB, 2)

        listed = sum(parts.get(name, 0) for name in ("index_bytes", "point_bytes", "segment_index_bytes",
                                                     "description_bytes"))
        memory = found["nova_memory_bytes"]
        row = {
            "seconds": round(time.monotonic() - self.started, 2),
            "phase": self.phase,
            "resident_mib": mib(resident),
            "cpu_seconds": used,
            "allocated_mib": mib(found["nova_allocator_allocated_bytes"]),
            "allocator_resident_mib": mib(found["nova_allocator_resident_bytes"]),
            "memory_mib": mib(memory),
            "listed_mib": mib(listed),
            "working_mib": None if memory is None else mib(max(memory - listed, 0)),
            "index_mib": mib(parts.get("index_bytes")),
            "point_mib": mib(parts.get("point_bytes")),
            "segment_index_mib": mib(parts.get("segment_index_bytes")),
            "series": found["nova_series"],
            "segments": found["nova_segments"],
            "merges_waiting": found["nova_merges_waiting"],
            "log_written_mib": mib(found["nova_log_written_bytes_total"]),
            "points_written": found["nova_points_written_total"],
            "_parts": parts,
            "_found": found,
        }
        self.rows.append(row)
        return row

    def loop(self):
        while not self.stopped.is_set():
            self.sample()
            self.stopped.wait(self.interval / 4 if self.fast else self.interval)

    def start(self):
        self.stopped.clear()
        self.thread = threading.Thread(target=self.loop, daemon=True)
        self.thread.start()

    def stop(self):
        self.stopped.set()
        if self.thread:
            self.thread.join()
        if self.client:
            self.client.close()
            self.client = None

    def save(self):
        with open(self.path, "w", newline="") as file:
            out = csv.DictWriter(file, COLUMNS, extrasaction="ignore")
            out.writeheader()
            out.writerows(self.rows)

    def of(self, phase):
        return [row for row in self.rows if row["phase"] == phase]


def highest(rows, column):
    values = [row[column] for row in rows if row[column] is not None]
    return max(values) if values else None


def machine():
    """What the numbers were measured on."""
    memory = None
    with contextlib.suppress(OSError, ValueError):
        for line in pathlib.Path("/proc/meminfo").read_text().splitlines():
            if line.startswith("MemTotal:"):
                memory = int(line.split()[1]) * 1024
    if memory is None and sys.platform == "darwin":
        with contextlib.suppress(OSError, ValueError, subprocess.SubprocessError):
            memory = int(subprocess.run(["sysctl", "-n", "hw.memsize"], capture_output=True, text=True,
                                        check=True).stdout)
    name = os.environ.get("CAPACITY_MACHINE") or platform.node()
    size = f", {memory / GIB:.0f} GiB" if memory else ""
    return f"{name}: {platform.system()} {platform.release()}, {os.cpu_count()} processors{size}"


def judge(value, low, high):
    """Adds a row to the table, and says whether the measured value is within what the sentence allows."""
    if value is None:
        verdict = "not measured"
    elif (low is None or value >= low) and (high is None or value <= high):
        verdict = "holds"
    else:
        verdict = "**wrong**"
    return verdict


# Limits for the processor time and the start, by size, from the capacity runs on GitHub's shared ubuntu-24.04 runners
# with four cores: runs 51960012484, 52123914376, 52288276215 and 52394827106, 26 to 28 December 2026, one job for each
# size in each. The guide gives the same ranges. The margins say how much worse than the highest a run may be before
# the guide's sentence counts as wrong. The cost of each point usually grows with the series, so one range for all
# sizes would either fail the large ones or let the small ones double unnoticed.
# Taking points, for each point: the lowest and highest of the runs with this row. Only the highest is judged. Run
# 52402428122 took 2.5 µs with 1,000,000 series, on a machine where 250,000 took as long. With 1,000,000
# series at 66,667 points per second, the thread that moves points to disk is busy in nearly every window between
# samples, so none measures taking points alone (8.8 and 9.1 µs): that row is shown, not judged. Margin 25%.
WRITING_MICROSECONDS = {250_000: (2.0, 3.5), 500_000: (3.0, 4.5), 1_000_000: (2.5, 5.5)}
WRITING_BUSY = {(1_000_000, 66_667)}
WRITING_MARGIN = 1.25
# Everything, by series and rate: taking points, moving them to disk and merging, the lowest and highest of the four
# runs. Margin 30% over the highest: twice the cost of moving points to disk adds 0.07 to 0.8 cores, which fails in
# all but the smallest case, where it would fail unless the run was also the quickest of the four.
MEASURED_CORES = {
    (250_000, 10_000): (0.087, 0.142), (500_000, 10_000): (0.138, 0.182), (1_000_000, 10_000): (0.141, 0.250),
    (250_000, 66_667): (0.289, 0.465), (500_000, 66_667): (0.705, 0.994), (1_000_000, 66_667): (0.687, 1.202),
}
CORES_MARGIN = 1.3
# The start after a clean stop, in seconds, the lowest and highest of the four runs. It grows with the series and the
# segments they are in, but the segments that `settle` leaves vary, and the time for each series in each segment
# varied from 1.1 to 2.6 µs, so the limit is by size, as the guide plans it. One start of 500,000 series took 8.8 s
# (run 52123914376), with 12 segments where the other runs had 3 to 7, and is left out; a start like it fails. Margin
# 30%, so that a start twice as slow fails.
START_SECONDS = {250_000: (3.3, 4.8), 500_000: (3.3, 4.7), 1_000_000: (7.8, 9.0)}
START_MARGIN = 1.3


# Segments that merging leaves, by the rule of crates/engine/src/merge_policy.rs (RFC 0004): a segment's level is the
# base-8 logarithm of its file's size, and once nothing waits, fewer than FAN_OUT = 8 segments are left for each level,
# apart from finished ones of at least 512 MiB, which aren't merged again. The levels that a run can fill go from its
# smallest segment up to the size of all its points together, so at most 7 times that many levels can be left. A start
# reads each of them, so more segments than that would make it slower without the limit above noticing.
MERGE_FAN_OUT = 8
FINISHED_SEGMENT_BYTES = 512 * MIB


def most_segments(sizes):
    """The most segments that the merge rule leaves for these sizes, and the levels it counts."""
    unfinished = [size for size in sizes if size < FINISHED_SEGMENT_BYTES]
    finished = len(sizes) - len(unfinished)
    if not unfinished:
        return finished, 0

    def level(size):
        found = 0
        while size >= MERGE_FAN_OUT ** (found + 1):
            found += 1
        return found

    levels = level(sum(unfinished)) - level(min(unfinished)) + 1
    return finished + (MERGE_FAN_OUT - 1) * levels, levels


def disk_written(pid):
    """The bytes that a process had written to the disk so far, as Linux counts them, or None elsewhere."""
    with contextlib.suppress(OSError, ValueError):
        for line in pathlib.Path(f"/proc/{pid}/io").read_text().splitlines():
            if line.startswith("write_bytes:"):
                return int(line.split()[1])
    return None


def log_bytes_on_disk(data):
    """The bytes of all logs in a data directory: what a start replays."""
    return sum(path.stat().st_size for path in pathlib.Path(data).glob("*.wal"))


def segment_sizes(data):
    """The sizes of the segment files in a data directory, or None without one."""
    directory = pathlib.Path(data) / "segments" if data else None
    if directory is None or not directory.is_dir():
        return None
    return [path.stat().st_size for path in directory.glob("*.seg")]


def segment_entries(data):
    """The series in all segments of a data directory, each counted once for every segment that has it: what a start
    looks up. Each segment's header has its count. None if a segment can't be read or has another format."""
    directory = pathlib.Path(data) / "segments" if data else None
    if directory is None or not directory.is_dir():
        return None
    entries = 0
    for path in directory.glob("*.seg"):
        try:
            with open(path, "rb") as file:
                header = file.read(88)
        except OSError:
            return None
        # The magic and the version, then the fields up to the count of series at byte 76.
        if len(header) < 88 or header[:4] != b"NVSG" or int.from_bytes(header[4:8], "little") != 2:
            return None
        entries += int.from_bytes(header[76:80], "little")
    return entries


def quiet_cores(rows):
    """The cores used between samples, at the tenth percentile: the cost while no segment is written or merged."""
    cores = []
    for before, after in zip(rows, rows[1:]):
        if before["cpu_seconds"] is None or after["cpu_seconds"] is None:
            continue
        seconds = after["seconds"] - before["seconds"]
        if seconds > 0:
            cores.append((after["cpu_seconds"] - before["cpu_seconds"]) / seconds)
    if len(cores) < 10:
        return None
    return sorted(cores)[len(cores) // 10]


def report(options, sampler, nova, phases):
    series = options.series
    limit = options.memory_gib * GIB
    rows = []

    def add(what, measured, sentence, verdict):
        rows.append((what, measured, sentence, verdict))

    index = phases.get("fill", {}).get("memory", {}).get("index_bytes")
    each = index / series if index else None
    add("Memory for each series, 8 labels", f"{each:,.0f} bytes" if each else "-",
        "About 1,350 with 8 labels such as Kubernetes adds", judge(each, 1_350 * 0.8, 1_350 * 1.2))

    settle = sampler.of("settle")
    working = highest(settle, "working_mib")
    each = working * MIB / series if working is not None else None
    interval = options.sample_seconds / 4
    # Nova counts 384 bytes for each series in the segment that it writes and for each series in the merge that runs,
    # each series of a merge once. A segment can be written while a merge waits for it, so with every series in both,
    # that is at most 768 for each series of the database. It is a constant in Nova's own count, so a shared machine
    # doesn't change it, and the limit has no margin beyond that: anything more is counted twice somewhere.
    add(f"Writing or merging segments, highest of samples every {interval:g} s",
        f"{each:,.0f} bytes for each series" if each is not None else "-",
        "About 400 bytes for each series in it, while it runs; a segment can be written during a merge, so up to 800 "
        "for each series of the database", judge(each, None, 800))

    # Once the points are on disk: the first sample without points in memory, or else the first of all.
    on_disk = [row for row in settle if not row["_found"]["nova_segments_waiting"]
               and row["_parts"].get("point_bytes", 0) < MIB]
    before = on_disk[:1] or settle[:1]
    after = settle[-1:]
    for name, sample in (("written to disk", before), ("merged", after)):
        if sample:
            found = sample[0]["_parts"].get("segment_index_bytes", 0)
            segments = sample[0]["segments"]
            add(f"Index of the segments on disk, once {name}",
                f"{found / series:,.0f} bytes for each series, in {segments:.0f} segments",
                "About 110 bytes for each series in each segment; a test of nova-storage checks the number",
                "shown")

    peak = highest(sampler.rows, "resident_mib")
    ratio = peak * MIB / limit if peak is not None else None
    during = next((row["phase"] for row in sampler.rows if row["resident_mib"] == peak), None)
    add(f"Highest resident memory, with max_memory_bytes {options.memory_gib} GiB, {options.writers} writers and "
        f"{options.readers} readers",
        f"{peak:,.0f} MiB, {ratio:.2f} times the limit, during `{during}`" if peak is not None else "-",
        "Plan for twice max_memory_bytes", judge(ratio, None, 2.0))
    allocated = highest(sampler.rows, "allocated_mib")
    if allocated is not None:
        add("Highest memory that the allocator handed out", f"{allocated:,.0f} MiB", "(shown, no sentence)", "shown")
    if series == 1_000_000 and options.memory_gib == 4:
        add("The example with 1,000,000 series", f"{peak:,.0f} MiB" if peak is not None else "-",
            "Twice 4 GiB is 8 GiB of memory", judge(peak, None, 8 * 1024))

    refused = sum(phase.get("refused", 0) for phase in phases.values())
    if index:
        rule = index * 2.7 <= limit
        add("Series refused, with the limit at least 2.7 times what the series take" if rule else
            "Series refused (the limit is less than 2.7 times what the series take)",
            f"{refused:,} points", "Set max_memory_bytes to at least 2.7 times what the series take",
            judge(refused, None, 0) if rule else "shown")

    for rate in (10_000, 66_667):
        phase = phases.get(f"rate-{rate}")
        if not phase:
            continue
        reached = phase["confirmed"] / phase["seconds"]
        short = reached < rate * 0.95
        # Taking points alone: the tenth percentile of the windows between samples, which is the cost while no segment
        # is written or merged.
        floor = quiet_cores(sampler.of(f"rate-{rate}"))
        each = floor / reached * 1e6 if floor is not None and reached else None
        writing = WRITING_MICROSECONDS.get(series)
        if writing is None:
            sentence, verdict = "(no measurement of this size)", "shown (no measurement of this size to compare)"
        elif (series, rate) in WRITING_BUSY:
            sentence = (f"{writing[0]:g} to {writing[1]:g} µs for each point with {series:,} series; at this rate the "
                        "thread that moves points to disk is busy in nearly every window, so this includes it")
            verdict = "shown"
        else:
            sentence = (f"{writing[0]:g} to {writing[1]:g} µs for each point with {series:,} series, in batches; at "
                        f"most {writing[1] * WRITING_MARGIN:.1f}")
            verdict = judge(each, None, writing[1] * WRITING_MARGIN)
        add(f"Processor time for taking points at {rate:,} per second, without segments being written",
            f"{each:.1f} µs for each point ({floor:.3f} cores)" if each is not None else "-", sentence,
            f"rate not reached ({verdict})" if short else verdict)
        # Everything: taking points, moving them to disk and merging. Without a limit of its own, merging could
        # become much more expensive and the floor above wouldn't notice.
        cores = phase["cpu"] / phase["seconds"] if phase["cpu"] is not None else None
        measured = MEASURED_CORES.get((series, rate))
        if measured is None:
            verdict = "shown (no measurement of this size to compare)"
            sentence = "(no measurement of this size)"
        else:
            verdict = judge(cores, None, measured[1] * CORES_MARGIN)
            sentence = (f"{measured[0]:.2f} to {measured[1]:.2f} of a core in all at {rate:,} points per second with "
                        f"{series:,} series; at most {measured[1] * CORES_MARGIN:.3f}")
        add(f"Processor time in all at {rate:,} points per second, on a shared machine",
            f"{cores:.3f} cores at {reached:,.0f} points per second" if cores is not None else "-", sentence,
            f"rate not reached ({verdict})" if short else verdict)
        if phase.get("disk_bytes") is not None and phase["confirmed"]:
            add(f"Bytes written to the disk at {rate:,} points per second",
                f"{phase['disk_bytes'] / phase['seconds'] / MIB:,.1f} MiB/s, "
                f"{phase['disk_bytes'] / phase['confirmed']:,.0f} bytes for each point", "(shown, no sentence)", "shown")
        resident = highest(sampler.of(f"rate-{rate}"), "resident_mib")
        if resident is not None:
            add(f"Highest resident memory at {rate:,} points per second", f"{resident:,.0f} MiB",
                "(shown, no sentence)", "shown")
        if phase.get("log_bytes") is not None:
            each = phase["log_bytes"]
            add(f"Log for each point, 8 labels, at {rate:,} per second", f"{each:,.0f} bytes",
                "About 210 with 8 (labels); a test of nova-wal checks the number", judge(each, 210 * 0.9, 210 * 1.1))

    sizes = phases.get("settle", {}).get("segment_sizes") or segment_sizes(getattr(nova, "data", None))
    if sizes:
        most, levels = most_segments(sizes)
        add("Segments after merging", f"{len(sizes)} segments, {sum(sizes) / MIB:,.0f} MiB",
            f"Fewer than 8 for each level of size; {levels} levels from {min(sizes) / MIB:,.1f} to "
            f"{sum(sizes) / MIB:,.0f} MiB, so at most {most}", judge(len(sizes), None, most))

    start = phases.get("restart", {}).get("start", nova.starts[1] if len(nova.starts) > 1 else None)
    # A start reads every segment's index and looks up each series in it, so it takes time for each series in each
    # segment. The segments are those at the end of `settle`, which the restart opens.
    segments = len(sizes) if sizes else (
        int(settle[-1]["segments"]) if settle and settle[-1]["segments"] is not None else None)
    expected = START_SECONDS.get(series)
    # A segment needn't have every series, so the series that all segments have together are what a start looks up.
    # They are shown, so that the limit can be fitted to them later; until then it stays as it is.
    entries = phases.get("settle", {}).get("segment_entries")
    looked_up = f"; the segments have {entries:,} series together" if entries else ""
    add("Start after a clean stop, until it takes connections",
        f"{start:.2f} s, {start / (series * segments) * 1e6:.2f} µs for each series in each of {segments} segments"
        f"{looked_up}" if start is not None and segments else f"{start:.2f} s" if start is not None else "-",
        f"{expected[0]:g} to {expected[1]:g} s with {series:,} series; plan about 5 s for up to 500,000 and 10 for "
        f"1,000,000; at most {expected[1] * START_MARGIN:.2f} s" if expected else "(no measurement of this size)",
        judge(start, None, expected[1] * START_MARGIN) if expected and start is not None else "shown")

    asked = phases.get("queries")
    if asked and asked.get("queries"):
        errors = asked.get("query_errors", {})
        counts = ", ".join(f"{kind} {count:,}" for kind, count in sorted(asked["queries"].items()))
        first = "; ".join(f"{kind}: {text}" for kind, text in sorted(errors.items()))
        add("Queries while writing", f"{counts}" + (f"; first errors: {first}" if errors else ""),
            "Every query is answered, and its memory is in the highest resident memory",
            "**wrong**: a kind of query got errors" if errors else "holds")

    killed = phases.get("kill")
    if killed:
        add("Start after SIGKILL, until it takes connections",
            f"{killed['start']:.2f} s, with {killed['log_bytes'] / MIB:,.1f} MiB of logs to replay",
            "(shown, no sentence)", "shown")
    if options.segment_age_ms is not None:
        add("max_segment_age_ms", f"{options.segment_age_ms:,}", "(set for this run)", "shown")

    lines = [
        f"### {series:,} series with 8 labels, max_memory_bytes {options.memory_gib} GiB",
        "",
        f"Measured on {machine()}. Allocator: {'jemalloc' if allocated is not None else 'the system one'}.",
        "",
        "| Number | Measured | The guide says | |",
        "| --- | --- | --- | --- |",
        *(f"| {what} | {measured} | {sentence} | {verdict} |" for what, measured, sentence, verdict in rows),
    ]
    for name, phase in phases.items():
        if "confirmed" not in phase:
            continue
        answers = ", ".join(f"{kind} {count}" for kind, count in phase["answers"].items()) or "none"
        lines.append("")
        lines.append(f"- `{name}`: {phase['confirmed']:,} points confirmed and {phase.get('refused', 0):,} refused in "
                     f"{phase['seconds']:.1f} s; other answers: {answers}")
        if phase.get("queries"):
            queries = ", ".join(f"{kind} {count:,}" for kind, count in sorted(phase["queries"].items()))
            lines.append(f"  - queries answered: {queries}")
    return lines, any("wrong" in row[3] for row in rows)


def parse_arguments():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("nova_server", type=pathlib.Path)
    parser.add_argument("--series", type=int, default=250_000)
    parser.add_argument("--memory-gib", type=float, default=1, help="max_memory_bytes, in GiB")
    parser.add_argument("--seconds", type=float, default=300, help="how long each rate runs")
    parser.add_argument("--rates", default="10000,66667", help="points per second, one after the other")
    parser.add_argument("--writers", type=int, default=4, help="processes that write")
    parser.add_argument("--readers", type=int, default=2, help="processes that ask queries in the phase `queries`")
    parser.add_argument("--query-seconds", type=float, default=60, help="how long the phase `queries` runs")
    parser.add_argument("--segment-age-ms", type=int,
                        help="max_segment_age_ms for Nova; without it, Nova's default")
    parser.add_argument("--kill-seconds", type=float, default=0,
                        help="after the restart, write this long at the last rate, end Nova with SIGKILL, and time the "
                             "start that replays the logs; 0 leaves it out")
    parser.add_argument("--sample-seconds", type=float, default=2.0)
    parser.add_argument("--quiet-seconds", type=float, default=30,
                        help="how long nothing may change before the run counts as settled")
    parser.add_argument("--settle-limit-seconds", type=float, default=1800)
    parser.add_argument("--work", type=pathlib.Path, help="an empty directory for the data, the log, and the samples")
    return parser.parse_args()


def settle(sampler, options):
    """Waits until the points are on disk, no merge waits, and the segments stay the same for a while."""
    deadline = time.monotonic() + options.settle_limit_seconds
    last, since = None, time.monotonic()
    while time.monotonic() < deadline:
        time.sleep(options.sample_seconds / 4)
        rows = sampler.of("settle")
        if not rows:
            continue
        row = rows[-1]
        found = row["_found"]
        state = (row["segments"], found["nova_segments_waiting"], row["merges_waiting"], row["_parts"].get("point_bytes"))
        if state != last:
            last, since = state, time.monotonic()
        elif not found["nova_segments_waiting"] and not row["merges_waiting"]:
            if time.monotonic() - since >= options.quiet_seconds:
                return True
    return False


def main():
    options = parse_arguments()
    rates = [int(rate) for rate in options.rates.split(",") if rate]
    work = options.work or pathlib.Path(tempfile.mkdtemp(prefix="nova-capacity-"))
    work.mkdir(parents=True, exist_ok=True)
    if any(work.iterdir()):
        sys.exit(f"{work} isn't empty")
    limit = int(options.memory_gib * GIB)
    arguments = [
        "--max-memory-bytes", str(limit), "--max-series", str(max(options.series * 2, 1_000_000)),
        "--max-series-per-metric", str(options.series), "--max-values-per-label", str(options.series),
        # Each query averages one metric's series, a tenth of all, by namespace, as a dashboard would. Nova selects at
        # most max_query_series series for a query, 10,000 by default, and refuses the rest, as the guide says; the run
        # raises it so that such queries are answered and their memory is counted.
        "--max-query-series", str(max(options.series, 10_000)),
    ]
    if options.segment_age_ms is not None:
        arguments += ["--max-segment-age-ms", str(options.segment_age_ms)]
    nova = Nova(options.nova_server, work, types.SimpleNamespace(
        retention="87600h", expiry_delay_ms=60_000, nova_arguments=arguments))
    sampler = Sampler(nova, options.sample_seconds, work / "samples.csv")
    phases = {}
    failed = None
    try:
        nova.start()
        sampler.start()

        def phase(name, rate, seconds=None, readers=0):
            sampler.phase = name
            used, began = cpu_seconds(nova.process.pid), time.monotonic()
            written = disk_written(nova.process.pid)
            first = metrics(nova)
            reading = run_readers(nova.address, options.series, readers, seconds) if readers else None
            confirmed, refused, answers = run_writers(nova.address, options.series, options.writers, rate, seconds)
            queries, query_errors = reading() if reading else ({}, {})
            took = time.monotonic() - began
            used_after, last = cpu_seconds(nova.process.pid), metrics(nova)
            written_after = disk_written(nova.process.pid)
            log_bytes = None
            points = (last["nova_points_written_total"] or 0) - (first["nova_points_written_total"] or 0)
            if points > 0 and last["nova_log_written_bytes_total"] is not None:
                # A counter that nothing has counted yet may be missing from the first answer.
                before = first["nova_log_written_bytes_total"] or 0
                log_bytes = (last["nova_log_written_bytes_total"] - before) / points
            with contextlib.closing(Client(nova.address, timeout=60)) as client:
                memory = memory_parts(client)
            phases[name] = {
                "memory": memory, "confirmed": confirmed, "refused": refused, "answers": answers, "seconds": took,
                "cpu": None if used is None or used_after is None else used_after - used, "log_bytes": log_bytes,
                "queries": queries, "query_errors": query_errors,
                "disk_bytes": None if written is None or written_after is None else written_after - written,
            }
            print(f"{name}: {confirmed:,} points confirmed, {refused:,} refused, in {took:.1f} s", flush=True)

        phase("fill", None)
        for rate in rates:
            phase(f"rate-{rate}", rate, options.seconds)
        if rates and options.readers > 0:
            phase("queries", rates[-1], options.query_seconds, options.readers)
        sampler.phase = "settle"
        sampler.fast = True
        if not settle(sampler, options):
            failed = f"the run didn't settle within {options.settle_limit_seconds:g} seconds"
        sampler.fast = False
        phases["settle"] = {"segment_sizes": segment_sizes(nova.data), "segment_entries": segment_entries(nova.data)}
        sampler.stop()
        sampler.phase = "restart"
        nova.stop()
        nova.start()
        phases["restart"] = {"start": nova.starts[-1]}
        print(f"restart: Nova took connections after {nova.starts[-1]:.2f} s", flush=True)
        sampler.start()
        time.sleep(options.sample_seconds * 2)
        if options.kill_seconds > 0 and rates:
            # Writes for a while, then ends Nova with SIGKILL, so that the next start replays what the logs hold:
            # the points that hadn't moved to a segment yet.
            phase("before-kill", rates[-1], options.kill_seconds)
            sampler.stop()
            sampler.phase = "kill"
            nova.stop(kill=True)
            replayed = log_bytes_on_disk(nova.data)
            nova.start()
            phases["kill"] = {"start": nova.starts[-1], "log_bytes": replayed}
            print(f"kill: Nova took connections after {nova.starts[-1]:.2f} s, with {replayed:,} bytes of logs",
                  flush=True)
            sampler.start()
            time.sleep(options.sample_seconds * 2)
    except Exception as error:  # noqa: BLE001 - the table shows what was measured until then
        failed = f"{type(error).__name__}: {error}"
    finally:
        sampler.stop()
        nova.stop()
        sampler.save()
    lines, wrong = report(options, sampler, nova, phases)
    if failed:
        lines += ["", f"**The run failed:** {failed}"]
    text = "\n".join(lines) + "\n"
    print(text)
    (work / "table.md").write_text(text)
    (work / "phases.json").write_text(json.dumps(phases, indent=2))
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a") as file:
            file.write(text)
    if options.work is None and not failed:
        shutil.rmtree(work, ignore_errors=True)
    return 2 if failed else 1 if wrong else 0


if __name__ == "__main__":
    sys.exit(main())
