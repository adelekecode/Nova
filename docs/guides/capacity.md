# Plan memory, disk, and processors

This guide works out what a server needs for a given load, from four numbers that you know or can estimate. It ends
with two examples. The measurements come from shared machines with four cores, GitHub's ubuntu-24.04 runners, with
the release build of `nova-server` and [scripts/capacity.py](../../scripts/capacity.py), which checks most of these
numbers against this guide. A machine of your own may need less.

## What you need to know

| | Example | Where it counts |
| --- | --- | --- |
| How many series | 100,000 | Memory |
| How many labels a series has, and how long they are | 3, such as `host`, `region`, and `service` | Memory and disk |
| How often each series gets a point | Every 10 seconds | Disk and processors |
| How long points are kept | 30 days, the [retention](expiry.md) | Disk |

The number of points per second is the series divided by the interval: 100,000 series every 10 seconds make 10,000
points per second.

## Memory

`max_memory_bytes`, 2 GiB by default, limits what Nova counts for series and points. Nova lowers it by itself on a
smaller machine, see [running a server](../OPERATIONS.md#when-memory-gets-short). These take memory:

| What | How much |
| --- | --- |
| Each series, with its name and labels | About 600 bytes with 3 short labels, and about 1,350 with 8 labels such as Kubernetes adds |
| Points that aren't on disk yet | At most 32 bytes each. A segment moves to disk after 1,000,000 points, 64 MiB, or 10 seconds, so this is at most about 32 MiB while the disk keeps up |
| Writing a segment, or merging segments | About 400 bytes for each series in it, while it runs. A merge counts each series once, however many of its segments have it. A segment can be written while a merge runs, so with every series in both, up to 800 bytes for each series |
| The index of each segment on disk | About 110 bytes for each series in it, while the segment has fewer than 4,096 points of the series, as most do, and 80 more for each further 4,096. Merging makes one segment of several, so the sum falls |
| Queries | Up to `max_query_memory_bytes`, 256 MiB, for each query that runs at once. Only while they run, and not counted in `max_memory_bytes` |

The bytes for each series come from the index's own estimate, which counts every name once, however many series share
it. Longer labels take more. `/status` shows what Nova counts as `memory_bytes`.

**Set `max_memory_bytes` to at least 2.7 times what the series take.** Series can use three quarters of it, and each
counts twice there, because files need an index of them too. Beyond that, a write that would create a series is refused
with `SERIES_MEMORY_LIMIT`. With 64 MiB, that was after 42,000 series with 3 labels, or 19,000 with 8.

**Plan for twice `max_memory_bytes`.** The process takes more than the points and series that this limits: the program,
its threads, queries and answers, and memory that was freed but not yet given back. In eight tests on Linux, each of
five minutes with 1 GiB, 250,000 new series, writes and queries, the limit was 256 MiB. Nova mostly took about 230 MiB,
no more than 304 MiB in 95 of 100 samples, and 390 MiB at most, one and a half times the limit. With larger limits it
stayed below the limit. In four capacity runs from 26 to 28 December 2026, on machines with 16 GiB, with series of 8
labels, writes at 10,000 and then 66,667 points per second, merges and, in the last three, two clients asking what a
dashboard asks, the highest resident memory was:

| `max_memory_bytes` | Series | Highest resident memory |
| --- | --- | --- |
| 1 GiB | 250,000 | 752 to 809 MiB, 0.73 to 0.79 times the limit |
| 2 GiB | 500,000 | 1,301 to 1,416 MiB, 0.64 to 0.69 times |
| 4 GiB | 1,000,000 | 2,022 to 2,387 MiB, 0.49 to 0.58 times |

Twice the limit leaves room for more queries and larger answers than these.

A start reads the index of every segment, and looks up each series in it, so its time grows with the series, and
with the segments that they are in. After a clean stop, 250,000 series in 9 or 10 segments took 3.3 to 4.8 seconds,
500,000 in 3 to 6 took 3.3 to 4.7, and 1,000,000 in 4 to 7 took 7.8 to 9.0. Once merging had left 12 segments of
500,000 series, a start took 8.8. Plan about 5 seconds for up to 500,000 series and 10 for 1,000,000, and more while
`disk_segments` in `/status`, or the metric `nova_segments`, is high. See [RFC 0025](../rfcs/0025-store-the-index.md).

## Disk

| What | How much |
| --- | --- |
| Each point in segments | 1.4 to 2 bytes for its time and value, measured with the three kinds of data of `nova-bench`. Values that change little take less, and values with full precision about 6 bytes |
| Names and indexes | Each name once in each segment file, and an index of its blocks. Merging puts many points under one name. A database with 2,000 series and a day of points every 20 seconds took 34 MB, 3.9 bytes for each point with everything |
| The log | Points that aren't in a segment yet, each with the name of its series: about 70 bytes for a point with 3 short labels, and 210 with 8. A log is deleted once its points are in segments |
| Logs for replicas | With `replication`, up to `replication_log_bytes` more: 4 GiB by default |

Multiply: points per second × seconds of retention × bytes per point. Use 2 bytes per point for many points in each
series and 4 for few, until you have measured your own data. Expired points leave the disk within minutes if much of
a file has expired, and after about a day otherwise, so add a day to the retention.

**Then add room that Nova needs to work:**

- `warn_free_disk_bytes`: 5 GiB by default, but at most 15% of the disk. Below it Nova warns.
- `min_free_disk_bytes`: 512 MiB by default, but at most 5% of the disk. Below it writes are refused.
- Merging writes a new file before it deletes the old ones, and needs up to 4 GiB above that limit. Without the room, it
  waits, and points stay in more files. Deleting or expiring points in a file that still has others needed writes it
  again, which takes as much again as that file for a while.

[When the disk is full](full-disk.md) says what happens below each limit.

**Backups** go to another disk. A complete backup is about as large as the database, so that disk needs the database
times the number of backups that you keep, see [running a server](../OPERATIONS.md#backups). A **replica** needs the
same disk as its primary.

## Processors

**Plan a quarter of one core for 10,000 points per second, half a core for 66,667 points per second with 250,000
series, and one and a half cores with 500,000 to 1,000,000, and then a core for each query that runs at once.** The
cost of each point usually grows with the series, so plan by both. The processor time of the whole process while
writing, in four capacity runs from 26 to 28 December 2026:

| Series | 10,000 points per second | 66,667 points per second |
| --- | --- | --- |
| 250,000 | 0.09 to 0.14 of a core | 0.29 to 0.47 |
| 500,000 | 0.14 to 0.18 | 0.71 to 0.99 |
| 1,000,000 | 0.14 to 0.25 | 0.69 to 1.20 |

The same build differed by up to half from one run to the next on these shared machines. On one machine, two builds
from 26 and 28 December that took turns in three rounds differed by at most 3% in the median of every row, so compare
builds that way, not across runs.

| What | How much |
| --- | --- |
| Taking points | Processor time for each point, in batches: 2 to 3.5 µs with 250,000 series, 3 to 4.5 with 500,000, and 2.5 to 5.5 with 1,000,000. Each point looks up its series, and on most machines a larger index cost more for each lookup, but on one, 1,000,000 series cost no more than 250,000. The machine decides about as much as the series. So one core takes about 200,000 to 300,000 points per second with 250,000 series, for taking them alone |
| Moving points to disk, and merging | One thread of its own, apart from writes. About 10 µs for each series in each segment. The whole process less taking points was 0.07 to 0.13 of a core at 10,000 points per second with 250,000 or 500,000 series, and 0.19 with 1,000,000; at 66,667 points per second 0.16 to 0.25 with 250,000 series and 0.50 to 0.67 with 500,000. With 1,000,000 series at that rate, the thread was busy almost all the time, so the two can't be measured apart |
| Queries | `max_concurrent_queries` run at once, by default one less than the cores, but at least 4. Each uses one core. A query selects at most `max_query_series` series, 10,000 by default, and is refused with `SERIES_LIMIT` beyond that, even if it only groups them. Raise it if a dashboard groups more series of one metric |

Each segment holds at most 10 seconds of points, so with many series, moving points to disk costs more than taking
them. A segment has an entry for each series with a point in it, and merging writes those entries again. At 10,000
points per second, a segment has 100,000 series with one point each, however many series there are. With fewer series
than the points of 10 seconds, each series has several points in a segment, and the cost for each point falls.

**With many series, the thread that moves points to disk is the limit, long before the cores are.** It is one thread,
and more cores don't make it faster. With 1,000,000 series and 66,667 points per second it was busy most of the time;
a point every 10 seconds from each of 1,000,000 series, 100,000 per second, would fill it, by the same measurements.
Then segments wait in memory to be written: `segments_waiting` in `/status`, and the metric `nova_segments_waiting`,
stay above 1, and `memory_bytes` rises. Once it reaches `max_memory_bytes`, writes wait until a segment is on disk, so
answers to writes come later and Nova takes points only as fast as that thread writes them. They aren't refused for
this; `nova_memory_wait_seconds_total` counts how long they waited. Alert on `nova_segments_waiting` above 1 for
minutes, and plan fewer series for each server where it stays there.

Writes in batches cost less for each point than one point per request. The
[benchmarks](../../benchmarks/README.md) have the details.

## Connections

`max_connections` allows 10,000 at once by default. Each needs a file handle. Nova also needs 17 for each of
`max_concurrent_queries`, and 256 for its own files, so it raises its limit for open files at the start. Under systemd,
`LimitNOFILE` sets the most it can get. If that is less, Nova allows fewer connections and the log says how many.

## The disk's speed

With the default durability, writes don't wait for the disk to synchronize. Measured on GitHub's machines with the
disk limited, while 64 clients wrote 10,000 points per second and segments of 1.2 GiB were merged:

| Disk | Slowest of 100 writes | Slowest write |
| --- | --- | --- |
| 20 MB/s, 200 operations per second | 0.4 to 1.2 ms | 186 to 241 ms |
| 125 MB/s, 3,000 operations per second | 0.2 to 0.9 ms | 20 to 63 ms |

Nova writes large files in parts of 4 MiB, and synchronizes each part, so that no write waits for a whole file. On a
disk of 20 MB/s, one part takes about 200 ms, and a write that starts a new log while a part is on its way waits for it.
With `durability = "always"` or `"group"`, each write waits for a synchronization, so the disk's time for one counts for
every write, and so does a part of a merge that the synchronization waits behind. With `always`, one client writing 100
times per second:

| Disk | Slowest of 100 writes, without and with merges | Slowest write, without and with merges |
| --- | --- | --- |
| 20 MB/s, 200 operations per second | 0.8 and 54 ms | 16 and 264 ms |
| 125 MB/s, 3,000 operations per second | 1.4 and 1.4 ms | 19 and 18 ms |

So on a disk as slow as the first, merges make `always` much slower, and `fast` is the better choice. Where nothing may
be lost, use `group`: it makes the same promise as `always`, and writes share their syncs instead of each waiting for
one of its own.

With `group` and 64 clients writing 500 times per second, each write waits for a synchronization that several share:

| Disk | Slowest of 100 writes, without and with merges | Slowest write, without and with merges |
| --- | --- | --- |
| 20 MB/s, 200 operations per second | 253 and 288 ms | 459 and 751 ms |
| 125 MB/s, 3,000 operations per second | 3.9 and 3.8 ms | 23 and 22 ms |

Reads of older points from the disk share its operations with the synchronizations. In the same runs, one client read
about 100 older points at a time, one request after another. On the slow disk, `always` then fell behind: the slowest
of 100 writes waited 1.3 to 1.5 seconds. The reads themselves stayed fast, 0.35 ms for 99 of 100, and up to 194 ms
while a merge wrote. On a disk as slow as the first, use `fast`, and leave room for what reads from it.

## Two examples

**100,000 series with 3 labels, every 10 seconds, kept for 30 days:**

- Memory: 100,000 × 600 bytes for the series, 32 MiB for points, and 40 MB while a merge runs, so about 130 MB that Nova
  counts. 2.7 times the 60 MB of the series is 162 MB, and on Linux with 1 GiB, Nova sets `max_memory_bytes` to 256 MiB
  by itself. Twice that is 512 MiB, so 1 GiB is enough.
- Disk: 10,000 points per second × 31 days × 2 to 4 bytes is 54 to 107 GB. With the room to work, at least 120 GB.
- Processors: with 250,000 series at 10,000 points per second, measured were 0.09 to 0.14 of one core for writing,
  and with fewer series it costs less. Plan a fifth of a core. Two cores leave the rest to queries.

**1,000,000 series with 8 labels, every 15 seconds, kept for 15 days:**

- Series: raise `max_series`, which is 1,000,000, and `max_series_per_metric` and `max_values_per_label`, which are
  100,000, if one metric or one label has more.
- Memory: 1,000,000 × 1,350 bytes is 1.35 GB for the series, and a merge of all of them takes 400 MB more, 800 MB
  while a segment of all of them is written during it. 2.7 times the series is 3.6 GB, so set `max_memory_bytes` to 4
  GiB. With the default of 2 GiB, Nova would refuse new series after about 600,000. Twice 4 GiB is 8 GiB of memory.
  Measured with these series, the highest resident memory was 2,022 to 2,387 MiB, while writing at this rate,
  merging and answering dashboard queries. In the last run, writing and merging segments took at most 440 bytes for
  each series.
- Disk: 66,667 points per second × 16 days × 2 to 4 bytes is 184 to 369 GB, so a disk of at least 400 GB.
- Processors: at 66,667 points per second with 1,000,000 series, measured were 0.69 to 1.20 of one core for writing.
  Plan one and a half cores, plus queries: four cores or more. The thread that moves points to disk is then busy most
  of the time, see above.

## Check it

Start with the estimate, then watch the server under its real load for a few days. `/status` and `/metrics` on the
[status address](../OPERATIONS.md#monitoring) show:

- `memory_bytes` against `max_memory_bytes`, and `memory_level`, which says `no` while memory isn't short, or
  `nova_memory_level`, which is 0 then;
- `series` against `max_series`;
- `nova_disk_free_bytes`, and how fast it falls;
- [problems](problems/README.md), such as one that says the disk is filling up or that merging waits for room.
