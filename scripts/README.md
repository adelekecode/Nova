# Nova development scripts

Small helpers for development. They fail clearly, document what they need, and change nothing outside
`target/` unless this page says so. Building and testing only need standard Cargo commands.

| To | Use |
| --- | --- |
| Install Nova on a server | [`install.sh`](#installing-as-a-service) |
| Check a change before a pull request | [`check_versions.py`](#versions), [`check_protocol.py`](#answers-that-stay-the-same), [`licenses.py`](#licenses), [`follow_guides.py`](#guides), [`cli_terminal.py`](#nova-cli-in-a-terminal) |
| See whether a change made Nova faster | [`compare_benches.py`](#comparing-two-revisions), [`compare_local.py`](#comparing-writes-on-this-machine), [`restart.py`](#starting-again) |
| Find out where time and memory go | [`flamegraph.sh`, `allocations.sh`](#profiling), [`capacity.py`, `long_series.py`](#capacity) |
| Test for hours, with faults | [`soak.py`, `failover_soak.py`](#hours-and-days), [`partition.py`](#networks-that-fail), [`upgrade_soak.py`](#upgrades), [`memory_pressure.py`](#little-memory), [`slow_disk.sh`](#slow-disks) |
| Compare with Prometheus, or test with other programs | [`compare_prometheus.py`](#comparing-promql-with-prometheus), [`prometheus.py`](#prometheus), [`grafana_check.py`](#grafana), [`kubernetes_check.py`](#kubernetes) |

## Installing as a service

`sudo scripts/install.sh NOVA_SERVER [NOVA_CLI]` is the one script here that changes the system: it adds the user
`nova`, the programs in `/usr/local/bin`, `/etc/nova/nova.toml`, and the unit of systemd, and starts Nova.
[OPERATIONS.md](../docs/OPERATIONS.md#as-a-service) explains it. CI runs it on Linux for every change.
`scripts/test_install.sh` tests, without systemd, how it tells whether a server is the primary.

## Versions

`python3 scripts/check_versions.py` checks that Nova and its packages for Python and Node.js have the same version,
because they are released together. It also checks that the READMEs name the versions of Rust and of the Redis clients that
are tested, and that this page has every script. It runs in CI and only needs Python 3.11 or newer.

## Answers that stay the same

`python3 scripts/check_protocol.py origin/main` checks that no request and answer in `crates/server/tests/protocol` was
changed or removed since that commit, because [programs rely on them](../docs/COMPATIBILITY.md). Requests can be added. It
runs in CI and only needs Python 3.9 or newer. That the server gives these answers is a test of `nova-server`.

## Working with the last release

`scripts/last_release.sh DIRECTORY` writes the source of the last release into a new directory and prints its tag, or says
that there is none yet. `scripts/check_cli.sh NOVA_SERVER NOVA_CLI` checks that a server and a `nova-cli` of different
versions work together. CI uses both to run the clients of the last release with today's server, and once a week today's
clients with the last server. `clients/check.py --older-server` accepts what an older server lacks, if our packages say so.

## Licenses

`python3 scripts/licenses.py` writes `THIRD-PARTY-LICENSES.txt` again, which is part of every release.
[When to run it](../docs/policies/dependencies.md#what-ci-checks). With `--check`, as in CI, it changes nothing. It needs
Python 3.9 or newer and the version of Rust in `rust-toolchain.toml`.

## Charts in the README

`python3 scripts/readme_charts.py` draws `docs/images/writes-*.svg` and `storage-*.svg` again from the published
results that it names. It only needs Python.

## Guides

`follow_guides.py` types what the [guides](../docs/guides/README.md) say, against a real server, and compares the
answers. CI does this for every change. It needs `redis-cli`, and the ports 7422 and 7423 have to be free:

```bash
cargo build -p nova-server -p nova-cli
python3 scripts/follow_guides.py target/debug
```

Add names of guides, such as `expiry`, to follow only those. The workflow for the container image also runs the commands
for Docker, which it gets with `--show`.

## Comparing two revisions

`compare_benches.py` says whether a change makes Nova faster, with one of the Criterion benchmarks of `nova-bench`. It
checks out and builds both revisions in `target/compare`, runs them in alternating rounds, and compares the medians.
The new one ships if the benchmarks it is meant to speed up are together at least `--faster` percent faster (5 by
default), and none is more than `--slower` percent slower (3). Exit status 0 means it ships, 1 that it doesn't.

```bash
python3 scripts/compare_benches.py origin/dev origin/faster-aggregation --filter query/ --expect '_by_|rate' --rounds 8
```

Numbers from a laptop settle nothing: [the dedicated Linux server](../benchmarks/README.md) does. `read_path` times each
stage of reading a block, and whole queries; options after `--` go to Criterion, such as `-- --measurement-time 5`.

## Comparing writes on this machine

`compare_local.py` sends the writes of [the comparison with other databases](../benchmarks/comparison/README.md) with
Redis's own `redis-benchmark`: TS.ADD from 1 to 500 clients, one at a time or in pipelines. It compares builds of Nova
with each other, or with Redis, in alternating rounds, and prints writes per second, the server's processor time per
write, and the median time of a request. It waits while other programs keep the processor busy, and stops every
server it started. With `--lock` and the file that builds lock too, nothing else builds or compares during it.

```bash
python3 scripts/compare_local.py nova:origin/dev nova:.          # the checkout as it is, against dev
python3 scripts/compare_local.py nova:. redis --redis-module /path/to/redistimeseries.so
```

`--durability fast`, the default, lets both lose a second of writes, and `safe` nothing. On macOS, a sync of either
takes about 5 ms, so `safe` mostly measures the disk. It is for tuning: speed against other databases is measured on
Linux. Redis needs its time series, which Homebrew's Redis doesn't have.

## Comparing PromQL with Prometheus

`scripts/compare_prometheus.py` asks Nova and a real Prometheus the same random queries about the same random data. CI
runs it with fixed numbers, and each week with others. It prints the number, which repeats a run with `--seed`, or only
a later database of it with `--first-database`. If an answer differs, it prints the smallest query that shows it, with
the data.

Powers can differ in their last digit, because Go calculates them in its own way, and `%` makes a large number's last
digit the first one of its answer. So if the smallest query that differs is a `%`, the script asks both servers for its
two sides. Only if these agree, and each server's answer is exactly the remainder of its own sides, it counts the query
as `rounded` and goes on.

With `--markers`, series also end and come back. Prometheus notes this with a *stale marker*, a NaN with bits of its
own, which its text format can't have. So both servers get the same requests of remote write instead. Besides the random
series, each such database has four counters named `ended`, and is asked the same questions about them: one ends, one
ends and comes back, one misses a single point, and one stops without a marker. The questions include the exact
millisecond at which a point or a marker begins or stops to count.

```bash
scripts/get_prometheus.sh target/prometheus
cargo build -p nova-server
python3 scripts/compare_prometheus.py --prometheus target/prometheus --nova target/debug/nova-server
```

`get_prometheus.sh` downloads the right version for Linux on x86-64, and checks it. For other systems, unpack
[its release](https://github.com/prometheus/prometheus/releases) yourself. The comparison only needs Python 3.10 or newer.

## nova-cli in a terminal

`python3 scripts/cli_terminal.py target/debug` uses `nova-cli` in a terminal as a person would, and checks that it leaves
the terminal as it found it, however it ends. CI runs it for every change. It needs Linux or macOS.

## Grafana

`grafana_check.py` asks a running Grafana for every query of every panel in the
[dashboards](../deploy/grafana/README.md), and fails if one shows nothing. Start `deploy/grafana/compose.yaml` first. CI runs
it when these files change.

## Networks that fail

`sudo python3 scripts/partition.py target/release/nova-server` runs three voters of [automatic
failover](../docs/COMMANDS.md#automatic-failover), and cuts and restores the links between them while clients write. It fails
if two servers confirm writes at the same time, or if a confirmed write disappears. It needs Linux and root, and runs each
week. `--trial` tries the script on any system, and cuts nothing.

`python3 scripts/failover_soak.py target/release/nova-server --minutes 10` runs the same three voters on this machine,
without root, and kills and pauses them one fault after another while clients write: most often it pauses the primary
with SIGSTOP for longer than its lease. Besides the checks of `partition.py`, a takeover has to come within 7 seconds,
a server that was replaced has to follow the new primary by itself, and the term may rise only as far as the fault
explains. A metric with a retention, a rollup and deletions, as in the long pair of `upgrade_soak.py`, has to have the
right values on every server with data at the end. The table shows how long each takeover took, and the warnings in the
logs. `--segment-ages 2000,10000` gives the servers different `max_segment_age_ms`, so that a replica can remove
expired points before its primary does, and `--expiry-delays` does the same for `expiry_delay_ms`; the run says how
often a deletion cut periods whose points were gone in part. `--break`
breaks one check on purpose, and the run must then fail.

`scripts/peak_use.sh DIRECTORY COMMAND` runs a command and then prints the most that was used on the file system of a
directory meanwhile. CI uses it to show how much of a disk in memory the tests of lost power need.

## Profiling

Both scripts build Nova with debugging symbols in `target/profiling`, put it under load with
`nova-bench`, and save their output in `target/profiles`. Options are passed on to `nova-bench`.
Without any, they run 16 clients writing 10 points per request for 10 seconds.

| Script | Shows | Needs |
| --- | --- | --- |
| `flamegraph.sh` | Where processor time goes, as a flame graph | [samply](https://github.com/mstange/samply) |
| `allocations.sh` | Which code allocated the server's memory | macOS: nothing else. Linux: [heaptrack](https://github.com/KDE/heaptrack) |

```bash
scripts/flamegraph.sh --clients 64 --batch-sizes 1 --seconds 10
scripts/allocations.sh --dataset many-series --clients 4 --batch-sizes 20 --seconds 30
```

Most of a durable write is spent waiting for the disk, which a processor profile doesn't show.
Recording allocations slows the server down a lot, so ignore the throughput that `nova-bench` prints
during it.

On Linux, recording processor time needs `kernel.perf_event_paranoid` to be 1 or less. The script checks
this and explains how to change it, but doesn't change it.

## Little memory

`sudo python3 scripts/memory_pressure.py target/release/nova-server` runs Nova in 1 GiB of memory next to a program
that takes up to 700 MiB of it, while clients write and query. It fails if the kernel stops Nova, if Nova confirms no
write for 30 seconds, if a confirmed point is missing afterwards, or if a read of the last 10 minutes isn't
answered. Reads of all points may be refused with `MEMORY_LIMIT` while memory is short. It needs Linux with control
groups version 2 and root, and runs in CI. `--trial` tries the script on any system, without the limit and the other
program.

`sudo python3 scripts/slow_readers.py target/release/nova-server` runs Nova alone in 1 GiB and sends it 1,000 queries
at once from clients that take their answers at 1 KiB a second. It notes what Nova counts (`nova_memory_bytes`,
`nova_waiting_bytes`), what jemalloc holds, Nova's resident memory, and the group's `anon`, `kernel` and `sock`, the
memory of Nova's sockets in the kernel, which Nova can't count itself. It fails if the kernel stops Nova, if Nova
doesn't answer afterwards, or if `anon + kernel + sock` goes over the group's limit. The workflow `capacity.yml` runs
it with `measure: slow-readers`. `--trial` tries the script on any system, without the group.

## Capacity

`python3 scripts/capacity.py target/release/nova-server --series 1000000 --memory-gib 4 --work /var/tmp/capacity` fills
a server once with series of 8 labels, writes 10,000 and then 66,667 points per second for five minutes each, lets the
points go to disk and the merges finish, and restarts it. It notes resident memory, processor time, what jemalloc counts,
`nova_memory_bytes`, and the parts that `MEMORY` lists, and prints a table with the sentence of the
[capacity guide](../docs/guides/capacity.md) next to each number, and whether it holds. It changes no document. The
workflow `capacity.yml`, started by hand, runs it with 250,000, 500,000 and 1,000,000 series under 1, 2 and 4 GiB.

`python3 scripts/long_series.py target/release/nova-server` creates series of 12,288 bytes, the longest that clients can
write, until Nova refuses one, for three kinds of labels, and then ordinary series to compare. It prints what Nova counts
next to what the process takes, and on Linux next to what jemalloc has in use. `--order both` does each kind twice, with
values that come in order and in none, since the trees of the index are fuller with the second. It fails if the process
takes more than 1.3 times `max_memory_bytes`, or if series that exist take no more points then. It needs about three
minutes for each order and 200 MiB of memory, on macOS or Linux. `capacity.yml` runs it for both with `measure:
long-series`.

## Floods of labels and background work

`python3 scripts/flood.py target/release --work /var/tmp/flood` runs the label flood of `nova-bench` (none, keep,
stop, churn) three times against the release server, a fresh one with 512 MiB for each, and tables what the other
clients' writes and reads did before, during and after it, the series it created, when it was refused, and the
server's memory.

`python3 scripts/background_latency.py target/release/nova-server --work /var/tmp/background` writes and reads on a
fixed schedule while Nova moves points to disk, merges, removes expired points and calculates a rollup, and compares
the waits while each of these ran with those while none did. Nova's debug log gives when each ran. It fails if the
99th percentile while one runs is more than one and a half times that with none, or 1 ms more if that is more.

`python3 scripts/compare_builds.py new=target/release/nova-server old=/var/tmp/old/nova-server --work /var/tmp/ab` runs
the writing part of the capacity run with two builds on one machine, taking turns, and tables their processor time and
starts. On shared machines one build varies too much between runs to compare two runs on different machines.

The workflow `capacity.yml`, started by hand with `measure` set to `flood`, `background` or `compare-builds`, runs
these on Linux.

## Hours and days

`python3 scripts/soak.py target/release/nova-server --hours 5 --work /var/tmp/soak` writes and reads for as long as it
is told, with points that expire after `--retention` (1h). Each writer has series that stay and series that come and go,
one replaced every two seconds, as containers do. Every answer is checked against what was written: each confirmed
point with the value that follows from its series and timestamp, nothing that wasn't written, exact counts and sums, and
no points older than the limit. Now and then it makes a backup, deletes points, changes a rollup and a rule of
retention, and lets Redis clients connect and leave. Nova is restarted once in the middle and once at the end, and
every series is read back whole each time.

Every minute it notes Nova's memory, open files, the size and number of its files, its series, the merges that wait, and
whether something fails, in `samples.csv`. Once the first expiry has settled, it fits a line through the samples of each
stretch without a restart, and fails if the slope per hour is clearly above zero and above the limit: 2 MiB of memory,
one open file, 4 MiB on disk, eight files, and 50 series per hour, each with an option such as `--limit-resident-mib`.
They come from the first runs on GitHub. The
table at the end gives each slope with its uncertainty and the smallest leak that the run could have seen. On Linux it
also judges the bytes that jemalloc counts in use, at 1 MiB per hour, and those it holds, at 2 MiB, from a run of five
hours without restarts: the first growing is a leak, and only the second growing is the allocator keeping freed pages.
Builds without jemalloc don't have them, which doesn't stop a pass, unless `--expect-allocator` says that the build
must have them, as the weekly workflow does: then a renamed metric fails the run instead of going unjudged. A run too
short to judge exits with 2. It also fails if a write or a chore was refused, no write was confirmed for 30 seconds,
merges waited during the whole last half, or Nova reported a fault or an unusable segment. The samples stay in the file
also when it fails or is interrupted.

It runs for five hours [every Saturday](../.github/workflows/soak.yml), and when started by hand, with a number of
restarts and the minutes before the fit as inputs, and for half an hour on a disk that takes 20 MB
and 200 writes per second, through `systemd-run` as in `slow_disk.sh`. Runs of days work the same way with `--hours 72`,
on a machine of their own. `--check` tries the judging of growth with made-up samples, in a second, as the normal
checks do. `--minutes 1` tries the rest.

## Upgrades

`python3 scripts/upgrade_soak.py --old OLD --new NEW --minutes 5` upgrades a primary and its replica from one build of
`nova-server` to another, round after round, while a client writes numbered points to whichever server is the primary
and keeps those that were confirmed. Every round begins with a fresh pair of the earlier build. Odd rounds upgrade the
replica first, as the [guide](../docs/guides/upgrades.md) says, then promote it and upgrade the old primary. Even rounds
upgrade the primary first, and expect its replica of the earlier build either to be refused with `REPLICA_TOO_OLD`
until it is upgraded too, or to follow correctly. Some rounds end a server with SIGKILL as it catches up, during or
right after a promotion, or as it begins to follow. Where both builds speak version 2 of replication, in which the new
primary calls the old one, an old primary that ended during the promotion after it stored that it hands over has to
refuse writes by itself within 10 seconds of its start, plus the time it was off, since the calls come with pauses that
grow to a minute. One that ended before it stored that is still the primary, and the new one has to say that two
servers accept writes; the soak then sends it `REPLICA OF`. The table counts both cases. The last part of the time goes to one pair of today's build, with switches, restarts and kills.

Each pair is checked in full, and deleted if everything was right: every confirmed point is on the primary, and only
after a kill during `REPLICA PROMOTE` may one be named in `replaced/` instead; both servers hold the same points and
nothing that wasn't sent; a query of the rollup by its name has the sum and count of each period, also on a replica that has just started
again, and on an upgraded replica while its primary is still the earlier build; points of a metric with a retention of
minutes are gone once they are older, and there while they are younger. In the long pair, short ranges of that metric
about as old as its retention are deleted now and then, and its own rollup has to have the sum and count of each period
of its two series, less what a deletion took, also once the points have expired; a deletion refused with
`ROLLUP_FROZEN` changes nothing. No write may wait longer than `--max-wait` seconds for a confirmation, or be refused for
an unexpected reason; the table counts refusals by reason. A failed pair keeps its directories and logs; one that passed
keeps the last lines of each server's log in `logs/`, and the table counts the warnings and errors in them, and how often
a replica restarted itself with a new copy, by the warning before it. A pair during which the machine slept, as a laptop does, is dropped and shown as
slept, since the script sees the wall clock go further than the steady clock. `--break` breaks one check on purpose, and the run must then fail. `--trial NOVA_SERVER`
uses one build for both, to try the script.

`scripts/previous_main.sh DIRECTORY` writes the source of the merge into main before the latest one into a new directory.
The [weekly job](../.github/workflows/soak.yml) builds it and this revision, and runs the upgrades for three hours.

`python3 scripts/cross_version.py --old OLD --new NEW` runs both builds side by side as the three voters of automatic
failover, with a witness, in a few minutes. An earlier primary with a replica of today's build and the other way round,
a handover by `REPLICA PROMOTE` each way, and a takeover after SIGKILL from each build have to keep every confirmed
point on both servers with data, and a server that was replaced has to follow by itself. Then the voters' term is raised
far above the data, as after many elections that nobody won: today's build has to get a primary by itself and store
version 3 of `REPLICATION`. An earlier build that doesn't know that version has to refuse to start on that data with a
text that says it is newer, and a replica of it has to be told to upgrade with `REPLICATION_VERSION`; one that knows it
has to start and follow with every point, and so does a replica of it. The output says which was checked. A failed
scenario keeps its directories and logs. `--trial` uses today's build for both and skips the checks that need two
versions. The weekly job runs it before the upgrades, with the same two builds.

## Starting again

`restart.py` measures how long the server takes to start with many series, how much memory it needs until then, and
what the parts of a start take. The points are in logs or in segments.

```bash
cargo build --release -p nova-server
cargo build --release -p nova-engine --example restart
python3 scripts/restart.py --series 10000 100000 1000000
```

The databases are in `target/restart`, and are deleted again. One with 1,000,000 series takes up to 3 GB of memory, and
its copies no extra disk space where the file system can share it, as with APFS and Btrfs.

## Prometheus

`prometheus.py` starts a real Prometheus that sends its data to Nova. Nova is killed, stopped, and seems to have a full
disk meanwhile. In the end, both must have the same samples, except for the series that Nova can't store. Then
Prometheus sends as a user that may only use some metrics: Nova must have all samples of those, refuse the others as
Prometheus counts them, and show that user no other metric or label in what the Prometheus data source of Grafana asks:
metadata, names, labels, series, and queries. It takes about two and a half minutes, and runs
[every night](../.github/workflows/prometheus.yml).

```bash
cargo build -p nova-server
python3 scripts/prometheus.py path/to/prometheus
```

It needs Python 3.9 or newer, and the program `prometheus` of version 3.17. Its data is in a temporary folder.

## Slow disks

`slow_disk.sh` shows what merging large segments costs writes. It first prepares a database with many segments that are
not merged yet. Then it puts the same load on two servers in turns, each with a copy of that database: one that only
moves points to disk (B), and one that also merges (C). One more client reads the latest points meanwhile, and another one older points of the prepared database, which come
from the disk. At the end,
each server runs once more with `--durability always`, where every write waits for a synchronization of its own, and
once with `--durability group`, where the writes that wait share one.

```bash
scripts/slow_disk.sh /mnt/data            # the disk as it is
scripts/slow_disk.sh /mnt/data 125M 3000  # 125 MB/s and 3,000 operations per second
scripts/slow_disk.sh /mnt/data 20M 200
```

The databases are created in the given directory, and are deleted again. They need up to 6 GB. Results are saved in
`target/slow-disk`: latencies, the longest wait of every second, the server's metrics, and its log with the time of every
segment. A `.disk` file per run has, for every second, the size of the folder of segments and how much the disk read
and wrote. The last lines of `results.txt` have the middle one of the runs for each server. A second table there
compares the longest write right after a merge removed its inputs, and in the seconds in which the disk read more than
it wrote, with the longest in the other seconds. The reads come from `/proc/diskstats`, so only Linux has them.

With a speed, the script first checks that the limit works. It stops with an error if it doesn't, or if the machine is
so slow that writing takes more than twice as long as the limit allows. `README.txt` next to the results says so.

Limiting the disk needs Linux with systemd, version 2 of control groups, and a file system whose delayed writes are
counted, such as ext4. The script uses `sudo` for this, and only to start the server, which then runs as
the current user. Without a limit, it also runs on macOS.

The workflow [Slow disks](../.github/workflows/slow-disk.yml) runs all three on GitHub's machines, every Monday and when started by hand.

These variables change the load. It should be about half of what the disk can take, and long enough for the largest merge.
If `nova-bench` warns that requests were never sent, the results only show that the load is too high.

| Variable | Default | |
| --- | ---: | --- |
| `RATE` | 500 | Requests per second |
| `ALWAYS_RATE` | 100 | Requests per second in the runs with `--durability always` |
| `GROUP_RATE` | the rate of the other runs | Requests per second in the runs with `--durability group` |
| `READERS` | 1 | Clients that read the latest points, in every run. Each sends its next read as soon as it has an answer |
| `DISK_READERS` | 1 | Clients that read about 100 older points of a random prepared series at a random time, in every run |
| `DATASET` | iot | Data to write, as for `nova-bench`. Data that compresses well leaves little to merge |
| `BATCH_SIZE` | 20 | Points in each request |
| `CLIENTS` | 64 | Connections |
| `SECONDS_PER_RUN` | 300 | There are ten runs |
| `REPEATS` | 3 | How often each server is measured |
| `SEGMENT_POINTS` | 100000 | Points after which a segment is moved to disk |
| `PREPARED_SEGMENTS` | 64 | Segments of the prepared database, at least 8 |
| `PREPARED_POINTS` | 10000000 | Points in each of them |
| `PREPARE_SECONDS` | 1800 | The script stops if preparing takes longer |
| `PORT`, `STATUS_PORT` | 17422, 17423 | Ports on this machine |

## Kubernetes

`python3 scripts/kubernetes_check.py chart` checks the [chart](../deploy/kubernetes/README.md) with Helm. With `cluster`
in place of `chart`, it follows the whole guide: one server, replicas, a promotion, and the chart with encryption. It
uses the current cluster of `kubectl` and **deletes the disks that it made there**, so give it one to throw away. CI does
this with [kind](https://kind.sigs.k8s.io) when these files change, and once a week:

```bash
docker build --tag nova:dev .
kind create cluster && kind load docker-image nova:dev
python3 scripts/kubernetes_check.py cluster
```
