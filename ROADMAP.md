# Nova development roadmap

Nova's destination is a production-grade, open-source time-series database with a fast
single-node core, compressed historical storage, expressive time-oriented queries, and a clear
path from one process to a distributed service.

This roadmap is organized by capability and exit criteria rather than calendar promises. Versions
may change as benchmarks and failure testing reveal better designs.
[The plan for the second half](docs/SECOND_HALF_PLAN.md) divides what is still open into issues.

## North-star outcome

Nova should eventually provide:

- Sustained, predictable ingestion for append-heavy time-series workloads
- Low-latency reads over recent data and efficient scans over compressed history
- Fast, deterministic crash recovery with explicitly documented durability modes
- High-cardinality label filtering without unbounded index memory growth
- Retention, downsampling, compaction, and tiered storage
- Replication, failover, backup, and safe operational tooling
- Prometheus-compatible integrations and stable client libraries
- An embeddable Rust engine and a simple standalone deployment

Performance claims will only be published with reproducible hardware, datasets, configurations,
competitor versions, and methodology. Nova stores millions of points per second today only with
`fast` durability, batches, and simple data. Doing so with every write synchronized is a goal to investigate.

## Status legend

- [x] Implemented and covered by automated tests
- [~] Built and tested as a library, but not used by the server yet
- [ ] Planned
- **Exit criteria** define what must be true before the milestone is considered complete

## Milestone 0 — project foundation

### Repository and engineering

- [x] Rust workspace with independent architectural crates
- [x] Server, CLI, engine, protocol, storage, WAL, compression, replication, and shared types
  boundaries
- [x] README, architecture, vision, use cases, contribution guide, security policy, and licenses
- [x] GitHub issue forms, pull-request template, and CI
- [x] Architecture decision record and RFC templates
- [x] Maintainer and reviewer policy
- [x] Release checklist and changelog process
- [x] Dependency auditing, license checks, and supply-chain policy
- [x] Code coverage reporting with meaningful thresholds for storage and recovery code

### Quality baseline

- [x] Formatting, strict linting, unit tests, and documentation tests in CI
- [x] Property-based tests for parsers and persistent formats
- [x] Fuzz targets for protocol, WAL, segment, and snapshot decoders. [They](fuzz/README.md) also cover the manifest,
  backups, rules, deletions, HTTP, PromQL, and data from Prometheus, and all of them run each week. The index has no
  snapshot to read, because it isn't stored ([RFC 0025](docs/rfcs/0025-store-the-index.md))
- [ ] Sanitizer and Miri jobs for critical unsafe-free code paths. Both run each week, but the sanitizer hasn't
  finished a run on GitHub yet
- [x] Cross-platform CI for Linux and macOS
- [x] Supported Rust version policy

**Exit criteria**

- A new contributor can build, test, understand, and change one crate from the documentation.
- Every persistent or network format has corruption tests and a versioning policy.
- CI prevents formatting, lint, test, audit, and compatibility regressions.

## Milestone 1 — durable single-node vertical slice

### Implemented

- [x] Validated metric names and timestamped `f64` points
- [x] Checksummed, append-only WAL frames
- [x] Write acknowledgment after `sync_data`
- [x] WAL replay on restart
- [x] Timestamp-ordered in-memory range reads
- [x] TCP server, line protocol, interactive CLI, `PING`, `WRITE`, `BATCH`, `RANGE`, and `INFO`
- [x] Recovery test proving write → close → reopen → read
- [x] Automated crash matrix: servers killed under concurrent writes, and logs truncated or damaged
  at every byte
- [x] Offline `nova-server repair` command that reports log damage and recovers every intact write

### Required to complete the slice

- [x] End-to-end tests that launch the server and exercise real client connections
- [x] Clean shutdown with a final durability barrier
- [x] Torn/truncated WAL-tail detection and safe repair
- [x] Maximum frame, metric, request, and connection limits
- [x] Duplicate timestamp and out-of-order write semantics
- [x] Batch write command with atomicity rules
- [x] Config file plus environment and command-line precedence
- [x] Structured error codes rather than human-text-only errors
- [x] Version and build metadata in `INFO`
- [x] Graceful resource exhaustion behavior

**Exit criteria**

- Acknowledged writes survive process termination and restart under an automated crash matrix.
- Corrupt complete frames fail loudly; incomplete final frames are handled without losing earlier
  valid records.
- Protocol limits make untrusted client input bounded.
- The quick start works on a clean machine exactly as documented.

## Milestone 2 — benchmark and observability harness

Build the measurement system before optimizing the engine.

- [x] End-to-end benchmark of durable write throughput and latency, with a recorded baseline
- [x] Criterion microbenchmarks for parsing, WAL encoding, checksums, and in-memory insertion
- [x] Workload generator for constant-rate, bursty, ordered, and out-of-order ingestion
- [x] Dataset fixtures representing infrastructure metrics, IoT sensors, financial ticks, and
  high-cardinality labels
- [x] End-to-end throughput, p50/p95/p99/p999 latency, memory, CPU, disk, and recovery benchmarks
- [ ] Soak tests lasting hours and days. [`soak.py`](scripts/README.md#hours-and-days) judges growth by its slope
  between restarts. A run of five hours passed on 2026-12-24. No run of days has been made
- [x] Flamegraph and allocation profiling scripts ([how to use them](scripts/README.md)). A flame graph hasn't been
  recorded yet
- [x] Machine-readable benchmark results and regression thresholds
- [x] Internal metrics for commands, errors, queue depth, WAL latency, memory, and disk activity
- [x] Health, readiness, and diagnostics endpoints

**Exit criteria**

- Every major optimization can be evaluated against repeatable baselines.
- CI detects material performance regressions on controlled runners.
- Nova reports enough internal state to explain latency or throughput degradation.

## Milestone 3 — memory segments and ingestion engine

Replace the per-point ordered-map baseline with a time-series-native memory layout.

- [x] Stable series identity derived from metric name and canonical label set
- [x] Bounded mutable segments with configurable point and byte limits
- [x] Sequential timestamp and value buffers for cache locality
- [x] Explicit handling for late and out-of-order points
- [x] Segment sealing and immutable handoff
- [x] Per-series and global memory accounting
- [x] Backpressure rather than unbounded queues
- [x] Configurable durability modes: always-sync, group commit, and a fast mode, which is the default
- [x] Group commit that shares each sync without adding a delay
- [x] Single logical command executor benchmarked against sharded alternatives
- [ ] Background worker scheduling isolated from foreground latency. Background work has a thread of its own and waits
  for room on a full disk. It syncs large files in parts, so that writes don't wait for long on slow disks

**Exit criteria**

- Memory use is bounded under sustained ingestion.
- Nova maintains its configured durability contract during bursts and slow storage.
- Segment sealing cannot reorder, duplicate, or silently lose acknowledged points.
- The chosen execution model is supported by published measurements.

## Milestone 4 — immutable segment storage

- [x] Versioned segment-file specification
- [x] Separate timestamp, value, and metadata blocks
- [x] Start/end time, point count, min/max, checksum, and codec metadata
- [x] Atomic segment publication using temporary files and rename
- [x] Manifest or catalog describing live segments
- [x] Memory-mapped or buffered historical reads selected through benchmarks. Blocks are read with one positioned
  read each: mapping files would save at most the copy from the cache, about 1% of a query
  ([ADR 0003](docs/adr/0003-reading-blocks.md))
- [x] Segment-level and block-level integrity validation
- [x] Startup recovery without replaying the entire lifetime WAL
- [x] Snapshot/checkpoint format
- [x] WAL truncation only after checkpoint durability is proven
- [x] Segment inspection and repair CLI

**Exit criteria**

- Historical data survives restart independently of the active WAL.
- Nova can detect corruption and identify the exact affected file or block.
- Recovery time is proportional to recent uncheckpointed work, not total database history.
- Persistent-format compatibility is tested with checked-in golden fixtures.

## Milestone 5 — time-series compression

- [x] Plain reference codecs for correctness comparison
- [x] Delta and delta-of-delta timestamp codecs
- [x] Gorilla-style XOR codec for floating-point values
- [x] Run-length encoding for repeated values and regular intervals
- [x] Decimal codec for values with few decimal places, and for counters
- [x] Dictionary encoding for repeated labels and metadata
- [x] Optional LZ4/Zstandard compression for appropriate blocks. Names, labels, and the index of a segment are
  compressed with LZ4. Zstandard would save too little ([RFC 0014](docs/rfcs/0014-segment-format-2.md))
- [x] Codec selection by measured data characteristics
- [x] Zero-copy or low-copy decoding interfaces. Queries read a block's bytes and decode its columns into the memory
  of the blocks read before ([ADR 0003](docs/adr/0003-reading-blocks.md))
- [x] Corruption, truncation, and decompression-bomb protections
- [x] Compression ratio and decode-throughput benchmark suite

**Exit criteria**

- Every codec round-trips arbitrary valid input under property tests and fuzzing.
- Codec metadata is versioned and unknown codecs fail safely.
- Compression improves representative storage footprints without unacceptable query-latency
  regressions.

## Milestone 6 — labels and indexing

- [x] Canonical, immutable label sets
- [x] Internal series IDs that stay the same while Nova runs. Nothing needs them to last longer ([RFC 0025](docs/rfcs/0025-store-the-index.md))
- [x] Inverted index from label pairs to candidate series
- [x] Exact, negative, regular-expression, and existence matchers
- [x] Cardinality accounting and configurable limits
- [x] Index recovery from the segments and the log. Storing the index was measured, and isn't worth it ([RFC 0025](docs/rfcs/0025-store-the-index.md))
- [x] Tombstones for deleted or expired series
- [x] Index compaction and garbage collection
- [x] APIs for cardinality discovery and top label values
- [x] Long names and labels: 12,288 bytes and 256 labels for a series, with any text in names and values
  ([RFC 0016](docs/rfcs/0016-longer-names-and-labels.md))
- [x] Protections against adversarial label explosions. Limits on series, labels, and memory refuse a flood of new
  series: [on Linux](benchmarks/results/2026-12-29-label-flood/README.md), each kind of flood was refused at the same
  number of series, with memory at most 0.71 times the limit, while other clients went on writing and reading. They
  notice it, with up to 37% fewer writes, and 65% if the flood also deletes, which needs the right `admin`

**Exit criteria**

- Label queries avoid full-database scans.
- Index memory and disk growth are measured and bounded.
- Restart, retention, and deletion preserve index/data consistency.
- High-cardinality benchmarks publish the practical operating envelope.

## Milestone 7 — query engine

- [x] Query intermediate representation independent of wire protocols
- [x] Time and label predicate planning
- [x] Segment pruning using time bounds and metadata
- [x] Compression-aware scans. Blocks stored as runs of one value at regular intervals are added up without
  unpacking them, with the same bits as adding each point ([RFC 0002](docs/rfcs/0002-query-semantics.md#runs))
- [x] Merge of mutable memory and immutable disk results
- [x] `LAST N` and range scans
- [x] `min`, `max`, `sum`, `count`, `avg`, and rate-style aggregations
- [x] Time buckets and downsampling
- [x] Grouping by labels
- [x] Aggregate pushdown into segment scans. `MIN`, `MAX`, `COUNT`, `SUM`, `AVG`, and `LAST 1` use what each block
  stores, without reading its points
- [x] Vectorized/SIMD execution where benchmarks justify it. The check that a block's timestamps ascend compares
  eight pairs at a time, and bounds are found without branches. Sums stay one value after the other, in the order
  that RFC 0002 sets ([ADR 0003](docs/adr/0003-reading-blocks.md))
- [x] Query memory budgets, deadlines, cancellation, and result limits
- [x] Consistent-read semantics during concurrent ingestion and compaction

**Exit criteria**

- Queries return deterministic results across memory, disk, and compaction boundaries.
- Expensive queries cannot starve ingestion or exceed configured resource budgets.
- Correctness is tested against a simple reference executor.
- Query plans and resource consumption are explainable to operators.

## Milestone 8 — retention, compaction, and downsampling

- [x] Per-database and per-series retention policies
- [x] Expiration scheduling and tombstone semantics
- [x] Leveled or size-tiered compaction chosen by workload measurements
- [x] Crash-safe segment replacement
- [x] Read correctness while compaction is active
- [x] Automatic rollups such as 1 second → 1 minute → 1 hour. Each width is a rule of its own, set with
  [`ROLLUP SET`](docs/COMMANDS.md#rollups)
- [x] User-defined rollup functions and retention windows. Each rollup keeps any of `MIN`, `MAX`, `SUM`, and `COUNT`,
  for as long as its own limit says
- [x] Disk-space watermarks and emergency backpressure
- [ ] Compaction throttling and observable debt. Metrics and `EXPLAIN MERGE` show which merges wait. A limit on merging
  isn't built: with the default durability, measurements show no need for one. With `always` on a slow disk, merges
  still make writes wait ([RFC 0012](docs/rfcs/0012-full-and-slow-disks.md))
- [x] Administrative dry-run and explain commands: [seeing what a command would remove](docs/COMMANDS.md#seeing-what-a-command-would-remove)

**Exit criteria**

- Retention reclaims space predictably without blocking the command path.
- Crashing at every compaction transition leaves a recoverable database.
- Downsampled results have documented precision and boundary semantics.
- Operators can see and control compaction debt.

## Milestone 9 — stable protocols and ecosystem integrations

- [x] Versioned native protocol with capability negotiation: [`HELLO`](docs/COMMANDS.md#asking-what-a-server-can-do)
  names the versions and features of a server
- [x] RESP3 compatibility where semantics fit Nova cleanly
- [x] HTTP ingestion and query API
- [x] Prometheus remote write ingestion
- [x] PromQL-compatible query surface or a clearly documented supported subset
- [x] OpenMetrics exposition for Nova internals
- [x] Import/export tools for CSV and line-oriented formats
- [x] Rust client with connection pooling, batching, retries, and timeouts
- [x] Go, Python, Java, and TypeScript clients based on demonstrated demand
- [x] Grafana data-source integration. Grafana's own Prometheus data source works with Nova
  ([how to set it up](docs/PROMQL.md#using-it)), and [a dashboard](deploy/grafana/README.md) is ready to use
- [x] Docker image, Compose example, and package artifacts

**Exit criteria**

- Protocol compatibility tests run against every release.
- Clients expose retry and idempotency behavior consistent with server semantics.
- A user can ingest, query, visualize, back up, and restore Nova using documented tools.

## Milestone 10 — production operations

- [x] Stable configuration schema and validation
- [x] Online backup and verified restore ([how to use them](docs/OPERATIONS.md#backups))
- [x] Point-in-time recovery boundaries: [restoring to a chosen moment](docs/OPERATIONS.md#restoring-to-a-chosen-moment)
- [x] Authentication, authorization, and TLS: a [password](docs/OPERATIONS.md#passwords),
  [users with rights](docs/OPERATIONS.md#users), and [encrypted connections](docs/OPERATIONS.md#encryption)
- [x] Audit logging for administrative actions: [who did what](docs/OPERATIONS.md#who-did-what)
- [ ] Per-tenant quotas and resource isolation where multi-tenancy is enabled
- [x] Upgrade, downgrade, and rollback procedures ([the guide](docs/guides/upgrades.md))
- [x] Storage migration tooling ([`nova-server migrate`](docs/guides/upgrades.md#bring-all-files-to-the-newest-format-optional))
- [ ] Kubernetes manifests, Helm chart, and operator. There are [manifests and a small Helm
  chart](deploy/kubernetes/README.md) that a test follows on a small cluster, and no operator
- [ ] Capacity-planning guide and production runbooks. Every problem that Nova reports has [a
  page](docs/guides/problems/README.md) that says what to do. [The guide to capacity](docs/guides/capacity.md) marks
  the numbers that still have to be measured
- [x] Failure injection for disk-full, slow I/O, clock changes, memory pressure, and network faults. Crashes, losses of
  power, full and slow disks, and memory pressure are tested with every change. The weekly job adds
  [clocks that jump forward and back](crates/server/tests/clock.rs) and
  [slow, stalled, and cut links](crates/server/tests/network.rs), and first passed them by schedule on 28 December
- [ ] Release candidates and long-running upgrade tests

**Exit criteria**

- Backup restoration is continuously tested, not only documented.
- Operators can upgrade supported versions without data loss.
- Security defaults are safe for networked deployment.
- Known limits and failure behavior are documented with evidence.

## Milestone 11 — replication and high availability

- [x] Ordered replication log with monotonic offsets
- [x] Full snapshot plus incremental catch-up
- [x] Primary-to-replica streaming
- [x] Replica lag, health, and durability metrics
- [x] Read-only replicas and documented consistency. Replicas answer queries and refuse writes, and
  [the documentation](docs/COMMANDS.md#replication) says what a client can see on a replica after its own write
- [x] Reconnect and partial resynchronization
- [x] Manual promotion with fencing ([how to use it](docs/COMMANDS.md#promoting-a-replica))
- [x] Automated failover design and failure model ([RFC 0026](docs/rfcs/0026-automatic-failover.md)). It is built too, and
  [off by default](docs/COMMANDS.md#automatic-failover)
- [x] Split-brain prevention, with automatic failover turned on. With only two servers, a person has to make sure that
  the old primary is off
- [x] Cross-version replication compatibility. Servers agree on the highest version that both speak when they connect,
  and a primary refuses at once a replica that knows fewer kinds of records, which says to upgrade the replicas first.
  Each week, [two real builds](scripts/cross_version.py), an earlier one of `main` and today's, run as primary, replica,
  and witness: each follows the other, takes over from it on purpose and after a crash, and refuses what it can't read

**Exit criteria**

- Replicas converge after disconnects, restarts, and snapshots.
- Promotion cannot acknowledge conflicting primaries under the documented failure model.
- Data-loss windows are explicit for every durability configuration.
- Jepsen-style fault tests or equivalent validate the published guarantees.

## Milestone 12 — partitioning, clustering, and tiered storage

- [~] Deterministic series-based partitioning: the slot of a series, of 16,384 as in Redis Cluster, in
  `nova_types::slot`. How the cluster uses it is a draft ([RFC 0028](docs/rfcs/0028-partitioning.md))
- [ ] Cluster metadata and membership model
- [ ] Rebalancing without unbounded ingestion pauses
- [ ] Query fan-out, partial failure, and result merging
- [ ] Tenant-aware placement and quotas
- [ ] Local SSD to object-storage tiering
- [ ] Object immutability, checksums, caching, and lifecycle rules
- [ ] Disaster recovery across failure domains
- [x] Evaluate Raft or another consensus mechanism for metadata and failover coordination
  ([RFC 0026](docs/rfcs/0026-automatic-failover.md#alternatives))
- [ ] Multi-region architecture only with explicit latency and consistency tradeoffs

**Exit criteria**

- Rebalancing and node failure preserve the documented availability and durability guarantees.
- Cluster-wide queries remain bounded and report partial results explicitly.
- Object-tier loss, corruption, and stale-cache behavior are tested.
- Operators can add, replace, and remove nodes using supported workflows.

## Milestone 13 — Nova 1.0

Nova 1.0 is a compatibility and trust milestone, not merely a feature milestone.

- [ ] Stable storage format and published compatibility window
- [x] Stable protocol and client compatibility policy ([what stays the same](docs/COMPATIBILITY.md))
- [x] Semantic versioning and deprecation policy
  ([how long something works that goes away](docs/COMPATIBILITY.md#when-something-goes-away))
- [ ] At least one production-proven deployment profile
- [ ] Published performance results and honest comparison methodology
- [ ] Security review of exposed and persistent-format surfaces
- [ ] Complete operator, architecture, client, and contributor documentation. The [guides](docs/guides/README.md),
  [architecture](ARCHITECTURE.md), [client pages](clients/README.md), and [Changing Nova](docs/DEVELOPMENT.md) are
  written, and CI follows the commands of the guides and runs the programs of the client pages. The steps for a service,
  Docker, backups on Kubernetes, and moving to another machine still have to be tried on Linux
- [ ] Recovery, backup, upgrade, and fault-injection suites passing continuously
- [ ] Governance and maintainer succession documented. [Governance](GOVERNANCE.md) says how it is today, and nobody has
  been named as a successor yet

**Exit criteria**

- Users can operate Nova through failure, backup, restore, and upgrade using supported procedures.
- The project can evolve without silently breaking stored data or clients.
- Claims in the README are backed by repeatable tests and real deployments.

## Ecosystem after 1.0

Development can expand according to user demand:

- Embedded engine API
- Edge synchronization
- Managed Nova service
- Kubernetes operator
- Additional language clients
- SQL, PromQL, or InfluxQL compatibility layers
- Streaming and change-data integrations
- Cloud marketplaces and enterprise support

The open-source engine remains the foundation. Commercial offerings, if created, should fund the
project without making the core database deliberately incomplete.
