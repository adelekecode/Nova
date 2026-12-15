#!/usr/bin/env python3
"""Runs the comparison, from the machine with the clients, and turns the results into tables.

    python3 benchmarks/comparison/run.py plan
    python3 benchmarks/comparison/run.py run --server root@10.0.0.2 --address 10.0.0.2 --repository /root/Nova \\
        --data /mnt/nvme/bench --results results/nvme
    python3 benchmarks/comparison/run.py report results/nvme

`plan` says what would run, and how long it takes. `run` starts each database on the server through SSH, always with
an empty directory, and deletes that directory afterwards. Results that exist already are skipped, so a run that was
interrupted goes on where it stopped. Use `--only nova,redis` and `--tests late,series` for parts of it.

nova-bench can't write to other databases yet (see README.md), so `run` refuses everything but Nova until it can.
Only the tests with pipelines also work with Redis, because they use Redis's own redis-benchmark for both.
"""

import argparse
import collections
import csv
import io
import json
import pathlib
import shlex
import statistics
import subprocess
import sys
import time
import tomllib

HERE = pathlib.Path(__file__).parent
DATABASES = tomllib.loads((HERE / "databases.toml").read_text())
SETUPS = ("after", "before", "default")
PROMISES = {
    "after": "Confirmed after it is on the disk",
    "before": "Confirmed before it is on the disk",
    "unknown": "Not known whether it is on the disk",
}
# Whoever teaches nova-bench another database adds it here.
SUPPORTED = {"nova"}
# They speak the protocol of Redis, and have its command TS.ADD.
LIKE_REDIS = {"nova", "redis"}
# A batch of Nova's text protocol takes up to 16 KiB. Over HTTP, requests can be larger.
LARGEST_BATCH = {"nova": 200}
SECONDS, WARMUP = 60, 10
# For starting and deleting a database.
OVERHEAD = 20

# `batch` is the number of points in a request, or of requests in a pipeline.
Test = collections.namedtuple("Test", "name clients batch options")


def tests():
    """Every combination of load. Each gets an empty database."""
    common = ["--dataset", "infrastructure"]
    for batch in (1, 100, 1000):
        for clients in (1, 8, 64, 256, 1000):
            yield Test("throughput", clients, batch, common)
    # What a user would notice: how long writes take if the server isn't at its limit.
    for rate in (1_000, 5_000, 20_000, 50_000):
        yield Test(f"rate-{rate}", 64, 1, [*common, "--rate", str(rate)])
    yield Test("late", 64, 100, [*common, "--order", "out-of-order"])
    yield Test("reads", 64, 100, [*common, "--rate", "1000", "--readers", "8"])
    # Every client has 10,000 series of its own.
    for clients in (1, 10, 100):
        yield Test(f"series-{clients * 10_000}", clients, 100, ["--dataset", "many-series"])
    # How people get the highest numbers of Redis: many commands are sent before the first answer is read.
    for commands in (1, 16, 100):
        for clients in (1, 50, 500):
            yield Test("pipeline", clients, commands, [])


def selected(options):
    """Every database, setup, and test, with the repetitions on the outside.

    This way, anything that changes over the hours affects all databases alike.
    """
    only = options.only.split(",") if options.only else list(DATABASES)
    wanted = options.tests.split(",") if options.tests else None
    if unknown := set(only) - set(DATABASES):
        sys.exit(f"unknown: {', '.join(unknown)}")
    for repetition in range(1, options.repeat + 1):
        order = only if repetition % 2 else only[::-1]
        for database in order:
            for setup in (setup for setup in SETUPS if setup in DATABASES[database]):
                for test in tests():
                    if test.name == "pipeline" and database not in LIKE_REDIS:
                        continue
                    if wanted is None or test.name.split("-")[0] in wanted:
                        yield repetition, database, setup, test


def promise(database, setup):
    """When this setup confirms a write: before or after it is on the disk."""
    return DATABASES[database][setup].get("promise", setup)


def plan(options):
    """Says what would run, without doing anything."""
    counts = collections.Counter((database, setup) for _, database, setup, _ in selected(options))
    for (database, setup), count in counts.items():
        loses = DATABASES[database][setup]["loses"]
        confirmed = promise(database, setup)
        print(f"{database:<16}{setup:<9}{count:>4} runs   confirms: {confirmed:<8} a loss of power takes: {loses}")
    total = sum(counts.values())
    print(f"{total} runs, about {total * (SECONDS + WARMUP + OVERHEAD) / 3600:.0f} hours for each disk")


def port(database):
    kind, _, where = DATABASES[database]["ready"].partition(":")
    return 5432 if kind == "exec" else int(where.split("/")[0].split(":")[0])


def measure_pipeline(options, database, test):
    """Sends TS.ADD with Redis's own tool, with as many as it takes to fill the time.

    Times come from the server, and there are 100,000 series. Two points of one series in the same millisecond become
    one in both databases, which is the same work.
    """
    # With more threads than clients, or a last pipeline that isn't full, redis-benchmark stops with "All clients
    # disconnected". So each thread has a client, and every count is whole pipelines of every client.
    threads = min(options.client_threads, test.clients)
    command = ["redis-benchmark", "-h", options.address, "-p", port(database), "-c", test.clients, "-P", test.batch]
    command += ["--threads", threads, "-r", 100_000, "--csv"]
    write = ["TS.ADD", "bench:__rand_int__", "*", "42.5", "ON_DUPLICATE", "LAST"]
    whole = test.clients * test.batch

    def send(count):
        arguments = [str(part) for part in (*command, "-n", count, *write)]
        start = time.monotonic()
        done = subprocess.run(arguments, capture_output=True, text=True, check=False)
        seconds = time.monotonic() - start
        lines = done.stdout.splitlines()
        # It also prints errors, and then goes on.
        header = next((number for number, line in enumerate(lines) if line.startswith('"test"')), None)
        if done.returncode or header is None or len(lines) < header + 2 or "rror" in done.stdout + done.stderr:
            raise RuntimeError(f"redis-benchmark failed with status {done.returncode}:\n{done.stdout}{done.stderr}")
        row = next(csv.DictReader(io.StringIO("\n".join(lines[header : header + 2]))))
        # redis-benchmark's own rate is off by up to 250 ms of time: with threads, it only sees the end of a run on a
        # tick of 250 ms, so a run of 640,000 writes was always 2.504 s for both databases. The time is taken here.
        return row | {"rps": count / seconds}

    # A short run makes it look slower than it is, above all with threads, so the count grows until a run fills most
    # of the time.
    count, sent = 20 * whole, 0
    for _ in range(5):
        row = send(count)
        sent += count
        rate = float(row["rps"])
        if count >= 0.8 * rate * options.seconds:
            break
        count = max(4 * count, -(-int(rate * options.seconds) // whole) * whole)
    result = {"clients": test.clients, "batch_size": test.batch, "points_per_second": rate}
    result |= {name: float(row[f"{name[:3]}_latency_ms"]) for name in ("p50_ms", "p99_ms")}
    return {"results": [result | {"points_total": sent}]}


def measure_load(options, database, test, path):
    """Sends what nova-bench generates."""
    load = [options.bench, "--address", f"{options.address}:{port(database)}", *test.options]
    load += ["--clients", test.clients, "--batch-sizes", test.batch]
    load += ["--seconds", options.seconds, "--warmup-seconds", options.warmup_seconds, "--json", path]
    subprocess.run([str(part) for part in load], check=True)
    measured = json.loads(path.read_text())
    # nova-bench doesn't say how many points it wrote while it warmed up.
    result = measured["results"][0]
    result["points_total"] = round(result["points_per_second"] * (options.seconds + options.warmup_seconds))
    return measured


def run(options):
    """Runs everything that has no result yet."""
    work = list(selected(options))
    if unsupported := sorted({database for _, database, _, test in work if test.name != "pipeline"} - SUPPORTED):
        only = ",".join(sorted(SUPPORTED))
        missing = ", ".join(unsupported)
        sys.exit(f"nova-bench can't write to these yet: {missing}. Use --only {only}, or --tests pipeline")
    options.results.mkdir(parents=True, exist_ok=True)

    def on_server(*arguments):
        command = ["python3", f"{options.repository}/benchmarks/comparison/servers.py", *map(str, arguments)]
        if options.server != "local":
            command = ["ssh", options.server, shlex.join(command)]
        done = subprocess.run(command, capture_output=True, text=True, check=False)
        if done.returncode:
            raise RuntimeError(f"{' '.join(command)}\n{done.stdout}{done.stderr}")
        return json.loads(done.stdout) if done.stdout.strip() else None

    failed = 0
    for repetition, database, setup, test in work:
        name = f"{database}.{setup}.{test.name}.c{test.clients}.b{test.batch}.{repetition}"
        path = options.results / f"{name}.json"
        is_pipeline = test.name == "pipeline"
        if path.exists() or not is_pipeline and test.batch > LARGEST_BATCH.get(database, test.batch):
            continue
        print(name, flush=True)
        measured = options.results / f"{name}.partial"
        try:
            limits = ("--cpus", options.cpus, "--memory-gb", options.memory_gb)
            on_server("start", database, setup, "--data", options.data, *limits)
            before = on_server("usage", database)
            if is_pipeline:
                load = measure_pipeline(options, database, test)
            else:
                load = measure_load(options, database, test, measured)
            result = {
                "database": database,
                "setup": setup,
                "test": test.name,
                "repetition": repetition,
                "image": DATABASES[database]["image"],
                "promise": promise(database, setup),
                "loses": DATABASES[database][setup]["loses"],
                "load": load,
                "usage_before": before,
                "usage": on_server("usage", database),
                "restart": on_server("restart", database),
                "restart_after_kill": on_server("restart", database, "--kill"),
            }
            # Last, so that a result is either complete or missing.
            path.write_text(json.dumps(result, indent=2) + "\n")
        except (RuntimeError, subprocess.CalledProcessError) as error:
            # A database that can't do something is a result too, and the others go on.
            failed += 1
            (options.results / f"{name}.failed").write_text(f"{error}\n")
            print(f"  failed: {error}", flush=True)
        finally:
            measured.unlink(missing_ok=True)
            try:
                on_server("stop", database, "--delete-data")
            except RuntimeError as error:
                sys.exit(f"{database} could not be stopped, so nothing else can be measured: {error}")
    if failed:
        sys.exit(f"{failed} runs failed. The .failed files say why")


def report(options):
    """Prints the median of all repetitions and their range. Each table has only databases with the same promise."""
    groups = collections.defaultdict(list)
    for path in sorted(options.results.glob("*.json")):
        result = json.loads(path.read_text())
        load = result["load"]["results"][0]
        test = (result["test"], load["batch_size"], load["clients"], result["promise"])
        groups[test, result["database"], result["setup"], result["loses"]].append((load, result))
    if not groups:
        sys.exit(f"there are no results in {options.results}")
    columns = "Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB"
    previous = None
    for (test, database, setup, loses), runs in sorted(groups.items()):
        if previous != test:
            previous = test
            name, batch, clients, promised = test
            unit = "commands in a pipeline" if name == "pipeline" else "points per request"
            print(f"\n### {name}: {clients} clients, {batch} {unit}. {PROMISES[promised]}\n")
            print(f"| Database | A loss of power takes | {columns} | Restart s | After a kill s |")
            print("| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |")

        def middle(value):
            return statistics.median(value(load, result) for load, result in runs)

        def processor(load, result):
            used = result["usage"]["processor_seconds"] - result["usage_before"]["processor_seconds"]
            return used * 1e6 / max(load["points_total"], 1)

        points = [load["points_per_second"] for load, _ in runs]
        cells = [f"{database}, {setup}", loses]
        cells.append(f"{statistics.median(points):,.0f} ({min(points):,.0f}–{max(points):,.0f})")
        cells.append(f"{middle(processor):.2f}")
        for value in ("p50_ms", "p99_ms", "p999_ms", "unsent_requests"):
            # redis-benchmark doesn't give the last two.
            known = all(value in load for load, _ in runs)
            digits = 0 if value == "unsent_requests" else 3
            cells.append(f"{middle(lambda load, _: load[value]):.{digits}f}" if known else "")
        for value in ("memory_bytes", "disk_bytes"):
            cells.append(f"{middle(lambda _, result: result['usage'][value]) / 2**20:,.0f}")
        for value in ("restart", "restart_after_kill"):
            cells.append(f"{middle(lambda _, result: result[value]['ready_seconds']):.2f}")
        print("| " + " | ".join(cells) + " |")
    if failed := sorted(path.stem for path in options.results.glob("*.failed")):
        print("\n### Failed\n")
        print("\n".join(f"- {name}" for name in failed))


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    actions = parser.add_subparsers(required=True)
    for action in (plan, run, report):
        command = actions.add_parser(action.__name__, help=action.__doc__)
        command.set_defaults(action=action)
        if action is report:
            command.add_argument("results", type=pathlib.Path)
            continue
        command.add_argument("--only", help="databases, separated by commas")
        command.add_argument("--tests", help="throughput, rate, late, reads, series, or pipeline")
        command.add_argument("--repeat", type=int, default=3)
        if action is run:
            command.add_argument("--server", required=True, help="where SSH connects to, or `local` for a short trial")
            command.add_argument("--address", required=True, help="address that the databases are measured at")
            command.add_argument("--repository", default=HERE.parent.parent, help="this repository, on the server")
            command.add_argument("--data", required=True, help="directory on the disk to measure, on the server")
            command.add_argument("--results", type=pathlib.Path, required=True)
            command.add_argument("--bench", default="nova-bench", help="the program nova-bench")
            command.add_argument("--client-threads", type=int, default=8, help="for redis-benchmark")
            command.add_argument("--cpus", default="0-7", help="cores that the database may use")
            command.add_argument("--memory-gb", type=int, default=32)
            command.add_argument("--seconds", type=int, default=SECONDS)
            command.add_argument("--warmup-seconds", type=int, default=WARMUP)
    options = parser.parse_args()
    options.action(options)


if __name__ == "__main__":
    main()
