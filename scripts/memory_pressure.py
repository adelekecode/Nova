#!/usr/bin/env python3
"""Runs Nova in 1 GiB of memory next to a program that takes more and more of it, while clients write and query.

    sudo python3 scripts/memory_pressure.py target/release/nova-server

Nova and the other program share one control group of Linux, which has 1 GiB and no swap, as on a small machine. The
other program can't be stopped by the kernel, so if the memory runs out, the kernel stops Nova. The test fails if that
happens, if a write that Nova confirmed is missing afterwards, if Nova confirms no write for 30 seconds, or if a read of
the last 10 minutes isn't answered, as a dashboard asks for. Reads of all points may be refused for their size.

At the end, the group gets too little memory for Nova on purpose, so that the kernel stops it while clients write. It is
started again at once with the same data, as a service manager does, and has to answer without any repair, with every
write that it confirmed before, and confirm new ones.

It needs Linux with control groups version 2, root, and Python 3.11. The clients run outside of the group. With
`--trial`, it runs on any system without the group and without the other program, to try the script itself.
"""

import argparse
import contextlib
import os
import pathlib
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

ADDRESS = ("127.0.0.1", 7499)
STATUS = "127.0.0.1:7498"
WRITERS = 4
SERIES_PER_WRITER = 50
# Times of points start here, one second apart for each batch.
START = 1_700_000_000_000
# How many batches are read back at once after the test, fewer than the points that one answer may have.
PART = 200_000
# Reads of the last 10 minutes always have to be answered. Reads of all points may be too large while memory is short.
RECENT_SECONDS = 600
ALLOWED_FOR_ALL_POINTS = ("POINTS", "SERIES", "MEMORY_LIMIT", "RESULT_LIMIT", "SCAN_LIMIT")
MIB = 1 << 20

# The other program. It takes memory in steps, touches every page so that it really has it, and keeps it.
HOG = """
import os, sys, time
os.write(sys.stdout.fileno(), b"started\\n")
target, step, pause = (int(argument) for argument in sys.argv[1:])
held = []
while True:
    if len(held) * step < target:
        held.append(bytearray(b"\\x01") * step)
        os.write(sys.stdout.fileno(), b"%d\\n" % (len(held) * step))
    time.sleep(pause / 1000)
"""


class Group:
    """A control group with a limit for memory and no swap. Processes are put into it before they start."""

    def __init__(self, memory_bytes):
        root = pathlib.Path("/sys/fs/cgroup")
        if not (root / "cgroup.controllers").exists():
            sys.exit("This needs control groups version 2.")
        if "memory" not in (root / "cgroup.subtree_control").read_text().split():
            (root / "cgroup.subtree_control").write_text("+memory")
        self.path = root / f"nova-memory-test-{os.getpid()}"
        self.path.mkdir()
        (self.path / "memory.max").write_text(str(memory_bytes))
        (self.path / "memory.swap.max").write_text("0")

    def enter(self):
        """For preexec_fn: moves the new process into the group."""
        (self.path / "cgroup.procs").write_text(str(os.getpid()))

    def events(self):
        return dict(line.split() for line in (self.path / "memory.events").read_text().splitlines())

    def current(self):
        return int((self.path / "memory.current").read_text())

    def limit(self, memory_bytes):
        """Changes the limit. One below what the group uses makes the kernel stop a process in it."""
        (self.path / "memory.max").write_text(str(memory_bytes))

    def remove(self):
        with contextlib.suppress(OSError):
            self.path.rmdir()


def stop_by_kernel(nova, group, memory_bytes):
    """Lets the kernel stop Nova for lack of memory, or stops it the same way without a group. Returns how it ended."""
    if group:
        # In a thread, since the kernel may keep the writer of the limit waiting while it reclaims.
        threading.Thread(target=group.limit, args=(8 * MIB,), daemon=True).start()
    else:
        nova.send_signal(signal.SIGKILL)
    try:
        return nova.wait(60)
    finally:
        if group:
            group.limit(memory_bytes)


class Client:
    """One connection with Nova's text protocol. Every answer is one line."""

    def __init__(self):
        self.socket = socket.create_connection(ADDRESS, timeout=120)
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


def connect(deadline):
    while True:
        try:
            return Client()
        except OSError:
            if time.monotonic() > deadline:
                raise
            time.sleep(0.1)


def series(writer, number):
    return f'pressure.value{{writer="{writer}",series="{number}"}}'


class Load:
    """Clients that write and query until they are stopped, and what they saw."""

    def __init__(self):
        self.stop = threading.Event()
        self.lock = threading.Lock()
        # For each writer, the numbers of its batches that Nova confirmed.
        self.confirmed = {writer: [] for writer in range(WRITERS)}
        self.answers = {}
        self.last_confirmed = time.monotonic()
        self.longest_without = 0.0
        self.new_series = 0

    def count(self, kind, answer):
        code = answer.split()[1] if answer.startswith("ERR") and len(answer.split()) > 1 else answer.split(" ")[0]
        with self.lock:
            self.answers[kind, code] = self.answers.get((kind, code), 0) + 1

    def note_confirmed(self):
        now = time.monotonic()
        with self.lock:
            self.longest_without = max(self.longest_without, now - self.last_confirmed)
            self.last_confirmed = now

    def run(self, kind, work):
        """Calls `work` with a connection again and again. A lost connection is counted, and opened again."""
        client = None
        while not self.stop.is_set():
            try:
                client = client or Client()
                work(client)
            except OSError as error:
                self.count(kind, f"lost: {type(error).__name__}")
                if client:
                    client.close()
                client = None
                time.sleep(0.2)

    def writer(self, number):
        batch = 0

        def work(client):
            nonlocal batch
            time_ms = START + batch * 1000
            points = " ".join(f"{series(number, item)} {time_ms} {batch}" for item in range(SERIES_PER_WRITER))
            answer = client.send(f"BATCH {points}")
            self.count("write", answer)
            if answer == "OK":
                with self.lock:
                    self.confirmed[number].append(batch)
                self.note_confirmed()
            else:
                time.sleep(0.05)
            # A batch whose answer was lost is never sent again with the same number, since it may be there.
            batch += 1

        self.run("write", work)

    def creator(self):
        """Creates new series all the time, which takes memory that grows with them."""

        def work(client):
            first = self.new_series
            # A metric can have 100,000 series, and a label 100,000 values.
            metric = f"pressure.new{first // 50_000}"
            labels = [f'{{group="{(first + item) // 50_000}",id="{(first + item) % 50_000}"}}' for item in range(100)]
            points = " ".join(f"{metric}{label} {START} 1" for label in labels)
            answer = client.send(f"BATCH {points}")
            self.count("new series", answer)
            if answer == "OK":
                self.new_series += 100
            else:
                time.sleep(0.2)

        self.run("new series", work)

    def reader(self, number):
        """Queries one after another: mostly of the last 10 minutes, as a dashboard asks, and some of all points."""
        end = START + 10**10
        own = series(number % WRITERS, 0)

        def recent():
            """The last 10 minutes of the points of the writer this reader follows. Each batch is a second."""
            with self.lock:
                batches = self.confirmed[number % WRITERS]
                latest = batches[-1] if batches else 0
            return START + max(latest - RECENT_SECONDS, 0) * 1000, START + latest * 1000

        queries = [
            ("recent range", lambda: "RANGE {} {} {}".format(own, *recent())),
            ("recent query", lambda: "QUERY pressure.value {} {} AVG EVERY 60000 BY writer".format(*recent())),
            ("recent range", lambda: "RANGE {} {} {}".format(own, *recent())),
            ("query all points", lambda: f"QUERY pressure.value 0 {end}"),
            ("recent range", lambda: "RANGE {} {} {}".format(own, *recent())),
            ("recent query", lambda: "QUERY pressure.value {} {} AVG EVERY 60000 BY writer".format(*recent())),
            ("range", lambda: f"RANGE {own} 0 {end}"),
            ("query", lambda: f"QUERY pressure.value 0 {end} AVG EVERY 60000 BY writer"),
            ("list", lambda: "LIST SERIES pressure.new0"),
        ]
        turn = 0

        def work(client):
            nonlocal turn
            kind, query = queries[turn % len(queries)]
            turn += 1
            self.count(kind, client.send(query())[:40])

        self.run(f"read {number}", work)

    def refused_reads(self):
        """Answers to reads that people make all the time that weren't answered, and those to reads of all points that
        were refused for another reason than a limit."""
        refused = []
        for (kind, code), count in sorted(self.answers.items()):
            if kind.startswith("recent") and code not in ("POINTS", "SERIES"):
                refused.append(f"{count} {kind} answered {code}")
            elif kind in ("range", "query", "query all points") and code not in ALLOWED_FOR_ALL_POINTS:
                refused.append(f"{count} {kind} answered {code}")
        return refused


def start_nova(program, data, preexec=None):
    environment = os.environ | {"NOVA_ALLOW_WITHOUT_PASSWORD": "true", "NOVA_MAX_NEW_SERIES_PER_SECOND": "0"}
    log = open(data.parent / "nova.log", "ab")
    arguments = [program, "--listen", f"{ADDRESS[0]}:{ADDRESS[1]}", "--status-listen", STATUS, "--data-dir", str(data)]
    process = subprocess.Popen(arguments, env=environment, stdout=log, stderr=log, preexec_fn=preexec)
    connect(time.monotonic() + 120).close()
    return process


def resident(process):
    """Memory that a process really uses, from Linux."""
    with contextlib.suppress(OSError):
        for line in pathlib.Path(f"/proc/{process.pid}/status").read_text().splitlines():
            if line.startswith("VmRSS:"):
                return int(line.split()[1]) * 1024
    return None


def metrics():
    """What Nova counts as its memory, and how short memory is, as Nova sees it, or "?" for each."""
    found = {"nova_memory_bytes": "?", "nova_memory_level": "?"}
    with contextlib.suppress(OSError, ValueError):
        with urllib.request.urlopen(f"http://{STATUS}/metrics", timeout=2) as response:
            for line in response.read().decode().splitlines():
                name, _, value = line.partition(" ")
                if name in found:
                    found[name] = int(float(value))
    counted = found["nova_memory_bytes"]
    return ("?" if counted == "?" else counted // MIB), found["nova_memory_level"]


def check(program, data, load):
    """Starts Nova again and looks for every confirmed point. Returns how many are missing."""
    nova = start_nova(program, data)
    missing = 0
    try:
        client = connect(time.monotonic() + 60)
        for writer, batches in load.confirmed.items():
            for item in range(SERIES_PER_WRITER):
                # In parts, since a fast machine writes more points than one answer may have.
                stored = set()
                for first in range(0, max(batches, default=0) + 1, PART):
                    start, end = START + first * 1000, START + (first + PART) * 1000 - 1
                    answer = client.send(f"RANGE {series(writer, item)} {start} {end}")
                    if not answer.startswith("POINTS"):
                        sys.exit(f"Nova didn't answer a RANGE after the test: {answer}")
                    if answer.split(" ", 2)[1] != "0":
                        stored |= {int(point.split()[0]) for point in answer.split(" ", 2)[2].split(";")}
                lost = [batch for batch in batches if START + batch * 1000 not in stored]
                if lost:
                    print(f"  {series(writer, item)}: {len(lost)} confirmed points are missing, first {lost[:5]}")
                missing += len(lost)
        client.close()
    finally:
        nova.send_signal(signal.SIGTERM)
        nova.wait(60)
    return missing


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("nova_server", type=pathlib.Path)
    parser.add_argument("--memory-mb", type=int, default=1024, help="for Nova and the other program together")
    parser.add_argument("--other-mb", type=int, default=700, help="the most that the other program takes")
    parser.add_argument("--step-mb", type=int, default=16, help="what the other program takes each time")
    parser.add_argument("--seconds", type=int, default=180, help="how long the other program keeps all of it")
    parser.add_argument("--readers", type=int, default=4)
    parser.add_argument("--max-stall", type=float, default=30, help="the longest time without a confirmed write")
    parser.add_argument("--work", type=pathlib.Path, help="an empty directory for the data and the log")
    parser.add_argument("--trial", action="store_true", help="without the group and the other program")
    options = parser.parse_args()
    program = options.nova_server.resolve()
    if not options.trial and (sys.platform != "linux" or os.geteuid() != 0):
        sys.exit("This needs Linux and root, or --trial.")

    group = None if options.trial else Group(options.memory_mb * MIB)
    work = options.work or pathlib.Path(tempfile.mkdtemp(prefix="nova-memory-"))
    work.mkdir(parents=True, exist_ok=True)
    if any(work.iterdir()):
        sys.exit(f"{work} isn't empty.")
    data = work / "data"
    load = Load()
    nova = start_nova(program, data, group.enter if group else None)
    other = None
    threads = [threading.Thread(target=load.writer, args=(number,)) for number in range(WRITERS)]
    threads += [threading.Thread(target=load.reader, args=(number,)) for number in range(options.readers)]
    threads.append(threading.Thread(target=load.creator))
    for thread in threads:
        thread.start()

    def other_starts():
        def enter():
            group.enter()
            # The kernel picks another process when memory runs out.
            pathlib.Path("/proc/self/oom_score_adj").write_text("-1000")

        arguments = [sys.executable, "-c", HOG, str(options.other_mb * MIB), str(options.step_mb * MIB), "1000"]
        return subprocess.Popen(arguments, stdout=subprocess.PIPE, preexec_fn=enter)

    # Calm, the other program grows and keeps what it has, then it ends, and calm again.
    growth = options.other_mb // options.step_mb
    phases = [("calm", 30), ("pressure", growth + options.seconds), ("after", 30), ("stopped", 30)]
    started = time.monotonic()
    killed = None
    # How the kernel's stop ended Nova, how long it took to answer again, and what it had confirmed until then.
    stopped = None
    oom_before = 0
    no_start = None
    try:
        for phase, seconds in phases:
            if phase == "pressure" and group:
                other = other_starts()
            if phase == "after" and other:
                other.kill()
                other.wait()
            if phase == "stopped":
                oom_before = int(group.events().get("oom_kill", "0")) if group else 0
                ended = stop_by_kernel(nova, group, options.memory_mb * MIB)
                confirmed = sum(len(batches) for batches in load.confirmed.values())
                begun = time.monotonic()
                try:
                    nova = start_nova(program, data, group.enter if group else None)
                except OSError as error:
                    no_start = error
                    break
                stopped = (ended, time.monotonic() - begun, confirmed)
                print(f"The kernel stopped Nova ({ended}), and it answered again after {stopped[1]:.1f} s", flush=True)
            end = time.monotonic() + seconds
            while time.monotonic() < end:
                time.sleep(5)
                if nova.poll() is not None:
                    killed = nova.returncode
                    break
                used = group.current() // MIB if group else "?"
                nova_mb = resident(nova)
                nova_mb = "?" if nova_mb is None else nova_mb // MIB
                confirmed = sum(len(batches) for batches in load.confirmed.values())
                counted, level = metrics()
                print(f"{time.monotonic() - started:5.0f} s {phase:<9} group {used} MiB, Nova {nova_mb} MiB "
                      f"(counts {counted} MiB, level {level}), {confirmed} batches confirmed, "
                      f"{load.new_series} new series", flush=True)
            if killed is not None:
                break
    finally:
        load.stop.set()
        if other and other.poll() is None:
            other.kill()
            other.wait()
        for thread in threads:
            thread.join(150)
        if nova.poll() is None:
            nova.send_signal(signal.SIGTERM)
            nova.wait(120)
        events = group.events() if group else {}
        if group:
            group.remove()

    print("\nAnswers:")
    for (kind, code), count in sorted(load.answers.items()):
        print(f"  {kind:<22}{code:<42}{count:>9}")
    print(f"Memory events of the group: {events}")
    failures = []
    if killed is not None:
        failures.append(f"Nova ended with {killed} while the other program held its memory")
    # Before the stop on purpose, if there was one.
    unplanned = oom_before if stopped or no_start else int(events.get("oom_kill", "0"))
    if unplanned:
        failures.append(f"the kernel stopped {unplanned} processes for lack of memory")
    if no_start:
        failures.append(f"Nova didn't answer again after the kernel stopped it: {no_start}")
    if stopped and stopped[0] != -signal.SIGKILL:
        failures.append(f"Nova ended with {stopped[0]} when the kernel stopped it")
    if stopped and sum(len(batches) for batches in load.confirmed.values()) <= stopped[2]:
        failures.append("Nova confirmed no write after it was started again")
    load.note_confirmed()
    refused = load.refused_reads()
    if refused:
        failures.append("reads weren't answered: " + ", ".join(refused))
    if load.longest_without > options.max_stall:
        failures.append(f"Nova confirmed no write for {load.longest_without:.0f} seconds")
    missing = check(program, data, load)
    if missing:
        failures.append(f"{missing} confirmed points are missing")
    print(f"\nData: {data}")
    if failures:
        sys.exit("FAILED: " + "; ".join(failures))
    print("Passed")


if __name__ == "__main__":
    main()
