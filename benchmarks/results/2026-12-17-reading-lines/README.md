# Nova, VictoriaMetrics, QuestDB and TimescaleDB again, after reading lines from their end, 2026-12-17

[The comparison after faster writes](../2026-12-16-faster-writes/README.md) once more, with the same day of data,
after [one more change](#what-changed-in-nova): Nova reads the series of a line from its end and finds repeated series
by the hash of their names. Everything else is as before, on the same kind of shared cloud machine.

- **Nova now writes the most when a second may be lost:** 2.53 million points a second against 2.42 million for
  VictoriaMetrics, 4% more. The lead is narrow. Nova wrote more in two of the three rounds; in the first, which was
  slower for both, VictoriaMetrics wrote 2% more. Nova took 0.73 µs of processor time for each point against 0.78 µs.
- **If nothing may be lost, Nova writes 2.26 million points a second,** 4.6 times QuestDB and 9.9 times TimescaleDB
  with the same promise. VictoriaMetrics still has no setting that puts every write on disk before confirming it.
- **Nova still takes the least disk and memory:** 1.2 bytes a point against 1.3 for VictoriaMetrics, and 56 MB of
  memory at most against 223 MB.
- **On reads, Nova answers the fastest** in four of the six measures: the hourly averages of one series from 1 client
  and from 8, every point of one hour from 8 clients, and the hourly averages of 100 series from 8 clients.
  TimescaleDB with its chunks as columns answers an hour of one series the fastest from 1 client, and VictoriaMetrics
  answers 100 series from 1 client in 9.4 ms at the median against 9.8 ms for Nova, though Nova's p99 is lower. The
  read path didn't change, so these differences are within what varies between runs.
- **Every answer was checked.** In each of the 24 rounds, before timing, 50 sample answers were compared with the
  expected values. All were correct.

## What changed in Nova

The changes of [the run before](../2026-12-16-faster-writes/README.md#what-changed-in-nova), and one more:

| Commit | What it does |
| --- | --- |
| `fb639a0` | The time and the value are the last two words of a line, and neither can hold a space, so a series that recent requests named is found from the end of the line without reading its name word by word. The hash of the text is worked out once for the request's own table and the series that recent requests named. Series that one request names more than once are found by the hash of their names rather than by sorting the names. On this load, that took about 13% less processor time for each point |

## How it was measured

| | |
| --- | --- |
| Machine | A shared cloud machine: 4 cores of an Intel(R) Xeon(R) Processor at 2.10 GHz, 15.7 GB of memory, Ubuntu 24.04.5 LTS, ext4 on a virtual disk. Every round ran on it without a restart. `machine.json` says more |
| Cores | Each database was pinned to cores 0 and 1 with `taskset`, the load tool to cores 2 and 3 |
| Nova | `dev` at `fb639a0`, built in release mode, `--max-memory-bytes 3GiB` |
| VictoriaMetrics | 1.158.0, the single-node release binary, `-retentionPeriod=100y` |
| QuestDB | 10.3.0, the release with its own Java runtime. The table `cpu` is created first, with `host` as an indexed `SYMBOL`, `region` as a `SYMBOL`, partitions of a day and WAL, as its documentation recommends for columns that queries filter on |
| TimescaleDB | 2.32.3 on PostgreSQL 16, built from its tag, set up by `timescaledb-tune --memory 6GB --cpus 2`. A hypertable with chunks of a day and indexes on `(host, ts)` and `(region, ts)` |
| Data | 1,000 series of the metric `cpu`, each with a `host` and one of 10 `region`s, one point every 10 seconds for one day from 2026-12-01: 8,640,000 points. The values are a random walk between 0 and 100 with two decimals, the same in every round |
| Writes | 8 clients, each request 1,000 points of one moment, as fast as the database took them. Each database got its own format: Nova `/v1/write`, VictoriaMetrics the Prometheus text format, QuestDB the InfluxDB line protocol over HTTP, TimescaleDB `COPY` |
| Reads | After the data settled (VictoriaMetrics is flushed and given 5 seconds, Nova is given 12 and then waits until no segment waits for the disk), three questions, first from 1 client and then from 8, each after a warm-up |
| Rounds | 3 per setup, on a fresh database each time, in alternating order. Figures are medians, with the lowest and highest round where it helps |
| Processor and memory | Of the database's whole process tree, read from `/proc`: processor time over the load, and the highest proportional memory (PSS), read twice a second |
| Tools | [`benchmarks/comparison/tsload`](../../comparison/tsload) loads, checks and asks; [`benchmarks/comparison/http_compare.py`](../../comparison/http_compare.py) starts each database and measures it. Every round is one JSON file in this folder, and `summary.json` brings them together |

InfluxDB isn't here, because its download was blocked from this machine. It should be added on the dedicated server.

## Writes, a second may be lost

Writes reach the disk about once a second. TimescaleDB with columns is the same setup, with its chunks turned into
columns after the load, so its writes are the same as TimescaleDB's.

| Database | Points per second, median | Lowest to highest round | Each request, p50 / p99 | Server processor time per point | Most memory |
| --- | ---: | ---: | ---: | ---: | ---: |
| Nova | 2,525,754 | 2,111,162 to 2,537,367 | 2.9 / 11.4 ms | 0.73 µs | 56 MB |
| VictoriaMetrics | 2,421,271 | 2,160,416 to 2,508,131 | 1.9 / 24.0 ms | 0.78 µs | 223 MB |
| QuestDB | 501,390 | 469,465 to 512,593 | 12.4 / 57.1 ms | 4.15 µs | 1,078 MB |
| TimescaleDB | 226,364 | 217,301 to 232,562 | 34.0 / 62.7 ms | 8.42 µs | 1,289 MB |
| TimescaleDB, columnstore | 229,343 | 215,552 to 236,012 | 33.6 / 63.3 ms | 8.30 µs | 1,288 MB |

## Writes, nothing lost

Every write is on disk before it is confirmed. VictoriaMetrics has no such setting, so it isn't in this table.

| Database | Points per second, median | Lowest to highest round | Each request, p50 / p99 | Server processor time per point | Most memory |
| --- | ---: | ---: | ---: | ---: | ---: |
| Nova | 2,258,192 | 2,128,255 to 2,309,550 | 3.3 / 9.6 ms | 0.74 µs | 55 MB |
| QuestDB | 486,133 | 438,855 to 500,962 | 13.8 / 54.8 ms | 4.31 µs | 1,070 MB |
| TimescaleDB | 228,677 | 222,173 to 229,589 | 34.1 / 66.2 ms | 8.18 µs | 1,286 MB |

## What each promise costs

Each setup took 1,000 writes of one point, one at a time, with 1 client, while `strace` counted every call that
pushes data to the disk. A database that loses nothing makes about one per write. This disk took 0.14 ms for a sync of
4 KiB (p99 0.46 ms), far less than a laptop's 4 to 5 ms, so here the promise costs little. On a slower disk
the second table above would look different.

| Database | Setting | Calls that push data to the disk, for 1,000 writes |
| --- | --- | ---: |
| Nova | `--durability fast` | 2 (fdatasync 2) |
| Nova | `--durability group` | 1,000 (fdatasync 1,000) |
| VictoriaMetrics | `-inmemoryDataFlushInterval=1s` | 0 (none) |
| QuestDB | `cairo.commit.mode=adaptive` | 18,127 (sync_file_range 12,016, fdatasync 6,096, msync 6, fsync 9) |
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
| Nova | 0.62 / 1.2 ms | 9,563 | 0.65 / 3.4 ms |
| VictoriaMetrics | 0.56 / 1.4 ms | 7,318 | 0.78 / 5.3 ms |
| QuestDB | 1.6 / 3.5 ms | 986 | 7.9 / 12.7 ms |
| TimescaleDB | 0.68 / 1.1 ms | 2,781 | 2.1 / 11.5 ms |
| TimescaleDB, columnstore | 0.21 / 0.49 ms | 8,646 | 0.65 / 3.8 ms |

### One series, hourly averages

The average of each hour of one series over the day: 24 values from 8,640 points.

| Database | 1 client, p50 / p99 | 8 clients, answers per second | 8 clients, p50 / p99 |
| --- | ---: | ---: | ---: |
| Nova | 0.29 / 0.91 ms | 13,609 | 0.53 / 1.9 ms |
| VictoriaMetrics | 0.56 / 0.95 ms | 6,943 | 0.92 / 4.8 ms |
| QuestDB | 4.3 / 6.2 ms | 286 | 27.8 / 41.8 ms |
| TimescaleDB | 11.3 / 13.8 ms | 187 | 39.7 / 163 ms |
| TimescaleDB, columnstore | 0.98 / 1.3 ms | 2,059 | 2.9 / 16.5 ms |

### 100 series, hourly averages

The same for each of the 100 series of one region: 2,400 values from 864,000 points.

| Database | 1 client, p50 / p99 | 8 clients, answers per second | 8 clients, p50 / p99 |
| --- | ---: | ---: | ---: |
| Nova | 9.8 / 13.1 ms | 240 | 31.9 / 51.5 ms |
| VictoriaMetrics | 9.4 / 15.6 ms | 173 | 44.8 / 86.8 ms |
| QuestDB | 32.0 / 55.5 ms | 49 | 156 / 274 ms |
| TimescaleDB | 916 / 971 ms | 2 | 2,806 / 4,761 ms |
| TimescaleDB, columnstore | 86.5 / 97.8 ms | 20 | 404 / 769 ms |

## Disk

The whole data folder, logs included, a minute after the same load in one more round of its own, as space allocated
on disk.

| Setup | Data folder | Per point |
| --- | ---: | ---: |
| Nova | 10 MB | 1.2 B |
| VictoriaMetrics | 11 MB | 1.3 B |
| QuestDB | 1,089 MB | 126.0 B |
| TimescaleDB | 2,290 MB | 265.1 B |
| TimescaleDB, columnstore | 1,185 MB | 137.1 B |

## What this doesn't show

- **A shared machine, with the load tool on it.** The ratios say more than the absolute figures, which will differ on
  a dedicated server.
- **A fast virtual disk.** Syncs took 0.14 ms, so the promise to lose nothing was cheap for everyone. On a laptop or a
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
