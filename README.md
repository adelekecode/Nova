<div align="center">

# Nova

### A fast, focused time-series database for the systems that never stop producing data.

**Memory-first. Durable by design. Built from the ground up in Rust.**

[Vision](#the-vision) · [Use cases](docs/USE_CASES.md) ·
[Architecture](#where-nova-is-going) · [Quick start](#quick-start) · [Roadmap](ROADMAP.md) ·
[Contributing](CONTRIBUTING.md)

</div>

---

Nova is an open-source time-series database inspired by the qualities that made Redis enduring:
a small command path, predictable latency, operational simplicity, and an architecture engineers
can understand.

It applies those ideas to a different problem: storing and querying enormous streams of timestamped
data. Nova is being designed for infrastructure metrics, IoT telemetry, financial ticks, energy
systems, industrial sensors, and every environment where data arrives continuously and recent
answers need to be fast.

> [!WARNING]
> Nova is pre-alpha software. Today it is a working foundation, not a production database. Its
> storage format and protocol will change before the first stable release.

## The vision

Modern systems generate more time-series data every year, but operating the databases behind that
data can still be expensive and complex. Nova's long-term goal is to make high-performance
time-series storage feel simple:

- **Fast enough for the hot path** — low-latency ingestion and recent-data reads without routing
  every operation through a heavyweight query engine.
- **Efficient across time** — mutable data in memory, compressed immutable segments on disk, and
  optional object storage for deep history.
- **Predictable under load** — foreground command execution stays small while compression,
  compaction, snapshots, and replication happen in controlled background work.
- **Understandable to operators** — explicit durability, observable resource use, safe defaults,
  and a deployment model that does not require a large platform team.
- **Embeddable and extensible** — a clean Rust core that can eventually power a standalone server,
  edge deployments, and application-native telemetry.

Nova is not intended to become a general-purpose relational database. It is being built to do one
job exceptionally well:

> Ingest timestamped data continuously, retain it efficiently, and answer time-oriented questions
> with predictable speed.

## Project direction

Nova is currently proving the single-node durability boundary before moving into the storage engine
that will make it a serious time-series system. The project is intentionally walking through the
database in layers:

- A small TCP command path with clear, machine-readable errors
- Durable WAL-backed writes and deterministic restart recovery
- Explicit crash, corruption, shutdown, and resource-limit behavior
- Bounded in-memory time-series segments
- Immutable segment files with checksums, manifests, snapshots, and repair tooling
- Compression, labels, indexing, aggregation, retention, and downsampling
- Benchmarks and observability before any performance claims
- Ecosystem integrations only after the core semantics are solid

That order matters. Nova should become fast because its storage and execution model are measured
and understood, not because the project skipped over recovery, limits, or operator trust.

## Why build another time-series database?

Nova starts from a deliberately different center of gravity.

| Nova's direction | What it means |
| --- | --- |
| Redis-inspired execution | A short, serialized command path before introducing concurrency only where measurements justify it |
| Time-series-native storage | Segments, timestamp compression, value compression, retention, and downsampling are foundational concerns |
| Rust from day one | Memory safety, explicit resource ownership, and performance without a garbage collector |
| Memory-first, not memory-only | Recent data remains immediately accessible while historical data moves through durable storage tiers |
| Small core, rich edges | Persistence, compaction, replication, integrations, and query interfaces evolve around a focused engine |

The goal is not to win a synthetic benchmark at any cost. The goal is sustained throughput,
predictable tail latency, compact storage, rapid recovery, and an operational experience people
trust.

## Where Nova is going

```text
                           Clients and integrations
                 RESP3 · HTTP · Prometheus · native SDKs
                                      |
                                      v
                         Network and command layer
                                      |
                                      v
                    Small, predictable execution core
                           /                    \
                          v                      v
                    Write engine            Read engine
                          \                      /
                           v                    v
                       Mutable in-memory time segments
                                      |
                         seal · compress · checksum
                                      |
                                      v
                    Immutable local storage segments
                                      |
                    compact · retain · downsample · tier
                                      |
                                      v
                         Object storage / deep history

                Background: snapshots · replication · indexing
```

Points are grouped into bounded segments, and compressed on disk with delta-of-delta encoding for
timestamps and XOR encoding for values. Small segments are merged into larger ones. Retention,
replication, and object storage are planned.

Those are design targets, not current claims. Each technique will earn its place through
reproducible benchmarks, failure testing, and documented tradeoffs.

## Where we are

Nova is being built in deliberate layers:

1. **Durable vertical slice** — WAL-backed writes, restart recovery, time-range reads, TCP server,
   CLI, bounded requests/connections, clean shutdown, batch writes, and correctness tests.
2. **Segmented storage** — bounded memory segments, immutable disk segments, timestamp/value
   compression, snapshots, retention, and background flushing.
3. **Query and indexing** — labels, inverted indexes, aggregations, downsampling, query limits,
   and versioned protocols.
4. **Operational maturity** — benchmarks, observability, backup tooling, corruption handling,
   stable storage compatibility, and production hardening.
5. **Distributed Nova** — streaming replication, failover, partitioning, sharding, and tiered
   object storage after the single-node engine is proven.

Milestone 1, the durable single-node vertical slice, is complete. Since then, labels, bounded memory,
compressed segments on disk that merge in the background, queries across series, and metrics about the
server itself have been added. A choice of durability modes is next.

| Milestone 1 area | Status |
| --- | --- |
| WAL-backed writes, restart recovery, TCP server, CLI, range reads | Complete |
| Real TCP integration tests | Complete |
| Clean shutdown and final durability flush | Complete |
| Torn/truncated WAL-tail repair | Complete |
| Automated crash and corruption matrix | Complete |
| Metric, WAL-frame, request, and connection limits | Complete |
| Duplicate timestamp and out-of-order write semantics | Complete |
| Batch write command with atomicity rules | Complete |
| Config file and precedence rules | Complete |
| Graceful resource exhaustion behavior | Complete |

See the complete [development roadmap](ROADMAP.md), [architecture](ARCHITECTURE.md), and
[project vision](docs/VISION.md).

## Quick start

Nova hasn't been released yet, so there is nothing to download. Both ways below build it from a copy of
this repository.

### With Docker

This needs Docker with Compose, and no Rust. From the root of the repository, build Nova and start it:

```bash
docker compose up --detach --wait
```

The first build takes several minutes. The image contains `nova-cli` too:

```bash
docker compose exec nova nova-cli WRITE cpu.usage 1700000000000 42.5
docker compose exec nova nova-cli RANGE cpu.usage 0 1800000000000
```

Data is kept in a volume. It is still there after `docker compose down` and the next start, unless you
add `--volumes`, which **deletes it**. After changing or updating the code, add `--build` to the first
command. To make `INFO` show the commit that the image was built from, build it with:

```bash
NOVA_COMMIT="$(git rev-parse HEAD)" docker compose build
```

> [!CAUTION]
> Nova has no password yet, so everyone who can connect can read and change all data. In a container it
> has to listen on all of the container's addresses, or nothing outside could reach it. That is why
> [`compose.yaml`](compose.yaml) opens the port on `127.0.0.1` only, where just this computer can connect.
> Don't remove that address from `ports`. Docker opens ports past firewalls such as `ufw`.

The process runs as a user without privileges (65532). If you replace the volume with a directory of your
own, that user has to be able to write to it.

### With Rust

Nova currently requires Rust 1.90 or newer.

Start the server:

```bash
cargo run -p nova-server
```

Then use the CLI from another terminal, either one command at a time:

```bash
cargo run -p nova-cli -- PING
cargo run -p nova-cli -- WRITE cpu.usage 1700000000000 42.5
cargo run -p nova-cli -- BATCH cpu.usage 1700000001000 43.1 mem.used 1700000001000 80.0
cargo run -p nova-cli -- RANGE cpu.usage 0 1800000000000
cargo run -p nova-cli -- QUERY cpu.usage 0 1800000000000 AVG EVERY 60000
cargo run -p nova-cli -- INFO
```

or interactively, similar to `redis-cli`:

```bash
cargo run -p nova-cli
nova> PING
PONG
nova> WRITE cpu.usage 1700000000000 42.5
OK
```

The interactive CLI keeps one server connection open, supports line editing and command history,
and understands local commands such as `HELP`, `?`, `CLEAR`, `QUIT`, `EXIT`, and `Q`. History is
stored at `~/.nova-cli-history` by default; use `--history-file path/to/history` to choose a
different file or `--no-history` to disable it.

`nova-cli` connects to `127.0.0.1:7422` by default. Use a full address:

```bash
cargo run -p nova-cli -- --address 127.0.0.1:7422 INFO
```

or split host and port, matching common database-client conventions:

```bash
cargo run -p nova-cli -- -h 127.0.0.1 -p 7422 INFO
```

The CLI also supports `NOVA_ADDRESS`, `NOVA_HOST`, `NOVA_PORT`, `NOVA_CLI_HISTORY`, `--raw`, and
`--no-color`. Piped input is accepted and reuses one connection:

```bash
printf 'PING\nINFO\n' | cargo run -p nova-cli -- --raw
```

For connection diagnostics, run:

```bash
cargo run -p nova-cli -- DOCTOR
```

Nova listens on `127.0.0.1:7422` and stores data under `./nova-data` by default. Use `--listen`
and `--data-dir` to change those server values. Pass `--no-banner` to `nova-server` to suppress
the startup banner.

Only one server can use a data directory at a time. Nova locks it through a `nova.lock` file, and a
second server pointed at the same directory exits with an error. The lock is released when the
process ends, even after a crash, so a leftover `nova.lock` is harmless and never needs deleting.

Ctrl-C and `SIGTERM` both shut the server down cleanly. It stops accepting connections, gives active
ones up to five seconds to finish, then performs a final flush and exits.

### Monitoring

Nova can answer HTTP requests about itself on a separate address. This is off by default:

```bash
cargo run -p nova-server -- --status-listen 127.0.0.1:7423
```

| Path | Answer |
| --- | --- |
| `/health` | 200, or 503 if the server has to be restarted |
| `/ready` | 200 while the server accepts commands, or 503 while it starts or stops |
| `/metrics` | Metrics for Prometheus and other systems that read OpenMetrics |
| `/status` | A summary, and what is wrong at the moment |

A full disk doesn't change the first two, because reads still work. To find out about it, alert on
`nova_failing`. [RFC 0006](docs/rfcs/0006-health-and-metrics.md) lists every metric.

There is no password, so only use an address that others can't reach. Both addresses need file handles, one
for each connection. If the limit is low (`ulimit -n`), new clients have to wait until others leave.

### Repairing a damaged log

If the log is damaged, the server refuses to start instead of guessing what is missing. With the
server stopped, see what is damaged and what can be recovered. This checks every log that isn't in
segments yet:

```bash
cargo run -p nova-server -- repair --data-dir ./nova-data
```

This changes nothing. Add `--apply` to keep every intact write, including those after the damage,
and drop the rest. The original log is kept next to the new one as `nova.wal.damaged-1`, so a repair
needs enough free space for a second copy of the log. The command exits with 0 if the log is intact
or was repaired, 2 if it found damage and left it in place, and 1 on errors.

If a damaged write had replaced an earlier value, the earlier value becomes visible again.

There is no repair for damaged segments yet. If part of one is damaged, reads that need that part fail
with `CORRUPT` and name the file. If its index is damaged or the file is missing, the server doesn't
start. Restore the data directory from a backup in both cases.

### Configuration file

`nova-server` can also read a TOML config file:

```toml
listen = "127.0.0.1:7422"
data_dir = "./nova-data"
status_listen = "127.0.0.1:7423"
no_banner = false
max_connections = 1024
max_request_bytes = 8192
client_idle_timeout_ms = 60000
max_series = 1000000
max_series_per_metric = 100000
max_values_per_label = 100000
max_memory_bytes = 1073741824
max_segment_points = 1000000
max_segment_bytes = 67108864
max_concurrent_queries = 4
max_query_series = 10000
max_query_scanned_points = 50000000
max_query_result_points = 1000000
max_query_memory_bytes = 268435456
query_timeout_ms = 30000
```

Pass it with `--config path/to/nova.toml` or `NOVA_CONFIG`. Configuration precedence is explicit:
defaults, then config file, then environment variables, then command-line flags. Supported
environment overrides are `NOVA_LISTEN`, `NOVA_DATA_DIR`, `NOVA_STATUS_LISTEN`, `NOVA_NO_BANNER`,
`NOVA_MAX_CONNECTIONS`, `NOVA_MAX_REQUEST_BYTES`, `NOVA_CLIENT_IDLE_TIMEOUT_MS`, `NOVA_MAX_SERIES`,
`NOVA_MAX_SERIES_PER_METRIC`, `NOVA_MAX_VALUES_PER_LABEL`, `NOVA_MAX_MEMORY_BYTES`,
`NOVA_MAX_SEGMENT_POINTS`, `NOVA_MAX_SEGMENT_BYTES`, `NOVA_MAX_CONCURRENT_QUERIES`,
`NOVA_MAX_QUERY_SERIES`, `NOVA_MAX_QUERY_SCANNED_POINTS`, `NOVA_MAX_QUERY_RESULT_POINTS`,
`NOVA_MAX_QUERY_MEMORY_BYTES`, and `NOVA_QUERY_TIMEOUT_MS`.

## Current protocol

| Command | Meaning |
| --- | --- |
| `PING` | Check server health |
| `WRITE <series> <timestamp-ms> <value>` | Durably write one point |
| `BATCH <series> <timestamp-ms> <value> [<series> <timestamp-ms> <value> ...]` | Durably write multiple points as one atomic WAL frame |
| `RANGE <series> <start-ms> <end-ms>` | Read an inclusive time range of one series |
| `QUERY <selector> <start-ms> <end-ms> [<operation>]` | Read or [aggregate](#queries) every series that matches conditions on labels |
| `EXPLAIN QUERY ...` | Run a query and show what it cost instead of its result |
| `INFO` | Show version, build, metric, series, segment, and point counts, and memory use |

A series is a metric name with optional labels, such as `cpu.usage` or
`cpu.usage{host="web-01",region="lagos"}`. The order of labels doesn't matter. Values can contain
spaces, and `"` and `\` are written as `\"` and `\\`. The same metric with other labels, or without
any, is a different series. `RANGE` reads exactly the series it names.

### Queries

`QUERY` selects every series of a metric, or those that match conditions on their labels:

```text
QUERY cpu.usage 0 1800000000000 LAST 1
QUERY cpu.usage{region="lagos",host!="web-01"} 0 1800000000000 MAX
QUERY cpu.usage{host=~"web-.*"} 0 1800000000000 AVG EVERY 60000 BY region
```

Conditions compare a label with a value (`=`, `!=`), compare its whole value with a regular expression
(`=~`, `!~`), or ask whether the label exists (`host`, `!host`). The operation is one of:

- nothing, for all points
- `LAST <count>`, for the most recent points of each series
- `MIN`, `MAX`, `SUM`, `COUNT`, `AVG`, or `RATE`, for one value per series. `RATE` is the increase per
  second of a counter. `EVERY <ms>` gives one value for each period, at the time it starts.
  `BY <label>,...` combines the series with the same values for these labels, and `COMBINED` combines all.

The response is `SERIES <count>`, and then for each series its key, its number of points, and that many
timestamps and values, all separated by spaces:

```text
SERIES 2 cpu.usage{region="accra"} 1 0 5 cpu.usage{region="lagos"} 2 0 20 60000 21.5
```

A query sees all data as it was at one moment, and writes continue while it runs. It is refused, rather
than answered in part, if it needs more than the [limits](#configuration-file) allow. By default four run
at once, and others wait. [RFC 0005](docs/rfcs/0005-serving-queries.md) describes the commands, and
[RFC 0002](docs/rfcs/0002-query-semantics.md) defines every result.

### Formats and limits

Commands and responses are newline-delimited. This intentionally small protocol gives the engine
a testable interface while its semantics mature. RESP3 and ecosystem-compatible ingestion
interfaces will be evaluated in later milestones.

Current safety limits are deliberately conservative: metric names are capped at 255 bytes,
a series can have 32 labels with names up to 64 and values up to 255 bytes, WAL
frame payloads are capped at 16 KiB, request lines are capped at 8,192 bytes, the server
allows up to 1,024 active TCP connections, and clients are closed after 60 seconds without a
complete request line or without accepting any of a pending response.

By default the server accepts 1,000,000 series, 100,000 of them for one metric, and 100,000 distinct
values for one label name. A write that would create a series beyond that is refused, while existing
series stay writable. This stops a label holding something unique, such as a request ID, from using
up memory.

New points are kept in memory and in the log. After every 1,000,000 points or 64 MiB, Nova moves them to
an immutable, compressed file in the `segments` directory and deletes the log. Reads use both. Small
files are merged into larger ones in the background. That needs free space for the merged file, which
can be as large as 4 GiB.

Memory for points and series is limited to about 1 GiB (`max_memory_bytes`). Writes that reach the limit
wait for points to move to disk. They are refused with `MEMORY_LIMIT` if the disk is failing, or if
series and segment indexes alone fill the memory. The limit doesn't cover responses being built, so
reading millions of points at once needs extra memory.

`WRITE` is an upsert keyed on `(series, timestamp)`: writing an existing timestamp again replaces
the previously visible value. Points may be written in any timestamp order — Nova does not require
monotonically increasing timestamps per series — and `RANGE` always returns results in ascending
timestamp order regardless of the order they were written or replayed from the WAL in.

`BATCH` validates every point before execution, persists the batch in one checksummed WAL frame,
and makes the points visible only after that frame is durable. Duplicate `(series, timestamp)` pairs
inside a batch use the last value in command order. A batch must fit in one 16 KiB frame, where
each point takes 18 bytes plus its metric name and labels: about 600 points with 9-character names.
The default limit on request lines is usually reached first.

Failures respond with `ERR <CODE> <message>`, where `<CODE>` is a stable, machine-readable
identifier that a client can match on without parsing the human-readable message:

| Code | Meaning |
| --- | --- |
| `UNKNOWN_COMMAND` | The command name isn't recognized |
| `WRONG_ARITY` | The command was sent with the wrong number of arguments |
| `INVALID_METRIC` | The metric name is empty, too long, or contains unsupported characters |
| `INVALID_LABELS` | The labels are malformed, repeated, too long, or too many |
| `INVALID_NUMBER` | A timestamp or value argument couldn't be parsed |
| `INVALID_RANGE` | `start` was greater than `end` |
| `INVALID_MATCHER`, `INVALID_REGEX` | A condition on a label is malformed |
| `INVALID_OPERATION`, `INVALID_LAST`, `INVALID_BUCKET`, `INVALID_GROUPING` | What a query should compute is malformed |
| `BATCH_TOO_LARGE` | A `BATCH` didn't fit in one WAL frame; nothing was written, so split it and retry |
| `SERIES_LIMIT`, `METRIC_SERIES_LIMIT`, `LABEL_VALUES_LIMIT` | The write would create a series beyond a [limit](#configuration-file); nothing was written |
| `MEMORY_LIMIT` | Memory is full and points can't be moved to disk; nothing was written |
| `SERIES_LIMIT`, `SCAN_LIMIT`, `RESULT_LIMIT`, `MEMORY_LIMIT` | The query needs more than a [limit](#configuration-file) allows |
| `DEADLINE_EXCEEDED` | The query ran, or waited for others, for too long |
| `REQUEST_TOO_LARGE` | A request line exceeded the configured byte limit |
| `TOO_MANY_CONNECTIONS` | The server's active connection limit was reached |
| `IDLE_TIMEOUT` | A client stayed connected without completing a request line before the idle timeout |
| `CORRUPT` | A log is damaged, see [Repairing a damaged log](#repairing-a-damaged-log), or a segment is |
| `IO` | A durable-storage I/O operation failed |

## Workspace

```text
crates/
├── server          Process lifecycle, networking, and scheduling
├── protocol        Wire command and response parsing
├── engine          Write/read semantics and in-memory state
├── storage         Segment and persistence coordination
├── index           Series identity and label lookup
├── query           Query planning, aggregation, and limits
├── metrics         Counters, histograms, and their text format
├── wal             Checksummed append-only log and recovery
├── compression     Timestamp, value, and metadata codecs
├── replication     Replication and failover primitives
├── types           Shared domain types and validation
├── cli             User and operator command-line client
└── bench           Write-load generator and microbenchmarks
```

The crates are separated around architectural boundaries so storage formats, scheduling, and
protocols can evolve without turning Nova into a monolith.

## Principles for the project

- Correctness before cleverness
- Benchmarks before performance claims
- Failure recovery as a first-class feature
- Stable behavior before broad compatibility
- Small, reviewable changes with documented tradeoffs
- An open design process for consequential architecture decisions

## Join the project

Nova is early enough that thoughtful contributors can shape its foundations. Useful contributions
include storage-format experiments, crash and corruption tests, representative datasets,
benchmarks, documentation, protocol design, and careful reviews.

Start with [CONTRIBUTING.md](CONTRIBUTING.md). Explore the intended applications in
[docs/USE_CASES.md](docs/USE_CASES.md). Large changes to storage, public APIs, protocols, or
architecture should begin with an issue or [RFC](docs/rfcs/README.md) so the reasoning remains
visible to the community.

If the idea of building a database from first principles excites you, Nova has plenty of hard,
worthwhile problems waiting.

## License

Nova is open source under the [MIT License](LICENSE).
