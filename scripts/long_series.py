#!/usr/bin/env python3
"""Fills Nova with the longest series that clients can write, and compares what it counts with what its process takes.

    python3 scripts/long_series.py target/release/nova-server

RFC 0016 has a table of how many series of 12,288 bytes fit. For each kind in it, this starts a server with an empty
directory and creates such series until one is refused, and does the same with ordinary series to compare. It fails if
the refusal isn't SERIES_MEMORY_LIMIT, if a series that exists takes no more points then, or if the process ever took
more than 1.3 times `max_memory_bytes`.

"counted" is `nova_memory_bytes`, which Nova compares with that limit. "taken" is the memory of the process: its physical
footprint on macOS, which `/usr/bin/time -l` shows too, and the resident memory on Linux. Both are also given for each
series, without what the empty server had. "in use" is what jemalloc counts in blocks that Nova has, on Linux only. It
should not be above "counted" once the points are on the disk.

Values that arrive in order leave the trees of the index emptier than others. `--order` chooses: `rising`, `random`, or
`both`, one after the other. It runs on macOS and Linux with Python 3.10, and leaves nothing running.
"""

import argparse
import ctypes
import os
import pathlib
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request
import zlib

SERIES_BYTES = 12_288
START = 1_700_000_000_000
# Requests that are sent before their answers are read.
AT_ONCE = 16
MIB = 1 << 20


def shared(_, number):
    """All but one of 40 labels are the same in every series."""
    labels = [("id", f"{number:08}")] + [(f"l{index:02}", "v") for index in range(39)]
    return fill(labels, len(labels) - 1)


def one_long_value(_, number):
    return fill([("host", "a"), ("path", f"{number:08}")], 1)


def many_values(_, number):
    """Every series has its own value of each label."""
    return fill([(f"{index:03}", f"{number:08}".ljust(42, "v")) for index in range(256)], 0)


def ordinary(place, number):
    """5 labels of 12 to 36 bytes, as servers have them, of which one is different in every series."""
    host = f"web-{number % 1_000:04}.lagos.example"
    pod = f"checkout-7f9c6d5b8-{number:08}-x2k4q"
    labels = f'host="{host}",instance="{host}:9100",namespace="payments-eu-west",pod="{pod}",service="checkout-api"'
    return f"ordinary{place // 50_000}{{{labels}}}"


# Each takes the place of a series, and the number that its values have.
KINDS = {
    "most of it shared": shared,
    "one long value": one_long_value,
    "256 values": many_values,
    "5 ordinary labels": ordinary,
}


def shuffled(number):
    """Another number below 100,000,000 for each, in no order, and always the same."""
    left, right = divmod(number, 10_000)
    for turn in range(4):
        left, right = right, (left + zlib.crc32(f"{turn} {right}".encode())) % 10_000
    return left * 10_000 + right


ORDERS = {"rising": lambda number: number, "random": shuffled}


def fill(labels, at):
    """Makes one value as long as it has to be, and returns the series as a command has it."""
    used = len("long") + sum(len(name) + len(value) + 2 for name, value in labels)
    name, value = labels[at]
    assert used <= SERIES_BYTES, used
    labels[at] = (name, value + "x" * (SERIES_BYTES - used))
    return "long{" + ",".join(f'"{name}"="{value}"' for name, value in labels) + "}"


def process_memory(pid):
    """Returns the bytes that a process takes now, and the most that it ever took."""
    if sys.platform == "darwin":
        # `struct rusage_info_v4` of `sys/resource.h`: 16 bytes, and then numbers of 8 bytes.
        info = (ctypes.c_uint64 * 64)()
        if ctypes.CDLL(None).proc_pid_rusage(pid, 4, info):
            sys.exit("macOS doesn't tell the memory of the process")
        footprint, highest = info[2 + 7], info[2 + 28]
        return footprint, highest
    fields = dict(line.split(":", 1) for line in pathlib.Path(f"/proc/{pid}/status").read_text().splitlines())
    return tuple(int(fields[name].split()[0]) * 1024 for name in ("VmRSS", "VmHWM"))


class Server:
    """A server with an empty directory. It ends with the `with`."""

    def __init__(self, program, folder, limit):
        ports = []
        for _ in range(2):
            with socket.create_server(("127.0.0.1", 0)) as free:
                ports.append(free.getsockname()[1])
        self.address, self.status = ("127.0.0.1", ports[0]), f"127.0.0.1:{ports[1]}"
        environment = {name: value for name, value in os.environ.items() if not name.startswith("NOVA_")}
        # Only the memory should limit the series, and not that many have a value of their own for the same label.
        environment |= {"NOVA_MAX_MEMORY_BYTES": str(limit), "NOVA_MAX_VALUES_PER_LABEL": "1000000"}
        command = [program, "--listen", f"127.0.0.1:{ports[0]}", "--status-listen", self.status]
        self.log = folder / "nova.log"
        with self.log.open("wb") as log:
            self.process = subprocess.Popen(
                [*command, "--data-dir", folder / "data"], env=environment, stdout=log, stderr=log
            )

    def __enter__(self):
        for _ in range(600):
            if self.process.poll() is not None:
                break
            try:
                self.socket = socket.create_connection(self.address, timeout=60)
                self.answers = self.socket.makefile("rb")
                return self
            except OSError:
                time.sleep(0.05)
        self.__exit__()
        sys.exit(f"Nova didn't start:\n{self.log.read_text()[-4000:]}")

    def __exit__(self, *_):
        self.process.terminate()
        try:
            self.process.wait(30)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait()

    def ask(self, commands):
        self.socket.sendall("".join(f"{command}\n" for command in commands).encode())
        return [self.answers.readline().decode().rstrip("\n") for _ in commands]

    def memory(self):
        """What Nova counts, what its process takes, and what jemalloc has in use, or 0 without jemalloc."""
        with urllib.request.urlopen(f"http://{self.status}/metrics", timeout=30) as response:
            lines = [line for line in response.read().decode().splitlines() if not line.startswith("#")]
        metrics = {name: float(value) for name, value in (line.rsplit(" ", 1) for line in lines)}
        if "nova_memory_bytes" not in metrics:
            sys.exit("Nova has no metric nova_memory_bytes")
        taken = process_memory(self.process.pid)[0]
        return metrics["nova_memory_bytes"], taken, metrics.get("nova_allocator_allocated_bytes", 0)


def measure(program, kind, order, limit, settle):
    """Fills one server. Returns what is wrong."""
    wrong = []

    def series_of(place):
        return KINDS[kind](place, ORDERS[order](place))

    folder = tempfile.TemporaryDirectory(prefix="nova-long-")
    with folder, Server(program, pathlib.Path(folder.name), limit) as server:
        time.sleep(1)
        empty = server.memory()
        created, refused = 0, None
        while refused is None:
            numbers = range(created, created + AT_ONCE)
            for answer in server.ask([f"WRITE {series_of(number)} {START} 1" for number in numbers]):
                if answer == "OK" and refused is None:
                    created += 1
                elif answer != "OK":
                    refused = refused or answer
        if "SERIES_MEMORY_LIMIT" not in refused:
            wrong.append(f"{kind}, {order}: series {created + 1} was refused with {refused[:200]}")
        print(f"\n{kind}, {order}: {created:,} series, then {refused[:60]}...")
        print(f"{'':>17} {'counted':>8} {'taken':>8} {'in use':>8}  "
              f"{'each: counted':>13} {'taken':>8} {'in use':>8} {'in use/counted':>15}")

        def show(moment):
            now = server.memory()
            each = [(value - before) / created for value, before in zip(now, empty)]
            has_blocks = now[2] > 0
            whole = " ".join(f"{value / MIB:>4,.0f} MiB" for value in now[:2 + has_blocks])
            blocks = f"{each[2]:>8,.0f} {each[2] / each[0]:>15.3f}" if has_blocks else ""
            print(f"{moment:>17} {whole:<26}  {each[0]:>13,.0f} {each[1]:>8,.0f} {blocks}", flush=True)

        print(f"{'empty':>17} " + " ".join(f"{value / MIB:>4,.0f} MiB" for value in empty[:2 + (empty[2] > 0)]))
        show("full")
        for answer in server.ask([f"WRITE {series_of(number)} {START + 1_000} 2" for number in (0, created - 1)]):
            if answer != "OK":
                wrong.append(f"{kind}, {order}: a point of a series that exists was refused with {answer[:200]}")
        # The points move to disk meanwhile, and the server then has the index of their segment as well.
        time.sleep(settle)
        show(f"{settle} seconds later")
        highest = process_memory(server.process.pid)[1]
        print(f"{'most ever':>17} {'':>8} {highest / MIB:>4,.0f} MiB, {highest / limit:.2f} times the limit")
        if highest > 1.3 * limit:
            wrong.append(f"{kind}, {order}: the process took {highest / limit:.2f} times max_memory_bytes")
    return wrong


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("program", type=pathlib.Path, help="the nova-server to measure")
    parser.add_argument("--memory-mib", type=int, default=256, help="max_memory_bytes, in MiB")
    parser.add_argument("--order", choices=[*ORDERS, "both"], default="rising", help="the order of the values")
    parser.add_argument("--settle", type=int, default=15, help="seconds until the second look")
    options = parser.parse_args()
    program = options.program.resolve()
    print(f"max_memory_bytes is {options.memory_mib} MiB")
    orders = ORDERS if options.order == "both" else [options.order]
    limit = options.memory_mib * MIB
    runs = [(kind, order) for kind in KINDS for order in orders]
    wrong = [line for run in runs for line in measure(program, *run, limit, options.settle)]
    if wrong:
        sys.exit("\n" + "\n".join(wrong))


if __name__ == "__main__":
    main()
