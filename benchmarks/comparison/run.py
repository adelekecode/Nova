#!/usr/bin/env python3
"""Runs the comparison, from the machine with the clients, and turns the results into tables.

    python3 benchmarks/comparison/run.py plan
    python3 benchmarks/comparison/run.py run --server root@10.0.0.2 --address 10.0.0.2 --repository /root/Nova \\
        --data /mnt/nvme/bench --results results/nvme
    python3 benchmarks/comparison/run.py report results/nvme
    python3 benchmarks/comparison/run.py summary results/nvme > summary.json

`plan` says what would run, and how long it takes. `run` starts each database on the server through SSH, always with
an empty directory, and deletes that directory afterwards. Results that exist already are skipped, so a run that was
interrupted goes on where it stopped. Use `--only nova,redis` and `--tests late,series` for parts of it. `summary`
gives the medians of "pipeline" and "queries" as JSON, which the console's pages read.

nova-bench can't write to other databases yet (see README.md), so `run` refuses everything but Nova until it can.
Only the tests "pipeline" and "queries" also work with Redis, because they use Redis's own redis-benchmark for both.
"""

import argparse
import collections
import csv
import io
import json
import math
import pathlib
import shlex
import socket
import statistics
import subprocess
import sys
import threading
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
# They speak the protocol of Redis, and have its commands for time series.
LIKE_REDIS = {"nova", "redis"}
# Tests that send Redis's commands with redis-benchmark, and so work with every database in LIKE_REDIS.
REDIS_TESTS = {"pipeline", "queries"}
# A batch of Nova's text protocol takes up to 16 KiB. Over HTTP, requests can be larger.
LARGEST_BATCH = {"nova": 200}
SECONDS, WARMUP = 60, 10
# For starting and deleting a database.
OVERHEAD = 20

# `batch` is the number of points in a request, or of requests in a pipeline.
Test = collections.namedtuple("Test", "name clients batch options")

# The data that the test "queries" reads: 2,000 series, each with a point every 20 seconds, for a day unless
# --query-hours says otherwise. That is 8,640,000 points. Every series has the labels `region`, one of 8, `host`, one
# of 250, `core`, one of 8, and `metric`, which is `cpu` for all of them. A region has 248 or 256 series.
SERIES, REGIONS, CORES, INTERVAL = 2_000, 8, 8, 20_000
# Midnight of 16 December 2025, in milliseconds. Buckets of an hour or of the whole data start there, since both
# databases align buckets to multiples of their width.
START = 1_765_843_200_000
HOUR = 3_600_000
# One client shows how long a query takes, and 50 how many a server answers.
QUERY_CLIENTS = (1, 50)
# Points of one TS.MADD while loading, about 25 KiB. Nova takes up to 256 KiB for a command.
LOAD_BATCH = 500
# redis-benchmark puts a number of 12 digits in its place, and `-r` says how many numbers there are.
RANDOM = "__rand_int__"

# `choices` is the number of values that RANDOM takes in `command`.
Query = collections.namedtuple("Query", "name about command choices")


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
    # Six queries over the same data in every database. Each runs with 1 and with 50 clients.
    yield Test("queries", QUERY_CLIENTS[-1], 1, [])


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
                    if test.name in REDIS_TESTS and database not in LIKE_REDIS:
                        continue
                    # Reads don't depend on when writes are confirmed, so they run with one promise: the usual one.
                    if test.name == "queries" and setup != "before":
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


class ReplyError(str):
    """An error that a database answered, in place of a value."""


class Client:
    """One connection that speaks the protocol of Redis, version 2, which both databases answer in the same way."""

    def __init__(self, address, port):
        self.connection = socket.create_connection((address, port), timeout=600)
        self.reader = self.connection.makefile("rb")

    def close(self):
        self.reader.close()
        self.connection.close()

    def send(self, data):
        self.connection.sendall(data)

    def read(self):
        line = self.reader.readline()
        kind, body = line[:1], line[1:-2]
        if kind == b"+":
            return body.decode()
        if kind == b"-":
            return ReplyError(body.decode())
        if kind == b":":
            return int(body)
        if kind == b"$":
            return None if body == b"-1" else self.reader.read(int(body) + 2)[:-2].decode()
        if kind == b"*":
            return None if body == b"-1" else [self.read() for _ in range(int(body))]
        raise RuntimeError(f"unexpected answer: {line[:200]!r}")

    def ask(self, *command):
        self.send(encode(command))
        return self.read()


def encode(command):
    """A command in the protocol of Redis."""
    parts = [str(part).encode() for part in command]
    return b"".join([b"*%d\r\n" % len(parts), *(b"$%d\r\n%s\r\n" % (len(part), part) for part in parts)])


def key(series):
    return f"bench:{series:012d}"


def labels(series):
    """Each host has 8 cores, and is in one region."""
    host = series // CORES
    return {"region": f"r{host % REGIONS:012d}", "host": f"h{host:03d}", "core": series % CORES, "metric": "cpu"}


def hundredths(series, index):
    """The value of a point, in hundredths, so that both databases get the same decimal numbers.

    Each series has its own level, a rise and fall over the day, and noise.
    """
    level = 1_000 + series % 97 * 50
    day = 2 * abs(index % 4_320 - 2_160)
    noise = (series * 7_919 + index * 104_729) % 1_000
    return level + day + noise


def text(value):
    return f"{value // 100}.{value % 100:02d}"


def points_per_series(hours):
    return hours * HOUR // INTERVAL


def queries(hours):
    """The six queries, with the same arguments for every database."""
    end = START + hours * HOUR
    region = f"region=r{RANDOM}"
    yield Query("get", "Latest value of one series", ["TS.GET", f"bench:{RANDOM}"], SERIES)
    yield Query("mget", "Latest value of every series of one region", ["TS.MGET", "FILTER", region], REGIONS)
    last = ["TS.RANGE", f"bench:{RANDOM}", end - 600_000, end - 1]
    yield Query("range", "One series over the last 10 minutes, every point", last, SERIES)
    hourly = ["AGGREGATION", "avg", HOUR]
    command = ["TS.RANGE", f"bench:{RANDOM}", "-", "+", *hourly]
    yield Query("range-hourly", "One series over all its data, average of each hour", command, SERIES)
    command = ["TS.MRANGE", "-", "+", *hourly, "FILTER", region]
    yield Query("mrange-hourly", "Every series of one region, average of each hour", command, REGIONS)
    # One bucket as wide as all the data. Both databases only allow an equal condition next to others in FILTER.
    command = ["TS.MRANGE", "-", "+", "AGGREGATION", "avg", hours * HOUR, "FILTER", "metric=cpu"]
    yield Query("mrange-all", "Every series, average of all its data", command, 1)


class Reference:
    """What each query has to answer, computed here from the data that is loaded."""

    def __init__(self, hours):
        count = points_per_series(hours)
        self.hours = hours
        self.newest = START + (count - 1) * INTERVAL
        self.end = START + hours * HOUR
        per_hour = HOUR // INTERVAL
        self.series = []
        for series in range(SERIES):
            values = [hundredths(series, index) / 100 for index in range(count)]
            hourly = [math.fsum(values[start : start + per_hour]) / per_hour for start in range(0, count, per_hour)]
            self.series.append(
                {
                    "newest": [self.newest, values[-1]],
                    # The last 10 minutes.
                    "last": [[START + index * INTERVAL, values[index]] for index in range(count - 30, count)],
                    "hourly": [[START + number * HOUR, value] for number, value in enumerate(hourly)],
                    "whole": [[START, math.fsum(values) / count]],
                }
            )

    def in_region(self, number):
        return [series for series in range(SERIES) if labels(series)["region"] == f"r{number:012d}"]

    def answer(self, query, number):
        """The answer when RANDOM is `number`. Answers for many series have no labels, since none are asked for."""
        many = {"mget": "newest", "mrange-hourly": "hourly"}
        if query.name in many:
            return {key(series): [[], self.series[series][many[query.name]]] for series in self.in_region(number)}
        if query.name == "mrange-all":
            return {key(series): [[], self.series[series]["whole"]] for series in range(SERIES)}
        one = {"get": "newest", "range": "last", "range-hourly": "hourly"}
        return self.series[number][one[query.name]]


REFERENCES = {}


def difference(expected, found, where):
    """Says where an answer differs from what was expected, or returns None. Values may differ by 1e-9 of their size."""
    if isinstance(found, ReplyError):
        return f"{where}: error {found}"
    if isinstance(expected, dict):
        is_table = isinstance(found, list) and all(isinstance(row, list) and row for row in found)
        rows = {row[0]: row[1:] for row in found} if is_table else {}
        if not is_table or len(rows) != len(found):
            return f"{where}: {str(found)[:200]} instead of one row for each series"
        if missing := sorted(set(expected) - set(rows)):
            return f"{where}: {len(missing)} series are missing, such as {', '.join(missing[:3])}"
        if extra := sorted(set(rows) - set(expected)):
            return f"{where}: {len(extra)} series too many, such as {', '.join(extra[:3])}"
        problems = (difference(expected[name], rows[name], f"{where} {name}") for name in sorted(expected))
        return next((problem for problem in problems if problem), None)
    if isinstance(expected, list):
        if not isinstance(found, list) or len(found) != len(expected):
            return f"{where}: {str(found)[:200]} instead of {str(expected)[:200]}"
        pairs = enumerate(zip(expected, found))
        problems = (difference(one, other, f"{where}[{number}]") for number, (one, other) in pairs)
        return next((problem for problem in problems if problem), None)
    if isinstance(expected, float):
        try:
            if math.isclose(float(found), expected, rel_tol=1e-9):
                return None
        except (TypeError, ValueError):
            pass
        return f"{where}: {found!r} instead of {expected!r}"
    return None if found == expected else f"{where}: {found!r} instead of {expected!r}"


def check(client, query, reference):
    """Sends a query with every value of RANDOM, and compares each answer with the reference.

    Returns the number of commands, and the first difference or None.
    """
    for number in range(query.choices):
        command = [str(part).replace(RANDOM, f"{number:012d}") for part in query.command]
        found = client.ask(*command)
        if problem := difference(reference.answer(query, number), found, " ".join(command)):
            return number + 1, problem
    return query.choices, None


def load_dataset(options, database):
    """Creates every series with its labels, and sends all points with TS.MADD, oldest first.

    A thread sends while this one reads the answers, so that the database never waits for the client.
    """
    client = Client(options.address, port(database))
    count = points_per_series(options.query_hours)
    started = time.monotonic()
    try:
        creates = []
        for series in range(SERIES):
            pairs = [part for name, value in labels(series).items() for part in (name, value)]
            creates.append(encode(["TS.CREATE", key(series), "LABELS", *pairs]))
        client.send(b"".join(creates))
        for series in range(SERIES):
            if (answer := client.read()) != "OK":
                raise RuntimeError(f"TS.CREATE {key(series)} was answered with {answer}")
        keys = [encode([key(series)]).partition(b"\r\n")[2] for series in range(SERIES)]
        batches = [range(first, min(first + LOAD_BATCH, SERIES)) for first in range(0, SERIES, LOAD_BATCH)]
        failure = []

        def send():
            try:
                for index in range(count):
                    time_part = b"$13\r\n%d\r\n" % (START + index * INTERVAL)
                    commands = []
                    for batch in batches:
                        commands.append(b"*%d\r\n$7\r\nTS.MADD\r\n" % (1 + 3 * len(batch)))
                        for series in batch:
                            value = text(hundredths(series, index)).encode()
                            commands.append(b"%s%s$%d\r\n%s\r\n" % (keys[series], time_part, len(value), value))
                    client.send(b"".join(commands))
            except OSError as error:
                failure.append(error)

        sender = threading.Thread(target=send, daemon=True)
        sender.start()
        for _ in range(count * len(batches)):
            line = client.reader.readline()
            if not line.startswith(b"*"):
                raise RuntimeError(f"TS.MADD was answered with {line[:200]!r}")
            for _ in range(int(line[1:-2])):
                if not (answer := client.reader.readline()).startswith(b":"):
                    raise RuntimeError(f"TS.MADD was answered with {answer[:200]!r}")
        sender.join()
        if failure:
            raise RuntimeError(f"sending points failed: {failure[0]}")
    finally:
        client.close()
    seconds = time.monotonic() - started
    points = count * SERIES
    return {"series": SERIES, "points": points, "seconds": round(seconds, 3), "points_per_second": points / seconds}


def measure_query(options, database, query, clients, usage):
    """Sends one query with redis-benchmark, with as many as it takes to fill the time, and times the last run.

    The runs before it warm up both the database and the client. Processor time is that of the last run.
    """
    threads = min(options.client_threads, clients)
    command = ["redis-benchmark", "-h", options.address, "-p", port(database), "-c", clients, "--threads", threads]
    command += ["--csv", *(["-r", query.choices] if query.choices > 1 else [])]

    def send(count):
        arguments = [str(part) for part in (*command, "-n", count, *query.command)]
        before = usage()
        start = time.monotonic()
        done = subprocess.run(arguments, capture_output=True, text=True, check=False)
        seconds = time.monotonic() - start
        after = usage()
        lines = done.stdout.splitlines()
        header = next((number for number, line in enumerate(lines) if line.startswith('"test"')), None)
        if done.returncode or header is None or len(lines) < header + 2 or "rror" in done.stdout + done.stderr:
            raise RuntimeError(f"redis-benchmark failed with status {done.returncode}:\n{done.stdout}{done.stderr}")
        row = next(csv.DictReader(io.StringIO("\n".join(lines[header : header + 2]))))
        # The time is taken here, as in measure_pipeline.
        return row | {"rps": count / seconds}, before, after

    # Queries can take from microseconds to a second, so the first run is short, and each next one is as long as the
    # last rate says, but at least twice as long.
    count = 2 * clients
    for _ in range(8):
        row, before, after = send(count)
        rate = float(row["rps"])
        if count >= 0.8 * rate * options.seconds:
            break
        count = max(2 * count, -(-int(rate * options.seconds) // clients) * clients)
    result = {"clients": clients, "batch_size": 1, "queries_per_second": rate, "queries_total": count}
    result |= {name: float(row[f"{name[:3]}_latency_ms"]) for name in ("p50_ms", "p99_ms")}
    return {"results": [result]}, before, after


def run_queries(options, on_server, repetition, database, setup):
    """Loads the same data into one database, and times each query whose answers are the same as the reference.

    Returns the number of runs that failed.
    """
    common = f"{database}.{setup}.queries"
    plan = [(query, clients) for query in queries(options.query_hours) for clients in QUERY_CLIENTS]

    def path(query, clients):
        return options.results / f"{common}.{query.name}.c{clients}.{repetition}.json"

    if all(path(query, clients).exists() for query, clients in plan):
        return 0
    print(f"{common}.{repetition}", flush=True)
    if options.query_hours not in REFERENCES:
        REFERENCES[options.query_hours] = Reference(options.query_hours)
    reference = REFERENCES[options.query_hours]
    failed = 0
    try:
        limits = ("--cpus", options.cpus, "--memory-gb", options.memory_gb)
        on_server("start", database, setup, "--data", options.data, *limits)
        loaded = load_dataset(options, database)
        print(f"  loaded {loaded['points']:,} points in {loaded['seconds']:.0f} s", flush=True)
        settled = on_server("settle", database)
        print(f"  settled after {settled['settled_seconds']:.0f} s: {settled['metrics']}", flush=True)
        stored = on_server("usage", database)
        for query in queries(options.query_hours):
            client = Client(options.address, port(database))
            try:
                checked, problem = check(client, query, reference)
            finally:
                client.close()
            verdict = f"different: {problem}" if problem else "the same"
            print(f"  {query.name}: {checked} answers checked, {verdict}", flush=True)
            for clients in QUERY_CLIENTS:
                name = f"{common}.{query.name}.c{clients}.{repetition}"
                if path(query, clients).exists():
                    continue
                result = {
                    "database": database,
                    "setup": setup,
                    "test": "queries",
                    "query": query.name,
                    "about": query.about,
                    "command": [str(part) for part in query.command],
                    "random_values": query.choices,
                    "repetition": repetition,
                    "image": DATABASES[database]["image"],
                    "promise": promise(database, setup),
                    "loses": DATABASES[database][setup]["loses"],
                    "dataset": {
                        "series": SERIES,
                        "regions": REGIONS,
                        "interval_ms": INTERVAL,
                        "start_ms": START,
                        "hours": options.query_hours,
                    },
                    "loaded": loaded,
                    "settled": settled,
                    "usage_loaded": stored,
                    "answers": {"checked": checked, "same": problem is None, "difference": problem},
                    "load": None,
                }
                # A query that answers otherwise isn't timed: its time would be compared with that of other work.
                if problem is None:
                    try:
                        def usage():
                            return on_server("usage", database)

                        measured, before, after = measure_query(options, database, query, clients, usage)
                    except (RuntimeError, subprocess.CalledProcessError) as error:
                        failed += 1
                        (options.results / f"{name}.failed").write_text(f"{error}\n")
                        print(f"  {name} failed: {error}", flush=True)
                        continue
                    result |= {"load": measured, "usage_before": before, "usage": after}
                path(query, clients).write_text(json.dumps(result, indent=2) + "\n")
    except (RuntimeError, OSError, subprocess.CalledProcessError) as error:
        failed += 1
        (options.results / f"{common}.{repetition}.failed").write_text(f"{error}\n")
        print(f"  failed: {error}", flush=True)
    finally:
        try:
            on_server("stop", database, "--delete-data")
        except RuntimeError as error:
            sys.exit(f"{database} could not be stopped, so nothing else can be measured: {error}")
    return failed


def run(options):
    """Runs everything that has no result yet."""
    work = list(selected(options))
    if unsupported := sorted({database for _, database, _, test in work if test.name not in REDIS_TESTS} - SUPPORTED):
        only = ",".join(sorted(SUPPORTED))
        missing = ", ".join(unsupported)
        sys.exit(f"nova-bench can't write to these yet: {missing}. Use --only {only}, or --tests pipeline,queries")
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
        if test.name == "queries":
            failed += run_queries(options, on_server, repetition, database, setup)
            continue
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


def report_queries(results):
    """Prints a table for loading the data, and one for each query, with the medians of all repetitions.

    A query whose answers differed in any database gets no times, only the difference.
    """
    print("\n## queries\n")
    dataset = results[0]["dataset"]
    points = results[0]["loaded"]["points"]
    print(
        f"{dataset['series']:,} series, each with a point every {dataset['interval_ms'] / 1000:g} s for "
        f"{dataset['hours']} hours: {points:,} points, the same in every database, loaded with TS.MADD. The answers "
        "are compared with what the data gives, computed by the script, to 1e-9 of each value.\n"
    )
    loading = {}
    for result in results:
        loading[result["database"], result["setup"], result["repetition"]] = result
    print("| Database | Points/s while loading | Settled after s | Memory MiB | Disk MiB | Its own metrics |")
    print("| --- | ---: | ---: | ---: | ---: | --- |")
    for (database, setup, repetition), result in sorted(loading.items()):
        shown = ", ".join(f"{name} {value:,.0f}" for name, value in result["settled"]["metrics"].items())
        cells = [f"{database}, {setup}, run {repetition}", f"{result['loaded']['points_per_second']:,.0f}"]
        cells.append(f"{result['settled']['settled_seconds']:.1f}")
        for value in ("memory_bytes", "disk_bytes"):
            cells.append(f"{(result['usage_loaded'][value] or 0) / 2**20:,.0f}")
        print("| " + " | ".join(cells + [shown]) + " |")

    order = [query.name for query in queries(dataset["hours"])]
    groups = collections.defaultdict(lambda: collections.defaultdict(list))
    for result in results:
        query = (order.index(result["query"]), result["query"], result["promise"])
        groups[query][result["database"], result["setup"], result["loses"]].append(result)
    for (_, name, promised), rows in sorted(groups.items()):
        first = next(iter(rows.values()))[0]
        print(f"\n### {name}: {first['about']}. {PROMISES[promised]}\n")
        random = f", with {first['random_values']} values in place of {RANDOM}" if first["random_values"] > 1 else ""
        print(f"`{' '.join(first['command'])}`{random}.\n")
        different = [(row, result) for row, runs in rows.items() for result in runs if not result["answers"]["same"]]
        if different:
            print("**Not comparable, so no times:**\n")
            for (database, setup, _), result in different:
                print(f"- {database}, {setup}: {result['answers']['difference']}")
            continue
        columns = "p50 ms, 1 client | p99 ms, 1 client | Queries/s, 50 clients (range)"
        columns += " | CPU µs per query, 1 / 50 clients | Queries timed, 1 / 50 clients"
        print(f"| Database | A loss of power takes | {columns} |")
        print("| --- | --- | ---: | ---: | ---: | ---: | ---: |")
        for (database, setup, loses), runs in sorted(rows.items()):
            timed = collections.defaultdict(list)
            for result in runs:
                if result["load"]:
                    timed[result["load"]["results"][0]["clients"]].append(result)

            def middle(clients, value):
                values = [value(result["load"]["results"][0], result) for result in timed[clients]]
                return statistics.median(values) if values else None

            def processor(load, result):
                used = result["usage"]["processor_seconds"] - result["usage_before"]["processor_seconds"]
                return used * 1e6 / max(load["queries_total"], 1)

            def shown(value, digits):
                return "" if value is None else f"{value:,.{digits}f}"

            few, many = QUERY_CLIENTS[0], QUERY_CLIENTS[-1]
            cells = [f"{database}, {setup}", loses]
            for value in ("p50_ms", "p99_ms"):
                cells.append(shown(middle(few, lambda load, _: load[value]), 3))
            rates = [result["load"]["results"][0]["queries_per_second"] for result in timed[many]]
            spread = f" ({min(rates):,.0f}–{max(rates):,.0f})" if len(rates) > 1 else ""
            cells.append(shown(middle(many, lambda load, _: load["queries_per_second"]), 0) + spread)
            cells.append(f"{shown(middle(few, processor), 1)} / {shown(middle(many, processor), 1)}")
            counts = [shown(middle(clients, lambda load, _: load["queries_total"]), 0) for clients in (few, many)]
            cells.append(" / ".join(counts))
            print("| " + " | ".join(cells) + " |")


def report(options):
    """Prints the median of all repetitions and their range. Each table has only databases with the same promise."""
    groups = collections.defaultdict(list)
    query_results = []
    for path in sorted(options.results.glob("*.json")):
        result = json.loads(path.read_text())
        if "test" not in result:
            continue
        if result["test"] == "queries":
            query_results.append(result)
            continue
        load = result["load"]["results"][0]
        test = (result["test"], load["batch_size"], load["clients"], result["promise"])
        groups[test, result["database"], result["setup"], result["loses"]].append((load, result))
    if not groups and not query_results:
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
    if query_results:
        report_queries(query_results)
    if failed := sorted(path.stem for path in options.results.glob("*.failed")):
        print("\n### Failed\n")
        print("\n".join(f"- {name}" for name in failed))


def spread(values):
    """The median of the rounds, with the lowest and the highest."""
    values = list(values)
    return {"median": statistics.median(values), "min": min(values), "max": max(values), "runs": len(values)}


def summary(options):
    """Prints the medians of the tests "pipeline" and "queries" as JSON, for pages that show them."""
    writes = collections.defaultdict(list)
    reads = collections.defaultdict(list)
    for path in sorted(options.results.glob("*.json")):
        result = json.loads(path.read_text())
        # Results have a test. A summary that was saved next to them has none.
        if result.get("test") == "pipeline":
            load = result["load"]["results"][0]
            writes[result["setup"], load["clients"], load["batch_size"], result["database"]].append((load, result))
        elif result.get("test") == "queries" and result["load"]:
            reads[result["query"], result["load"]["results"][0]["clients"], result["database"]].append(result)
    if not writes and not reads:
        sys.exit(f"there are no results of pipeline or queries in {options.results}")

    def used(result, total):
        return (result["usage"]["processor_seconds"] - result["usage_before"]["processor_seconds"]) * 1e6 / max(total, 1)

    found = {"writes": collections.defaultdict(list), "loaded": {}, "queries": []}
    cases = sorted({key[:3] for key in writes}, key=lambda key: (key[0], key[2], key[1]))
    for setup, clients, batch in cases:
        case = {"clients": clients, "batch": batch}
        for database in sorted({key[3] for key in writes}):
            runs = writes.get((setup, clients, batch, database), [])
            if not runs:
                continue
            case[database] = {
                "points_per_second": spread(load["points_per_second"] for load, _ in runs),
                "cpu_us_per_point": spread(used(result, load["points_total"]) for load, result in runs),
                "p50_ms": spread(load["p50_ms"] for load, _ in runs),
                "p99_ms": spread(load["p99_ms"] for load, _ in runs),
                "memory_bytes": spread(result["usage"]["memory_bytes"] for _, result in runs),
                "disk_bytes": spread(result["usage"]["disk_bytes"] or 0 for _, result in runs),
            }
        found["writes"][setup].append(case)
    loaded = collections.defaultdict(dict)
    for (_, _, database), runs in reads.items():
        for result in runs:
            loaded[database][result["repetition"]] = result
    for database, rounds in sorted(loaded.items()):
        rounds = list(rounds.values())
        found["loaded"][database] = {
            "points": rounds[0]["loaded"]["points"],
            "points_per_second": spread(result["loaded"]["points_per_second"] for result in rounds),
            "memory_bytes": spread(result["usage_loaded"]["memory_bytes"] for result in rounds),
            "disk_bytes": spread(result["usage_loaded"]["disk_bytes"] or 0 for result in rounds),
            "answers_checked": all(result["answers"]["same"] for result in rounds),
        }
    hours = next(iter(reads.values()))[0]["dataset"]["hours"] if reads else 24
    for query in queries(hours):
        entry = {"name": query.name, "about": query.about, "command": [str(part) for part in query.command]}
        for database in sorted(loaded):
            one = reads.get((query.name, QUERY_CLIENTS[0], database), [])
            many = reads.get((query.name, QUERY_CLIENTS[-1], database), [])
            if not one or not many:
                continue

            def load(result):
                return result["load"]["results"][0]

            entry[database] = {
                "p50_ms": spread(load(result)["p50_ms"] for result in one),
                "p99_ms": spread(load(result)["p99_ms"] for result in one),
                "queries_per_second": spread(load(result)["queries_per_second"] for result in many),
                "cpu_us_per_query": spread(used(result, load(result)["queries_total"]) for result in many),
            }
        found["queries"].append(entry)
    print(json.dumps(found, indent=2))


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    actions = parser.add_subparsers(required=True)
    for action in (plan, run, report, summary):
        command = actions.add_parser(action.__name__, help=action.__doc__)
        command.set_defaults(action=action)
        if action in (report, summary):
            command.add_argument("results", type=pathlib.Path)
            continue
        command.add_argument("--only", help="databases, separated by commas")
        command.add_argument("--tests", help="throughput, rate, late, reads, series, pipeline, or queries")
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
            hours = [hours for hours in range(1, 25) if 24 % hours == 0]
            command.add_argument("--query-hours", type=int, default=24, choices=hours, help="of data for queries")
    options = parser.parse_args()
    options.action(options)


if __name__ == "__main__":
    main()
