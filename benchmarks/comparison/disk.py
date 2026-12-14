#!/usr/bin/env python3
"""Measures how long a disk takes to make writes durable, which limits every database that keeps its promises.

    python3 benchmarks/comparison/disk.py /mnt/nvme/test --json nvme.json

The directory has to be on the disk in question, and needs 300 MB. Everything written there is deleted again.

- `append` adds to a file, as the log of Nova does. Most file systems then also have to store the new length.
- `overwrite` writes to a part of a file that existed before. The difference to `append` is what preparing a log could
  gain.
- `logs` has several threads that each add to a file of their own. It shows whether several logs would be faster than
  one.

On Linux, this uses `fdatasync`. On macOS, it uses `F_FULLFSYNC`, because `fsync` doesn't empty the cache of the disk
there.
"""

import argparse
import json
import os
import pathlib
import platform
import shutil
import subprocess
import sys
import tempfile
import threading
import time

PREPARED_BYTES = 64 * 1024 * 1024

if sys.platform == "darwin":
    import fcntl

    def sync(file):
        fcntl.fcntl(file, fcntl.F_FULLFSYNC)
else:
    sync = os.fdatasync


def percentile(ordered, share):
    return ordered[min(len(ordered) - 1, int(len(ordered) * share))]


def write_and_sync(path, size, seconds, prepared, start=None):
    """Writes again and again, and returns how many seconds each write took until it was durable."""
    data = os.urandom(size)
    file = os.open(path, os.O_RDWR | os.O_CREAT, 0o600)
    try:
        if prepared:
            # Real data, because a file system may treat space that was only reserved like a new part of the file.
            for _ in range(PREPARED_BYTES // (1024 * 1024)):
                os.write(file, os.urandom(1024 * 1024))
            os.fsync(file)
        if start:
            start.wait()
        times, position, end = [], 0, time.perf_counter() + seconds
        while True:
            started = time.perf_counter()
            if started >= end:
                return times
            os.pwrite(file, data, position)
            sync(file)
            times.append(time.perf_counter() - started)
            position += size
            if prepared and position + size > PREPARED_BYTES:
                position = 0
    finally:
        os.close(file)


def describe(name, size, logs, times, seconds):
    times.sort()
    return {
        "test": name,
        "bytes": size,
        "logs": logs,
        "per_second": len(times) / seconds,
        "p50_us": percentile(times, 0.5) * 1e6,
        "p99_us": percentile(times, 0.99) * 1e6,
        "max_us": times[-1] * 1e6,
    }


def several_logs(directory, count, size, seconds):
    start, results = threading.Barrier(count), [None] * count

    def run(number):
        results[number] = write_and_sync(directory / f"log-{number}", size, seconds, False, start)

    threads = [threading.Thread(target=run, args=(number,)) for number in range(count)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    return [taken for result in results for taken in result]


def output_of(*command):
    if not shutil.which(command[0]):
        return None
    done = subprocess.run(command, capture_output=True, text=True, check=False)
    return done.stdout.strip() or None


def system(directory):
    """What has to be known to understand the numbers. No names of computers or users."""
    found = {"system": platform.system(), "kernel": platform.release(), "architecture": platform.machine()}
    if sys.platform == "linux":
        mount = output_of("findmnt", "--json", "--output", "SOURCE,FSTYPE,OPTIONS", "--target", str(directory))
        found["mount"] = json.loads(mount)["filesystems"][0] if mount else None
        disks = output_of("lsblk", "--json", "--output", "NAME,MODEL,SIZE,ROTA,TRAN,SCHED")
        found["disks"] = json.loads(disks)["blockdevices"] if disks else None
        # "write back" means that the disk has a cache that a sync has to empty.
        caches = pathlib.Path("/sys/block").glob("*/queue/write_cache")
        found["write_caches"] = {path.parts[3]: path.read_text().strip() for path in caches}
    return found


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("directory", type=pathlib.Path)
    parser.add_argument("--seconds", type=float, default=10, help="for each test")
    parser.add_argument("--json", type=pathlib.Path)
    options = parser.parse_args()
    options.directory.mkdir(parents=True, exist_ok=True)

    report = {"system": system(options.directory), "seconds": options.seconds, "results": []}
    print(f"{'test':<10}{'bytes':>9}{'logs':>6}{'per second':>12}{'p50 us':>10}{'p99 us':>10}{'max us':>10}")

    def add(result):
        report["results"].append(result)
        numbers = "".join(f"{result[key]:>10.0f}" for key in ("p50_us", "p99_us", "max_us"))
        start = f"{result['test']:<10}{result['bytes']:>9}{result['logs']:>6}{result['per_second']:>12.0f}"
        print(start + numbers, flush=True)

    with tempfile.TemporaryDirectory(dir=options.directory) as work:
        work = pathlib.Path(work)
        for name, prepared in (("append", False), ("overwrite", True)):
            for size in (512, 4096, 16 * 1024, 64 * 1024, 1024 * 1024):
                times = write_and_sync(work / "file", size, options.seconds, prepared)
                add(describe(name, size, 1, times, options.seconds))
                (work / "file").unlink()
        for count in (1, 2, 4, 8, 16):
            directory = work / str(count)
            directory.mkdir()
            times = several_logs(directory, count, 4096, options.seconds)
            add(describe("logs", 4096, count, times, options.seconds))
    if options.json:
        options.json.write_text(json.dumps(report, indent=2) + "\n")


if __name__ == "__main__":
    main()
