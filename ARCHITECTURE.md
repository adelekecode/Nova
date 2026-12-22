# Nova architecture

Nova takes inspiration from Redis's engineering philosophy—small command execution, append-only
durability, and operational simplicity—without copying Redis or treating time-series data as
ordinary key/value records.

This document separates what Nova does **today** from the architecture it is **working toward**.

## Design principles

1. Do as little as possible for each request and each point, and keep foreground command execution small and
   predictable. Nova should be fast by itself on any machine, so this comes before tuning for a disk.
2. Acknowledge writes only after the configured durability boundary is satisfied.
3. Bound memory, queues, requests, and background work.
4. Optimize layouts for time-ordered numerical data.
5. Move compression, compaction, snapshots, and replication off the command path.
6. Prefer explicit, versioned, testable formats over opaque serialization.
7. Add concurrency only when measurements show it improves the target workload.
8. Treat crash recovery and observability as product features.

## Current architecture

```text
client
  |
  v
TCP line protocol -> parser -> engine with a single writer
                                  |
                                  +-> append + sync checksummed WAL (sync later if fast)
                                  |
                                  +-> ordered in-memory series
```

The TCP server accepts connections concurrently and passes their writes to a single writer. The
writer appends every waiting write to the WAL, synchronizes once, updates the visible in-memory
index, and then acknowledges them all. This is group commit: writes that arrive during one
synchronization share the next. The writer never waits for more writes, so grouping adds no delay
of its own. If a group fails, all of it is rolled back and every write in it is refused.

Startup opens the segments on disk and replays the logs they don't cover yet. Range reads combine disk and
memory, and do not wait for a synchronization in progress.

Points in memory are divided into segments. New points go to the active segment, where each series has
a column of timestamps and one of values. A point older than the newest of its series goes to a small
ordered map instead, so it never has to move the points after it. Once the active segment holds 1,000,000
points or 64 MiB, it is sealed: it never changes again, and reads use it without a lock. When the same
timestamp is in several segments, the newest segment wins.

Sealing also starts a new log. A background thread writes the sealed segment to an immutable file, lists
it in the manifest, and only then deletes the old log. Writes that reach the memory limit wait for this
thread, and are refused if the disk is failing. [RFC 0001](docs/rfcs/0001-segment-storage.md) explains
why no step can lose an acknowledged write. When it has nothing to move, the same thread merges small
files into larger ones, as [RFC 0004](docs/rfcs/0004-merging-segments.md) describes. Reads that need the
disk run on separate threads, so they don't hold up other connections.

A query finds its series in the label index, takes a fixed view of memory and disk, and then runs without
any lock, so writes go on. At most four queries run at once, and each is limited in time, memory, and the
points it reads and returns. [RFC 0005](docs/rfcs/0005-serving-queries.md) describes this.

The server counts and times commands, log synchronizations, checkpoints, and merges. It can report them
over HTTP on a separate address, together with its health.
[RFC 0006](docs/rfcs/0006-health-and-metrics.md) describes this.

This is a correctness baseline. It is not yet the target storage layout or a final claim about the
best scheduling model.

## Target architecture

```text
                  RESP3 / HTTP / Prometheus / native clients
                                      |
                                      v
                            network + protocol layer
                                      |
                                      v
                         serialized command executor
                              /               \
                             v                 v
                       write engine         query engine
                             \                 /
                              v               v
                         time-series engine + index
                                      |
                         mutable in-memory segments
                                      |
                         seal · compress · checksum
                                      |
                         immutable disk segments
                                      |
                      compact · retain · downsample
                                      |
                           object storage tiers

          background: WAL · snapshots · compression · compaction · replication
```

## Write path

```text
receive -> parse -> validate -> resolve series -> append WAL -> memory segment -> acknowledge
                                                                  |
                                                                  v
                                                     seal and flush in background
```

With `fast`, the default, writes are acknowledged first and synchronized by a background thread, and losing power
can undo the last second of them. Otherwise they are synchronized before they are acknowledged, either each on its own
(`always`) or in groups (`group`). [RFC 0007](docs/rfcs/0007-durability-modes.md) describes
what each mode guarantees, also when the disk is slow or fails.

There is one writer. On a laptop, splitting writes among several logs is slower, because their
synchronizations compete for the disk ([decision 0002](docs/adr/0002-single-writer.md)). This has to be
[measured again](benchmarks/comparison/README.md#what-has-to-be-measured-again) on a server.

## Read path

```text
query -> plan -> label index -> prune by time -> scan memory + disk -> aggregate -> merge -> return
```

The planner should select only relevant series and segments. Segment metadata enables time
pruning and aggregate pushdown. Decoders operate directly on compressed blocks where practical.
Every query receives memory, time, and result limits.

## Series and segments

A series is identified by a metric name and a canonical set of labels:

```text
cpu.usage{host="web-01", region="lagos", rack="4"}
```

Each series owns a sequence of bounded time segments:

```text
series
├── mutable segment
├── immutable segment
├── immutable segment
└── ...
```

Segments store timestamps and values in separate sequential buffers. This reduces allocation
overhead, improves cache locality, and makes column-specific compression possible.

The initial size—whether 4,096 points or another byte/point threshold—will be selected through
benchmarks rather than fixed by intuition.

## Compression

Candidate timestamp encodings include delta and delta-of-delta. Candidate value encodings include
Gorilla-style XOR, whole numbers with a power of ten for decimal values, run-length encoding for repeats, and
plain values when compression would add cost without benefit. Labels and metadata may use dictionary encoding.

Codecs are block-scoped, checksummed, versioned, and selected using representative datasets.
Corrupt or unknown blocks fail safely.

## Labels and indexing

Nova's target index maps label pairs to candidate series IDs:

```text
host=web-01  -> {series 1, series 9, series 20}
region=lagos -> {series 1, series 2, series 9}
```

Set intersection answers compound selectors without scanning every series. Cardinality budgets,
persistent index recovery, tombstones, and index garbage collection are part of the design—not
afterthoughts.

## Persistence and recovery

The current WAL frame is:

```text
magic[4] | payload_length[u32] | crc32[u32] | payload
```

The payload contains a metric length, UTF-8 metric bytes, any labels, an `i64` millisecond timestamp, and the
raw IEEE-754 bits of an `f64`, all using little-endian integers.

If an append fails, for example because the disk is full, Nova truncates the log back to the end of
the last durable frame before accepting another write. If that rollback fails, writes are refused
until it succeeds, so an acknowledged frame never follows a partial one.

On startup, an incomplete final frame is treated as an interrupted append and truncated. Anything
else that isn't an intact frame stops startup with the file unchanged. The checksum does not cover
the length field, so before truncating, Nova also checks that the apparent tail holds neither a
complete payload with a damaged length nor any intact frame.

`nova-server repair` handles such logs offline. It reads them with the same parser as startup, skips
forward from damage to the next intact frame, and writes the intact frames to a new file. That file
is synchronized and replayed as a check before it atomically replaces the log, and the original is
kept under another name. Frames are independent upserts, so dropping a damaged one affects only the
points it held: an earlier value for the same timestamp becomes visible again.

A repair writes a log with a newer format, which Nova reads and continues like any other. It has a start of 4,108 bytes with
a random number, the salt, and each entry has a checksum over its header, so Nova always knows where it ends.
[RFC 0003](docs/rfcs/0003-labels.md#salted-logs) describes it.

A frame that matches its checksum, but holds something that only a newer version knows, isn't damage. A repair refuses
to drop it unless `--drop-unknown-records` is given. The marker that replaces the contents of log 0 only counts as the first
frame of a log, since Nova never writes it anywhere else.

Power loss during a synchronization can persist parts of an unacknowledged group out of order. Nova cuts off the
end of the log after the last synchronization by itself when it starts. With the durability `fast`, this also
removes writes that were acknowledged but not synchronized.

Damaged segments are repaired by the same command. Their index has its own checksum and says where each block is,
so a repair copies the intact blocks to a new segment and never searches damaged bytes. If the index is wrong about
the points of a block whose checksum matches, the repair keeps them and describes them again. The new segment takes the
place of the old one in the manifest, since the order of segments decides which value of a timestamp wins. Without
a readable index, the repair is refused.

The target recovery chain is:

```text
manifest -> immutable segments -> replay recent WAL tail -> serve
```

This bounds recovery time. The index of series is created again at each start, for the reasons in
[RFC 0025](docs/rfcs/0025-store-the-index.md). WAL truncation only occurs after the corresponding checkpoint and
segments are durable.

## Data expiry

Every series has a limit on the age of its points, from a setting or from a stored rule. Reads calculate the
first timestamp that is still visible and leave out the rest, so a point disappears on time whether or not it was
deleted. A background thread later deletes whole segments, or writes them again without what has expired. It
removes older versions of a point before newer ones, so no tombstones are needed. It only deletes when the clock
and the limits have been steady for a while, and never relative to a time later than the newest point.
[RFC 0008](docs/rfcs/0008-data-expiry.md) has the details.

## Deleting points

A deletion starts a new log, which separates everything written before it from everything after it, and is then
stored in a file of its own. Reads hide its points in all older logs and segments. Segments that are written later
leave them out, and their higher numbers say so. The same background thread as for expiry rewrites the remaining
segments within a day, and then drops the deletion. [RFC 0013](docs/rfcs/0013-deleting-points.md) has the details.

## Background work

Foreground execution should not perform unbounded compression, compaction, retention, snapshot,
or replication work. Background workers receive explicit concurrency, I/O, memory, and queue
budgets. When those budgets are exhausted, Nova applies observable backpressure.

## Replication and distribution

A primary streams its log to replicas ([RFC 0021](docs/rfcs/0021-replication.md)). Every change has a position, and
every promotion begins a new term, so two servers can tell whether they share a history. A replica that was away
catches up from the logs that the primary keeps, or gets a copy of the whole database when they are gone. Writes don't
wait for replicas, so a replica can be slightly behind, and the last moments before a failure can be missing on it.

Automatic failover ([RFC 0026](docs/rfcs/0026-automatic-failover.md)) uses votes and leases among three or more voters,
one of which can be a witness without data. A primary confirms writes only while a majority confirms its lease. Both are
off by default. `crates/replication` decides without a network or a disk, so a simulation can test it with lost messages,
cuts, and crashes, and `crates/server/src/replication` moves the bytes.

Sharding, cluster membership, and consensus are intentionally deferred until the single-node
storage and recovery model is stable. Consensus may coordinate metadata; it is not a
substitute for designing correct local persistence.

## Crate boundaries

```text
crates/
├── server        Process lifecycle, networking, and command scheduling
├── protocol      Wire command and response parsing
├── engine        Write/read semantics and in-memory state
├── storage       Segment files, merging, and the manifest of live segments
├── index         Series identity, label lookup, and limits on series
├── query         Query planning, aggregation, and limits
├── promql        Reading and checking queries in the language of Prometheus
├── metrics       Counters, histograms, and the text format for monitoring systems
├── wal           Append-only log format, synchronization, repair, and replay
├── compression   Timestamp, value, and metadata codecs for segments
├── replication   Messages, terms, votes, and leases of replication and failover
├── types         Shared domain types and validation
├── cli           User and operator command-line client
├── client        Client library for Rust programs: connections, batches, and repeated requests
└── bench         Load generator, result comparison, and microbenchmarks
```

The log's records are specified in [RFC 0003](docs/rfcs/0003-labels.md), and the formats of segments
in [RFC 0001](docs/rfcs/0001-segment-storage.md), [RFC 0014](docs/rfcs/0014-segment-format-2.md), and
[`compression/FORMAT.md`](crates/compression/FORMAT.md).
Query results are defined in [RFC 0002](docs/rfcs/0002-query-semantics.md).

More client crates should be introduced when real implementations
need independent ownership—not merely to make the workspace appear larger.

## Non-goals before 1.0

- General-purpose relational transactions
- Distributed consensus before local durability is proven
- Every query language at once
- Performance claims without reproducible evidence
- Compatibility that compromises clear time-series semantics

See [ROADMAP.md](ROADMAP.md) for the implementation order and exit criteria.

