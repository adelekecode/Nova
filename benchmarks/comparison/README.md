# Comparing Nova with other databases

**The full comparison needs a dedicated Linux server, and hasn't run on one yet.** The part with Redis has run on shared
machines, writes and reads: [Nova and Redis, 2026-12-17](../results/2026-12-17-redis-comparison/README.md), on a cloud
machine, and [writes only, 2026-12-16](../results/2026-12-16-redis-comparison/README.md), on GitHub. Writes and
reads next to VictoriaMetrics, QuestDB and TimescaleDB have run on a shared cloud machine, with
[`http_compare.py`](http_compare.py) and [`tsload`](tsload):
[four databases, 2026-12-16](../results/2026-12-16-four-databases/README.md), and
[again after faster writes](../results/2026-12-16-faster-writes/README.md), and
[after reading lines from their end](../results/2026-12-17-reading-lines/README.md). Other numbers
that Nova has published come from a [laptop](#what-has-to-be-measured-again).

The rules are simple: the same data, the same limits, and the same promise about a loss of power. If another database
wins, the report says so.

## Who takes part

Versions and licenses were looked up on 14 December 2026. Everything runs from the official image on Docker Hub, since
that is the same on every distribution. No license that was read restricts publishing results. That was a search of the
texts for such terms and is no legal advice. Trademarks weren't looked up.

| Database | Version | License |
| --- | --- | --- |
| Redis, with its time series | 8.12.2 | RSALv2, SSPLv1, or AGPLv3, as you choose |
| InfluxDB 3 Core | 3.12.3 | MIT or Apache 2.0 |
| TimescaleDB, with PostgreSQL 18 | 2.32.3 | Apache 2.0, and the Timescale License for the community features |
| QuestDB | 10.3.0 | Apache 2.0 |
| VictoriaMetrics, one server | 1.158.0 | Apache 2.0 |
| ClickHouse | 26.8, which has long support | Apache 2.0 |
| Prometheus | 3.17.0 | Apache 2.0 |

Prometheus normally collects data itself. Here it receives it through remote write, so its results for writes have to
say that this isn't what it is built for.

## What makes it fair

### The same promise about a loss of power

This matters more than everything else. A database that confirms a write before it is on disk can be a hundred times
faster, and Nova can do that too. So results are only compared with those that make the same promise:

| Database | `after`: confirmed after it is on the disk | `before`: confirmed before that | What it does by default |
| --- | --- | --- | --- |
| Nova | `group` | `fast`: 1 second can be lost | `before` |
| Redis | `appendfsync always` | `appendfsync everysec`: 1 second | `before`. Snapshots only: up to an hour |
| InfluxDB 3 | Not known | Not known | Log written every second |
| TimescaleDB | `synchronous_commit` on | Off: 0.6 seconds | `after` |
| QuestDB | `adaptive` with a window of 0 | `adaptive`: 50 ms | `before`. Files can be damaged |
| VictoriaMetrics | No such setting found | Written every second | `before`: 5 seconds |
| ClickHouse | `fsync_after_insert` and `fsync_part_directory` | What the system hasn't written yet | `before` |
| Prometheus | No such setting found | What the system hasn't written yet | `before` |

**Every database runs under both promises, if it can.** The report has a table for each, and never puts numbers with
different promises next to each other.

**Check the promise before measuring.** Count what each database with the setup `after` really does, with one client
that writes 1,000 points one after another:

```bash
process="$(docker inspect --format '{{.State.Pid}}' bench-redis)"
strace --follow-forks --summary-only --trace=fsync,fdatasync,msync --attach "$process"
```

With one client, there must be about one sync for each confirmed write. If there are far fewer, the database doesn't
keep this promise, whatever its documentation says. Some can open files so that every write waits for the disk. `strace`
then shows no sync, so look at how its log was opened. For InfluxDB 3, this decides where its results belong.

### The same limits

- Each database runs alone, with 8 cores and 32 GB of memory, and without swap. `servers.py` starts all of them in the
  same way.
- The clients run on a second machine. Otherwise, a fast client takes processor time from the server.
- Every run starts with an empty directory on the disk in question. Each is repeated three times, the second time in the
  opposite order, and the report shows the median and the range.

### Default and recommended settings

Each database is measured as its image starts it, and with the settings above. Added to those are the settings that its
own documentation recommends:

| Database | Recommended by its documentation | Where |
| --- | --- | --- |
| Redis | Append-only file with `everysec`. More threads for input and output aren't looked up yet | [Persistence](https://redis.io/docs/latest/operate/oss_and_stack/management/persistence/) |
| InfluxDB 3 | `wal-flush-interval` of 100 ms on local disks. Threads and memory by workload | [Tuning](https://docs.influxdata.com/influxdb3/core/admin/performance-tuning/) |
| TimescaleDB | `timescaledb-tune`, which its image runs by itself. Columnstore isn't looked up yet | [timescaledb-tune](https://github.com/timescale/timescaledb-tune) |
| QuestDB | Higher limits for open files and memory maps, and ext4, XFS, or ZFS | [Capacity](https://questdb.com/docs/getting-started/capacity-planning/) |
| VictoriaMetrics | Half of the memory and processor, and 20% of the disk free. Nothing else to set | [Capacity](https://docs.victoriametrics.com/victoriametrics/#capacity-planning) |
| ClickHouse | Large batches, or `async_insert` with `wait_for_async_insert` | [Asynchronous inserts](https://clickhouse.com/docs/concepts/features/operations/insert/asyncinserts) |
| Prometheus | A window for late points. Without one, it refuses them | [Configuration](https://prometheus.io/docs/prometheus/latest/configuration/configuration/#tsdb) |

Before the report is published, send each project its results and settings, and ask whether they would change something.

### The same data and the same answers

- All databases get the points that `nova-bench` generates, in the same order.
- Every query has to give the same numbers in all of them, apart from rounding. Average of averages isn't the same as
  the average of all points, for example. If a database can't compute the same, the report says so and gives no time.
- Points with a time that exists already are the last ones in every test, because the databases treat them differently.

## What is measured

| Test | Load |
| --- | --- |
| Writes | 1, 8, 64, 256, and 1,000 clients, with 1, 100, and 1,000 points for each request |
| Waiting at a fixed rate | 1,000, 5,000, 20,000, and 50,000 writes per second from 64 clients |
| Late points | About 1 of 18 arrives late |
| Number of series | 10,000, 100,000, and 1,000,000 |
| Queries during writes | 8 clients read while 64 write |
| Six kinds of queries | [The same as for Nova](../../docs/rfcs/0005-serving-queries.md#measurements), over 8,000,000 and 1,000,000,000 points |
| Pipelines | `TS.ADD` with 1, 16, and 100 commands at once, from 1, 50, and 500 clients, for Nova and Redis. This is how people get the highest numbers of Redis |
| Queries with Redis's commands | For Nova and Redis: 2,000 series with labels and 8,640,000 points, the same in both, then [six queries](#queries-with-rediss-commands) from 1 and 50 clients |
| More data than memory | A database three times as large as the memory it may use. Otherwise, reads never reach the disk |
| Costs | Memory, processor time for each point, and space on disk, at once and an hour later, since some tidy up afterwards |
| Starting again | After a clean stop, and after a kill |

### Queries with Redis's commands

The test `queries` loads the same data into each database with `TS.CREATE ... LABELS` and `TS.MADD`: 2,000 series of a
day, with a point every 20 seconds, at fixed times. Each series has the labels `region` (8 values), `host` (250),
`core` (8), and `metric`, which is `cpu` for all. Then `servers.py settle` waits until the database is done with what it
does by itself after writes. For Nova, that is until no segment waits to be moved to disk, which `/metrics` says, so
all but the newest points, at most a segment of them, are read from disk. Then come six queries, with `redis-benchmark`
putting a random series or region in each:

| Query | Command |
| --- | --- |
| Latest value of one series | `TS.GET` |
| Latest value of every series of one region | `TS.MGET FILTER region=...` |
| One series over the last 10 minutes, every point | `TS.RANGE` |
| One series over the day, average of each hour | `TS.RANGE - + AGGREGATION avg 3600000` |
| Every series of one region, average of each hour | `TS.MRANGE - + AGGREGATION avg 3600000 FILTER region=...` |
| Every series, average of the day | `TS.MRANGE - + AGGREGATION avg 86400000 FILTER metric=cpu` |

Before a query is timed, it runs once with every series or region in place of the random one, and each answer is
compared with what the script computes from the data, to 1e-9 of each value. A query that any database answers
differently gets no times in the report, only the difference. Each query runs with 1 client, for its median and
slowest 1%, and with 50, for how many a database answers each second, and the report gives the server's processor time
for each query. Reads don't depend on when writes are confirmed, so this runs only with the setup `before`: Nova's
default, and Redis with `appendfsync everysec`.

**Look at the fixed rates first.** With a fixed rate, waiting counts from when a write was due. The highest throughput
shows a server at its limit, where nobody wants to run one.

`python3 benchmarks/comparison/run.py plan` lists all runs of the writes: 1,530 of them, or about 38 hours for each
disk. For the first day, `--only nova,redis --repeat 1` is enough.

## Disks and systems

**Measure each disk first,** because it explains most of the rest. `disk.py` says how long a sync takes, with one log
and with up to 16 at once.

| Difference | What to do | Why |
| --- | --- | --- |
| How long a sync takes | Everything, on each disk | Every safe write waits for it. NVMe disks for servers usually have a cache that survives a loss of power, and can then confirm a sync without waiting for the flash. Those for laptops usually don't |
| SATA and NVMe | Everything, on each disk | They differ in how much they do at once, too |
| ext4 and XFS | Writes of Nova, with 1 and 64 clients | A sync that makes a file longer also writes the journal of the file system, and they do that differently |
| Kernel | Newest version of two distributions, the same short test | Expected to matter little |
| glibc and musl | Writes and memory of Nova, once | Their allocators differ a lot with many threads. Only needed if Nova is published with musl |
| Distribution itself | Nothing more | The databases bring their own libraries in their images |

Network disks get all tests of reading and safe writing, since most servers in a cloud have them. ZFS and Btrfs can wait
until somebody asks.

## The server

No prices or vendors were looked up. It needs:

- **A machine of its own, not a virtual one.** Other users and an unknown cache below the disk would spoil the results.
- **64 equal cores, if possible,** and 128 GB of memory. Limited to 4 or 16 of them (`--cpus`, or `taskset`), it also
  stands for smaller servers. At least 16 cores and 64 GB.
- **Two empty disks next to the one with the system:** an NVMe disk for servers, with protection from a loss of power,
  and a simple SATA SSD without it. 1 TB each. A third, an NVMe disk for laptops, would show what most people have.
- **A network disk** as clouds have them. A dedicated server can't have exactly that, so this needs either a disk that
  the second machine shares, or a short run in a cloud.
- **A second machine for the clients** with as many cores, connected with 10 Gbit/s. With 1 Gbit/s, large batches would
  measure the network. Both need a private network, because the databases run without a password.
- **Root access and a current Linux,** such as Debian 13 or Ubuntu 24.04, which `prepare.sh` expects.

## From an empty server to the report

On the server, as root, with the disks formatted and mounted:

```bash
git clone https://github.com/adelekecode/Nova && cd Nova
benchmarks/comparison/prepare.sh server /mnt/nvme /mnt/ssd
```

On the machine for the clients, which has to reach the server through SSH:

```bash
git clone https://github.com/adelekecode/Nova && cd Nova
benchmarks/comparison/prepare.sh clients
python3 benchmarks/comparison/run.py run --only nova --server root@10.0.0.2 --address 10.0.0.2 \
    --repository /root/Nova --data /mnt/nvme/bench --results benchmarks/comparison/results/nvme
python3 benchmarks/comparison/run.py report benchmarks/comparison/results/nvme
```

A run that was interrupted goes on where it stopped. If one fails, the others go on, and the report lists it. `run.py summary`
gives the medians of the pipelines and the queries as JSON, which the website reads. The script measures memory and
processor time in the container's group, with cgroup v2 and v1.

**The most important question for Nova itself takes a few minutes:** whether one log is still faster than several. This
runs on the server alone, after `prepare.sh clients` has built `nova-bench` there too:

```bash
for shards in 1 2 4 8; do
    nova-bench --shards "$shards" --clients 64,256 --batch-sizes 1,100 --data-dir /mnt/nvme/shards
done
```

| File | What it does |
| --- | --- |
| `databases.toml` | Version, settings, and promise of each database |
| `prepare.sh` | Installs what is missing, gets all images, builds Nova and `nova-bench`, and measures the disks |
| `disk.py` | Measures how long syncs take |
| `servers.py` | Starts, restarts, and stops one database, waits until it is done with work in the background, and says what it uses |
| `run.py` | Runs all tests, and writes the report |

The workflow "Comparison" on GitHub starts every database once and measures Nova for a few seconds. It shows that the
scripts work. **No number from there counts.**

## What a request costs in Nova itself

**This comes first, and needs no server.** Nova should be fast on any machine, so what counts is how much processor time
it spends on each write and each point, with no disk in the way. Use `fast`, and compare versions on one machine:

| Measure | With |
| --- | --- |
| Each stage: reading the command, the log, and memory | `cargo bench -p nova-bench` |
| Processor time of the whole server for each write and each point | `nova-bench --durability fast`, with 1 and 64 clients and batches of 1 and 100 |
| The same with pipelines, next to Redis on the same machine | `redis-benchmark -P`, as `run.py` uses it |
| Where the time goes | `scripts/flamegraph.sh` |
| Memory that is requested for each write, and calls to the system | `scripts/allocations.sh`, and `strace --summary-only` |

On the laptop, reading a command, adding it to the log, and storing the point took about 1.1 µs together. The whole
server confirmed a write every 6 µs with 64 clients. So most of the time may go to connections and to passing writes
from thread to thread. A profile has to show whether that is true.

## Questions about Nova that the server answers

One list, in the order in which they are best answered. Each is run at least three times, with nothing else running, and
the load from the second machine.

| Question | Measurement | What it decides |
| --- | --- | --- |
| **Writes and syncs** | | |
| How long is a sync? | `disk.py`: add 4 and 64 KiB to a file and synchronize. Median and 99th percentile | Which of the next questions matter |
| Is it faster with space written in advance? | `disk.py`, `overwrite` | Whether the log prepares its space |
| Do syncs compete? | `disk.py`, `logs` with 1 to 16 files | Several logs |
| Is one log still faster than several? | `nova-bench --shards 1,2,4,8` with `group` and `fast` | Whether one writer stays |
| How large are groups today? | `nova_log_append_writes` with 4, 16, 64, and 256 clients | Whether waiting for clients can gain anything |
| What does the writer do? | A profile of its thread, and the time of each of its steps | What the writer gives away first |
| Where is the limit today? | `--clients 1,4,16,64,256 --batch-sizes 1,100`, with `group` and `fast` | `fast` shows what is left without any sync |
| Do queries wait for writes? | The same with `--readers 4` | Whether queries need their own lock |
| Do steady streams stay as they are? | `--clients 64 --rate 1000` and more, up to half of the limit | That a change for many clients harms no one |
| **What a request costs** | | |
| How much processor time for each request and each point? | Server and `nova-bench` both, with `fast` | The number that every change has to make smaller |
| What do the socket and the loop cost alone? | `PING`, compared with a write | How much the way to the writer costs |
| How many system calls and changes of thread? | `strace -c -f` and `perf stat -e context-switches` | Whether a write can stay on the thread of its connection |
| Do fewer threads for connections help? | `TOKIO_WORKER_THREADS` with 1, 2, 4, and all cores | How many threads Nova starts |
| How fast are pipelines? | 1, 10, 100, and 1,000 writes for each pipeline | Whether a pipeline goes to the writer at once |
| How fast is the latest value? | Of one series, with everything in memory | Whether it can stay on the thread of its connection |
| **Queries** | | |
| Where does the time go? | Each stage of a block by itself, and whole queries | What to change on one core |
| What does it cost to start a thread? | Starting and ending one, with the server under load | From which size on a query is divided |
| How far does dividing a query go? | 1 to 64 threads for one query, in memory | The limit for one query |
| What stays on one thread? | Finding, adding up, and answering, for 10, 2,000, and 10,000 series, and with a period for each point | Whether adding up has to be divided too |
| How many reads at once? | 1 to 64, with and without reading neighbors together, for all series and for 1 in 100, on each disk | The limit on reads |
| Are hints to the system as good as threads? | The same reads, once with hints and once with a thread for each | Which of them is built |
| What do writes notice? | Points per second, and the median and slowest 1% and 0.1% of writes from 32 clients, next to large queries, on each disk | How many cores queries may use |
| How many queries at once? | Small and large ones per second from 64 clients, with writes next to them, with 4, 8, 16, 32, and 63 at once | The default of `max_concurrent_queries` |
| Is memory in the way? | The largest use of memory, and the time spent in getting it, with 16 and 64 threads | Whether buffers are used again |

For reads from the disk, empty the memory of the system before each run (`/proc/sys/vm/drop_caches`), and use a database
three times as large as the memory. `--memory-gb 4` makes that possible with less data, because the limit of a container
also counts files that the system keeps in memory.

## What is missing

`nova-bench` can only write to Nova, so only Nova can be measured today. `run.py` refuses the others until this is
built:

1. **A choice of database,** `--target redis`. The schedule, the percentiles, and the data stay as they are. Only two
   places are specific to Nova: sending a write and sending a query in `load.rs`, and asking for the version in
   `client.rs`.
2. **A way to write to each,** which is the one that its documentation recommends for many points:

   | Database | Writes |
   | --- | --- |
   | Nova | Its text protocol, and HTTP for batches of 1,000, since a batch of the text protocol takes up to 16 KiB, or 200 to 300 points |
   | Redis | `TS.ADD` and `TS.MADD` |
   | InfluxDB 3 | `/api/v3/write_lp` |
   | QuestDB | InfluxDB's line protocol over HTTP, with connections that stay open |
   | VictoriaMetrics | `/api/v1/import/prometheus` |
   | Prometheus | Remote write |
   | TimescaleDB | `INSERT` with many rows, and `COPY` for batches of 1,000 |
   | ClickHouse | `INSERT` over HTTP, with asynchronous inserts for small batches |

   Four of them only need an HTTP client. PostgreSQL's protocol and remote write each need a library. These belong only
   to `nova-bench`, so nothing is added to Nova itself.
3. **Creating tables and series,** where a database needs them, with its recommended settings.
4. **A fixed number of points** instead of a time, so that queries, memory, and space compare the same data.
5. **The six queries for each database,** with a check that all give the same answer.
6. **Proof that the clients aren't the limit:** their processor time in each result, and a run against a server that
   answers at once.
7. **For the questions above:** `--pipeline <n>` for requests in flight from each client, `--command` for `WRITE`,
   `BATCH`, `TS.ADD`, the latest value, and `PING`, processor time for each request in the table, and data with labels
   and several series for each client in single writes.

Start with Redis, because it is the one that Nova is compared with most. Then come those with HTTP.

## What has to be measured again

All results so far come from one laptop, an Apple M4 with macOS and APFS, where a sync takes 4 to 5 ms. A server can be
a hundred times faster or not faster at all, and that changes which design is the best. So these have to be measured
again before anyone relies on them:

| Result | Where | Why it can change |
| --- | --- | --- |
| **Several logs are slower than one,** so Nova has one writer | [Durability modes](../results/2026-12-13-durability-modes/README.md#sharded-writers) | There, syncs of several logs compete for the disk. Others handle many at once. Writes with one log might then be limited by one processor core |
| **How many writes share a sync** | [Group commit](../results/2026-12-12-group-commit/README.md) | They gather while a sync runs. If it is short, few do, and a short wait for others might be better or worse |
| Writes usually wait for two syncs, about 9 ms | [Group commit](../results/2026-12-12-group-commit/README.md) | Follows from how long one takes |
| A sync takes as long for 1 write as for 10,000 | [Write baseline](../results/2026-12-12-write-baseline/README.md) | Once syncs are short, the size counts |
| `fast` is 21 to 160 times as fast | [Durability modes](../results/2026-12-13-durability-modes/README.md) | With a fast disk, the difference gets much smaller |
| Reading a command takes no noticeable time, so the text protocol is enough | [RFC 0022](../../docs/rfcs/0022-protocol-versions.md) | Only true next to a sync of 5 ms |
| How long writes wait during queries, expiry, and deletions | RFCs [0005](../../docs/rfcs/0005-serving-queries.md#measurements), [0008](../../docs/rfcs/0008-data-expiry.md), [0013](../../docs/rfcs/0013-deleting-points.md) | The disk's noise hid smaller effects |
| How long starting again takes | [The plan](../../docs/SECOND_HALF_PLAN.md) | Depends on reading speed and on the processor |
| Times of queries | [RFC 0005](../../docs/rfcs/0005-serving-queries.md#measurements) | Depends on the processor, and on the disk if the data doesn't fit into memory |

These stay: bytes for each point and for each series don't depend on the disk or the system.

## Not looked up yet

- Whether InfluxDB 3 waits for the disk when it writes its log. Its documentation doesn't say it.
- Whether Prometheus has a setting that syncs its log for every write. None was found.
- How TimescaleDB recommends using columnstore for data that is written all the time.
- Whether a ClickHouse client that waits for an asynchronous insert also waits for the sync.
- The limits of each database for a million series, and for 1,000 connections.
- What the newest versions are on the day of the first run. Change them in `databases.toml`, and then keep them.
