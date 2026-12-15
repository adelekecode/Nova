# Measurements that decide

Some changes wait for a measurement on the Linux server before they ship, because numbers from a laptop settle
nothing. `run.py` makes all of them with one command and writes one table, with each threshold next to its result:

```bash
python3 benchmarks/decisions/run.py --data /mnt/nvme/decisions --results results/decisions
```

It takes about three hours, and the builds come first. `--dry-run` prints every command without running any, and works
on any system. `--only single-write,rollups` makes only some of them. A run that was interrupted goes on where it
stopped, since rounds that exist are kept. `--report` writes the table again from the rounds that exist.

## What it measures

| Measurement | Versions | Load | Threshold |
| --- | --- | --- | --- |
| Long answers without a string for each point (PR 75) | dev 922c15d, and PR 75 at f0f2472 | `TS.RANGE` of 10,000 points and `TS.MRANGE` of 10 series, 1 client | Server processor time for each request lower by more than the spread. p99 not higher by more than the spread |
| A lone write without the writer thread (PR 88) | PR 85 at 8b43856, and PR 88 at bfbfdb1 | Writes of one point: 1 client, 16 clients, and 1 next to 15 | **Agreed:** at least 2 µs less processor time per write with 1 client, and the p99 with 16 clients not higher by more than the spread. The p99 of the 15 next to 1 not higher by more than the spread |
| Rollups, with all functions in one pass (PR 73) | PR 62 at aa1d4a3, and PR 73 at 122a3d1 | `QUERY ... AVG EVERY` of each of 200 series, and `MAX EVERY ... BY region`, over 1,000,000 points | Server processor time for each query at most 5% higher. It was 10% on 14 December |
| Large blocks through mmap (PR 63's trial) | dev, with and without `MALLOC_MMAP_THRESHOLD_=1048576` | Writes of 100 points from 16 and from 64 clients, with 4 clients reading | Points per second, and the p99 of the reads, not worse by more than the spread. The trial saw about 12% fewer writes |
| Two heaps against glibc's own number (PR 51) | dev, with Nova's two heaps and with `MALLOC_ARENA_MAX` at 8 per core | The same | The same, for two heaps |
| Faster aggregation (PR 91) | The dev that PR 91 has merged, and PR 91 | Criterion's `read_path` benchmark of queries, through `scripts/compare_benches.py`, 8 rounds, alone after the others | **From its author:** `_by_` and `rate` together at least 5% faster as a geometric mean, and no query more than 3% slower |
| Encrypted connections (PR 53) | dev, on `listen` and on `tls_listen` | Writes of 100 points from 16 clients, `LAST 1` and `RANGE` from 1 client, new connections, 1,000 open connections | Points per second at most 10% lower, the p99 of `LAST 1` at most 10% higher, and `RANGE` at most 15% more processor time. Connections are only shown |

The thresholds of the single write were agreed, in its design note, and PR 91's come from its author. The others are
proposals, and the table says which is which. The **spread** is the highest round of the baseline minus its lowest: a
change smaller than that can't be told apart from chance.

## How it measures

- **One client for all.** `nova-bench` is built from this checkout, and needs dev at fb0e64d or later. Each version
  only builds `nova-server`, in a work tree of its own under `target/decisions`.
- **An empty database for every run.** Each kind of load gets a new server with a new directory in `--data`, which is
  deleted afterwards. Put it on the disk to measure. The server confirms writes before the disk sync (`unsafe`), the
  mode that the single write is for, so that the disk counts as little as possible.
- **Rounds in turns.** Each round runs every version once: A then B, and B then A in the next one. Six rounds by
  default. The table shows the median with the lowest and the highest round.
- **The server's processor time,** read from `/proc` before and after the measured part. `ps` would round it to whole
  seconds on Linux. Every run writes the same timestamps from its start, so the warm-up is part of the run, and the
  script reads the time when the warm-up ends. That counts the few milliseconds it takes to connect, the same for every
  version.
- **Cores apart.** The server runs on the first half of the cores and the client on the other, with `taskset`.
  `--server-cpus` and `--client-cpus` change that.
- **What it writes.** `summary.md` with the table, `machine.md` with the kernel, processor, disk and commits, a file
  for each round, and the server's output in `logs/`.

PR 91 is measured differently, with the benchmark and the script that its author wrote for it. It needs no server and
runs last. Until `scripts/compare_benches.py` is on dev and PR 91 has merged that dev, the table says so and leaves it
out, and the next run tries again. `--commit aggregation.new=<commit>` and `aggregation.base=<commit>` measure others.

## Before running it

- Linux, with `git`, `cargo`, Python 3, `openssl`, and `taskset` from util-linux.
- A clone with `origin` on GitHub, so that commits of pull requests can be fetched. `--remote` names another.
- Nothing else running on the machine, and nothing listening on ports 17422, 17423 and 17425.
- After a rebase, measure the new commit with `--commit single-write.after=<commit>`. Each measurement and version is
  named as in the table: `answer-strings`, `single-write`, `rollups`, `heaps` (`two-heaps`, `mmap`, `glibc`) and
  `encryption` (`plain`, `encrypted`).

## What it leaves out

- The client runs on the same machine. [RFC 0010](../../docs/rfcs/0010-passwords-and-encryption.md) asks for a
  second one for encryption, and so does the [comparison](../comparison/README.md).
- The memory of 1,000 connections includes 1,000 small series, since only writes can be sent at a fixed rate. It is
  the same for both, so the difference is what encryption costs.
- The points of the rollups are in memory, as just written. Queries of points on disk aren't measured here.
