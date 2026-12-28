#!/usr/bin/env python3
"""Runs the writing part of the capacity run with two builds of nova-server on one machine, taking turns.

    python3 scripts/compare_builds.py new=target/release/nova-server old=/var/tmp/old/nova-server --work /var/tmp/ab

On a shared machine, the processor time of one build varies by up to half from one run to the next, so two runs on
different machines can't tell whether a build got slower. This runs both on the same one, `--rounds` times each, in
the order AB, BA, AB and so on, with scripts/capacity.py: it fills `--series` series, writes at 10,000 and then
66,667 points per second for `--seconds` each, lets the points go to disk, and starts the server again. No queries.

It prints, and writes to `table.md` in `--work`, the processor time and the start of each run. capacity.py's own
verdicts don't matter here, only how the builds compare.

The rule was set before the first run on Linux, and it compares the processor time of the whole process at each rate,
round by round, with the first build named as the new one and the second as the old one:

- The code is slower: at either rate, the old build needed less in every round, and at least 15% less in the median.
  Then the limits that the capacity check took from runs of the new build follow a slowdown and go back down, and the
  same job looks for the commit that caused it.
- It isn't the code: at neither rate did the old build need 15% less in the median. The limits stay.
- Not settled: at a rate, the old build needed 15% less in the median but not in every round, or a number is missing.

It prints which of the three it is, and exits with 0 whatever it is, or 2 if a run failed.
"""

import argparse
import os
import pathlib
import platform
import re
import statistics
import subprocess
import sys

ROWS = [
    ("Taking points at 10,000 per second, µs for each point",
     r"Processor time for taking points at 10,000 per second[^|]*\| ([\d.]+) µs"),
    ("Taking points at 66,667 per second, µs for each point",
     r"Processor time for taking points at 66,667 per second[^|]*\| ([\d.]+) µs"),
    ("Everything at 10,000 per second, cores", r"Processor time in all at 10,000 points[^|]*\| ([\d.]+) cores"),
    ("Everything at 66,667 per second, cores", r"Processor time in all at 66,667 points[^|]*\| ([\d.]+) cores"),
    ("Start after a clean stop, seconds", r"Start after a clean stop[^|]*\| ([\d.]+) s"),
]


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("builds", nargs=2, help="name=path of nova-server, twice")
    parser.add_argument("--series", type=int, default=1_000_000)
    parser.add_argument("--memory-gib", type=float, default=4)
    parser.add_argument("--seconds", type=int, default=120)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--work", type=pathlib.Path, required=True)
    options = parser.parse_args()
    builds = [build.split("=", 1) for build in options.builds]
    options.work.mkdir(parents=True, exist_ok=True)
    capacity = pathlib.Path(__file__).with_name("capacity.py")
    found = {name: {row: [] for row, _ in ROWS} for name, _ in builds}
    failed = False
    for round_number in range(options.rounds):
        order = builds if round_number % 2 == 0 else builds[::-1]
        for name, path in order:
            work = options.work / f"{name}-{round_number}"
            print(f"Round {round_number + 1}: {name}", flush=True)
            result = subprocess.run(
                [sys.executable, str(capacity), path, "--series", str(options.series), "--memory-gib",
                 str(options.memory_gib), "--seconds", str(options.seconds), "--readers", "0", "--quiet-seconds", "5",
                 "--settle-limit-seconds", "600", "--work", str(work)],
                capture_output=True, text=True)
            (options.work / f"{name}-{round_number}.txt").write_text(result.stdout + result.stderr)
            if result.returncode == 2:
                failed = True
                print(result.stdout[-3000:] + result.stderr[-3000:], file=sys.stderr)
            for row, pattern in ROWS:
                match = re.search(pattern, result.stdout)
                found[name][row].append(float(match.group(1)) if match else None)
    names = [name for name, _ in builds]
    lines = [
        f"{options.series:,} series, max_memory_bytes {options.memory_gib:g} GiB, {options.seconds} s at each rate, "
        f"{options.rounds} rounds taking turns on one machine: {os.cpu_count()} processors, {platform.platform()}.",
        "",
        "| | " + " | ".join(f"{name}, each round" for name in names) + " | " + " | ".join(
            f"{name}, median" for name in names) + " |",
        "| --- |" + " --- |" * (2 * len(names)),
    ]
    for row, _ in ROWS:
        cells = []
        medians = []
        for name in names:
            values = found[name][row]
            cells.append(", ".join("–" if value is None else f"{value:g}" for value in values))
            present = [value for value in values if value is not None]
            medians.append(f"{statistics.median(present):g}" if present else "–")
        lines.append(f"| {row} | " + " | ".join(cells) + " | " + " | ".join(medians) + " |")
    outcome = verdict(found, names)
    lines += ["", outcome]
    text = "\n".join(lines) + "\n"
    (options.work / "table.md").write_text(text)
    print(text)
    return 2 if failed else 0


def verdict(found, names):
    """Which of the three outcomes of the description it is."""
    new, old = names
    slower = []
    unsettled = []
    for row in ("Everything at 10,000 per second, cores", "Everything at 66,667 per second, cores"):
        newer, older = found[new][row], found[old][row]
        pairs = list(zip(newer, older))
        if not pairs or any(a is None or b is None for a, b in pairs):
            unsettled.append(f"{row}: a number is missing")
            continue
        saving = 1 - statistics.median(older) / statistics.median(newer)
        every = all(b < a for a, b in pairs)
        said = f"{row}: {old} needed {saving:.0%} less in the median, and less in {sum(b < a for a, b in pairs)} of " \
               f"{len(pairs)} rounds"
        if saving >= 0.15 and every:
            slower.append(said)
        elif saving >= 0.15:
            unsettled.append(said)
    if slower:
        return f"**The code is slower:** {'; '.join(slower)}. The limits for this size go back down."
    if unsettled:
        return f"**Not settled:** {'; '.join(unsettled)}."
    return f"**It isn't the code:** at neither rate did {old} need 15% less in the median. The limits stay."


if __name__ == "__main__":
    sys.exit(main())
