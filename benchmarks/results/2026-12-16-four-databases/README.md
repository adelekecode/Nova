# Nova, VictoriaMetrics, QuestDB and TimescaleDB, 2026-12-16

Nova next to three time-series databases, on one machine, with the same data, the same load and the same questions.
Each database that can make both promises about a power failure was measured with both. This ran on a shared cloud
machine, so it shows how the four compare, and a dedicated server will give the final figures.

- **VictoriaMetrics writes the fastest,** 2.6 times as fast as Nova, with the least processor time and the least disk.
  It has no setting that puts every write on disk before confirming it.
- **If nothing may be lost, Nova writes the most:** 1.06 million points a second, 2.1 times QuestDB and 3.9 times
  TimescaleDB with the same promise. Keeping the promise cost Nova almost nothing here, because this disk syncs in
  0.09 ms.
- **Nova uses the least memory,** 73 MB at most against 211 MB for VictoriaMetrics and about 1 GB for the other two.
- **On reads,** TimescaleDB with its chunks as columns answers an hour of one series the fastest, and VictoriaMetrics
  answers the hourly averages of one series and of 100 series the fastest. Nova is second on those two and third on
  the first, and ahead of QuestDB and TimescaleDB as it stores rows by default on all three.
- **Every answer was checked.** In each of the 24 rounds, before timing, 50 sample answers were compared with the
  expected values. All were correct.

## How it was measured

| | |
| --- | --- |
| Machine | A shared cloud machine: 4 cores of an Intel(R) Xeon(R) Processor @ 2.30GHz, 15.7 GB of memory, Ubuntu 24.04.5 LTS, kernel 6.18.44-fc-v2641, ext4 on a virtual disk |
| Cores | Each database was pinned to cores 0 and 1 with `taskset`, the load tool to cores 2 and 3 |
| Nova | `dev` at `a3569ad`, built in release mode, `--max-memory-bytes 3GiB` |
| VictoriaMetrics | 1.158.0, the single-node release binary, `-retentionPeriod=100y` |
| QuestDB | 10.3.0, the release with its own Java runtime. The table `cpu` is created first, with `host` as an indexed `SYMBOL`, `region` as a `SYMBOL`, partitions of a day and WAL, as its documentation recommends for columns that queries filter on |
| TimescaleDB | 2.32.3 on PostgreSQL 16, built from its tag, set up by `timescaledb-tune --memory 6GB --cpus 2`. A hypertable with chunks of a day and indexes on `(host, ts)` and `(region, ts)` |
| Data | 1,000 series of the metric `cpu`, each with a `host` and one of 10 `region`s, one point every 10 seconds for one day from 2026-12-01: 8,640,000 points. The values are a random walk between 0 and 100 with two decimals, the same in every round |
| Writes | 8 clients, each request 1,000 points of one moment, as fast as the database took them. Each database got its own format: Nova `/v1/write`, VictoriaMetrics the Prometheus text format, QuestDB the InfluxDB line protocol over HTTP, TimescaleDB `COPY` |
| Reads | After the data settled, three questions, first from 1 client and then from 8, each after a warm-up |
| Rounds | 3 per setup, on a fresh database each time, in alternating order. Figures are medians, with the lowest and highest round where it helps |
| Processor and memory | Of the database's whole process tree, read from `/proc`: processor time over the load, and the highest proportional memory (PSS), read twice a second |
| Tools | [`benchmarks/comparison/tsload`](../../comparison/tsload) loads, checks and asks; [`benchmarks/comparison/http_compare.py`](../../comparison/http_compare.py) starts each database and measures it. Every round is one JSON file in this folder, and `summary.json` brings them together |

InfluxDB isn't here, because its download was blocked from this machine. It should be added on the dedicated server.

## Writes, a second may be lost

Writes reach the disk about once a second. TimescaleDB with columns is the same setup, with its chunks turned into
columns after the load, so its writes are the same as TimescaleDB's.

| Database | Points per second, median | Lowest to highest round | Each request, p50 / p99 | Server processor time per point | Most memory |
| --- | ---: | ---: | ---: | ---: | ---: |
| Nova | 1,060,820 | 1,028,650 to 1,142,860 | 7.1 / 17.6 ms | 1.73 µs | 73 MB |
| VictoriaMetrics | 2,795,299 | 2,759,167 to 3,007,531 | 1.6 / 22.4 ms | 0.67 µs | 211 MB |
| QuestDB | 515,146 | 511,796 to 579,860 | 13.2 / 42.3 ms | 3.99 µs | 950 MB |
| TimescaleDB | 259,281 | 252,041 to 274,261 | 29.6 / 59.8 ms | 7.41 µs | 1,217 MB |
| TimescaleDB, columnstore | 251,811 | 239,491 to 268,868 | 30.5 / 61.3 ms | 7.58 µs | 1,221 MB |

## Writes, nothing lost

Every write is on disk before it is confirmed. VictoriaMetrics has no such setting, so it isn't in this table.

| Database | Points per second, median | Lowest to highest round | Each request, p50 / p99 | Server processor time per point | Most memory |
| --- | ---: | ---: | ---: | ---: | ---: |
| Nova | 1,056,370 | 990,664 to 1,089,761 | 7.2 / 15.4 ms | 1.66 µs | 70 MB |
| QuestDB | 504,983 | 480,899 to 656,824 | 14.1 / 46.5 ms | 4.05 µs | 1,008 MB |
| TimescaleDB | 267,559 | 246,128 to 270,023 | 29.1 / 54.7 ms | 6.95 µs | 1,218 MB |

## What each promise costs

Each setup took 1,000 writes of one point, one at a time, with 1 client, while `strace` counted every call that
pushes data to the disk. A database that loses nothing makes about one per write. This disk took 0.09 ms for a sync of
4 KiB (p99 0.19 ms), far less than a laptop's 4 to 5 ms, so here the promise costs little. On a slower disk
the second table above would look different.

| Database | Setting | Calls that push data to the disk, for 1,000 writes |
| --- | --- | ---: |
| Nova | `--durability fast` | 1 (fdatasync 1) |
| Nova | `--durability group` | 1,000 (fdatasync 1,000) |
| VictoriaMetrics | `-inmemoryDataFlushInterval=1s` | 0 (none) |
| QuestDB | `cairo.commit.mode=adaptive` | 18,109 (sync_file_range 12,016, fdatasync 6,078, msync 6, fsync 9) |
| QuestDB | adaptive, `cairo.adaptive.commit.group.window=0` | 20,036 (sync_file_range 12,016, fdatasync 7,003, msync 1,008, fsync 9) |
| TimescaleDB | `synchronous_commit=off` | 8 (fdatasync 4, fsync 4) |
| TimescaleDB | `synchronous_commit=on`, the default | 1,004 (fdatasync 1,000, fsync 4) |

QuestDB maps its files into memory and writes them out on its own, so it makes many calls in both setups, and its
group window of 0 adds about two per write.

## Reads

### One series, one hour

Every point of one series over one hour: 360 points.

| Database | 1 client, p50 / p99 | 8 clients, answers per second | 8 clients, p50 / p99 |
| --- | ---: | ---: | ---: |
| Nova | 0.52 / 0.88 ms | 9,284 | 0.66 / 3.53 ms |
| VictoriaMetrics | 0.49 / 1.26 ms | 8,409 | 0.70 / 4.64 ms |
| QuestDB | 1.49 / 2.96 ms | 1,107 | 7.20 / 15.5 ms |
| TimescaleDB | 0.63 / 1.01 ms | 2,953 | 2.21 / 9.44 ms |
| TimescaleDB, columnstore | 0.17 / 0.36 ms | 10,677 | 0.48 / 3.25 ms |

### One series, hourly averages

The average of each hour of one series over the day: 24 values from 8,640 points.

| Database | 1 client, p50 / p99 | 8 clients, answers per second | 8 clients, p50 / p99 |
| --- | ---: | ---: | ---: |
| Nova | 0.41 / 0.66 ms | 9,655 | 0.73 / 2.04 ms |
| VictoriaMetrics | 0.39 / 0.75 ms | 10,481 | 0.62 / 3.97 ms |
| QuestDB | 4.08 / 6.69 ms | 235 | 33.7 / 51.4 ms |
| TimescaleDB | 9.92 / 12.5 ms | 204 | 29.8 / 133 ms |
| TimescaleDB, columnstore | 0.71 / 0.98 ms | 2,498 | 2.35 / 12.8 ms |

### 100 series, hourly averages

The same for each of the 100 series of one region: 2,400 values from 864,000 points.

| Database | 1 client, p50 / p99 | 8 clients, answers per second | 8 clients, p50 / p99 |
| --- | ---: | ---: | ---: |
| Nova | 12.7 / 16.8 ms | 182 | 43.3 / 67.9 ms |
| VictoriaMetrics | 7.43 / 13.0 ms | 226 | 34.5 / 61.0 ms |
| QuestDB | 32.2 / 50.3 ms | 55 | 138 / 361 ms |
| TimescaleDB | 778 / 922 ms | 3 | 3,124 / 3,875 ms |
| TimescaleDB, columnstore | 70.6 / 80.3 ms | 24 | 344 / 671 ms |

## Disk

The whole data folder, logs included, a minute after the same load in one more round of its own, as space allocated
on disk.

| Setup | Data folder | Per point |
| --- | ---: | ---: |
| Nova | 35 MB | 4.2 B |
| VictoriaMetrics | 11 MB | 1.3 B |
| QuestDB | 963 MB | 116.9 B |
| TimescaleDB | 2,181 MB | 264.6 B |
| TimescaleDB, columnstore | 1,130 MB | 137.1 B |

QuestDB and TimescaleDB keep write-ahead logs and space set aside in advance, which a server running longer trims or
reuses, so their data alone takes less. TimescaleDB's columns halve its folder here.

## What this doesn't show

- **A shared machine, with the load tool on it.** The ratios say more than the absolute figures, which will differ on
  a dedicated server.
- **A fast virtual disk.** Syncs took 0.09 ms, so the promise to lose nothing was cheap for everyone. On a laptop or a
  slower disk, the gap between the two promises grows.
- **Data that fits in memory.** One day of 1,000 series. More series, longer ranges or data larger than memory may
  change the order.
- **Each database as recommended, not tuned further.** TimescaleDB's rowstore is its default; its columnstore is shown
  as well because it suits these questions better.
- **No InfluxDB**, for the reason above.
- **No recovery time, and no p95 or p999.** The round files also hold p90 and the slowest request. Recovery after a
  crash and the higher percentiles belong to the run on the dedicated server.

## Repeating it

With the four databases installed, build the load tool and run every setup three times, then the counts, the disk
and the summary:

```sh
cargo build --release
cd benchmarks/comparison/tsload && go build -o ~/bin/tsload . && cd ../../..
python3 benchmarks/comparison/http_compare.py disk --results results
python3 benchmarks/comparison/http_compare.py promise --dbs ~/dbs --results results
python3 benchmarks/comparison/http_compare.py run --dbs ~/dbs --results results --rounds 3
python3 benchmarks/comparison/http_compare.py size --dbs ~/dbs --results results
python3 benchmarks/comparison/http_compare.py report results
```

`--dbs` is the folder with the unpacked releases of VictoriaMetrics and QuestDB, as the top of `http_compare.py`
describes. TimescaleDB goes into the system's PostgreSQL 16, and `nova-server` comes from `target/release`.
