# Nova architecture

How Nova works inside, for people who want to understand it, change it, or judge whether its promises can hold. It
describes what Nova does today. You don't need to have used Nova, but it helps to run through the
[quick start](README.md#quick-start) first.

- **To understand it,** read from the top. [Follow a write](#follow-a-write) and [follow a read](#follow-a-read) are the
  two paths that explain most of the rest.
- **To find something in the code,** go to [the crates](#crate-boundaries), which say where to begin reading.
- **For the reasons behind a design,** each part links its [RFC](docs/rfcs/README.md).
  [Where to read on](#where-to-read-on) has all of them by topic.

## Design principles

1. Do as little as possible for each request and each point, and keep the path of a command small and predictable. Nova
   should be fast by itself on any machine, so this comes before tuning for a disk.
2. Acknowledge writes only after the configured durability boundary is satisfied.
3. Bound memory, queues, requests, and background work.
4. Optimize layouts for time-ordered numerical data.
5. Keep compression, merging, backups, and replication off the path of a command.
6. Prefer explicit, versioned, testable formats over opaque serialization.
7. Add concurrency only when measurements show it improves the target workload.
8. Treat crash recovery and observability as product features. Nova starts again by itself, whatever happened to it, unless
   it would then show or delete the wrong points.

Nova takes the way of working from Redis: one small server, short commands, and a log that is only appended to. It doesn't
copy Redis, and it doesn't treat time series as ordinary keys and values.

## The parts

```text
 nova-cli, nova-client    Redis clients     curl, programs    Prometheus, Grafana    replicas
        |                      |                  |                    |                 |
  Nova's protocol             RESP              HTTP            remote write, PromQL     |
        |                      |                  |                    |                 |
        +----------------------+--------+---------+--------------------+-----------------+
                                        |
                                        v
                 server: logins and rights, limits, one task for each connection
                               |                            |
                            writes                        reads
                               v                            v
                      one writer (groups)        queries, a few at a time
                               |                            |
             - - - - - - - - - | - - - - engine - - - - - - | - - - - - - - - -
                               v                            v
                      log  ->  memory  <-----------  fixed view of memory and disk
                       |         |                          |
                       |         v  checkpoint              |
                       |      segments on disk  <-----------+
                       |         ^
                       |         |  in the background: merge, expire, delete, roll up
                       v
                   replicas, backups
```

Everything is one process, `nova-server`, with one data directory. There is no cluster to set up, and a second server is
either independent or a [replica](#replication-and-failover).

## Words

These words have one meaning in the code, the documents, and the log messages:

| Word | Means |
| --- | --- |
| **Point** | A timestamp in milliseconds, an `i64`, and a value, an `f64`. A series has at most one point for each timestamp, and the one written last wins |
| **Series** | A metric name with a set of labels, such as `cpu.usage{host="web-01",region="lagos"}`. The order of labels doesn't matter |
| **Log** | The file to which every change is appended before anything else happens, also called WAL. There are several, with increasing numbers, and only the newest takes writes |
| **Segment** | Points of many series that belong together because they were written at about the same time. The *active* segment in memory takes writes. A *sealed* one never changes again. One on disk is a compressed file |
| **Block** | Up to 4,096 points of one series in a segment on disk, compressed, with a checksum of its own. The unit in which points are read, and in which they are lost if a disk damages something |
| **Checkpoint** | Moving a sealed segment from memory to a file, after which its log isn't needed anymore |
| **Manifest** | The small file that says which segments count. What it doesn't list doesn't exist |
| **Merge** | Writing several small segments as one larger one |
| **Synchronize** | Asking the system to put a file on the disk for good, with `fsync` or its like. Only then does it survive a loss of power |
| **Durable** | On the disk for good. *Confirmed* or *acknowledged* means that the client got its `OK`, which can be earlier, see [durability](#when-is-a-write-safe) |
| **Gap** | A note about points that can't be read, because a disk damaged or lost them. Answers say that these are missing |
| **View** | What one query sees: memory and disk as they were at one moment |
| **Rollup** | Values per period, such as the average of each minute, which Nova calculates from the points and keeps as series of their own |
| **Position, term, voter, lease** | See [replication and failover](#replication-and-failover) |

## Follow a write

A client sends `WRITE cpu{host="web-01"} 1700000000000 42.5`.

1. **The connection reads it** ([`server/src/connection.rs`](crates/server/src/connection.rs)). Each connection is a task.
   The first bytes tell whether the client speaks Nova's own protocol or that of Redis, and
   [`crates/protocol`](crates/protocol/src/lib.rs) turns the text into a `Command`. HTTP has an address of its own, and
   leads to the same place.
2. **The server decides whether it may.** Is this user logged in, with the right for this command and this metric? Is this
   server a replica, which refuses writes?
3. **The write goes to the writer** ([`server/src/writer.rs`](crates/server/src/writer.rs)). There is one for the whole
   server. It takes everything that waits as one *group*, so writes that arrive during one synchronization share the next.
   It never waits for more to arrive, so grouping adds no delay of its own. This is group commit, see
   [decision 0001](docs/adr/0001-group-commit.md). If nothing else is waiting and the durability is `fast`, the
   connection stores the write itself, which saves waking another thread.
4. **The engine checks and resolves it** ([`Engine::commit`](crates/engine/src/lib.rs)). It finds the series in the index
   or creates it, within the limits on series and memory. A write that isn't possible is refused here, alone, and the rest
   of the group goes on.
5. **It is appended to the log.** Each record has its length and two checksums, one for the points and one for the header.
6. **It is synchronized,** now or a little later, depending on the durability.
7. **It becomes visible in memory,** and the client gets `OK`.

If a group can't be written to the log, for example because the disk is full, the log is cut back to where it was, and
every write of the group is refused. So a client never gets an `OK` for something that the log doesn't have.

### When is a write safe?

| `durability` | The client gets `OK` | If only Nova ends | If the machine loses power |
| --- | --- | --- | --- |
| `fast`, the default | Once the log was written. A thread synchronizes it within `max_unsynced_ms`, a second | Nothing is lost | Up to the last second can be lost, without holes: Nova has exactly the state of an earlier moment |
| `group` | Once the log was synchronized. Writes that wait share it | Nothing is lost | Nothing is lost |
| `always` | The same, with a synchronization for each write | Nothing is lost | Nothing is lost |

[RFC 0007](docs/rfcs/0007-durability-modes.md) has the details, also for a disk that is slow or fails.

### One writer

There is one log and one writer, not one for each core. On a laptop, several logs are slower, because their
synchronizations compete for the disk ([decision 0002](docs/adr/0002-single-writer.md)). This has to be
[measured again](benchmarks/comparison/README.md#what-has-to-be-measured-again) on a server.

## Follow a read

A client sends `QUERY cpu{region="lagos"} 0 1800000000000 AVG EVERY 60000 BY host`.

1. **It waits for its turn** ([`server/src/queries.rs`](crates/server/src/queries.rs)). By default one query fewer than
   there are cores runs at once, at least four, and no more than memory allows. Each runs on a thread of its own. A short
   read of one series, such as `TS.GET`, runs on the thread of its connection instead.
2. **The index finds the series** ([`crates/index`](crates/index/src/lib.rs)). It has a sorted list of series for each
   metric and each label with its value, and intersects those that the query names. Conditions that leave series out and
   regular expressions come last, on what is left.
3. **The query takes a view** ([`engine/src/view.rs`](crates/engine/src/view.rs)): the segments in memory and on disk, and
   what has expired or was deleted, as they are at this moment. From here on it holds no lock, so writes go on, and no
   file that it needs disappears before it is done.
4. **It reads only the blocks that it needs.** A segment's index says for each block which series it belongs to, its first
   and last timestamp, and its smallest, largest, and total value. A block outside of the time is skipped. For one that is
   inside as a whole, the stored totals can be enough, and it isn't read at all.
5. **It combines them** ([`crates/query`](crates/query/src/lib.rs)). The same timestamp can be in several segments, and the
   newest segment wins. Then the points are aggregated, by group and by period.
6. **The answer says what it lacks.** Points that can't be read are left out, and the answer ends with `INCOMPLETE` and
   where they are missing. The setting `incomplete_answers` makes it an error instead.

Every query has limits on time, memory, series, and the points that it reads and returns. It checks them *before* it uses
something, and fails as a whole when it reaches one. [RFC 0002](docs/rfcs/0002-query-semantics.md) defines what each query
means, and [RFC 0005](docs/rfcs/0005-serving-queries.md) how they are served.

## Memory

[`engine/src/memory.rs`](crates/engine/src/memory.rs) has the index of all series, the active segment, the sealed ones, and
the list of segments on disk with their indexes. In the active segment, each series has a column of timestamps and one of
values. A point that arrives far too late goes to a small sorted map instead, so that it doesn't move the points after it.

The active segment is sealed after 1,000,000 points, 64 MiB, or ten seconds, whichever comes first. A new log begins at
the same moment, so each sealed segment has exactly the points of the logs before.

`max_memory_bytes` limits all of this together. When it is reached, writes wait until points have moved to disk or
segments were merged, and are refused if that doesn't help. Queries, answers that clients don't take, and requests that
have only partly arrived have limits of their own. If the machine itself runs short of memory, Nova makes the ones that it
can do without smaller ([`server/src/pressure.rs`](crates/server/src/pressure.rs)).
[The capacity guide](docs/guides/capacity.md) says what a server needs.

## What is on the disk

A data directory looks like this. **Don't change or delete anything in it by hand,** unless a guide says so:

| File or directory | What it has | Without it |
| --- | --- | --- |
| `nova.lock` | Nothing. The server locks it, so that a second one can't use the same directory | It is made again |
| `nova.wal`, `nova-<number>.wal` | The logs whose points aren't all in segments yet | Those writes are lost |
| `segments/<number>.seg` | A segment: compressed blocks, and an index of them at the end | Its points are missing, and answers say so |
| `segments/<number>.index` | A copy of that index, for when the segment is damaged | It is made again |
| `segments/MANIFEST` | Which segments count, which logs they replace, and how far each rollup is | The database doesn't open |
| `segments/TIMES` | The first and last timestamp of each segment | Answers know less exactly what is missing if a segment is lost |
| `RULES` | The limits of `RETENTION SET`, and the rollups | The database doesn't open if it had any |
| `DESCRIPTIONS` | Labels and limits that Redis clients gave to series | The same |
| `DELETIONS` | Deletions whose points are still in some files | The same |
| `GAPS` | The notes about points that can't be read | The same |
| `NEEDS` | The oldest version of Nova that can read these files | Nova finds out from the files themselves |
| `segments/WAITING` | For how long Nova has tried to read a segment that it can't read | It counts again from the start |
| `RESERVE` | Nothing: space that Nova keeps, so that it can still free some on a full disk | It is made again |
| `RESTORING` | A note that a restore isn't finished. Such a directory doesn't open | That is how it should be |
| `damaged/` | Damaged files and parts of files, for people to look at | Nothing |

With [replication](#replication-and-failover) there are more:

| File or directory | What it has |
| --- | --- |
| `REPLICATION` | Whether this server is a primary or a replica, of which history, and its terms |
| `VOTES`, `FAILOVER_OFF` | For whom this voter voted, and whether failover is turned off |
| `kept-logs/` | Logs whose points are in segments, kept for replicas that were away, and to restore to a chosen moment |
| `LAST_CHANGE` | The checksum of the last change of the newest deleted log, by which servers compare their histories |
| `replaced/` | Changes that only an old primary had, and points that a new copy lacked. A person decides what to do with them |
| `replica-copies/` | On a primary: a copy that is being sent |
| `incoming.partial/`, `incoming/`, `installing/` | On a replica: a copy that is arriving, has arrived, and is being put in place |

`MANIFEST`, `RULES`, `DESCRIPTIONS`, and `DELETIONS` exist twice, the second time with `.2` at the end. Both have the same
content, and a start uses the one that is intact ([`storage/src/copies.rs`](crates/storage/src/copies.rs)). Files that end
in `.tmp`, `.new`, or `.partial` weren't finished, and the next start removes them. Every file has a version in its first
bytes, and Nova refuses to open one that a later version made.

The formats are specified byte by byte: segments in [RFC 0001](docs/rfcs/0001-segment-storage.md) and
[RFC 0014](docs/rfcs/0014-segment-format-2.md), the encodings of points in
[`compression/FORMAT.md`](crates/compression/FORMAT.md), and logs in [RFC 0003](docs/rfcs/0003-labels.md#salted-logs).
The others are described at the top of their source file in `crates/storage/src`.

### Why no step loses a write

Files are never changed in place. A segment is written under a temporary name, synchronized, and renamed. Then a new
manifest that lists it takes the place of the old one in a single step. Only after that is the log deleted. A crash between
any two steps leaves either the old state or the new one, and perhaps a file that nothing lists, which the next start
removes. Merges, deletions, and restores work in the same way.
[RFC 0001](docs/rfcs/0001-segment-storage.md) goes through each step.

## Starting again

1. **Lock the directory,** and check that this version can read its files.
2. **Read the small files:** the manifest, then rules, descriptions, deletions, and gaps. A damaged copy is replaced by the
   intact one.
3. **Open the segments** and read their indexes. One that can't be opened is noted, and Nova goes on without it and keeps
   trying.
4. **Read each log that segments don't replace yet,** once, and put its points back into memory.
5. **Finish what was interrupted,** such as a deletion that is in the log and not in its file.
6. **Accept connections,** and do the rest in the background.

An end of the log that was never synchronized is cut off, since nothing promised to keep it. If a log is damaged *before*
that, confirmed writes are missing. Then Nova keeps every intact write and the original file, and says so in `/status`
([`engine/src/recovery.rs`](crates/engine/src/recovery.rs)). It refuses to start only if it would otherwise show or delete
the wrong points, for example without the file of deletions.

The index of series isn't stored but built again at each start, for the reasons in
[RFC 0025](docs/rfcs/0025-store-the-index.md). So the number of a series changes with each start, and nothing on disk or
sent to a replica may use it.

`nova-server repair` handles damage while the server is stopped, as [Running Nova](docs/OPERATIONS.md#a-damaged-log)
describes. It uses the same code for reading as a start.

## In the background

One thread, `nova-checkpoint`, does all work on segments, one thing at a time and in this order
([`engine/src/checkpoint.rs`](crates/engine/src/checkpoint.rs)):

1. **Checkpoint:** writes sealed segments to disk, since writes may be waiting for their memory.
2. **Merge:** takes up to eight neighbors of about the same size, so that a point is written again about once for each
   level. Segments of 512 MiB or more aren't merged again. A segment with a damaged block is left alone, since merging would
   turn known damage into points that are silently missing ([RFC 0004](docs/rfcs/0004-merging-segments.md)).
3. **Remove:** deletes segments whose points have all expired, and writes others again without what expired or was deleted.

Expired and deleted points disappear from answers at once, because each view leaves them out. What the thread removes later
is only the space that they take. For expiry it waits until the clock and the limits have been steady for a while, so that
a mistake can be undone ([RFC 0008](docs/rfcs/0008-data-expiry.md)). A deletion begins a new log, which separates what was
written before from what comes after ([RFC 0013](docs/rfcs/0013-deleting-points.md)).

**Rollups** have a thread of their own ([`engine/src/rollups/roller.rs`](crates/engine/src/rollups/roller.rs)). It reads
segments on disk that a rollup doesn't have yet, calculates each period that they touch again from all of its points, and
writes the values like a client does. A point waits for every rollup that needs it before it is removed
([RFC 0019](docs/rfcs/0019-rollups.md)).

**On a full disk,** Nova refuses writes before the last space is gone, keeps a reserve, and uses it to remove what makes
room ([RFC 0012](docs/rfcs/0012-full-and-slow-disks.md)).

### Threads and tasks

| Name | Does |
| --- | --- |
| Threads of the runtime | All connections, replication, voting, and timers, as tasks of [Tokio](https://tokio.rs) |
| Threads for blocking work | The writer, which has one for itself, one for each query that runs, backups, and files of replication |
| `nova-log-sync` | Synchronizes the log with `fast`, notes in it how far it is durable, and seals segments that are old enough |
| `nova-checkpoint` | Everything on segments, see above |
| `nova-rollup` | Rollups |
| `nova-disk` | Asks how much space is left, and frees some, such as kept logs, before writes have to be refused |
| `nova-audit` | Writes `audit_file`, if it is set |

Nothing that can block, such as reading a file or waiting for a lock that is held for long, may happen on a thread of the
runtime.

### Locks of the engine

Whoever changes the engine has to take its locks in this order: the **log**, the **files** (rules and deletions), the
**records of rollups** (`round_records`), and then the **memory**. The comments on `Shared` in
[`engine/src/lib.rs`](crates/engine/src/lib.rs) say what each one protects. Two rules follow from them:

- The log is locked for the whole of a commit, and writers can wait for the checkpoint thread meanwhile. So that thread
  never waits for the log.
- The memory is locked only briefly. Reading files, matching regular expressions, sorting, and copying happen outside of
  it.

## How clients connect

| Interface | Address | Code | Described in |
| --- | --- | --- | --- |
| Nova's own protocol, one line for each request | `listen`, `tls_listen` | `crates/protocol`, `server/src/connection.rs` | [Commands](docs/COMMANDS.md) |
| The protocol of Redis, with its commands for time series and Nova's own | The same | `protocol/src/resp.rs`, `server/src/redis.rs`, `server/src/timeseries.rs` | [Redis](docs/REDIS.md), [RFC 0009](docs/rfcs/0009-redis-clients.md) |
| HTTP, with lines or JSON | `http_listen` | `server/src/http/` | [HTTP](docs/HTTP.md), [RFC 0015](docs/rfcs/0015-http.md) |
| Remote write and PromQL of Prometheus | `http_listen`, below `/prometheus/` | `crates/prometheus`, `crates/promql`, `crates/prometheus-api` | [Prometheus](docs/PROMETHEUS.md), [PromQL](docs/PROMQL.md) |
| Health, problems, and metrics | `status_listen` | `server/src/status.rs`, `server/src/monitor.rs` | [Monitoring](docs/OPERATIONS.md#monitoring), [RFC 0006](docs/rfcs/0006-health-and-metrics.md) |

All of them end in the same few functions of the engine, so a point that came from Prometheus can be read with `QUERY`. The
engine knows none of these protocols, and CI checks that it doesn't depend on PromQL.

Passwords, users with rights, and encryption are the server's work too. The engine doesn't know who asks.
[RFC 0010](docs/rfcs/0010-passwords-and-encryption.md) describes them, and
[where a security review can start](docs/policies/security-review.md) what protects each entrance.

## Backups

`BACKUP START` copies a database in use. It begins a new log, so that everything until then is in files that don't change
anymore, and then copies these in peace. A restore checks the whole backup before it creates a database from it. With the
logs that a server keeps, it can also stop at a chosen moment. [RFC 0020](docs/rfcs/0020-backup-and-restore.md) has the
steps, and [Running Nova](docs/OPERATIONS.md#backups) the commands.

## Replication and failover

Both are off by default, and [automatic failover](docs/rfcs/0026-automatic-failover.md) isn't ready to be relied on yet.

**Replication** ([RFC 0021](docs/rfcs/0021-replication.md)): a primary sends its log to up to eight replicas, which store
the changes in the same order in a log of their own, and answer reads.

- Every change has a **position**, a number that counts all changes of this database.
- Every promotion begins a new **term**. With the terms and the positions where they began, two servers can tell whether
  they share a history, or where it split.
- Writes don't wait for replicas. So a replica can be slightly behind, and the last moments before a failure can be missing
  on it.
- A replica that was away goes on from the logs in `kept-logs/`, or gets a copy of the whole database if those are gone.

**Failover** ([RFC 0026](docs/rfcs/0026-automatic-failover.md)): three or more **voters** watch each other. One of them can
be a **witness**, which votes and has no data.

- The primary asks the voters again and again to confirm its **lease**, the right to accept writes for a few seconds. If a
  majority doesn't confirm it, the primary stops accepting writes by itself.
- Once a lease has run out, a replica can ask for votes. A majority elects at most one server in a term, so two never accept
  writes at the same time, as long as their clocks run at about the same speed.

`crates/replication` decides all of this without a network or a disk, so tests can lose messages, cut connections, and stop
servers at every step. `server/src/replication/` moves the bytes.

## Crate boundaries

| Crate | Responsible for | Begin reading at | Uses |
| --- | --- | --- | --- |
| `types` | Names, labels, series, points, and the checks on them | `src/lib.rs` | |
| `compression` | Encodings of timestamps, values, and names | `FORMAT.md` | |
| `metrics` | Counters, histograms, and their text format | `src/lib.rs` | |
| `wal` | The log: format, synchronizing, reading, repairing | `src/lib.rs` | `types` |
| `storage` | Segments, the manifest, and all other files of a database | `src/store.rs`, `src/segment.rs` | `compression`, `wal` |
| `index` | Finding series by labels, and limits on series | `src/index.rs` | `types` |
| `query` | What queries mean, and running them on any source of points | `src/execute.rs` | `types` |
| `engine` | Everything that makes these a database: writes, views, checkpoints, expiry, deletions, rollups, backups | `src/lib.rs`, then `src/memory.rs`, `src/checkpoint.rs`, `src/view.rs` | `storage`, `index`, `query`, `metrics` |
| `protocol` | Reading commands and writing answers, for Nova's protocol and that of Redis | `src/lib.rs` | `query`, `types` |
| `prometheus` | Reading what Prometheus sends | `src/lib.rs` | `types` |
| `promql` | Reading, checking, and computing queries in PromQL | `src/lib.rs` | `types` |
| `prometheus-api` | Answering requests as Prometheus does, so that Grafana can use Nova | `src/lib.rs` | `engine`, `promql` |
| `replication` | Messages, terms, votes, and leases, without a network or a disk | `src/lib.rs` | |
| `server` | The program `nova-server`: connections, logins, limits, settings, HTTP, replication, status | `src/main.rs`, `src/connection.rs`, `src/writer.rs` | `engine`, `protocol`, and the four above |
| `client` | The library for Rust programs | `src/lib.rs` | `protocol` |
| `cli` | The program `nova-cli` | `src/main.rs`, `src/session.rs` | `client` |
| `bench` | Load generator, comparison of results, and microbenchmarks | `src/main.rs`, [benchmarks](benchmarks/README.md) | `client`, `engine`, `server` |

Three rules keep them apart:

- **What decides doesn't read files or talk to a network,** where that is possible. `query`, `promql`, and `replication` can
  be tested with plain values for that reason.
- **Files of a database are synchronized through `nova_wal::sync` only,** so that tests of lost power know what is on the
  disk. Clippy refuses the original calls in `wal`, `storage`, `engine`, and `server`.
- **No crate has `unsafe` code.** The workspace forbids it. Only dependencies have some.

A new crate needs an owner of its own, and not only a name. Outside of the workspace are the [fuzz targets](fuzz/README.md)
and the website in `nova-console`.

## What isn't there

- **Dividing the data among several servers,** and members of a cluster that find each other. One server has all series.
- **Old points in object storage.**
- **Writes that wait for a replica.** Replication is always asynchronous.
- **One query on several cores.** [RFC 0024](docs/rfcs/0024-queries-on-several-cores.md) proposes it.

The [roadmap](ROADMAP.md) says what is planned. These aren't goals before 1.0:

- General-purpose relational transactions
- Every query language at once
- Performance claims without reproducible evidence
- Compatibility that compromises clear time-series semantics

## Where to read on

| Topic | Documents |
| --- | --- |
| Files and recovery | [0001 Segment storage](docs/rfcs/0001-segment-storage.md), [0014 Segment format, version 2](docs/rfcs/0014-segment-format-2.md), [0004 Merging](docs/rfcs/0004-merging-segments.md), [0023 Upgrades and older files](docs/rfcs/0023-upgrades.md) |
| Writes and disks | [0007 Durability modes](docs/rfcs/0007-durability-modes.md), [0012 Full and slow disks](docs/rfcs/0012-full-and-slow-disks.md), decisions [0001](docs/adr/0001-group-commit.md) and [0002](docs/adr/0002-single-writer.md) |
| Series and labels | [0003 Labels in commands and the log](docs/rfcs/0003-labels.md), [0016 Longer names](docs/rfcs/0016-longer-names-and-labels.md), [0011 Listing names](docs/rfcs/0011-listing-names.md), [0025 Store the index, or not](docs/rfcs/0025-store-the-index.md) |
| Queries | [0002 Query semantics](docs/rfcs/0002-query-semantics.md), [0005 Serving queries](docs/rfcs/0005-serving-queries.md), [0018 PromQL](docs/rfcs/0018-promql.md), decision [0003](docs/adr/0003-reading-blocks.md) |
| Points that go away | [0008 Data expiry](docs/rfcs/0008-data-expiry.md), [0013 Deleting points](docs/rfcs/0013-deleting-points.md), [0019 Rollups](docs/rfcs/0019-rollups.md), [0027 Previews and a record](docs/rfcs/0027-previews-and-record.md) |
| Interfaces | [0009 Redis clients](docs/rfcs/0009-redis-clients.md), [0015 HTTP](docs/rfcs/0015-http.md), [0017 Data from Prometheus](docs/rfcs/0017-receive-data-from-prometheus.md), [0022 Protocol versions](docs/rfcs/0022-protocol-versions.md) |
| Running it | [0006 Health and metrics](docs/rfcs/0006-health-and-metrics.md), [0010 Passwords and encryption](docs/rfcs/0010-passwords-and-encryption.md), [0020 Backup and restore](docs/rfcs/0020-backup-and-restore.md) |
| Several servers | [0021 Replication](docs/rfcs/0021-replication.md), [0026 Automatic failover](docs/rfcs/0026-automatic-failover.md) |

An RFC was written before its code, so it can describe more than one way. Where it matters, a section such as "What was
built" says what became of it. If an RFC and the code differ and nothing explains why, that is a mistake in one of them:
please report it.

To change something, go on with [CONTRIBUTING.md](CONTRIBUTING.md).
