# Nova and Redis, writing and reading time series, 2026-12-17

Nova against Redis 8.12.2 with its time series, again, now with reads too: on the same machine, with the same load, and
with the same promise about a loss of power. Since the [first comparison](../2026-12-16-redis-comparison/README.md), a
day earlier on a GitHub machine, Nova has had a series of changes to make it faster. This run took place on a shared
cloud machine, so it shows how the two compare, and a dedicated server will give the final figures.

- **If a second of writes may be lost, Nova writes faster in all 9 cases,** from 1.16 to 2.41 times as fast as Redis,
  and up to 743,000 points per second.
- **If nothing may be lost, Nova writes faster in 6 of 9 cases,** up to 2.47 times as fast. With a single client, each
  write waits for the disk, and Redis is ahead or level: 0.84, 0.86 and 1.00 times.
- **Nova answers 4 of 6 queries faster,** from 2 times as many answers a second for the latest values of a region to
  55 times for the average of every series. For the latest value of one series and the last 10 minutes of one series,
  both answer one client as fast, and Redis answers 7 to 17% more a second to 50 clients.
- **Nova used less memory:** 21 to 179 MiB while writing against Redis's 172 to 548 MiB, and 26 MB against 96 MB with
  a day of data.
- **On the same machine, Nova from 16 December, the version of the first comparison, writes up to 2.6 times slower and
  answers up to 6.5 times fewer queries** than Nova today. [What changed](#what-changed-since-16-december).

## How it was measured

| | |
| --- | --- |
| Machine | A cloud machine shared with other users: 4 cores of an Intel Xeon at 2.30 GHz, 16 GB of memory, ext4 on a virtual disk, Ubuntu 24.04, Docker 29.10.1. Details in [machine.txt](machine.txt) |
| Nova | `dev` at [`2fc1b5b`](https://github.com/adelekecode/Nova/commit/2fc1b5b), built in release mode, in a Docker image based on `gcr.io/distroless/cc-debian13` |
| Redis | `redis:8.12.2` from Docker Hub, whose time series are part of it |
| Limits | Each server on cores 0 and 1 (`--cpuset-cpus 0-1`), with 6 GB of memory. `redis-benchmark` 7.0.15 ran on the same machine with 2 threads, not limited to other cores |
| Writes | `TS.ADD` with `ON_DUPLICATE LAST` to 100,000 random series, from 1, 50, or 500 clients, each sending 1, 16, or 100 writes before it waits for the answers. 1 second of warm-up, then 3 seconds measured |
| Reads | The same 2,000 series with labels and 8,640,000 points, a day every 20 seconds, loaded into both with `TS.MADD`. Then [six queries](../../comparison/README.md#queries-with-rediss-commands), each for 10 seconds with 1 client and again with 50 |
| Rounds | Everything three times. The tables give the median, and `summary.json` the lowest and highest too |
| Command | `run.py run --server local --address 127.0.0.1 --seconds 3 --warmup-seconds 1 --client-threads 2 --cpus 0-1 --memory-gb 6 --repeat 3`, with `--tests pipeline` and then `--tests queries --seconds 10`, as for the first comparison but with three rounds in place of one |

The two promises, which are never mixed in one table:

| | Nova | Redis |
| --- | --- | --- |
| A second may be lost | `--durability fast`, Nova's default | `appendonly yes`, `appendfsync everysec`, its recommended setting |
| Nothing may be lost | `--durability group` | `appendonly yes`, `appendfsync always` |

Redis as it starts by default keeps no log, and loses everything since its last snapshot. That isn't compared. Reads
don't depend on when writes are confirmed, so they ran with the first promise only.

Processor time is that of the server for each point or query, from its container's control group. The typical wait is
the median time until a client has its answer. Memory is what the server's container used at the end of a case,
without the system's cache of files.

## A second may be lost

| Clients | Writes sent together | Nova, per second | Redis, per second | Nova against Redis | Processor time per point, Nova / Redis | Typical wait, Nova / Redis | Memory, Nova / Redis |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 1 | 25,028 | 21,522 | 1.16× | 22.7 / 26.1 µs | 0.04 / 0.05 ms | 40 / 270 MiB |
| 50 | 1 | 144,640 | 108,822 | 1.33× | 12.9 / 9.9 µs | 0.31 / 0.38 ms | 57 / 623 MiB |
| 500 | 1 | 137,888 | 105,140 | 1.31× | 11.6 / 9.5 µs | 2.86 / 3.98 ms | 120 / 543 MiB |
| 1 | 16 | 217,027 | 171,848 | 1.26× | 3.4 / 4.5 µs | 0.07 / 0.09 ms | 58 / 540 MiB |
| 50 | 16 | 398,541 | 313,161 | 1.27× | 3.1 / 4.0 µs | 1.87 / 2.23 ms | 101 / 544 MiB |
| 500 | 16 | 475,591 | 296,289 | 1.61× | 3.3 / 4.1 µs | 14.81 / 24.18 ms | 140 / 546 MiB |
| 1 | 100 | 436,362 | 298,195 | 1.46× | 2.1 / 3.7 µs | 0.21 / 0.28 ms | 91 / 542 MiB |
| 50 | 100 | 743,293 | 376,301 | 1.98× | 2.3 / 3.6 µs | 5.56 / 10.53 ms | 134 / 545 MiB |
| 500 | 100 | 709,641 | 295,004 | 2.41× | 2.4 / 3.3 µs | 62.02 / 122.37 ms | 179 / 548 MiB |

## Nothing may be lost

Every write is on disk before it is confirmed. With one client, each write waits for the disk, and Redis is ahead or
level. With more clients, Nova saves the writes that arrive together with one sync, and is up to 2.47 times as fast.

| Clients | Writes sent together | Nova, per second | Redis, per second | Nova against Redis | Processor time per point, Nova / Redis | Typical wait, Nova / Redis | Memory, Nova / Redis |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 1 | 5,901 | 7,057 | 0.84× | 97.0 / 61.9 µs | 0.16 / 0.14 ms | 21 / 172 MiB |
| 50 | 1 | 80,063 | 67,903 | 1.18× | 15.5 / 12.3 µs | 0.55 / 0.63 ms | 57 / 540 MiB |
| 500 | 1 | 117,090 | 92,479 | 1.27× | 12.2 / 10.5 µs | 3.31 / 4.83 ms | 125 / 543 MiB |
| 1 | 16 | 72,083 | 83,549 | 0.86× | 9.2 / 7.0 µs | 0.21 / 0.18 ms | 50 / 533 MiB |
| 50 | 16 | 570,515 | 299,232 | 1.91× | 2.9 / 3.5 µs | 1.21 / 2.39 ms | 119 / 543 MiB |
| 500 | 16 | 553,355 | 243,738 | 2.27× | 2.9 / 4.0 µs | 11.59 / 23.41 ms | 138 / 546 MiB |
| 1 | 100 | 185,369 | 185,947 | 1.00× | 3.9 / 4.4 µs | 0.51 / 0.48 ms | 72 / 541 MiB |
| 50 | 100 | 808,250 | 351,398 | 2.30× | 2.2 / 3.5 µs | 5.59 / 11.16 ms | 130 / 544 MiB |
| 500 | 100 | 679,591 | 274,659 | 2.47× | 2.4 / 3.6 µs | 60.29 / 133.38 ms | 168 / 548 MiB |

## Reads

Before a query was timed, it ran once with every series or region, and every answer of both was compared with what the
script computes from the data. All were the same. The typical and slowest waits are with 1 client, the answers per
second with 50.

| Query | Typical wait, 1 client, Nova / Redis | Slowest 1 in 100, 1 client, Nova / Redis | Answers per second, 50 clients, Nova / Redis | Nova against Redis |
| --- | ---: | ---: | ---: | ---: |
| Latest value of one series | 0.039 / 0.039 ms | 0.063 / 0.063 ms | 149,872 / 174,895 | 0.86× |
| Latest value of every series of one region | 0.207 / 0.199 ms | 0.407 / 0.351 ms | 10,744 / 5,410 | 1.99× |
| One series over the last 10 minutes, every point | 0.047 / 0.047 ms | 0.079 / 0.079 ms | 75,681 / 80,886 | 0.94× |
| One series over all its data, average of each hour | 0.079 / 0.103 ms | 0.127 / 0.143 ms | 33,426 / 15,568 | 2.15× |
| Every series of one region, average of each hour | 8.8 / 13.8 ms | 10.4 / 16.1 ms | 222 / 70 | 3.18× |
| Every series, average of all its data | 3.0 / 101.3 ms | 4.6 / 110.5 ms | 534 / 10 | 54.89× |

Nova gains most where a query reads many points or many series. Where a query reads one series and few points, both
answer one client in about 0.04 ms. Redis then answers more a second with 50 clients, and takes less processor time
for each answer, for example 5.7 µs against Nova's 12.9 µs for the latest value. Redis runs its commands on one
thread, and with 50 clients it used one of its two cores for every query, while Nova used both.

| With the day of data | Nova | Redis |
| --- | ---: | ---: |
| Memory | 26 MB | 96 MB |
| On disk | 34 MB | 69 MB |
| Loading, points per second | 1,440,000 | 1,450,000 |

The loading rate is that of the script, which sent the same batches to both, so it says little about either database.

## What changed since 16 December

The first comparison measured Nova at commit [`26c1a07`](https://github.com/adelekecode/Nova/commit/26c1a07), on a
GitHub machine, with one round. To see how much of the difference comes from Nova and how much from the machine, Nova
at `26c1a07` ran again on this machine, with the same settings and three rounds. Its raw results and `summary.json` are
in [`nova-26c1a07`](nova-26c1a07).

| Clients | Writes sent together | A second may be lost, 26c1a07 → 2fc1b5b | Nothing may be lost, 26c1a07 → 2fc1b5b |
| ---: | ---: | ---: | ---: |
| 1 | 1 | 23,077 → 25,028 (1.08×) | 5,178 → 5,901 (1.14×) |
| 50 | 1 | 103,505 → 144,640 (1.40×) | 67,689 → 80,063 (1.18×) |
| 500 | 1 | 132,142 → 137,888 (1.04×) | 101,714 → 117,090 (1.15×) |
| 1 | 16 | 216,643 → 217,027 (1.00×) | 62,627 → 72,083 (1.15×) |
| 50 | 16 | 270,145 → 398,541 (1.48×) | 298,242 → 570,515 (1.91×) |
| 500 | 16 | 243,704 → 475,591 (1.95×) | 243,445 → 553,355 (2.27×) |
| 1 | 100 | 279,709 → 436,362 (1.56×) | 160,938 → 185,369 (1.15×) |
| 50 | 100 | 351,604 → 743,293 (2.11×) | 397,320 → 808,250 (2.03×) |
| 500 | 100 | 274,811 → 709,641 (2.58×) | 274,629 → 679,591 (2.47×) |

| Query, answers per second with 50 clients | 26c1a07 | 2fc1b5b |
| --- | ---: | ---: |
| Latest value of one series | 44,103 | 149,872 (3.4×) |
| Latest value of every series of one region | 1,408 | 10,744 (7.6×) |
| One series over the last 10 minutes, every point | 31,110 | 75,681 (2.4×) |
| One series over all its data, average of each hour | 18,962 | 33,426 (1.8×) |
| Every series of one region, average of each hour | 142 | 222 (1.6×) |
| Every series, average of all its data | 82 | 534 (6.5×) |

On this machine, the older Nova was level with Redis or behind it in most cases with batches, where today's is up to
2.5 times as fast. With a day of data, the older Nova used 101 MB of memory, today's 26 MB. Processor time for each
point in batches went from 3.4 to 5.0 µs down to 2.1 to 3.4 µs.

The figures from GitHub and from this machine differ for both databases, so compare the ratios between them, not the
rates. Nova's highest rate was 518,860 points per second there, and is 743,293 here.

## What to keep in mind

- **The machine is shared.** The slowest and fastest of three rounds differ by up to 40% in a few cases, for both
  databases. Ratios near 1, such as 0.84 to 1.16, are within that.
- **The clients ran on the same machine,** on cores that were not reserved for them, so at the highest rates both servers
  shared the machine with `redis-benchmark`.
- **Redis runs its commands on one thread.** While writing, it used up to 1.4 of its two cores, with the work of its
  log, and for queries one. Nova used up to 1.9 for writes and both for queries. On a server with more cores, Nova can
  use them and Redis mostly can't, which this run doesn't show.
- **The disk is virtual.** How long a sync takes decides the cases where nothing may be lost, and a server's disk will
  differ.
- **Redis's memory** includes 100,000 series with their labels and chunks, made at the start of each case, and it kept
  about 540 MiB for most of them.
- Nova's recent changes made reads and its own HTTP line format faster too, which this comparison with `TS.ADD` doesn't
  show.

## Measure it again

On a Linux machine with Docker, Python 3 and `redis-benchmark`, after building Nova's image as
[the comparison](../../comparison/README.md) describes:

```bash
python3 benchmarks/comparison/run.py run --only nova,redis --tests pipeline --server local --address 127.0.0.1 \
    --seconds 3 --warmup-seconds 1 --client-threads 2 --cpus 0-1 --memory-gb 6 --repeat 3 --data /tmp/bench --results results
python3 benchmarks/comparison/run.py run --only nova,redis --tests queries --server local --address 127.0.0.1 \
    --seconds 10 --warmup-seconds 1 --client-threads 2 --cpus 0-1 --memory-gb 6 --repeat 3 --data /tmp/bench --results results
python3 benchmarks/comparison/run.py report results
python3 benchmarks/comparison/run.py summary results > summary.json
```

The JSON files in this folder are the raw results, one for each database, case and round. [report.md](report.md) is
what `run.py report` makes of them, with the slowest answers, the size on disk and how long each server took to start
again, and `summary.json` is what the website shows.
