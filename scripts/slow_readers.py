#!/usr/bin/env python3
"""Sends 1,000 queries to Nova at once from clients that read their answers slowly, and notes the memory meanwhile.

    sudo python3 scripts/slow_readers.py target/release/nova-server

Nova runs alone in a control group of Linux with 1 GiB and no swap, from which it sizes its own limits, as in a small
container. The clients run outside of it. Each has a small receive buffer, asks for one series of 20,000 points, about
400 KiB of answer, and then takes 1 KiB of it each second, so that answers pile up in Nova and in the kernel. After
`--hold-seconds` they read the rest as fast as they can.

Every quarter of a second it notes:

- what Nova counts itself: `nova_memory_bytes`, for points and series, and `nova_waiting_bytes`, for answers that wait
  for their clients;
- what the allocator holds: `nova_allocator_allocated_bytes` and `nova_allocator_resident_bytes`, with jemalloc as in
  the release build on Linux;
- the process's resident memory, and its highest, from `/proc`;
- the group's memory from `memory.stat`: `anon`, `kernel`, `sock`, which is the memory of Nova's sockets in the kernel,
  and `file`, the page cache of its files, which the kernel can always take back;
- the memory of all TCP sockets of the machine from `/proc/net/sockstat`, which also has the clients' side.

The run passes if the kernel never stopped Nova, Nova answers afterwards, and the group's highest memory apart from the
page cache, `anon + kernel + sock`, stays at or below the group's limit. The table names the kernel's part, `sock`,
apart, since Nova can't count it itself. It fails too if what it tests never came about: if fewer than nine in ten
clients waited for their answers at the same moment, or if neither Nova nor the kernel held as much as 1 MiB of them.
Loopback isn't a real network, so the table also gives the machine's `tcp_wmem`, `tcp_rmem` and `tcp_mem`.

It writes `samples.csv`, `clients.json` and `table.md` into `--work`, and exits with 0 if the run passed, 1 if it
didn't, and 2 if the run itself failed. It needs Linux with control groups version 2, root, and Python 3.11. With
`--trial`, it runs on any system without the group, to try the script itself.
"""

import argparse
import contextlib
import csv
import errno
import json
import os
import pathlib
import resource
import selectors
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from memory_pressure import Group  # noqa: E402

ADDRESS = ("127.0.0.1", 7489)
STATUS = "127.0.0.1:7488"
MIB = 1 << 20
SERIES = 100
POINTS = 20_000
# Points in each write, well below the 32 KiB that a batch may take in the log.
BATCH_POINTS = 400
START = 1_700_000_000_000
RECEIVE_BUFFER = 4096
# What the answers that wait have to reach, in Nova or in the kernel, for the run to have tested anything.
HELD_AT_LEAST = MIB
# The share of the clients that have to wait at the same moment.
WAITING_SHARE = 0.9
# Seconds after the clients asked from which those that wait count.
SETTLED = 2
METRICS = [
    "nova_memory_bytes", "nova_waiting_bytes", "nova_max_waiting_bytes", "nova_allocator_allocated_bytes",
    "nova_allocator_resident_bytes", "nova_queries_running", "nova_connections", "nova_answers_without_room_total",
    "nova_answers_refused_total", "nova_connections_refused_total", "nova_connections_evicted_total",
]
GROUP_PARTS = ["anon", "file", "kernel", "sock"]
COLUMNS = ["seconds", "phase", "resident_mib", "highest_resident_mib", "group_mib", "outside_cache_mib", "tcp_mib"]
COLUMNS += [f"{part}_mib" for part in GROUP_PARTS] + METRICS


def series(number):
    return f'slow.value{{series="{number}"}}'


class Line:
    """One connection with Nova's text protocol, for the writes and checks around the slow clients."""

    def __init__(self, deadline):
        while True:
            try:
                self.socket = socket.create_connection(ADDRESS, timeout=120)
                break
            except OSError:
                if time.monotonic() > deadline:
                    raise
                time.sleep(0.1)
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


def start_nova(program, work, preexec):
    environment = os.environ | {"NOVA_ALLOW_WITHOUT_PASSWORD": "true"}
    log = open(work / "nova.log", "ab")
    arguments = [program, "--listen", f"{ADDRESS[0]}:{ADDRESS[1]}", "--status-listen", STATUS,
                 "--data-dir", str(work / "data")]
    process = subprocess.Popen(arguments, env=environment, stdout=log, stderr=log, preexec_fn=preexec)
    Line(time.monotonic() + 120).close()
    return process


def fill():
    """Writes `POINTS` points to each of `SERIES` series, one second apart."""
    line = Line(time.monotonic() + 60)
    try:
        for number in range(SERIES):
            name = series(number)
            for first in range(0, POINTS, BATCH_POINTS):
                points = range(first, min(first + BATCH_POINTS, POINTS))
                answer = line.send("BATCH " + " ".join(f"{name} {START + 1000 * point} {point}" for point in points))
                if answer != "OK":
                    raise RuntimeError(f"a write was answered {answer}")
    finally:
        line.close()


def metrics():
    found = dict.fromkeys(METRICS)
    with contextlib.suppress(OSError, ValueError):
        with urllib.request.urlopen(f"http://{STATUS}/metrics", timeout=5) as response:
            for line in response.read().decode().splitlines():
                name, _, number = line.rpartition(" ")
                # Values with labels add up.
                name = name.partition("{")[0]
                if name in found and not line.startswith("#"):
                    found[name] = (found[name] or 0) + float(number)
    return found


def process_memory(pid):
    """Resident memory and its highest, in bytes, from Linux."""
    found = {}
    with contextlib.suppress(OSError):
        for line in pathlib.Path(f"/proc/{pid}/status").read_text().splitlines():
            name, _, value = line.partition(":")
            if name in ("VmRSS", "VmHWM"):
                found[name] = int(value.split()[0]) * 1024
    return found.get("VmRSS"), found.get("VmHWM")


def tcp_bytes():
    """The memory of all TCP sockets of the machine, from the pages that `/proc/net/sockstat` counts."""
    with contextlib.suppress(OSError, ValueError, IndexError):
        for line in pathlib.Path("/proc/net/sockstat").read_text().splitlines():
            if line.startswith("TCP:"):
                fields = line.split()
                return int(fields[fields.index("mem") + 1]) * os.sysconf("SC_PAGESIZE")
    return None


def tcp_settings():
    """The machine's buffers for TCP: `tcp_wmem` and `tcp_rmem` in bytes, `tcp_mem` in pages."""
    found = {}
    for name in ("tcp_wmem", "tcp_rmem", "tcp_mem"):
        with contextlib.suppress(OSError):
            found[name] = " ".join(pathlib.Path(f"/proc/sys/net/ipv4/{name}").read_text().split())
    return found


def group_memory(group):
    if group is None:
        return None, {}
    with contextlib.suppress(OSError, ValueError):
        current = int((group.path / "memory.current").read_text())
        stat = dict(line.split() for line in (group.path / "memory.stat").read_text().splitlines())
        return current, {part: int(stat[part]) for part in GROUP_PARTS if part in stat}
    return None, {}


def mib(value):
    return None if value is None else round(value / MIB, 2)


class Sampler:
    def __init__(self, nova, group, path):
        self.nova, self.group = nova, group
        self.phase = "fill"
        self.rows = []
        self.started = time.monotonic()
        self.stopping = threading.Event()
        self.file = open(path, "w", newline="")
        self.writer = csv.DictWriter(self.file, COLUMNS)
        self.writer.writeheader()
        self.thread = threading.Thread(target=self.loop, daemon=True)

    def sample(self):
        resident, highest = process_memory(self.nova.pid)
        current, parts = group_memory(self.group)
        outside = sum(parts.get(part, 0) for part in ("anon", "kernel", "sock")) if parts else None
        row = {
            "seconds": round(time.monotonic() - self.started, 2), "phase": self.phase,
            "resident_mib": mib(resident), "highest_resident_mib": mib(highest), "group_mib": mib(current),
            "outside_cache_mib": mib(outside), "tcp_mib": mib(tcp_bytes()),
        }
        row.update({f"{part}_mib": mib(parts.get(part)) for part in GROUP_PARTS})
        row.update(metrics())
        self.rows.append(row)
        self.writer.writerow(row)

    def loop(self):
        while not self.stopping.wait(0.25):
            self.sample()

    def start(self):
        self.thread.start()

    def stop(self):
        self.stopping.set()
        self.thread.join()
        self.sample()
        self.file.close()


class Slow:
    """Clients that each ask for one answer at once and take it slowly, all in one thread."""

    def __init__(self, count):
        self.clients = []
        for number in range(count):
            connection = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            # Before connecting, so that the window that Nova sees stays small.
            connection.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, RECEIVE_BUFFER)
            connection.settimeout(30)
            connection.connect(ADDRESS)
            connection.setblocking(False)
            self.clients.append({"socket": connection, "series": number % SERIES, "bytes": 0, "head": b"",
                                 "complete": False, "closed": False, "error": None})
        # The most clients that had asked and still waited for the rest of their answers at the same moment, counted
        # from `SETTLED` seconds after they asked, when Nova had time to answer or refuse.
        self.most_waiting = 0

    def ask(self):
        end = START + 1000 * POINTS
        for client in self.clients:
            request = f"RANGE {series(client['series'])} {START} {end}\n".encode()
            try:
                client["socket"].sendall(request)
            except OSError as error:
                client["error"] = f"send: {type(error).__name__}"
                client["closed"] = True

    def take(self, client, most):
        try:
            data = client["socket"].recv(most)
        except BlockingIOError:
            return 0
        except OSError as error:
            if error.errno not in (errno.EAGAIN, errno.EWOULDBLOCK):
                client["error"] = f"receive: {type(error).__name__}"
                client["closed"] = True
            return 0
        if not data:
            client["closed"] = True
            return 0
        if len(client["head"]) < 64:
            client["head"] += data[:64 - len(client["head"])]
        client["bytes"] += len(data)
        client["complete"] = client["complete"] or data.endswith(b"\n")
        return len(data)

    def open_clients(self):
        return [client for client in self.clients if not client["complete"] and not client["closed"]]

    def hold(self, seconds, step_bytes, interval):
        """Each client takes `step_bytes` every `interval` seconds."""
        started = time.monotonic()
        ends = started + seconds
        while time.monotonic() < ends:
            due = time.monotonic() + interval
            waiting = self.open_clients()
            if time.monotonic() - started >= SETTLED:
                self.most_waiting = max(self.most_waiting, len(waiting))
            for client in waiting:
                self.take(client, step_bytes)
            time.sleep(max(0, due - time.monotonic()))

    def drain(self, seconds):
        """All read as fast as they can, until every answer is complete or closed, or `seconds` have passed."""
        ends = time.monotonic() + seconds
        with selectors.DefaultSelector() as selector:
            for client in self.open_clients():
                selector.register(client["socket"], selectors.EVENT_READ, client)
            while selector.get_map() and time.monotonic() < ends:
                for key, _ in selector.select(timeout=1):
                    client = key.data
                    while self.take(client, 1 << 16):
                        pass
                    if client["complete"] or client["closed"]:
                        selector.unregister(key.fileobj)

    def outcomes(self):
        found = {}
        for client in self.clients:
            if client["error"]:
                kind = client["error"]
            elif client["head"].startswith(b"POINTS") and client["complete"]:
                kind = "whole answer"
            elif client["complete"]:
                kind = " ".join(client["head"].decode(errors="replace").split()[:2])
            elif client["closed"]:
                kind = "closed by Nova"
            else:
                kind = "unfinished"
            found[kind] = found.get(kind, 0) + 1
        return found

    def answer_bytes(self):
        """The bytes of the largest whole answer."""
        whole = [client["bytes"] for client in self.clients
                 if client["complete"] and client["head"].startswith(b"POINTS")]
        return max(whole, default=None)

    def close(self):
        for client in self.clients:
            with contextlib.suppress(OSError):
                client["socket"].close()


def highest(rows, column):
    values = [row[column] for row in rows if row.get(column) is not None]
    return max(values) if values else None


def at_highest(rows, column, other):
    """`other` in the sample in which `column` was highest."""
    found = [row for row in rows if row.get(column) is not None]
    return max(found, key=lambda row: row[column]).get(other) if found else None


def report(options, rows, outcomes, answer_bytes, most_waiting, events, limit, answering):
    lines = []

    def add(what, value):
        lines.append(f"| {what} | {value} |")

    def size(value):
        return "?" if value is None else f"{value:,.1f} MiB"

    def counted(value):
        return "?" if value is None else f"{value / MIB:,.1f} MiB"

    add("Clients, each with one query at once", f"{options.clients:,}")
    add("Answer of each", f"{POINTS:,} points, " + ("?" if answer_bytes is None else f"{answer_bytes / 1024:,.0f} KiB"))
    add("Most clients that waited for their answers at the same moment", f"{most_waiting:,}")
    add("Group limit", "none (--trial)" if limit is None else f"{limit / MIB:,.0f} MiB")
    add("Highest of anon + kernel + sock (the criterion)", size(highest(rows, "outside_cache_mib")))
    add("... of which sock, Nova's sockets in the kernel", size(at_highest(rows, "outside_cache_mib", "sock_mib")))
    add("Highest sock", size(highest(rows, "sock_mib")))
    add("Highest anon", size(highest(rows, "anon_mib")))
    add("Highest kernel (sock included)", size(highest(rows, "kernel_mib")))
    add("Highest page cache of its files", size(highest(rows, "file_mib")))
    add("Highest TCP memory of the machine, clients included", size(highest(rows, "tcp_mib")))
    add("Highest resident memory of Nova", size(highest(rows, "highest_resident_mib")))
    add("Highest that jemalloc held (resident)", counted(highest(rows, "nova_allocator_resident_bytes")))
    add("Highest that jemalloc gave out (allocated)", counted(highest(rows, "nova_allocator_allocated_bytes")))
    add("Highest nova_memory_bytes", counted(highest(rows, "nova_memory_bytes")))
    add("Highest nova_waiting_bytes (answers that wait)", counted(highest(rows, "nova_waiting_bytes")))
    add("nova_max_waiting_bytes", counted(highest(rows, "nova_max_waiting_bytes")))
    add("Highest queries running", highest(rows, "nova_queries_running"))
    add("Answers without room, refused (at the end)",
        f"{rows[-1].get('nova_answers_without_room_total')}, {rows[-1].get('nova_answers_refused_total')}")
    add("Connections refused, closed to make room (at the end)",
        f"{rows[-1].get('nova_connections_refused_total')}, {rows[-1].get('nova_connections_evicted_total')}")
    add("What the clients got", ", ".join(f"{count:,} {kind}" for kind, count in sorted(outcomes.items())))
    add("memory.events", ", ".join(f"{name} {value}" for name, value in events.items()) or "none (--trial)")
    add("Nova answered afterwards", "yes" if answering else "no")
    settings = tcp_settings()
    for name in ("tcp_wmem", "tcp_rmem"):
        add(f"{name} of the machine (least, default, most bytes)", settings.get(name, "?"))
    add("tcp_mem of the machine (pages: low, pressure, high)", settings.get("tcp_mem", "?"))
    add("Page size", f"{os.sysconf('SC_PAGESIZE'):,} bytes")
    return "| What | Measured |\n| --- | --- |\n" + "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("nova_server", type=pathlib.Path)
    parser.add_argument("--memory-mb", type=int, default=1024, help="the limit of Nova's group")
    parser.add_argument("--clients", type=int, default=1000)
    parser.add_argument("--hold-seconds", type=float, default=180, help="how long the clients read slowly")
    parser.add_argument("--step-bytes", type=int, default=1024, help="what each client takes each interval")
    parser.add_argument("--interval", type=float, default=1.0)
    parser.add_argument("--drain-seconds", type=float, default=180, help="the longest time for reading the rest")
    parser.add_argument("--work", type=pathlib.Path, help="an empty directory for the data, the log, and the samples")
    parser.add_argument("--trial", action="store_true", help="without the group")
    options = parser.parse_args()
    program = options.nova_server.resolve()
    if not options.trial and (sys.platform != "linux" or os.geteuid() != 0):
        sys.exit("This needs Linux and root, or --trial.")
    work = options.work or pathlib.Path(tempfile.mkdtemp(prefix="nova-slow-"))
    work.mkdir(parents=True, exist_ok=True)
    if any(work.iterdir()):
        sys.exit(f"{work} isn't empty.")
    # A file for each client, besides what Python has open.
    _, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    wanted = options.clients + 256
    if hard != resource.RLIM_INFINITY and hard < wanted:
        sys.exit(f"{options.clients} clients need {wanted} open files, and the limit is {hard}.")
    resource.setrlimit(resource.RLIMIT_NOFILE, (wanted, hard))

    limit = None if options.trial else options.memory_mb * MIB
    group = None if options.trial else Group(limit)
    nova = slow = sampler = None
    try:
        nova = start_nova(program, work, group.enter if group else None)
        sampler = Sampler(nova, group, work / "samples.csv")
        sampler.start()
        fill()
        sampler.phase = "connect"
        slow = Slow(options.clients)
        sampler.phase = "hold"
        slow.ask()
        slow.hold(options.hold_seconds, options.step_bytes, options.interval)
        sampler.phase = "drain"
        slow.drain(options.drain_seconds)
        outcomes = slow.outcomes()
        answer_bytes = slow.answer_bytes()
        most_waiting = slow.most_waiting
        slow.close()
        slow = None
        sampler.phase = "after"
        time.sleep(2)
        answering = nova.poll() is None
        with contextlib.suppress(OSError):
            line = Line(time.monotonic() + 10)
            answering = answering and line.send("PING") == "PONG"
            line.close()
        sampler.stop()
        events = group.events() if group else {}
    except Exception as error:  # noqa: BLE001
        print(f"The run failed: {error!r}", file=sys.stderr)
        return 2
    finally:
        if slow:
            slow.close()
        if sampler and not sampler.stopping.is_set():
            sampler.stop()
        if nova and nova.poll() is None:
            nova.terminate()
            try:
                nova.wait(60)
            except subprocess.TimeoutExpired:
                nova.kill()
                nova.wait()
        if group:
            group.remove()

    (work / "clients.json").write_text(json.dumps(outcomes, indent=2) + "\n")
    table = report(options, sampler.rows, outcomes, answer_bytes, most_waiting, events, limit, answering)
    (work / "table.md").write_text(table)
    print(table)
    top = highest(sampler.rows, "outside_cache_mib")
    within = limit is None or (top is not None and top * MIB <= limit)
    killed = int(events.get("oom_kill", 0)) > 0
    # A kernel that takes every answer at once, or clients that get theirs too soon, would test nothing.
    too_few = most_waiting < WAITING_SHARE * options.clients
    held = max(highest(sampler.rows, "sock_mib") or 0, (highest(sampler.rows, "nova_waiting_bytes") or 0) / MIB)
    held_nothing = held * MIB < HELD_AT_LEAST
    reasons = [
        ("the kernel stopped Nova", killed), ("Nova didn't answer", not answering),
        ("the memory went over the limit", not within),
        (f"only {most_waiting:,} clients waited at the same moment", too_few),
        ("neither Nova nor the kernel held as much as 1 MiB of answers", held_nothing),
    ]
    failed = [reason for reason, is_true in reasons if is_true]
    print("Failed: " + ", ".join(failed) + "." if failed else "Passed.")
    passed = not failed
    return 0 if passed else 1


if __name__ == "__main__":
    sys.exit(main())
