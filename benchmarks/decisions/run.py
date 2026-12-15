#!/usr/bin/env python3
"""Measures, on the Linux server, every change that waits for a measurement before it ships, and writes one table.

    python3 benchmarks/decisions/run.py --data /mnt/nvme/decisions --results results/decisions
    python3 benchmarks/decisions/run.py --data /mnt/nvme/decisions --results results/decisions --dry-run
    python3 benchmarks/decisions/run.py --results results/decisions --report

It builds `nova-server` from each commit, and `nova-bench` once from this checkout, which is the client for all of
them. Each round starts every version once with an empty directory in `--data`, in turns: A then B, and B then A in
the next round. Results that exist already are kept, so a run that was interrupted goes on where it stopped. The table
is `summary.md` in `--results`. README.md says what each measurement is and where its threshold comes from.
"""

import argparse
import collections
import datetime
import json
import math
import os
import pathlib
import platform
import re
import resource
import shlex
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import time
import urllib.request

HERE = pathlib.Path(__file__).resolve().parent
REPOSITORY = HERE.parent.parent
# The first commit of dev whose nova-bench sends TS.RANGE and TS.MRANGE (PR 79).
CLIENT_NEEDS = "fb0e64d51b867ebaf27e860224bd9e9c4bb49e4a"
PORT, TLS_PORT, STATUS_PORT = 17422, 17425, 17423
# For one query loop of the rollups.
QUERY_SERIES, QUERY_POINTS, QUERY_STEP_MS, QUERY_START = 200, 5_000, 10_000, 1_700_000_000_000

# A version of Nova: the commit it is built from, and how it runs.
Version = collections.namedtuple("Version", "name commit pull environment encrypted", defaults=({}, False))
# A number that a run produces. `better` is "lower" or "higher".
Metric = collections.namedtuple("Metric", "key label unit better")
# What the candidate has to show against the baseline, for one metric.
#   gain:     at least `value` better, in the metric's unit
#   spread:   not worse than the baseline's run-to-run spread (its highest round minus its lowest)
#   beyond:   better by more than the baseline's run-to-run spread
#   percent:  not worse by more than `value` percent
#   info:     shown, decides nothing
Rule = collections.namedtuple("Rule", "metric kind value source", defaults=(None, "proposed"))
Comparison = collections.namedtuple("Comparison", "baseline candidate rules")
Item = collections.namedtuple("Item", "key title question versions runs comparisons")


def metrics(*rows):
    return {key: Metric(key, label, unit, better) for key, label, unit, better in rows}


METRICS = metrics(
    ("ts_range_cpu", "TS.RANGE of 10,000 points, server processor time", "µs", "lower"),
    ("ts_mrange_cpu", "TS.MRANGE of 10 × 1,000 points, server processor time", "µs", "lower"),
    ("ts_range_p99", "TS.RANGE, p99", "ms", "lower"),
    ("one_cpu", "1 client, server processor time per write", "µs", "lower"),
    ("one_p50", "1 client, p50", "ms", "lower"),
    ("one_p99", "1 client, p99", "ms", "lower"),
    ("one_direct", "1 client, writes without the writer", "%", "higher"),
    ("sixteen_p99", "16 clients, p99", "ms", "lower"),
    ("sixteen_p999", "16 clients, p999", "ms", "lower"),
    ("sixteen_rate", "16 clients, writes per second", "/s", "higher"),
    ("sixteen_direct", "16 clients, writes without the writer", "%", "higher"),
    ("others_p99", "15 clients next to 1, p99 of the 15", "ms", "lower"),
    ("lone_p99", "1 client next to 15, its p99", "ms", "lower"),
    ("query_each_cpu", "AVG EVERY 10 minutes of each series, server processor time", "µs", "lower"),
    ("query_by_cpu", "MAX EVERY 10 minutes BY region, server processor time", "µs", "lower"),
    ("query_each_p99", "AVG EVERY 10 minutes of each series, p99", "ms", "lower"),
    ("w16_points", "16 clients, points per second", "/s", "higher"),
    ("w16_read_p99", "16 clients, reads next to them, p99", "ms", "lower"),
    ("w64_points", "64 clients, points per second", "/s", "higher"),
    ("w64_read_p99", "64 clients, reads next to them, p99", "ms", "lower"),
    ("w64_peak_mib", "64 clients, peak memory of the server", "MiB", "lower"),
    ("batch_points", "16 clients writing 100 points at once, points per second", "/s", "higher"),
    ("latest_p50", "LAST 1 of one series, p50", "ms", "lower"),
    ("latest_p99", "LAST 1 of one series, p99", "ms", "lower"),
    ("range_cpu", "RANGE of 10,000 points, server processor time", "µs", "lower"),
    ("connects", "New connections per second, each with a whole handshake", "/s", "higher"),
    ("connection_kib", "Memory for each of 1,000 open connections", "KiB", "lower"),
)


def items():
    """Every open question. The commits are those that were reviewed. `--commit` replaces one."""
    two_heaps = {}
    mmap = {"MALLOC_MMAP_THRESHOLD_": "1048576"}
    # glibc's own default for 64-bit programs. Nova keeps a value that is set already.
    glibc = {"MALLOC_ARENA_MAX": str(8 * (os.cpu_count() or 1))}
    return [
        Item(
            "answer-strings",
            "Long answers without a string for each point (PR 75)",
            "Does TS.RANGE and TS.MRANGE of many points cost the server less?",
            [
                Version("before", "922c15dcd6a77a840c37f3bfab18a150c52861a9", None),
                Version("after", "f0f2472c8a69f5705ac5e58ab079387afd105f52", 75),
            ],
            ["ts-range", "ts-mrange"],
            [
                Comparison(
                    "before",
                    "after",
                    [
                        Rule("ts_range_cpu", "beyond"),
                        Rule("ts_mrange_cpu", "beyond"),
                        Rule("ts_range_p99", "spread"),
                    ],
                )
            ],
        ),
        Item(
            "single-write",
            "A lone write without the writer thread (PR 88)",
            "Does a write that arrives alone cost less, without slowing down many clients?",
            [
                Version("before", "8b4385668df948db5a9659cedce3b1fd3c355025", 85),
                Version("after", "bfbfdb1b2d8aa81943eb3d8e3805fa235befae82", 88),
            ],
            ["write-1", "write-16", "write-15-and-1"],
            [
                Comparison(
                    "before",
                    "after",
                    [
                        Rule("one_cpu", "gain", 2.0, "agreed"),
                        Rule("sixteen_p99", "spread", None, "agreed"),
                        Rule("others_p99", "spread"),
                        Rule("one_p50", "info"),
                        Rule("one_p99", "info"),
                        Rule("sixteen_p999", "info"),
                        Rule("sixteen_rate", "info"),
                        Rule("lone_p99", "info"),
                        Rule("one_direct", "info"),
                        Rule("sixteen_direct", "info"),
                    ],
                )
            ],
        ),
        Item(
            "rollups",
            "Rollups, with all functions in one pass (PR 73)",
            "Are ordinary queries slower with the code of the rollups? They were 10% slower on 14 December.",
            [
                Version("before", "aa1d4a358a44ec51266c1eeea2de0861ec52c990", 62),
                Version("after", "122a3d153a1ed41984dad18fd6f43d96d4261698", 73),
            ],
            ["queries"],
            [
                Comparison(
                    "before",
                    "after",
                    [
                        Rule("query_each_cpu", "percent", 5.0),
                        Rule("query_by_cpu", "percent", 5.0),
                        Rule("query_each_p99", "info"),
                    ],
                )
            ],
        ),
        Item(
            "heaps",
            "Large blocks through mmap, and two heaps (PR 63's trial, PR 51)",
            "Does MALLOC_MMAP_THRESHOLD_=1048576 cost writes, as the trial suggested (about 12%)? "
            "And are two heaps as fast as glibc's own number?",
            [
                Version("two-heaps", "HEAD", None, two_heaps),
                Version("mmap", "HEAD", None, {**two_heaps, **mmap}),
                Version("glibc", "HEAD", None, glibc),
            ],
            ["writes-and-reads-16", "writes-and-reads-64"],
            [
                Comparison(
                    "two-heaps",
                    "mmap",
                    [
                        Rule("w16_points", "spread"),
                        Rule("w64_points", "spread"),
                        Rule("w16_read_p99", "spread"),
                        Rule("w64_read_p99", "spread"),
                        Rule("w64_peak_mib", "info"),
                    ],
                ),
                Comparison(
                    "glibc",
                    "two-heaps",
                    [
                        Rule("w16_points", "spread"),
                        Rule("w64_points", "spread"),
                        Rule("w16_read_p99", "spread"),
                        Rule("w64_read_p99", "spread"),
                        Rule("w64_peak_mib", "info"),
                    ],
                ),
            ],
        ),
        Item(
            "encryption",
            "Encrypted connections (PR 53, RFC 0010)",
            "What does encryption cost Nova itself? One build, plain on one address and encrypted on another.",
            [
                Version("plain", "HEAD", None),
                Version("encrypted", "HEAD", None, {}, True),
            ],
            ["batches", "latest", "range", "connect", "connections"],
            [
                Comparison(
                    "plain",
                    "encrypted",
                    [
                        Rule("batch_points", "percent", 10.0),
                        Rule("latest_p99", "percent", 10.0),
                        Rule("range_cpu", "percent", 15.0),
                        Rule("latest_p50", "info"),
                        Rule("connects", "info"),
                        Rule("connection_kib", "info"),
                    ],
                )
            ],
        ),
    ]


class Plan:
    """Runs commands, or with --dry-run only prints them."""

    def __init__(self, options):
        self.options = options
        self.dry = options.dry_run

    def say(self, text):
        print(text, flush=True)

    def show(self, command, environment=None, where=None):
        prefix = "".join(f"{name}={shlex.quote(value)} " for name, value in (environment or {}).items())
        place = f"(cd {shlex.quote(str(where))} && " if where else ""
        self.say(f"  $ {place}{prefix}{shlex.join(str(part) for part in command)}{')' if where else ''}")

    def run(self, command, environment=None, where=None, output=None, check=True):
        self.show(command, environment, where)
        if self.dry:
            return None
        return subprocess.run(
            [str(part) for part in command],
            cwd=where,
            env={**os.environ, **(environment or {})},
            stdout=output,
            stderr=subprocess.STDOUT if output else None,
            check=check,
            text=True,
        )


# PR 91 is measured with Criterion's read_path benchmark of nova-bench, by scripts/compare_benches.py, as its author
# asked. It needs no server, and runs after the others. Its threshold is part of these options.
AGGREGATION = "aggregation"
AGGREGATION_PULL = 91
AGGREGATION_OPTIONS = ["--filter", "query/", "--expect", "_by_|rate", "--rounds", "8", "--faster", "5", "--slower", "3"]
AGGREGATION_MINUTES = 45


def aggregation_commits(plan, replacements):
    """PR 91's commit, and the commit of dev that it has merged, unless --commit names others."""
    given = dict(replacement.split("=", 1) for replacement in replacements)
    remote = plan.options.remote
    if f"{AGGREGATION}.new" not in given or f"{AGGREGATION}.base" not in given:
        plan.run(
            [
                "git",
                "-C",
                REPOSITORY,
                "fetch",
                remote,
                f"+pull/{AGGREGATION_PULL}/head:refs/decisions/pr-{AGGREGATION_PULL}",
                "+dev:refs/decisions/dev",
            ]
        )

    def known(*arguments):
        found = subprocess.run(["git", "-C", str(REPOSITORY), *arguments], capture_output=True, text=True)
        return found.stdout.strip() if found.returncode == 0 else None

    new = given.get(f"{AGGREGATION}.new") or known("rev-parse", f"refs/decisions/pr-{AGGREGATION_PULL}")
    base = given.get(f"{AGGREGATION}.base") or (new and known("merge-base", new, "refs/decisions/dev"))
    return base or "<dev>", new or f"<PR-{AGGREGATION_PULL}>"


def not_ready(base, new):
    """Why PR 91 can't be measured yet, or None."""
    if not (REPOSITORY / "scripts" / "compare_benches.py").exists():
        return "scripts/compare_benches.py isn't in this checkout yet. It comes with read-bench-49d1524.patch on dev."
    for name, commit in (("dev", base), (f"PR {AGGREGATION_PULL}", new)):
        if not has_commit(commit):
            return f"the commit {commit} of {name} isn't in this clone"
        if not has_commit(f"{commit}:crates/bench/benches/read_path.rs"):
            missing = f"{name} at {commit[:12]} has no read_path benchmark"
            return f"{missing}: PR {AGGREGATION_PULL} has to merge a dev that has it"
    return None


def measure_aggregation(plan, base, new):
    """Runs compare_benches.py once, and keeps its table and its record in --results."""
    options = plan.options
    folder = options.results / AGGREGATION
    if (folder / "comparison.json").exists():
        plan.say(f"## {AGGREGATION}: done already")
        return
    plan.say(f"## {AGGREGATION}: PR {AGGREGATION_PULL} at {new[:12]} against dev at {base[:12]}")
    command = [
        sys.executable,
        REPOSITORY / "scripts" / "compare_benches.py",
        base,
        new,
        *AGGREGATION_OPTIONS,
        "--work",
        options.work / "compare",
    ]
    if plan.dry:
        plan.say(
            "  first check that this checkout has scripts/compare_benches.py, and both commits the read_path benchmark"
        )
        plan.show(command, where=REPOSITORY)
        return
    folder.mkdir(parents=True, exist_ok=True)
    why = not_ready(base, new)
    if why:
        (folder / "not-ready.txt").write_text(why + "\n")
        plan.say(f"  not ready, so left out: {why}")
        return
    (folder / "not-ready.txt").unlink(missing_ok=True)
    plan.show(command, where=REPOSITORY)
    done = subprocess.run([str(part) for part in command], cwd=REPOSITORY, stdout=subprocess.PIPE, text=True)
    print(done.stdout, flush=True)
    (folder / "table.txt").write_text(done.stdout)
    # 0 if it ships, 1 if not, and 2 if it failed.
    if done.returncode not in (0, 1):
        (folder / "not-ready.txt").write_text(f"compare_benches.py failed with {done.returncode}; see above\n")
        return
    shutil.copy2(options.work / "compare" / "comparison.json", folder / "comparison.json")


def report_aggregation(options):
    """The section of summary.md for PR 91, from the record of compare_benches.py."""
    folder = options.results / AGGREGATION
    if not folder.exists():
        return []
    lines = [
        f"## Faster aggregation (PR {AGGREGATION_PULL})",
        "",
        "Are aggregations by period and rates faster, without any query getting slower? Criterion's read_path "
        "benchmark, measured by scripts/compare_benches.py, alone on the machine.",
        "",
    ]
    if not (folder / "comparison.json").exists():
        why = (folder / "not-ready.txt").read_text().strip() if (folder / "not-ready.txt").exists() else "unknown"
        return lines + [f"Not measured: {why}", ""]
    record = json.loads((folder / "comparison.json").read_text())
    settings = record["arguments"]
    expected = re.compile(settings["expect"])
    faster, slower = float(settings["faster"]), float(settings["slower"])
    times = record["times_ns"]
    microseconds = Metric("", "", "µs", "lower")
    lines += [
        f"PR {AGGREGATION_PULL} at {record['commits']['new'][:12]} against dev at {record['commits']['base'][:12]}, "
        f"{settings['rounds']} rounds. Thresholds from the pull request's author.",
        "",
        "| Benchmark | dev | PR 91 | Change | Threshold | Result |",
        "| --- | --- | --- | --- | --- | --- |",
    ]
    ratios, slowest = [], None
    for name in sorted(set(times["base"]) & set(times["new"])):
        base = [value / 1000 for value in times["base"][name]]
        new = [value / 1000 for value in times["new"][name]]
        ratio = statistics.median(new) / statistics.median(base)
        if slowest is None or ratio > slowest[1]:
            slowest = (name, ratio)
        if expected.search(name):
            ratios.append(ratio)
            rule, result = f"together at least {faster:g}% faster", "see below"
        else:
            rule = f"at most {slower:g}% slower"
            result = "met" if ratio <= 1 + slower / 100 else "**not met**"
        lines.append(
            f"| {name} | {cell(base, microseconds)} | {cell(new, microseconds)} | {change(base, new)} "
            f"| {rule} | {result} |"
        )
    together = math.exp(statistics.fmean(math.log(ratio) for ratio in ratios)) if ratios else None
    if together is not None:
        met = "met" if together <= 1 - faster / 100 else "**not met**"
        lines += ["", f"The {len(ratios)} expected ones together: {(together - 1) * 100:+.1f}% ({met})."]
    if slowest:
        lines.append(f"Slowest change: {slowest[0]} {(slowest[1] - 1) * 100:+.1f}% (at most +{slower:g}% allowed).")
    lines += ["", f"All thresholds met: {'**yes**' if record['ships'] else '**no**'}.", ""]
    return lines


def git(*arguments):
    return subprocess.run(
        ["git", "-C", str(REPOSITORY), *arguments], check=True, capture_output=True, text=True
    ).stdout.strip()


def has_commit(commit):
    found = subprocess.run(
        ["git", "-C", str(REPOSITORY), "cat-file", "-e", f"{commit}^{{commit}}"], capture_output=True
    )
    return found.returncode == 0


def resolve(plan, version):
    """The full commit of a version, fetched from its pull request if this clone doesn't have it."""
    if version.commit == "HEAD":
        return git("rev-parse", "HEAD")
    if not has_commit(version.commit):
        remote = plan.options.remote
        if version.pull:
            plan.run(["git", "-C", REPOSITORY, "fetch", remote, f"pull/{version.pull}/head"], check=False)
        if not plan.dry and not has_commit(version.commit):
            plan.run(["git", "-C", REPOSITORY, "fetch", remote, version.commit])
    return version.commit


# Work trees that a dry run has shown being added.
ADDED = set()


def build(plan, commit, package):
    """Builds one program of one commit in a work tree of its own, and returns where the program is."""
    work = plan.options.work
    short = commit[:12]
    program = work / "bin" / f"{package}-{short}"
    if program.exists():
        plan.say(f"  {program} exists already")
        return program
    source = work / "source" / short
    target = work / "target" / short
    if not source.exists() and source not in ADDED:
        ADDED.add(source)
        plan.run(["git", "-C", REPOSITORY, "worktree", "add", "--detach", source, commit])
    plan.run(["cargo", "build", "--release", "--locked", "-p", package], {"CARGO_TARGET_DIR": str(target)}, source)
    if not plan.dry:
        program.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(target / "release" / package, program)
    else:
        plan.say(f"  copy {target / 'release' / package} to {program}")
    return program


# What a process has used, read from /proc so that it isn't rounded to whole seconds as `ps` does on Linux.
def cpu_seconds(pid):
    fields = pathlib.Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    return (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")


def memory_kib(pid, field):
    for line in pathlib.Path(f"/proc/{pid}/status").read_text().splitlines():
        if line.startswith(field + ":"):
            return int(line.split()[1])
    raise RuntimeError(f"{field} is missing for process {pid}")


# --dry-run shows taskset even where it is missing, such as on macOS.
SHOW_TASKSET = False


def pinned(cpus, command):
    return ["taskset", "-c", cpus, *command] if cpus and (SHOW_TASKSET or shutil.which("taskset")) else command


class Server:
    """One nova-server with an empty data directory, deleted when it stops."""

    def __init__(self, plan, program, version, label):
        self.plan = plan
        options = plan.options
        self.directory = options.data / label
        self.log = options.results / "logs" / f"{label}.log"
        self.version = version
        self.process = None
        lines = [
            f'listen = "127.0.0.1:{PORT}"',
            f'data_dir = "{self.directory / "data"}"',
            'durability = "unsafe"',
            f'status_listen = "127.0.0.1:{STATUS_PORT}"',
        ]
        if version.encrypted:
            lines += [
                f'tls_listen = "127.0.0.1:{TLS_PORT}"',
                f'tls_cert_file = "{options.work / "cert.pem"}"',
                f'tls_key_file = "{options.work / "key.pem"}"',
            ]
        self.config = "\n".join(lines) + "\n"
        self.command = pinned(options.server_cpus, [program, "--config", self.directory / "nova.toml"])

    def __enter__(self):
        plan = self.plan
        plan.say(f"  start the server, with {self.directory / 'nova.toml'}:")
        for line in self.config.splitlines():
            plan.say(f"      {line}")
        plan.show(self.command, self.version.environment)
        if plan.dry:
            return self
        if self.directory.exists():
            shutil.rmtree(self.directory)
        self.directory.mkdir(parents=True)
        (self.directory / "nova.toml").write_text(self.config)
        self.log.parent.mkdir(parents=True, exist_ok=True)
        for port in (PORT, STATUS_PORT, TLS_PORT):
            if is_open(port):
                raise RuntimeError(f"something listens on 127.0.0.1:{port} already")
        environment = {**os.environ, **self.version.environment}
        # Nova sets two heaps itself unless MALLOC_ARENA_MAX is set, so a setting of the shell mustn't leak in.
        if "MALLOC_ARENA_MAX" not in self.version.environment:
            environment.pop("MALLOC_ARENA_MAX", None)
        environment.pop("MALLOC_MMAP_THRESHOLD_", None)
        environment.update(self.version.environment)
        with self.log.open("a") as log:
            log.write(f"\n=== {datetime.datetime.now().isoformat()} {shlex.join(map(str, self.command))}\n")
            log.flush()
            self.process = subprocess.Popen(
                [str(part) for part in self.command], env=environment, stdout=log, stderr=subprocess.STDOUT
            )
        deadline = time.monotonic() + 120
        while not is_open(PORT):
            if self.process.poll() is not None:
                raise RuntimeError(f"the server stopped at once; see {self.log}")
            if time.monotonic() > deadline:
                raise RuntimeError(f"the server didn't listen within 2 minutes; see {self.log}")
            time.sleep(0.05)
        return self

    @property
    def pid(self):
        return self.process.pid

    def cpu(self):
        return cpu_seconds(self.pid)

    def counter(self, name):
        """A counter from /metrics, with or without `_total`, or None if this version doesn't have it."""
        text = urllib.request.urlopen(f"http://127.0.0.1:{STATUS_PORT}/metrics", timeout=10).read().decode()
        for line in text.splitlines():
            for known in (name, name + "_total"):
                if line.startswith(known + " ") or line.startswith(known + "{"):
                    return float(line.rsplit(" ", 1)[1])
        return None

    def __exit__(self, *_):
        if self.plan.dry:
            self.plan.say("  stop the server, and delete its directory")
            return
        if self.process and self.process.poll() is None:
            self.process.send_signal(signal.SIGTERM)
            try:
                self.process.wait(timeout=60)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()
        shutil.rmtree(self.directory, ignore_errors=True)


def is_open(port):
    with socket.socket() as probe:
        probe.settimeout(0.2)
        return probe.connect_ex(("127.0.0.1", port)) == 0


class Bench:
    """nova-bench, the same client for every version."""

    def __init__(self, plan, program):
        self.plan = plan
        self.program = program

    def command(self, server, out, arguments):
        options = self.plan.options
        address = ["--address", f"127.0.0.1:{TLS_PORT if server.version.encrypted else PORT}"]
        if server.version.encrypted:
            address += ["--tls-ca", options.work / "cert.pem"]
        timing = ["--seconds", options.seconds, "--warmup-seconds", options.warmup_seconds]
        return pinned(options.client_cpus, [self.program, *address, *timing, "--json", out, *arguments])

    def start(self, server, out, arguments):
        command = self.command(server, out, arguments)
        self.plan.show(command)
        if self.plan.dry:
            return None
        return subprocess.Popen([str(part) for part in command], stdout=subprocess.DEVNULL)

    def measure(self, server, arguments, sample=None):
        """One run. Returns its result, with the server's processor time for each request that was measured.

        Every run writes the same timestamps from the start, so the warm-up has to be part of the run: a second run
        would only replace points. The server's processor time is read when the warm-up ends. nova-bench starts its
        warm-up once it has connected, so this counts a few milliseconds of the warm-up, the same for every version.
        `sample` is called at the same times, and its two values are in the result."""
        out = self.plan.options.work / "run.json"
        process = self.start(server, out, arguments)
        if self.plan.dry:
            return None
        time.sleep(self.plan.options.warmup_seconds)
        sampled = None if sample is None else sample()
        before = server.cpu()
        finish(process)
        used = server.cpu() - before
        result = json.loads(out.read_text())["results"][0]
        if sample is not None:
            result["sampled"] = (sampled, sample())
        result["server_cpu_us"] = used * 1e6 / max(result["writes"]["requests"], 1)
        return result

    def measure_side_by_side(self, server, first, second):
        """Two runs at once, such as 15 clients and 1 more."""
        outs = [self.plan.options.work / "first.json", self.plan.options.work / "second.json"]
        processes = [self.start(server, outs[0], first), self.start(server, outs[1], second)]
        for process in processes:
            finish(process)
        if self.plan.dry:
            return None, None
        return [json.loads(out.read_text())["results"][0] for out in outs]


def finish(process):
    if process is not None and process.wait() != 0:
        raise RuntimeError(f"nova-bench failed with {process.returncode}")


def connection(server):
    sock = socket.create_connection(("127.0.0.1", PORT), timeout=60)
    return sock, sock.makefile("rb")


def fill_for_queries(plan, server):
    """200 series of 5,000 points each, the same in every run: 1,000,000 points."""
    plan.say(f"  write {QUERY_SERIES} series × {QUERY_POINTS} points of bench.query with BATCH")
    if plan.dry:
        return
    sock, answers = connection(server)
    with sock:
        sent = 0
        for series in range(QUERY_SERIES):
            key = f'bench.query{{host="h{series:03}",region="r{series % 4}"}}'
            for first in range(0, QUERY_POINTS, 100):
                points = (
                    f"{key} {QUERY_START + index * QUERY_STEP_MS} {(series * 7 + index) % 1000 / 10}"
                    for index in range(first, min(first + 100, QUERY_POINTS))
                )
                sock.sendall(("BATCH " + " ".join(points) + "\n").encode())
                sent += 1
            while sent:
                answer = answers.readline()
                if answer.strip() != b"OK":
                    raise RuntimeError(f"a write was refused: {answer[:200]!r}")
                sent -= 1


def query_loop(plan, server, query):
    """Sends one query after another for --seconds. Returns server µs per query, and p50 and p99 in ms."""
    seconds = plan.options.seconds
    plan.say(f"  for {plan.options.warmup_seconds} s and then {seconds} s, one at a time: {query}")
    if plan.dry:
        return None

    def loop(duration):
        times = []
        end = time.monotonic() + duration
        sock, answers = connection(server)
        with sock:
            while time.monotonic() < end:
                start = time.perf_counter()
                sock.sendall(query.encode() + b"\n")
                answer = answers.readline()
                times.append(time.perf_counter() - start)
                if not answer.startswith(b"SERIES "):
                    raise RuntimeError(f"the query was refused: {answer[:200]!r}")
        return times

    loop(plan.options.warmup_seconds)
    before = server.cpu()
    times = loop(seconds)
    used = server.cpu() - before
    times.sort()
    return {
        "cpu_us": used * 1e6 / len(times),
        "p50_ms": times[len(times) // 2] * 1000,
        "p99_ms": times[int(len(times) * 0.99)] * 1000,
        "queries": len(times),
    }


def run_one(plan, bench, server, run):
    """Runs one kind of load against a server that has just started, and returns the numbers it gives."""
    plan.say(f"  -- {run}")
    out = {}
    if run in ("ts-range", "ts-mrange"):
        result = bench.measure(server, ["--command", run, "--clients", "1"])
        if result:
            name = run.replace("-", "_")
            out[f"{name}_cpu"] = result["server_cpu_us"]
            out[f"{name}_p99"] = result["writes"]["p99_ms"]
    elif run in ("write-1", "write-16"):
        clients = run.split("-")[1]
        result = bench.measure(
            server,
            ["--command", "write", "--clients", clients, "--batch-sizes", "1"],
            lambda: server.counter("nova_writes_without_writer"),
        )
        if result:
            prefix = "one" if clients == "1" else "sixteen"
            out.update(
                {
                    f"{prefix}_cpu": result["server_cpu_us"],
                    f"{prefix}_p50": result["writes"]["p50_ms"],
                    f"{prefix}_p99": result["writes"]["p99_ms"],
                    f"{prefix}_p999": result["writes"]["p999_ms"],
                    f"{prefix}_rate": result["writes"]["requests_per_second"],
                }
            )
            before, after = result["sampled"]
            # Only the version with the single write has the counter.
            if before is not None and after is not None:
                out[f"{prefix}_direct"] = 100 * (after - before) / max(result["writes"]["requests"], 1)
    elif run == "write-15-and-1":
        common = ["--command", "write", "--batch-sizes", "1"]
        # The lone client writes other series than the 15, whose series are bench.000 to bench.014.
        others, lone = bench.measure_side_by_side(
            server, [*common, "--clients", "15"], [*common, "--clients", "1", "--dataset", "infrastructure"]
        )
        if others:
            out["others_p99"] = others["writes"]["p99_ms"]
            out["lone_p99"] = lone["writes"]["p99_ms"]
    elif run == "queries":
        fill_for_queries(plan, server)
        end = QUERY_START + QUERY_POINTS * QUERY_STEP_MS
        each = query_loop(plan, server, f"QUERY bench.query {QUERY_START} {end} AVG EVERY 600000")
        by = query_loop(plan, server, f"QUERY bench.query {QUERY_START} {end} MAX EVERY 600000 BY region")
        if each:
            out.update(query_each_cpu=each["cpu_us"], query_each_p99=each["p99_ms"], query_by_cpu=by["cpu_us"])
    elif run.startswith("writes-and-reads-"):
        clients = run.rsplit("-", 1)[1]
        arguments = ["--command", "write", "--dataset", "many-series", "--batch-sizes", "100"]
        result = bench.measure(server, [*arguments, "--clients", clients, "--readers", "4"])
        if result:
            name = f"w{clients}"
            out[f"{name}_points"] = result["writes"]["points_per_second"]
            out[f"{name}_read_p99"] = result["reads"]["p99_ms"]
            out[f"{name}_peak_mib"] = memory_kib(server.pid, "VmHWM") / 1024
    elif run == "batches":
        result = bench.measure(server, ["--command", "write", "--clients", "16", "--batch-sizes", "100"])
        if result:
            out["batch_points"] = result["writes"]["points_per_second"]
    elif run == "latest":
        result = bench.measure(server, ["--command", "latest", "--clients", "1"])
        if result:
            out.update(latest_p50=result["writes"]["p50_ms"], latest_p99=result["writes"]["p99_ms"])
    elif run == "range":
        result = bench.measure(server, ["--command", "range", "--clients", "1"])
        if result:
            out["range_cpu"] = result["server_cpu_us"]
    elif run == "connect":
        arguments = ["--command", "connect", "--clients", "16"]
        if server.version.encrypted:
            arguments.append("--no-resumption")
        result = bench.measure(server, arguments)
        if result:
            out["connects"] = result["writes"]["requests_per_second"]
    elif run == "connections":
        out.update(measure_connections(plan, bench, server))
    else:
        raise ValueError(run)
    return out


def measure_connections(plan, bench, server):
    """Memory of the server with 1,000 clients that each write a point a second, against none.

    Only writes can be sent at a rate, so each client also adds a series of its own."""
    idle = None if plan.dry else memory_kib(server.pid, "VmRSS")
    out = plan.options.work / "connections.json"
    arguments = ["--command", "write", "--clients", "1000", "--batch-sizes", "1", "--rate", "1000"]
    process = bench.start(server, out, arguments)
    if plan.dry:
        plan.say("  halfway through the measured part, read VmRSS of the server")
        return {}
    time.sleep(plan.options.warmup_seconds + plan.options.seconds / 2)
    busy = memory_kib(server.pid, "VmRSS")
    finish(process)
    return {"connection_kib": (busy - idle) / 1000}


def make_certificate(plan):
    work = plan.options.work
    if (work / "cert.pem").exists() and (work / "key.pem").exists():
        return
    plan.run(
        [
            "openssl",
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "30",
            "-keyout",
            work / "key.pem",
            "-out",
            work / "cert.pem",
            "-subj",
            "/CN=nova-bench",
            "-addext",
            "subjectAltName=IP:127.0.0.1",
            "-addext",
            "basicConstraints=critical,CA:FALSE",
        ],
        output=subprocess.DEVNULL,
    )


def round_order(versions, number):
    """Round 1 runs A, B, round 2 B, A, and so on. With three versions, each goes first in turn."""
    turn = (number - 1) % len(versions)
    return versions[turn:] + versions[:turn]


def measure(options):
    global SHOW_TASKSET
    SHOW_TASKSET = options.dry_run
    plan = Plan(options)
    chosen = [item for item in items() if not options.only or item.key in options.only]
    with_aggregation = not options.only or AGGREGATION in options.only
    replacements = options.commit or []
    replace(chosen, [given for given in replacements if not given.startswith(AGGREGATION + ".")])
    if not plan.dry and platform.system() != "Linux":
        sys.exit("This measures on Linux only, since it reads /proc. On other systems, use --dry-run.")
    if not plan.dry:
        options.work.mkdir(parents=True, exist_ok=True)
        options.results.mkdir(parents=True, exist_ok=True)
        # 1,000 connections need more open files than the usual 1,024 on both sides. Children inherit this.
        _, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
        resource.setrlimit(resource.RLIMIT_NOFILE, (hard, hard))

    plan.say("# Build")
    client_commit = git("rev-parse", "HEAD")
    if (
        chosen
        and not plan.dry
        and subprocess.run(
            ["git", "-C", str(REPOSITORY), "merge-base", "--is-ancestor", CLIENT_NEEDS, "HEAD"]
        ).returncode
    ):
        sys.exit(f"This checkout is older than {CLIENT_NEEDS[:7]}, whose nova-bench sends TS.RANGE. Update dev first.")
    bench = Bench(plan, build(plan, client_commit, "nova-bench")) if chosen else None
    programs, built = {}, {}
    for item in chosen:
        for index, version in enumerate(item.versions):
            commit = resolve(plan, version)
            item.versions[index] = version = version._replace(commit=commit)
            if commit not in built:
                built[commit] = build(plan, commit, "nova-server")
            programs[item.key, version.name] = built[commit]
    if any(version.encrypted for item in chosen for version in item.versions):
        make_certificate(plan)

    aggregation = aggregation_commits(plan, [given for given in replacements if given.startswith(AGGREGATION + ".")])
    if not with_aggregation:
        aggregation = None
    describe_machine(plan, client_commit, chosen, aggregation)
    runs = sum(len(item.versions) * len(item.runs) for item in chosen) * options.rounds
    each = options.warmup_seconds + options.seconds + 10
    hours = runs * each / 3600 + (AGGREGATION_MINUTES / 60 if aggregation else 0)
    plan.say(f"# Measure: {runs} runs with servers, then PR {AGGREGATION_PULL} alone: about {hours:.1f} hours")
    for number in range(1, options.rounds + 1):
        for item in chosen:
            for version in round_order(item.versions, number):
                path = options.results / item.key / version.name / f"round-{number}.json"
                if path.exists():
                    plan.say(f"## {item.key} {version.name} round {number}: done already")
                    continue
                plan.say(f"## {item.key} {version.name} round {number}, {version.commit[:12]}")
                numbers = {}
                for run in item.runs:
                    # Every kind of load gets a server of its own, so that one doesn't leave data for the next.
                    label = f"{item.key}-{version.name}-{number}-{run}"
                    with Server(plan, programs[item.key, version.name], version, label) as server:
                        numbers.update(run_one(plan, bench, server, run))
                if not plan.dry:
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.write_text(json.dumps({"commit": version.commit, "numbers": numbers}, indent=2) + "\n")
    if aggregation:
        measure_aggregation(plan, *aggregation)
    if not plan.dry:
        report(options)


def replace(chosen, replacements):
    """--commit single-write.after=SHA measures another commit, such as one after a rebase."""
    for replacement in replacements or []:
        name, commit = replacement.split("=", 1)
        key, version_name = name.split(".", 1)
        found = False
        for item in chosen:
            if item.key == key:
                for index, version in enumerate(item.versions):
                    if version.name == version_name:
                        item.versions[index] = version._replace(commit=commit)
                        found = True
        if not found:
            sys.exit(f"--commit {replacement}: there is no {name} among the chosen measurements")


def describe_machine(plan, client_commit, chosen, aggregation):
    options = plan.options
    lines = [
        f"- Date: {datetime.date.today().isoformat()}",
        f"- Client: nova-bench from {client_commit[:12]}, on cores {options.client_cpus or 'any'}",
        f"- Server: on cores {options.server_cpus or 'any'}, data in {options.data}",
        f"- Rounds: {options.rounds}, each run {options.seconds} s after {options.warmup_seconds} s to warm up",
    ]
    if not plan.dry:
        lines.append(f"- Kernel: {platform.release()}")
        model = next(
            (
                line.split(":", 1)[1].strip()
                for line in pathlib.Path("/proc/cpuinfo").read_text().splitlines()
                if line.startswith("model name")
            ),
            "unknown",
        )
        lines.append(f"- Processor: {model}, {os.cpu_count()} cores")
        mount = subprocess.run(["df", "-T", str(options.data)], capture_output=True, text=True).stdout.splitlines()
        lines.append(f"- Disk: {mount[-1] if mount else 'unknown'}")
    if aggregation:
        lines.append(f"- {AGGREGATION}: dev {aggregation[0][:12]}, PR {AGGREGATION_PULL} {aggregation[1][:12]}")
    for item in chosen:
        lines.append(
            f"- {item.key}: " + ", ".join(f"{version.name} {version.commit[:12]}" for version in item.versions)
        )
    if not plan.dry:
        (options.results / "machine.md").write_text("\n".join(lines) + "\n")
    plan.say("# Machine\n" + "\n".join(lines))


def report(options):
    """Writes summary.md from the rounds that exist, and prints it."""
    lines = ["# Measurements that decide", ""]
    machine = options.results / "machine.md"
    if machine.exists():
        lines += [machine.read_text().rstrip(), ""]
    lines += [
        "Each cell is the median of the rounds, with the lowest and the highest in brackets. The spread is the",
        "baseline's highest round minus its lowest. A threshold is *agreed* if its note says so, otherwise *proposed*.",
        "",
    ]
    for item in items():
        rounds = {
            version.name: [
                json.loads(path.read_text())["numbers"]
                for path in sorted((options.results / item.key / version.name).glob("round-*.json"))
            ]
            for version in item.versions
        }
        if not any(rounds.values()):
            continue
        lines += [f"## {item.title}", "", item.question, ""]
        for comparison in item.comparisons:
            verdicts, unfinished = [], False
            lines += [
                f"{comparison.candidate} against {comparison.baseline}:",
                "",
                f"| Measurement | {comparison.baseline} | {comparison.candidate} | Change | Threshold | Result |",
                "| --- | --- | --- | --- | --- | --- |",
            ]
            for rule in comparison.rules:
                metric = METRICS[rule.metric]
                base = [numbers[rule.metric] for numbers in rounds[comparison.baseline] if rule.metric in numbers]
                new = [numbers[rule.metric] for numbers in rounds[comparison.candidate] if rule.metric in numbers]
                result, passed = judge(rule, metric, base, new)
                if passed is not None:
                    verdicts.append(passed)
                unfinished |= rule.kind != "info" and passed is None
                lines.append(
                    f"| {metric.label} | {cell(base, metric)} | {cell(new, metric)} | {change(base, new)} "
                    f"| {threshold(rule, metric)} | {result} |"
                )
            if unfinished:
                lines += ["", "All thresholds met: not known yet, since some need at least two rounds of each."]
            elif verdicts:
                answer = "**yes**" if all(verdicts) else "**no**"
                lines += ["", f"All thresholds met: {answer} ({sum(verdicts)} of {len(verdicts)})."]
            lines.append("")
    lines += report_aggregation(options)
    text = "\n".join(lines)
    (options.results / "summary.md").write_text(text)
    print(text)


def cell(values, metric):
    if not values:
        return "–"
    digits = 0 if metric.unit in ("/s",) else 1 if metric.unit in ("µs", "%", "MiB", "KiB") else 3
    middle = statistics.median(values)
    return f"{middle:,.{digits}f} ({min(values):,.{digits}f}–{max(values):,.{digits}f}) {metric.unit}"


def change(base, new):
    if not base or not new or statistics.median(base) == 0:
        return "–"
    return f"{100 * (statistics.median(new) / statistics.median(base) - 1):+.1f}%"


def threshold(rule, metric):
    worse = "higher" if metric.better == "lower" else "lower"
    if rule.kind == "gain":
        text = f"at least {rule.value:g} {metric.unit} {metric.better}"
    elif rule.kind == "spread":
        text = f"not {worse} by more than the spread"
    elif rule.kind == "beyond":
        text = f"{metric.better} by more than the spread"
    elif rule.kind == "percent":
        text = f"at most {rule.value:g}% {worse}"
    else:
        text = ""
    return f"{text} ({rule.source})" if text else "shown only"


def judge(rule, metric, base, new):
    """Whether the candidate meets the threshold: ("met", True), ("**not met**", False), or (text, None) if unknown."""
    if rule.kind == "info":
        return "", None
    if len(base) < 2 or len(new) < 2:
        return "too few rounds", None
    sign = 1 if metric.better == "higher" else -1
    # How much better the candidate is, in the metric's unit. Negative is worse.
    gain = sign * (statistics.median(new) - statistics.median(base))
    spread = max(base) - min(base)
    if rule.kind == "gain":
        passed = gain >= rule.value
    elif rule.kind == "spread":
        passed = gain >= -spread
    elif rule.kind == "beyond":
        passed = gain > spread
    else:
        passed = gain >= -abs(statistics.median(base)) * rule.value / 100
    return ("met" if passed else "**not met**"), passed


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    cores = os.cpu_count() or 2
    half = max(cores // 2, 1)
    parser.add_argument("--data", type=pathlib.Path, help="an empty directory on the disk to measure")
    parser.add_argument("--results", type=pathlib.Path, required=True)
    parser.add_argument(
        "--work",
        type=pathlib.Path,
        default=REPOSITORY / "target" / "decisions",
        help="for the builds and their work trees",
    )
    parser.add_argument(
        "--only",
        type=lambda text: set(text.split(",")),
        help="answer-strings, single-write, rollups, heaps, encryption, or aggregation, separated by commas",
    )
    parser.add_argument(
        "--commit",
        action="append",
        metavar="ITEM.VERSION=SHA",
        help="measure another commit, such as single-write.after=abc123 after a rebase, or aggregation.new or .base",
    )
    parser.add_argument("--rounds", type=int, default=6)
    parser.add_argument("--seconds", type=int, default=30)
    parser.add_argument("--warmup-seconds", type=int, default=5)
    parser.add_argument("--server-cpus", default=f"0-{half - 1}", help="cores for the server, for taskset")
    parser.add_argument(
        "--client-cpus", default=f"{half}-{cores - 1}" if cores > 1 else "0", help="cores for the client, for taskset"
    )
    parser.add_argument("--remote", default="origin", help="where to fetch commits of pull requests from")
    parser.add_argument("--dry-run", action="store_true", help="only print what would run")
    parser.add_argument("--report", action="store_true", help="only write the table from the results that exist")
    options = parser.parse_args()
    options.results = options.results.resolve()
    options.work = options.work.resolve()
    if options.report:
        report(options)
        return
    if options.data is None:
        parser.error("--data is needed, except with --report")
    options.data = options.data.resolve()
    known = {item.key for item in items()} | {AGGREGATION}
    if options.only and options.only - known:
        parser.error(f"unknown measurement: {', '.join(sorted(options.only - known))}")
    measure(options)


if __name__ == "__main__":
    main()
