#!/usr/bin/env python3
"""Runs Nova in 1 GiB of memory next to a program that takes more and more of it, while clients write and query.

    sudo python3 scripts/memory_pressure.py target/release/nova-server

Nova and the other program share one control group of Linux, which has 1 GiB and no swap, as on a small machine. The
other program can't be stopped by the kernel, so if the memory runs out, the kernel stops Nova. The test fails if that
happens, if a write that Nova confirmed is missing afterwards, or if Nova confirms no write for 30 seconds.

It needs Linux with control groups version 2, root, and Python 3.11. The clients run outside of the group. With
`--trial`, it runs on any system without the group and without the other program, to try the script itself.
"""

import argparse
import contextlib
import os
import pathlib
import shlex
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

    def remove(self):
        with contextlib.suppress(OSError):
            self.path.rmdir()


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
        """Large queries and answers, one after another."""
        end = START + 10**10
        queries = [
            f"QUERY pressure.value 0 {end} AVG EVERY 60000 BY writer",
            f"QUERY pressure.value 0 {end}",
            f"RANGE {series(number % WRITERS, 0)} 0 {end}",
            "LIST SERIES pressure.new0",
        ]
        turn = 0

        def work(client):
            nonlocal turn
            query = queries[turn % len(queries)]
            turn += 1
            answer = client.send(query)
            self.count(query.split()[0].lower() + (" all points" if query.count(" ") == 3 and "QUERY" in query else ""),
                       answer[:40])

        self.run(f"read {number}", work)


def start_nova(program, data, preexec=None, arenas=None, wrap=None):
    """Starts Nova, after the command in `wrap` if given, such as a profiler that starts it."""
    environment = os.environ | {"NOVA_ALLOW_WITHOUT_PASSWORD": "true", "NOVA_MAX_NEW_SERIES_PER_SECOND": "0"}
    if arenas:
        # How many heaps glibc keeps for threads. Each keeps memory that was freed in it.
        environment["MALLOC_ARENA_MAX"] = str(arenas)
        # Trial: large blocks go to mmap and back to the kernel when freed.
        environment["MALLOC_MMAP_THRESHOLD_"] = "1048576"
    log = open(data.parent / "nova.log", "ab")
    arguments = [program, "--listen", f"{ADDRESS[0]}:{ADDRESS[1]}", "--status-listen", STATUS, "--data-dir", str(data)]
    arguments = shlex.split(wrap) + arguments if wrap else arguments
    process = subprocess.Popen(arguments, env=environment, stdout=log, stderr=log, preexec_fn=preexec)
    connect(time.monotonic() + 120).close()
    process.nova_pid = find_nova(process.pid, program) if wrap else process.pid
    return process


def find_nova(pid, program):
    """Returns the process of `program` among those that `pid` started, at any depth."""
    path = pathlib.Path(program).resolve()
    waiting = [pid]
    while waiting:
        pid = waiting.pop()
        with contextlib.suppress(OSError):
            if pathlib.Path(f"/proc/{pid}/exe").resolve() == path:
                return pid
            for task in pathlib.Path(f"/proc/{pid}/task").iterdir():
                waiting += [int(child) for child in (task / "children").read_text().split()]
    sys.exit(f"{program} didn't start")


def stop_nova(process, seconds):
    """Asks Nova to stop, and waits for it, and for what started it."""
    if process.poll() is None:
        with contextlib.suppress(ProcessLookupError):
            os.kill(process.nova_pid, signal.SIGTERM)
        process.wait(seconds)


def resident(process, field="VmRSS"):
    """Memory that a process really uses, from Linux. RssAnon is its heap and stacks, without its program file."""
    with contextlib.suppress(OSError):
        for line in pathlib.Path(f"/proc/{process.nova_pid}/status").read_text().splitlines():
            if line.startswith(f"{field}:"):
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
                answer = client.send(f"RANGE {series(writer, item)} 0 {START + 10**10}")
                if not answer.startswith("POINTS"):
                    sys.exit(f"Nova didn't answer a RANGE after the test: {answer}")
                stored = set()
                if answer.split(" ", 2)[1] != "0":
                    stored = {int(point.split()[0]) for point in answer.split(" ", 2)[2].split(";")}
                lost = [batch for batch in batches if START + batch * 1000 not in stored]
                if lost:
                    print(f"  {series(writer, item)}: {len(lost)} confirmed points are missing, first {lost[:5]}")
                missing += len(lost)
        client.close()
    finally:
        stop_nova(nova, 60)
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
    parser.add_argument("--arenas", type=int, help="the most heaps of glibc for Nova's threads, if given")
    parser.add_argument("--wrap", help="a command that starts Nova during the test, such as a profiler")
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
    nova = start_nova(program, data, group.enter if group else None, options.arenas, options.wrap)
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
    phases = [("calm", 30), ("pressure", growth + options.seconds), ("after", 30)]
    started = time.monotonic()
    killed = None
    try:
        for phase, seconds in phases:
            if phase == "pressure" and group:
                other = other_starts()
            if phase == "after" and other:
                other.kill()
                other.wait()
            end = time.monotonic() + seconds
            while time.monotonic() < end:
                time.sleep(5)
                if nova.poll() is not None:
                    killed = nova.returncode
                    break
                used = group.current() // MIB if group else "?"
                nova_mb = resident(nova)
                nova_mb = "?" if nova_mb is None else nova_mb // MIB
                heap_mb = resident(nova, "RssAnon")
                nova_mb = f"{nova_mb} MiB, heap {'?' if heap_mb is None else heap_mb // MIB}"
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
        stop_nova(nova, 120)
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
    if events.get("oom_kill", "0") != "0":
        failures.append(f"the kernel stopped {events['oom_kill']} processes for lack of memory")
    load.note_confirmed()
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
