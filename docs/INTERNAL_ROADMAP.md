# Internal roadmap

Working notes for in-progress and near-term development on the `dev` branch. This file tracks
granular, fast-moving implementation tasks that don't belong in the public-facing `ROADMAP.md`
(which is organized by capability milestone and exit criteria for external contributors).

**The counts, the table of milestones, and the lists of what is built are those of 2026-12-14,** and aren't brought up to
date. [`ROADMAP.md`](../ROADMAP.md) has what is done today, and [the plan for the second half](SECOND_HALF_PLAN.md) what is
left of each issue.

## Path to 50%

On 2026-12-12, before this plan, 26 of the 161 items in `ROADMAP.md` were done (16%). On 2026-12-14, 98 of 162 were
done (60%), and 4 more were built and tested but not used by the server yet.
Half is 81 items. Finishing the feasible parts of Milestones 0 and 2 to 7 reaches about 94, and makes
Nova a complete single-node database: bounded memory, compressed files on disk, labels, and real
queries.

The count measures checklist items, not effort. Everything distributed is in the second half.

### Milestones on 2026-12-14

| Milestone | Done | Not connected | Outcome | Plan |
| --- | ---: | ---: | --- | --- |
| 0 Foundation | 13/15 | | Contributors can work safely | Wave 1 |
| 1 Durable single node | 19/19 | | Confirmed writes survive crashes | Complete |
| 2 Benchmarks and observability | 8/10 | | Performance and health can be measured | Waves 1 and 2 |
| 3 Memory segments | 10/11 | | Memory use is bounded | Wave 2 |
| 4 Segment storage | 10/11 | | Restart no longer replays all history | Waves 1 and 2 |
| 5 Compression | 8/11 | 3 | History takes less space | Wave 1 |
| 6 Labels and index | 7/10 | 1 | Series are found by label | Waves 1 and 2 |
| 7 Queries | 10/13 | | Aggregation, buckets, and limits | Waves 1 and 2 |
| 8 Retention and compaction | 6/10 | | Old data is removed or rolled up | Wave 2, rest after 50% |
| 9 Protocols and integrations | 6/11 | | Redis clients, client libraries, Prometheus, Grafana | After 50% |
| 10 Production operations | 1/12 | | Backup, security, upgrades | After 50% |
| 11 Replication | 0/10 | | Survives losing a machine | After 50% |
| 12 Clustering and tiering | 0/10 | | Grows past one machine | After 50% |
| 13 Nova 1.0 | 0/9 | | Stable formats and guarantees | After 50% |

### Issues

Wave 1 issues touch separate crates and can be built at the same time. Wave 2 issues all change the
engine or server, so they are built in order.

| ID | Issue | Milestone | Area | Needs |
| --- | --- | --- | --- | --- |
| N-01 | Timestamp and value codecs with codec selection | 5 | `crates/compression` | |
| N-02 | Label index, matchers, and cardinality limits | 6 | `crates/index` | |
| N-03 | Segment files, manifest, and checkpoint format | 4 | `crates/storage` | |
| N-04 | Query planning, aggregation, and limits | 7 | `crates/query` | |
| N-05 | Workload generator, fuzzing, CI, and project policies | 0, 2 | `crates/bench`, `fuzz`, `.github` | |
| N-06 | Labels in the WAL and protocol | 6 | `wal`, `protocol`, `engine` | N-02 |
| N-07 | Bounded memory segments, sealing, and backpressure | 3 | `engine` | N-06 |
| N-08 | Numbered logs, flush to segments, checkpoint, and delete old logs | 4 | `engine`, `storage` | N-01, N-03, N-07 |
| N-09 | Serve queries across memory and disk | 7 | `engine`, `server`, `cli` | N-04, N-08 |
| N-10 | Internal metrics, health, and readiness | 2 | `server` | N-09 |
| N-11 | Durability modes and execution-model benchmarks | 3 | `engine`, `bench` | N-08 |
| N-12 | Crash matrix for flush and checkpoint, with before and after benchmarks | 3, 4 | tests, `bench` | N-08 |
| N-13 | Merge small segments, so that their number and indexes stay bounded | 8 | `engine`, `storage` | N-08 |

On 2026-12-14, N-01 to N-14 were built. N-14 is data expiry (Milestone 8). Of the second half, these were too:

- N-15: Redis clients can use Nova, with the most-used `TS.*` commands (Milestone 9).
- N-16: packages that install Nova in one step. Nothing is published yet.
- N-17: guides and checks for Redis clients in four languages, and a Python package, which isn't published yet.
- N-18, part 1: a password. Part 2 is encryption, and users with different rights.
- N-19: deleting points and series. The manifest records which files must exist.
- N-20, except for a benchmark: commands that show what a database contains and what uses memory, and a limit on new
  series.
- N-21: a Rust client, which `nova-bench` uses.
- N-23: the upgraded `nova-cli`.
- N-24: settings that are declared once, and checked before the server starts.
- N-25, for a full disk: a warning, refused writes, and recovery by itself. A limit on merging for slow disks is left.
- N-27: writing and querying over HTTP.
- N-29, the first step: PromQL queries are read and checked. The server doesn't use this yet.
- N-32, in part: coverage limits, random tests, and fuzz targets. A complete weekly run on GitHub is left.
- N-31: checking and repairing segments.

Begun then, and not merged yet: N-33, segment format 2. The designs of N-22, N-26,
and N-28 were accepted.

[The plan for the second half](SECOND_HALF_PLAN.md) divides the 80 items that were open before N-14 into issues N-14 to N-47,
and says which can be built at the same time. It also covers what is left from the issues above.

An issue is done when its roadmap items are implemented, covered by automated tests, and documented,
and the full workspace checks pass. Items that need days of soak testing, controlled benchmark
machines, or real users stay open until that evidence exists.

## Milestone 1 — durable single-node vertical slice (extended scope)

### Tooling and developer experience (added)

- [x] `nova-server` startup banner — version, listen address, PID, and data dir shown on launch
- [x] `nova-cli` interactive REPL mode (connect once, issue multiple commands, like `redis-cli`)
- [x] `nova-cli` colorized, pretty-printed responses (tables for `RANGE`, key/value for `INFO`)
- [x] `nova-cli` command history and line editing — backed by `rustyline`, with configurable
  history storage and local `HELP`/`CLEAR`/`QUIT` commands
- [x] `nova-cli` shorthand `-h`/`-p` host and port flags to match common client conventions,
  while keeping `--help` available
- [x] `nova-cli` completion with the Tab key, hints while typing, and automatic reconnection (N-23)
- [x] `nova-cli` relative times, output as JSON or CSV, and import and export of files (N-23)
- [x] `nova-cli` charts, live views of the server and of a metric, and a latency test (N-23)

### Still open from the original slice checklist (see `ROADMAP.md`)

- [x] End-to-end tests that launch the server and exercise real client connections — covered by
  `nova-server` TCP integration tests that bind an ephemeral local listener, reuse a client
  connection across `PING`/`WRITE`/`RANGE`, and verify structured error responses
- [x] Clean shutdown with a final durability barrier — shutdown now stops accepting connections,
  signals active handlers to exit, waits for them, and performs an explicit final engine/WAL flush
- [x] Torn/truncated WAL-tail detection and safe repair — `Wal::replay` now truncates incomplete
  final headers or payloads back to the last valid frame while preserving hard failures for
  complete corrupt frames
- [x] Maximum frame, metric, request, and connection limits — metric and WAL payload limits are
  named constants; server runtime limits now cap request-line bytes and active TCP connections
- [x] Duplicate timestamp and out-of-order write semantics — defined as an upsert keyed on
  `(metric, timestamp)` with no ordering requirement; documented on `Engine::write`/`range` and
  in the README protocol section, and locked in with three new engine tests covering duplicate
  overwrite, out-of-order insertion, and both surviving a WAL-replay restart
- [x] Batch write command with atomicity rules — `BATCH` validates all triples before execution,
  writes the full batch as one WAL frame, and applies it to memory only after the frame is durable
- [x] Config file plus environment and command-line precedence — `nova-server` accepts a TOML
  config file, environment overrides, and CLI overrides with documented precedence
- [x] Structured error codes rather than human-text-only errors — `ParseError`, `EngineError`,
  and `WalError` each expose a `code()` method returning a stable `SCREAMING_SNAKE_CASE`
  identifier (`UNKNOWN_COMMAND`, `WRONG_ARITY`, `INVALID_METRIC`, `INVALID_NUMBER`,
  `INVALID_RANGE`, `CORRUPT`, `IO`); `nova-server` now replies `ERR <CODE> <message>` instead of
  `ERR <message>`, documented in the README protocol section, with a `code()` test per crate
- [x] Version and build metadata in `INFO` — `INFO` now reports `version`, `git` (short SHA via
  new `crates/server/build.rs`), `rustc`, and `profile`, in addition to `metrics`/`points`; the
  startup banner shows the same `git`/`profile` pair
- [x] Graceful resource exhaustion behavior — server limits reject excess connections, reject
  oversized requests, close idle/slow clients with `ERR IDLE_TIMEOUT`, and drain completed
  handlers before deciding whether a new connection exceeds the active limit

## Notes

- This file is for internal tracking only and can be edited freely without going through the same
  bar as `ROADMAP.md`.
- Promote an item to `ROADMAP.md` once it's stable enough to be a public commitment.
