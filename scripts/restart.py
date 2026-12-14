"""Measures how long Nova takes to start again with many series. See scripts/README.md.

    cargo build --release -p nova-server
    cargo build --release -p nova-engine --example restart
    python3 scripts/restart.py --series 10000 100000 1000000

Every start has a copy of the same database, because a start can change it. All databases are deleted again.
"""

import argparse
import os
import pathlib
import shutil
import signal
import statistics
import subprocess
import sys
import time

ROOT = pathlib.Path(__file__).resolve().parent.parent
SERVER = ROOT / "target" / "release" / "nova-server"
EXAMPLE = ROOT / "target" / "release" / "examples" / "restart"
DATABASES = ROOT / "target" / "restart"


def copy(database):
    """Copies a database, without using space for it if the file system can share it."""
    target = DATABASES / "copy"
    shutil.rmtree(target, ignore_errors=True)
    options = ["-cR"] if sys.platform == "darwin" else ["-R", "--reflink=auto"]
    subprocess.run(["cp", *options, database, target], check=True)
    return target


def start(database):
    """Starts a server. Returns the seconds until it is ready, and the most memory it used until then."""
    started = time.monotonic()
    server = subprocess.Popen(
        [SERVER, "--listen", "127.0.0.1:0", "--data-dir", database, "--no-banner"], stdout=subprocess.PIPE, text=True
    )
    try:
        lines = []
        for line in server.stdout:
            lines.append(line)
            if "Nova is ready" in line:
                break
        else:
            sys.exit(f"the server didn't start:\n{''.join(lines)}")
        seconds = time.monotonic() - started
    finally:
        # At once, because the background threads could use more. Also if this script is interrupted.
        os.kill(server.pid, signal.SIGKILL)
        _, _, usage = os.wait4(server.pid, 0)
        server.returncode = -signal.SIGKILL
        server.stdout.close()
    return seconds, usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024)


def size(database):
    return sum(file.stat().st_size for file in database.rglob("*") if file.is_file())


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--series", nargs="+", type=int, default=[10_000, 100_000, 1_000_000])
    parser.add_argument("--points", type=int, default=3, help="points for each series")
    parser.add_argument("--places", nargs="+", choices=["logs", "segments"], default=["logs", "segments"])
    parser.add_argument("--repeats", type=int, default=3)
    options = parser.parse_args()

    for place in options.places:
        for series in options.series:
            shutil.rmtree(DATABASES, ignore_errors=True)
            DATABASES.mkdir(parents=True)
            database = DATABASES / "database"
            try:
                fill = [EXAMPLE, "fill", database, str(series), str(options.points), place]
                subprocess.run(fill, check=True, stdout=subprocess.DEVNULL)
                print(f"\n{series:,} series, {options.points} points each, in {place}, {size(database) / 1e6:.0f} MB")
                # Not counted: the first start of a program can take longer, whatever it does.
                start(copy(database))
                runs = [start(copy(database)) for _ in range(options.repeats)]
                for name, unit, values in (
                    ("ready after", "s", [seconds for seconds, _ in runs]),
                    ("most memory", "MB", [memory / 1e6 for _, memory in runs]),
                ):
                    each = " ".join(f"{value:.3g}" for value in values)
                    print(f"  {name} {statistics.median(values):.3g} {unit} ({each})")
                print("  parts of a start, one by one:", flush=True)
                subprocess.run([EXAMPLE, "open", copy(database)], check=True)
            finally:
                shutil.rmtree(DATABASES, ignore_errors=True)


if __name__ == "__main__":
    main()
