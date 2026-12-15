#!/usr/bin/env python3
"""Compares two revisions of Nova with one of its Criterion benchmarks, in alternating rounds.

Each revision is checked out and built once, in its own folder under the work folder. Then the rounds run the two
benchmark programs one after the other, the base first in even rounds and the new one first in odd rounds, so that a
machine that gets warmer or busier over time doesn't favour either. For each benchmark, the median of a revision's
rounds is compared.

The new revision ships if the benchmarks that it is meant to make faster are, together, at least `--faster` percent
faster, and no benchmark is more than `--slower` percent slower. The exit status is 0 if it ships, 1 if it doesn't, and 2
if something failed.
"""

import argparse
import json
import math
import os
import re
import shutil
import statistics
import subprocess
import sys
from pathlib import Path


class Failure(Exception):
    """Something that keeps the comparison from finishing."""


def run(command, **options):
    print("+", " ".join(str(part) for part in command), file=sys.stderr, flush=True)
    return subprocess.run(command, check=True, **options)


def check_out(root, work, label, revision):
    """Returns a folder with the revision, created again each time."""
    folder = work / label
    if folder.exists():
        run(["git", "-C", root, "worktree", "remove", "--force", folder])
    run(["git", "-C", root, "worktree", "add", "--detach", folder, revision])
    return folder


def build(folder, target, bench):
    """Builds the benchmark program of a revision and returns its path."""
    environment = dict(os.environ, CARGO_TARGET_DIR=str(target))
    command = ["cargo", "bench", "--locked", "-p", "nova-bench", "--bench", bench, "--no-run"]
    output = run([*command, "--message-format=json"], cwd=folder, env=environment, stdout=subprocess.PIPE, text=True)
    for line in output.stdout.splitlines():
        message = json.loads(line)
        if message.get("executable") and message["target"]["name"] == bench:
            return Path(message["executable"])
    raise Failure(f"cargo built no program for the benchmark {bench}")


def measure(program, folder, results, filter_text, extra):
    """Runs the benchmarks once, and returns the median time of each in nanoseconds."""
    environment = dict(os.environ, CRITERION_HOME=str(results))
    command = [program, "--bench", "--noplot", *extra]
    if filter_text:
        command.append(filter_text)
    run(command, cwd=folder, env=environment, stdout=subprocess.DEVNULL)
    times = {}
    for estimates in results.rglob("new/estimates.json"):
        name = json.loads((estimates.parent / "benchmark.json").read_text())["full_id"]
        times[name] = json.loads(estimates.read_text())["median"]["point_estimate"]
    if not times:
        raise Failure(f"no benchmark matched {filter_text!r}")
    return times


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("base", help="the revision to compare with, such as origin/dev")
    parser.add_argument("new", help="the revision that should be faster, such as a pull request's commit")
    parser.add_argument("--bench", default="read_path", help="the benchmark program of nova-bench")
    parser.add_argument("--filter", default="", help="runs only the benchmarks whose names contain this")
    parser.add_argument("--expect", default="", help="a regular expression for the names that should get faster")
    parser.add_argument("--rounds", type=int, default=6, help="how often each revision runs, at least 2")
    parser.add_argument("--faster", type=float, default=5.0, help="percent that the expected ones must gain")
    parser.add_argument("--slower", type=float, default=3.0, help="percent that any one may lose")
    parser.add_argument("--work", type=Path, default=Path("target/compare"), help="where to build and keep results")
    # What comes after `--` is for Criterion, such as `-- --measurement-time 5`.
    given = sys.argv[1:]
    split = given.index("--") if "--" in given else len(given)
    arguments = parser.parse_args(given[:split])
    criterion = given[split + 1 :]
    if arguments.rounds < 2:
        parser.error("--rounds has to be at least 2, so that each revision runs first once")

    root = Path(run(["git", "rev-parse", "--show-toplevel"], stdout=subprocess.PIPE, text=True).stdout.strip())
    work = (root / arguments.work).resolve()
    results = work / "results"
    shutil.rmtree(results, ignore_errors=True)
    revisions = {"base": arguments.base, "new": arguments.new}
    commits = {}
    programs = {}
    folders = {}
    for label, revision in revisions.items():
        commit = run(["git", "-C", root, "rev-parse", revision], stdout=subprocess.PIPE, text=True).stdout.strip()
        commits[label] = commit
        folders[label] = check_out(root, work, label, commit)
        # Never one target folder for both: Cargo could reuse what the other one built.
        programs[label] = build(folders[label], work / f"target-{label}", arguments.bench)

    times = {"base": {}, "new": {}}
    for number in range(arguments.rounds):
        order = ["base", "new"] if number % 2 == 0 else ["new", "base"]
        for label in order:
            measured = measure(
                programs[label], folders[label], results / str(number) / label, arguments.filter, criterion
            )
            for name, time in measured.items():
                times[label].setdefault(name, []).append(time)

    names = sorted(set(times["base"]) & set(times["new"]))
    expected = re.compile(arguments.expect)
    rows = []
    for name in names:
        base, new = statistics.median(times["base"][name]), statistics.median(times["new"][name])
        rows.append((name, base, new, new / base, bool(expected.search(name))))
    width = max(len(name) for name in names)
    print(f"\n{'benchmark':<{width}}  {'base':>12}  {'new':>12}  change")
    for name, base, new, ratio, is_expected in rows:
        mark = " *" if is_expected and arguments.expect else ""
        print(f"{name:<{width}}  {base / 1e3:>10.1f}µs  {new / 1e3:>10.1f}µs  {(ratio - 1) * 100:+6.1f}%{mark}")

    gains = [ratio for *_, ratio, is_expected in rows if is_expected]
    if not gains:
        raise Failure(f"no benchmark matched --expect {arguments.expect!r}")
    together = math.exp(statistics.fmean(math.log(ratio) for ratio in gains))
    worst_name, *_, worst = max(rows, key=lambda row: row[3])[:4]
    ships = together <= 1 - arguments.faster / 100 and worst <= 1 + arguments.slower / 100
    print(
        f"\n{len(gains)} expected benchmarks: {(together - 1) * 100:+.1f}% together "
        f"(needed: -{arguments.faster:g}% or better)."
        f"\nSlowest change: {worst_name} {(worst - 1) * 100:+.1f}% (allowed: +{arguments.slower:g}%)."
        f"\n{arguments.rounds} rounds, base {commits['base'][:12]}, new {commits['new'][:12]}."
        f"\n{'SHIP' if ships else 'DO NOT SHIP'}"
    )
    record = {
        "commits": commits,
        "arguments": {key: str(value) for key, value in vars(arguments).items()},
        "criterion": criterion,
        "times_ns": times,
        "ships": ships,
    }
    (work / "comparison.json").write_text(json.dumps(record, indent=2))
    return 0 if ships else 1


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (Failure, subprocess.CalledProcessError) as error:
        print(f"failed: {error}", file=sys.stderr)
        sys.exit(2)
