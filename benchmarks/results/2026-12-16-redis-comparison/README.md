# Nova and Redis, writing time series, 2026-12-16

Nova against Redis 8.12.2 with its time series, on the same machine, with the same load, and with the same promise about
a loss of power. This is the first comparison with another database. It ran on a shared GitHub machine, so it shows
how the two compare, and a dedicated server will give the final figures.

- **If a second of writes may be lost, Nova writes faster in all 9 cases,** from 1.15 to 1.86 times as fast as
  Redis.
- **If nothing may be lost, Nova writes faster in 6 of 9 cases,** up to 1.77 times as fast. With a single client,
  Redis is a little ahead, by 9 to 21%.
- **In batches, Nova takes less processor time for each point:** 2.6 to 4.2 µs against Redis's 3.9 to 4.8 µs when a
  second may be lost.

## How it was measured

| | |
| --- | --- |
| Machine | A GitHub-hosted runner, `ubuntu-24.04`, shared with other users, so figures from different runs differ |
| Nova | Commit [`26c1a07`](https://github.com/adelekecode/Nova/commit/26c1a07), built in release mode, in Docker |
| Redis | `redis:8.12.2` from Docker Hub, whose time series are part of it |
| Load | `redis-benchmark` with 2 threads, sending `TS.ADD` with `ON_DUPLICATE LAST` to 100,000 random series. Nova takes the same command |
| Each case | 1 second of warm-up, then 3 seconds measured, once. Times come from the script, not from `redis-benchmark`, whose own rate can be off by a quarter of a second |
| Cases | 1, 50, or 500 clients, each sending 1, 16, or 100 writes before it waits for the answers |
| Run | [GitHub Actions run 49687838065](https://github.com/adelekecode/Nova/actions/runs/49687838065), workflow `comparison.yml`. The raw results are the JSON files in this folder |

The two promises, which are never mixed in one table:

| | Nova | Redis |
| --- | --- | --- |
| A second may be lost | `--durability fast`, Nova's default | `appendonly yes`, `appendfsync everysec`, its recommended setting |
| Nothing may be lost | `--durability group` | `appendonly yes`, `appendfsync always` |

Redis as it starts by default keeps no log, and loses everything since its last snapshot. That isn't compared.

Processor time is that of the server for each point, measured from its process. The typical wait is the median time
until a client has its answer.

## A second may be lost

| Clients | Writes sent together | Nova, per second | Redis, per second | Nova against Redis | Processor time per point, Nova / Redis | Typical wait, Nova / Redis |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 1 | 29,702 | 25,731 | 1.15× | 17.0 / 19.9 µs | 0.03 / 0.04 ms |
| 50 | 1 | 169,010 | 109,681 | 1.54× | 11.0 / 10.1 µs | 0.26 / 0.38 ms |
| 500 | 1 | 144,414 | 97,463 | 1.48× | 11.9 / 10.7 µs | 3.17 / 4.17 ms |
| 1 | 16 | 260,797 | 206,415 | 1.26× | 2.7 / 4.5 µs | 0.06 / 0.07 ms |
| 50 | 16 | 442,990 | 272,396 | 1.63× | 3.5 / 4.3 µs | 1.57 / 2.17 ms |
| 500 | 16 | 401,460 | 222,351 | 1.81× | 4.1 / 4.8 µs | 16.94 / 17.57 ms |
| 1 | 100 | 397,678 | 268,600 | 1.48× | 2.6 / 4.7 µs | 0.21 / 0.24 ms |
| 50 | 100 | 518,860 | 279,209 | 1.86× | 3.3 / 4.8 µs | 8.04 / 11.01 ms |
| 500 | 100 | 379,795 | 275,302 | 1.38× | 3.6 / 3.9 µs | 109.57 / 121.28 ms |

## Nothing may be lost

Every write is on disk before it is confirmed. With one client, each write waits for the disk, and both databases
spend most of their time waiting. With more clients, Nova saves the writes that arrive together with one sync.

| Clients | Writes sent together | Nova, per second | Redis, per second | Nova against Redis | Processor time per point, Nova / Redis | Typical wait, Nova / Redis |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 1 | 2,774 | 3,122 | 0.89× | 60.9 / 34.2 µs | 0.35 / 0.31 ms |
| 50 | 1 | 66,564 | 54,702 | 1.22× | 12.9 / 10.5 µs | 0.70 / 0.80 ms |
| 500 | 1 | 126,735 | 73,939 | 1.71× | 12.2 / 10.3 µs | 3.44 / 5.03 ms |
| 1 | 16 | 38,413 | 42,336 | 0.91× | 6.5 / 5.2 µs | 0.39 / 0.38 ms |
| 50 | 16 | 333,575 | 230,441 | 1.45× | 3.9 / 4.3 µs | 2.02 / 2.24 ms |
| 500 | 16 | 358,942 | 222,507 | 1.61× | 4.2 / 4.6 µs | 17.55 / 19.84 ms |
| 1 | 100 | 105,535 | 134,238 | 0.79× | 3.5 / 4.3 µs | 0.90 / 0.63 ms |
| 50 | 100 | 467,686 | 263,665 | 1.77× | 3.0 / 4.5 µs | 8.70 / 12.91 ms |
| 500 | 100 | 379,978 | 257,042 | 1.48× | 3.3 / 3.9 µs | 108.03 / 142.08 ms |

## What this doesn't show

- **One round on a shared machine.** Each case ran once, on a machine with neighbours. The ratios are what to look at;
  the absolute figures change from run to run, for Redis as well.
- **Only writes.** Reads, storage, and other databases come with the comparison on a dedicated server, which
  [`benchmarks/comparison`](../../comparison/README.md) prepares.
- **Client and server share the machine.** `redis-benchmark` takes processor time that either database could have
  used.
- **Redis does much more than time series.** This compares only writing points.

## Repeating it

Start the workflow `comparison.yml` on GitHub, or run `benchmarks/comparison/run.py` on your own Linux machine. Please
share what you find.
