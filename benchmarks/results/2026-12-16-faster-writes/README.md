# Nova, VictoriaMetrics, QuestDB and TimescaleDB again, after faster writes, 2026-12-16

The [first comparison](../2026-12-16-four-databases/README.md) once more, with the same day of data, after three
changes that came from [how VictoriaMetrics writes](#what-changed-in-nova): Nova remembers the series that recent
requests named, finds the points of one series by a number, and moves points to disk 10 seconds after they arrive.
Everything else is as before, on another shared cloud machine of the same kind.

- **Nova writes 1.98 million points a second, 1.9 times as many as in the first run**, with 0.92 µs of processor time
  for each point, where it took 1.73 µs.
- **VictoriaMetrics still writes the fastest,** 2.63 million points a second, 1.3 times as fast as Nova, where it was 2.6
  times. It still has no setting that puts every write on disk before confirming it.
- **If nothing may be lost, Nova writes the most:** 1.86 million points a second, 3.6 times QuestDB and 7.0 times
  TimescaleDB with the same promise.
- **Nova now takes the least disk,** 1.2 bytes a point against 1.3 for VictoriaMetrics, because its points are in
  segments within seconds and no longer wait in its log. It still uses the least memory, 81 MB at most against 202 MB
  for VictoriaMetrics.
- **On reads, Nova answers the fastest** in five of the six measures: the hourly averages of one series and of 100
  series, from 1 client and from 8, and every point of one hour from 8 clients. TimescaleDB with its chunks as columns
  answers an hour of one series the fastest from 1 client. VictoriaMetrics answered reads more slowly on this machine
  than in the first run, 140 answers a second for 100 series against 226, so part of that gap is the machine.
- **Every answer was checked.** In each of the 24 rounds, before timing, 50 sample answers were compared with the
  expected values. All were correct.

## What changed in Nova

| Commit | What it does |
| --- | --- |
| `58bf152` | The server keeps the series that recent requests named, in a sixteenth of the memory for request bodies, so a name that comes again isn't parsed, sorted and checked again. Names and labels are shared rather than copied, consecutive points of one series look up its number once, and tables keyed by series numbers hash with a multiply |
| `2dfd8c7` | A segment in memory moves to disk once its first point has waited `max_segment_age_ms`, 10 seconds by default, and not only when it is full |
| `f0032ea` | This comparison gives Nova 12 seconds to move its points to disk before reading, as VictoriaMetrics is flushed and given 5 |

## How it was measured

| | |
| --- | --- |
| Machine | A shared cloud machine: 4 cores of an Intel(R) Xeon(R) Processor @ 2.10GHz, 15.7 GB of memory, Ubuntu 24.04.5 LTS, kernel 6.18.44-fc-v2641, ext4 on a virtual disk |
| Cores | Each database was pinned to cores 0 and 1 with `taskset`, the load tool to cores 2 and 3 |
| Nova | `dev` at `f0032ea`, built in release mode, `--max-memory-bytes 3GiB` |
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
| Nova | 1,984,179 | 1,936,859 to 1,990,115 | 3.7 / 10.7 ms | 0.92 µs | 81 MB |
| VictoriaMetrics | 2,625,613 | 2,612,157 to 2,649,572 | 1.7 / 23.7 ms | 0.73 µs | 202 MB |
| QuestDB | 552,640 | 496,669 to 601,041 | 12.7 / 46.8 ms | 3.74 µs | 816 MB |
| TimescaleDB | 267,978 | 261,443 to 273,594 | 28.8 / 57.2 ms | 7.14 µs | 1,224 MB |
| TimescaleDB, columnstore | 270,723 | 259,732 to 272,995 | 28.4 / 55.5 ms | 7.10 µs | 1,215 MB |

## Writes, nothing lost

Every write is on disk before it is confirmed. VictoriaMetrics has no such setting, so it isn't in this table.

| Database | Points per second, median | Lowest to highest round | Each request, p50 / p99 | Server processor time per point | Most memory |
| --- | ---: | ---: | ---: | ---: | ---: |
| Nova | 1,863,415 | 1,818,443 to 1,879,759 | 4.0 / 11.6 ms | 0.93 µs | 74 MB |
| QuestDB | 524,702 | 506,780 to 547,357 | 12.0 / 47.2 ms | 3.95 µs | 796 MB |
| TimescaleDB | 266,614 | 266,262 to 271,072 | 28.7 / 56.2 ms | 7.00 µs | 1,221 MB |

## What each promise costs

Each setup took 1,000 writes of one point, one at a time, with 1 client, while `strace` counted every call that
pushes data to the disk. A database that loses nothing makes about one per write. This disk took 0.11 ms for a sync of
4 KiB (p99 0.25 ms), far less than a laptop's 4 to 5 ms, so here the promise costs little. On a slower disk
the second table above would look different.

| Database | Setting | Calls that push data to the disk, for 1,000 writes |
| --- | --- | ---: |
| Nova | `--durability fast` | 1 (fdatasync 1) |
| Nova | `--durability group` | 1,000 (fdatasync 1,000) |
| VictoriaMetrics | `-inmemoryDataFlushInterval=1s` | 0 (none) |
| QuestDB | `cairo.commit.mode=adaptive` | 18,099 (sync_file_range 12,016, fdatasync 6,068, msync 6, fsync 9) |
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
| Nova | 0.34 / 0.69 ms | 11,385 | 0.56 / 2.2 ms |
| VictoriaMetrics | 0.40 / 0.94 ms | 8,041 | 0.69 / 5.1 ms |
| QuestDB | 1.3 / 3.1 ms | 1,223 | 6.2 / 11.2 ms |
| TimescaleDB | 0.51 / 0.78 ms | 3,706 | 1.6 / 9.3 ms |
| TimescaleDB, columnstore | 0.20 / 0.44 ms | 10,016 | 0.58 / 3.4 ms |

### One series, hourly averages

The average of each hour of one series over the day: 24 values from 8,640 points.

| Database | 1 client, p50 / p99 | 8 clients, answers per second | 8 clients, p50 / p99 |
| --- | ---: | ---: | ---: |
| Nova | 0.22 / 0.42 ms | 15,751 | 0.47 / 1.5 ms |
| VictoriaMetrics | 0.38 / 0.59 ms | 7,729 | 0.88 / 5.6 ms |
| QuestDB | 3.4 / 5.6 ms | 358 | 21.7 / 37.8 ms |
| TimescaleDB | 7.7 / 9.2 ms | 243 | 30.8 / 114 ms |
| TimescaleDB, columnstore | 0.88 / 1.1 ms | 2,219 | 2.5 / 17.3 ms |

### 100 series, hourly averages

The same for each of the 100 series of one region: 2,400 values from 864,000 points.

| Database | 1 client, p50 / p99 | 8 clients, answers per second | 8 clients, p50 / p99 |
| --- | ---: | ---: | ---: |
| Nova | 9.1 / 11.9 ms | 253 | 31.3 / 47.5 ms |
| VictoriaMetrics | 10.1 / 16.4 ms | 140 | 54.7 / 103 ms |
| QuestDB | 28.5 / 41.2 ms | 61 | 127 / 204 ms |
| TimescaleDB | 931 / 999 ms | 2 | 2,839 / 4,617 ms |
| TimescaleDB, columnstore | 90.7 / 105 ms | 20 | 376 / 646 ms |

## Disk

The whole data folder, logs included, a minute after the same load in one more round of its own, as space allocated
on disk.

| Setup | Data folder | Per point |
| --- | ---: | ---: |
| Nova | 10 MB | 1.2 B |
| VictoriaMetrics | 11 MB | 1.3 B |
| QuestDB | 960 MB | 116.5 B |
| TimescaleDB | 2,182 MB | 264.8 B |
| TimescaleDB, columnstore | 1,130 MB | 137.1 B |

In the first run Nova's folder held 35 MB, most of it a log whose points were still in memory. Now they are in a
segment 10 seconds after they arrive, and the log that held them is gone.

## What this doesn't show

- **A shared machine, with the load tool on it.** The ratios say more than the absolute figures, which will differ on
  a dedicated server.
- **A fast virtual disk.** Syncs took 0.11 ms, so the promise to lose nothing was cheap for everyone. On a laptop or a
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
