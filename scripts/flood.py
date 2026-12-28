#!/usr/bin/env python3
"""Runs the label flood of nova-bench against the release server, and tables what it did to other clients and memory.

    cargo build --release --locked -p nova-server -p nova-bench
    python3 scripts/flood.py target/release --work /var/tmp/flood

For each of `--rounds` rounds and each way of flooding (none, keep, stop, churn), it starts `nova-server` on an empty
database with `max_memory_bytes` set to `--memory-mib`, and lets `nova-bench --address` measure 4 clients that write
batches of 10 points and one that reads, while another client creates new series as fast as it can, 50 in each request,
in the middle third. `keep` goes on after it is refused, `stop` stops at the first refusal, and `churn` deletes older
series so that only the newest 1,000 stay. A fresh server for each keeps one way from filling memory for the next.

The server is the release build, with jemalloc on Linux, as published. Its memory is sampled every quarter of a second:
resident memory and its highest from `/proc`, and `nova_memory_bytes`, `nova_allocator_resident_bytes` and
`nova_series` from `/metrics`.

With `--probe`, one more client writes a point every 5 ms on a fixed schedule, and the series are sampled every 50 ms,
so that the table can say when the longest waits came and how many series there were then. It is off by default, so
that the published measurement stays as it was.

It writes `table.md`, and the JSON of every run of nova-bench, into `--work`. The table gives the median of the rounds,
with the lowest and highest, for the other clients' writes and reads before, during and after the flood, and for the
flood itself and memory.
"""

import argparse
import contextlib
import json
import os
import pathlib
import platform
import socket
import statistics
import subprocess
import sys
import threading
import time
import urllib.request

ADDRESS = "127.0.0.1:7479"
STATUS = "127.0.0.1:7478"
MODES = ["none", "keep", "stop", "churn"]
MIB = 1 << 20


def metrics():
    found = {}
    with contextlib.suppress(OSError, ValueError):
        with urllib.request.urlopen(f"http://{STATUS}/metrics", timeout=5) as response:
            for line in response.read().decode().splitlines():
                name, _, number = line.rpartition(" ")
                if name in ("nova_memory_bytes", "nova_allocator_resident_bytes", "nova_series"):
                    found[name] = float(number)
    return found


def process_memory(pid):
    found = {}
    with contextlib.suppress(OSError):
        for line in pathlib.Path(f"/proc/{pid}/status").read_text().splitlines():
            name, _, value = line.partition(":")
            if name in ("VmRSS", "VmHWM"):
                found[name] = int(value.split()[0]) * 1024
    return found


class Sampler:
    def __init__(self, pid, interval=0.25):
        self.pid = pid
        self.interval = interval
        self.highest = {}
        self.last = {}
        # (time, series) of every sample.
        self.series = []
        self.stopping = threading.Event()
        self.thread = threading.Thread(target=self.loop, daemon=True)
        self.thread.start()

    def loop(self):
        while not self.stopping.wait(self.interval):
            found = metrics() | process_memory(self.pid)
            if "nova_series" in found:
                self.series.append((time.time(), found["nova_series"]))
            self.last = found or self.last
            for name, value in found.items():
                self.highest[name] = max(self.highest.get(name, value), value)

    def stop(self):
        self.stopping.set()
        self.thread.join()


class Probe:
    """Writes one point every 5 ms on a fixed schedule, and notes when each was due and how long it waited."""

    def __init__(self):
        self.waits = []
        self.stopping = threading.Event()
        self.thread = threading.Thread(target=self.loop, daemon=True)
        self.thread.start()

    def loop(self):
        host, port = ADDRESS.rsplit(":", 1)
        connection = socket.create_connection((host, int(port)), timeout=60)
        connection.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        answers = connection.makefile("rb")
        due = time.time()
        while not self.stopping.is_set():
            pause = due - time.time()
            if pause > 0:
                time.sleep(pause)
            connection.sendall(f'WRITE flood_probe{{probe="1"}} {int(time.time() * 1000)} 1\n'.encode())
            answers.readline()
            self.waits.append((due, time.time() - due))
            due += 0.005
        connection.close()

    def stop(self):
        self.stopping.set()
        self.thread.join()


def series_at(samples, moment):
    """The series that the samples say there were at a moment, from the nearest sample before it."""
    before = [count for when, count in samples if when <= moment]
    return before[-1] if before else None


def wait_for(address, seconds):
    host, port = address.rsplit(":", 1)
    ends = time.monotonic() + seconds
    while True:
        try:
            socket.create_connection((host, int(port)), timeout=5).close()
            return
        except OSError:
            if time.monotonic() > ends:
                raise
            time.sleep(0.1)


def run(programs, work, mode, round_number, options):
    data = work / f"data-{mode}-{round_number}"
    log = open(work / f"nova-{mode}-{round_number}.log", "wb")
    environment = os.environ | {"NOVA_ALLOW_WITHOUT_PASSWORD": "true"}
    server = subprocess.Popen(
        [programs / "nova-server", "--listen", ADDRESS, "--status-listen", STATUS, "--data-dir", str(data),
         "--max-memory-bytes", str(options.memory_mib * MIB)],
        env=environment, stdout=log, stderr=log)
    try:
        wait_for(ADDRESS, 120)
        sampler = Sampler(server.pid, 0.05 if options.probe else 0.25)
        probe = Probe() if options.probe else None
        result = work / f"bench-{mode}-{round_number}.json"
        subprocess.run(
            [programs / "nova-bench", "--address", ADDRESS, "--clients", "4", "--batch-sizes", "10", "--readers", "1",
             "--flood", mode, "--seconds", str(options.seconds), "--json", str(result)],
            check=True, stdout=sys.stdout, stderr=sys.stderr)
        sampler.stop()
        longest = []
        if probe:
            probe.stop()
            for due, waited in sorted(probe.waits, key=lambda wait: -wait[1])[:3]:
                longest.append((waited, series_at(sampler.series, due)))
        report = json.loads(result.read_text())
        return {"report": report, "highest": sampler.highest, "last": sampler.last, "longest": longest}
    finally:
        server.terminate()
        try:
            server.wait(60)
        except subprocess.TimeoutExpired:
            server.kill()
            server.wait()


def spread(values, unit=""):
    values = [value for value in values if value is not None]
    if not values:
        return "–"
    middle = statistics.median(values)
    text = f"{middle:,.2f}{unit}" if middle < 100 else f"{middle:,.0f}{unit}"
    if len(values) > 1 and min(values) != max(values):
        low, high = min(values), max(values)
        text += f" ({low:,.2f} to {high:,.2f})" if high < 100 else f" ({low:,.0f} to {high:,.0f})"
    return text


def phase_value(run_result, phase, kind, field):
    result = run_result["report"]["results"][0]
    phases = result.get("phases")
    # Without a flood there are no thirds: the whole measurement stands for each. Its writes are the result itself.
    if phases is None:
        part = result.get(kind, result if kind == "writes" else None)
    else:
        part = phases[phase].get(kind)
    return None if not part else part[field]


def table(results, options, server):
    lines = [
        f"Server: {server}. Machine: {options.machine}, {os.cpu_count()} processors, {platform.platform()}.",
        f"`max_memory_bytes` {options.memory_mib} MiB; 4 clients writing batches of 10 points, 1 reading, "
        f"{options.seconds} s each, the flood in the middle third; {options.rounds} rounds, a fresh server for each. "
        "Median of the rounds, lowest to highest in brackets. Without a flood, the whole measurement stands for each "
        "third.",
        "",
        "| | " + " | ".join(MODES) + " |",
        "| --- |" + " --- |" * len(MODES),
    ]

    def row(name, take, unit=""):
        lines.append(f"| {name} | " + " | ".join(spread([take(run) for run in results[mode]], unit) for mode in MODES)
                     + " |")

    for phase in ("before", "during", "after"):
        row(f"Writes per second, {phase}", lambda run, p=phase: phase_value(run, p, "writes", "requests_per_second"))
        row(f"p99 of writes, {phase}", lambda run, p=phase: phase_value(run, p, "writes", "p99_ms"), " ms")
        row(f"p99 of reads, {phase}", lambda run, p=phase: phase_value(run, p, "reads", "p99_ms"), " ms")

    def flood(run):
        return run["report"]["results"][0].get("flood") or {}

    row("Series the flood created", lambda run: flood(run).get("created_series"))
    row("Seconds until the first refusal", lambda run: flood(run).get("first_refusal_s"), " s")
    lines.append("| Refusals | " + " | ".join(
        ", ".join(sorted({code for run in results[mode] for code in (flood(run).get("refused") or {})})) or "–"
        for mode in MODES) + " |")
    row("Highest resident memory", lambda run: run["highest"].get("VmHWM", 0) / MIB or None, " MiB")
    row("Highest that jemalloc held", lambda run: (run["highest"].get("nova_allocator_resident_bytes") or 0) / MIB
        or None, " MiB")
    row("Highest nova_memory_bytes", lambda run: (run["highest"].get("nova_memory_bytes") or 0) / MIB or None,
        " MiB")
    row("Series at the end", lambda run: run["last"].get("nova_series"))
    if options.probe:
        lines.append("| Longest waits of the probe, with the series then | " + " | ".join(
            "<br>".join(", ".join(f"{waited * 1000:.0f} ms at {count:,.0f}" if count is not None else
                                  f"{waited * 1000:.0f} ms" for waited, count in run["longest"])
                        for run in results[mode]) for mode in MODES) + " |")
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("programs", type=pathlib.Path, help="the directory with nova-server and nova-bench")
    parser.add_argument("--memory-mib", type=int, default=512)
    parser.add_argument("--seconds", type=int, default=45)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--probe", action="store_true", help="note when the longest waits came, see above")
    parser.add_argument("--machine", default=os.environ.get("FLOOD_MACHINE", platform.node()))
    parser.add_argument("--work", type=pathlib.Path, required=True)
    options = parser.parse_args()
    programs = options.programs.resolve()
    work = options.work
    work.mkdir(parents=True, exist_ok=True)
    if any(work.iterdir()):
        sys.exit(f"{work} isn't empty.")
    results = {mode: [] for mode in MODES}
    # Rounds outside, so that a slow moment of a shared machine doesn't fall on one way only.
    for round_number in range(options.rounds):
        for mode in MODES:
            results[mode].append(run(programs, work, mode, round_number, options))
    server = results["none"][0]["report"].get("server", "?")
    text = table(results, options, server)
    (work / "table.md").write_text(text)
    print(text)


if __name__ == "__main__":
    main()
