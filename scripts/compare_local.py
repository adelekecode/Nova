#!/usr/bin/env python3
"""Compares builds of Nova with each other, or with Redis, on this machine, with Redis's own redis-benchmark.

Each target is either a revision of Nova, `nova:origin/dev`, the checkout as it is now, `nova:.`, or `redis`. Every
target gets the same writes: TS.ADD to 100,000 series, from 1 to 500 clients, one at a time or several in a pipeline.
The rounds alternate the order of the targets, so that a machine that gets warmer or busier doesn't favour one.

For each case and target, it prints the median of the rounds for writes per second, the server's processor time per
write, and the median time of a request. Each run starts a server with an empty folder, and stops it afterwards.

This is for tuning. A laptop settles nothing about speed against other databases: benchmarks/comparison does that, on
Linux. On macOS, a sync takes about 5 ms, so compare with `--durability safe` only to see what the disk costs.

Redis needs its time series. A Redis built without them, such as Homebrew's, can load them with `--redis-module`.
"""

import argparse
import csv
import fcntl
import io
import json
import os
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

# What a loss of power may take: Nova's durability, and Redis's way to sync its log.
DURABILITY = {
    "fast": {"nova": "unsafe", "redis": "everysec", "loses": "1 second"},
    "safe": {"nova": "group", "redis": "always", "loses": "nothing"},
}
WRITE = ["TS.ADD", "bench:__rand_int__", "*", "42.5", "ON_DUPLICATE", "LAST"]


class Failure(Exception):
    """Something that keeps the comparison from finishing."""


def run(command, **options):
    print("+", " ".join(str(part) for part in command), file=sys.stderr, flush=True)
    return subprocess.run([str(part) for part in command], check=True, **options)


def free_port():
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def answers(port):
    """Whether a server answers PING at the port."""
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=1) as connection:
            # In the format of Redis, which Nova answers in the same way.
            connection.sendall(b"*1\r\n$4\r\nPING\r\n")
            return connection.recv(64).startswith(b"+PONG")
    except OSError:
        return False


def processor_seconds(pid):
    """The processor time of a process so far, from `ps`, which works on macOS and Linux alike."""
    text = subprocess.run(["ps", "-o", "time=", "-p", str(pid)], capture_output=True, text=True).stdout.strip()
    if not text:
        raise Failure(f"process {pid} is gone")
    days, _, clock = text.rpartition("-")
    seconds = 0.0
    for part in clock.split(":"):
        seconds = seconds * 60 + float(part)
    return seconds + int(days or 0) * 86400


def build_nova(root, work, revision):
    """Builds nova-server for a revision, or for the checkout as it is with `.`, and returns its path."""
    if revision == ".":
        folder, label = root, "checkout"
    else:
        commit = run(["git", "-C", root, "rev-parse", revision], stdout=subprocess.PIPE, text=True).stdout.strip()
        label = commit[:12]
        folder = work / label
        if not folder.exists():
            run(["git", "-C", root, "worktree", "add", "--detach", folder, commit])
    # Never one target folder for two revisions: Cargo could reuse what the other one built.
    environment = dict(os.environ, CARGO_TARGET_DIR=str(work / f"target-{label}"))
    run(["cargo", "build", "--release", "--locked", "-p", "nova-server"], cwd=folder, env=environment)
    return work / f"target-{label}" / "release" / "nova-server", label


class Server:
    """One server with an empty folder, started for one run."""

    def __init__(self, target, options, folder):
        self.port = free_port()
        self.folder = folder
        modes = DURABILITY[options.durability]
        if target["kind"] == "nova":
            command = [target["program"], "--no-banner", "--data-dir", folder, "--durability", modes["nova"]]
            environment = dict(
                os.environ,
                NOVA_LISTEN=f"127.0.0.1:{self.port}",
                NOVA_ALLOW_WITHOUT_PASSWORD="true",
                NOVA_MAX_NEW_SERIES_PER_SECOND="0",
            )
        else:
            command = [options.redis_server, "--port", self.port, "--bind", "127.0.0.1", "--dir", folder]
            command += ["--save", "", "--appendonly", "yes", "--appendfsync", modes["redis"]]
            if options.redis_module:
                command += ["--loadmodule", options.redis_module]
            environment = dict(os.environ)
        self.log = open(folder.parent / f"{folder.name}.log", "w")
        self.process = subprocess.Popen([str(part) for part in command], env=environment, stdout=self.log, stderr=self.log)
        deadline = time.monotonic() + 30
        while not answers(self.port):
            if self.process.poll() is not None or time.monotonic() > deadline:
                self.stop()
                raise Failure(f"{target['name']} didn't start; see {self.log.name}")
            time.sleep(0.05)

    def stop(self):
        if self.process.poll() is None:
            self.process.send_signal(signal.SIGTERM)
            try:
                self.process.wait(timeout=60)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()
        self.log.close()
        shutil.rmtree(self.folder, ignore_errors=True)


def measure(server, clients, batch, options):
    """Sends TS.ADD until a run fills most of the time, and returns its rate, latency, and processor time."""
    # With more threads than clients, or a last pipeline that isn't full, redis-benchmark stops with "All clients
    # disconnected". So each thread has a client, and every count is whole pipelines of every client.
    command = ["redis-benchmark", "-h", "127.0.0.1", "-p", server.port, "-c", clients, "-P", batch]
    command += ["--threads", min(options.client_threads, clients), "-r", 100_000, "--csv"]
    whole = clients * batch

    def send(count):
        start = time.monotonic()
        done = subprocess.run([str(part) for part in (*command, "-n", count, *WRITE)], capture_output=True, text=True)
        seconds = time.monotonic() - start
        lines = done.stdout.splitlines()
        header = next((number for number, line in enumerate(lines) if line.startswith('"test"')), None)
        # It also prints errors, and then goes on.
        if done.returncode or header is None or len(lines) < header + 2 or "rror" in done.stdout + done.stderr:
            raise Failure(f"redis-benchmark failed with status {done.returncode}:\n{done.stdout}{done.stderr}")
        row = next(csv.DictReader(io.StringIO("\n".join(lines[header : header + 2]))))
        # redis-benchmark's own rate is off by up to 250 ms of time: with threads, it only sees the end of a run on a
        # tick of 250 ms, so a run of 640,000 writes was always 2.504 s for both databases. The time is taken here.
        return row | {"rps": count / seconds}

    # The first runs create the series and find how many writes fill the time. A short run looks slower than it is.
    count = 20 * whole
    for _ in range(6):
        rate = float(send(count)["rps"])
        wanted = -(-int(rate * options.seconds) // whole) * whole
        if count >= 0.8 * wanted:
            break
        count = max(4 * count, wanted)
    before = processor_seconds(server.process.pid)
    row = send(count)
    used = processor_seconds(server.process.pid) - before
    return {"writes_per_second": float(row["rps"]), "p50_ms": float(row["p50_latency_ms"]), "us_per_write": used * 1e6 / count}


def busy_cores():
    """How many cores the processes of this machine use now, from `ps`.

    Not the load average: that takes a minute to fall, and so still counts the run before.
    """
    shares = subprocess.run(["ps", "-A", "-o", "pcpu="], capture_output=True, text=True).stdout.split()
    return sum(float(share) for share in shares) / 100


def wait_until_quiet(options):
    """Waits until other programs use few cores, and returns how many they used, which goes into the results."""
    deadline = time.monotonic() + options.wait_for_quiet
    busy = busy_cores()
    while busy > options.max_busy and time.monotonic() < deadline:
        print(f"  other programs use {busy:.1f} cores, more than {options.max_busy:g}; waiting", file=sys.stderr, flush=True)
        time.sleep(5)
        busy = busy_cores()
    return busy


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("targets", nargs="+", help="nova:<revision>, nova:. for the checkout as it is, or redis")
    parser.add_argument("--cases", default="1x1,1x16,50x1,50x100,500x100", help="clients x writes in a pipeline")
    parser.add_argument("--durability", choices=DURABILITY, default="fast", help="what a loss of power may take")
    parser.add_argument("--rounds", type=int, default=3, help="how often each target runs each case")
    parser.add_argument("--seconds", type=float, default=10, help="how long a run should take")
    parser.add_argument("--client-threads", type=int, default=2, help="threads of redis-benchmark")
    parser.add_argument("--redis-server", default="redis-server", help="the program of Redis")
    parser.add_argument("--redis-module", help="the time series of Redis, if it doesn't have them built in")
    parser.add_argument("--max-busy", type=float, default=1.5, help="waits while others use more cores than this")
    parser.add_argument("--wait-for-quiet", type=float, default=120, help="seconds to wait for that at most")
    parser.add_argument(
        "--lock",
        type=Path,
        help="a file that builds and other comparisons also lock, so that nothing else runs during one",
    )
    parser.add_argument("--work", type=Path, default=Path("target/compare-local"), help="where to build and keep results")
    options = parser.parse_args()
    for program in ("redis-benchmark", *(["redis-server"] if "redis" in options.targets else [])):
        name = options.redis_server if program == "redis-server" else program
        if not shutil.which(name):
            raise Failure(f"{name} isn't installed; on macOS: brew install redis")
    cases = [tuple(int(part) for part in case.split("x")) for case in options.cases.split(",")]
    if options.lock:
        # Kept until the end: two comparisons at once, or a build next to one, would measure each other.
        held = open(options.lock, "a")
        print(f"waiting for {options.lock}", file=sys.stderr, flush=True)
        fcntl.flock(held, fcntl.LOCK_EX)

    root = Path(run(["git", "rev-parse", "--show-toplevel"], stdout=subprocess.PIPE, text=True).stdout.strip())
    work = (root / options.work).resolve()
    work.mkdir(parents=True, exist_ok=True)
    targets = []
    for given in options.targets:
        if given == "redis":
            targets.append({"name": "redis", "kind": "redis"})
        elif given.startswith("nova:"):
            program, label = build_nova(root, work, given.removeprefix("nova:"))
            targets.append({"name": f"nova {label}", "kind": "nova", "program": program})
        else:
            parser.error(f"{given} is neither nova:<revision> nor redis")

    results = {target["name"]: {case: [] for case in cases} for target in targets}
    loads = []
    for number in range(options.rounds):
        order = targets if number % 2 == 0 else targets[::-1]
        for clients, batch in cases:
            for target in order:
                loads.append(wait_until_quiet(options))
                print(f"round {number + 1}, {target['name']}, {clients} x {batch}", file=sys.stderr, flush=True)
                server = Server(target, options, Path(tempfile.mkdtemp(prefix="run-", dir=work)))
                try:
                    results[target["name"]][(clients, batch)].append(measure(server, clients, batch, options))
                finally:
                    server.stop()

    loses = DURABILITY[options.durability]["loses"]
    print(f"\nWrites per second, median of {options.rounds} rounds (lowest-highest). A loss of power takes {loses}.")
    print(f"Other programs used {min(loads):.1f} to {max(loads):.1f} cores before the runs.\n")
    print(f"{'case':<10}{'target':<22}{'writes/s':>12}{'range':>24}{'µs per write':>15}{'p50 ms':>9}")
    for clients, batch in cases:
        first = None
        for target in targets:
            runs = results[target["name"]][(clients, batch)]
            rates = [run["writes_per_second"] for run in runs]
            rate = statistics.median(rates)
            first = first or rate
            change = "" if rate == first else f" {(rate / first - 1) * 100:+.0f}%"
            spread = f"{min(rates):,.0f}-{max(rates):,.0f}"
            processor = statistics.median(run["us_per_write"] for run in runs)
            latency = statistics.median(run["p50_ms"] for run in runs)
            print(
                f"{f'{clients} x {batch}':<10}{target['name']:<22}{rate:>12,.0f}{spread:>24}"
                f"{processor:>15.2f}{latency:>9.3f}{change}"
            )
    record = {
        "options": {key: str(value) for key, value in vars(options).items()},
        "loads": loads,
        "results": {name: {f"{c}x{b}": runs for (c, b), runs in cases_.items()} for name, cases_ in results.items()},
    }
    (work / "results.json").write_text(json.dumps(record, indent=2) + "\n")
    print(f"\nEvery run is in {work / 'results.json'}.")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (Failure, subprocess.CalledProcessError) as error:
        print(f"failed: {error}", file=sys.stderr)
        sys.exit(2)
