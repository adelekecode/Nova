# Plan for the second half

Written on 2026-12-13 against commit `c972c6a`, and last brought up to date on 2026-12-28. This plan
covers every item that was open in [`ROADMAP.md`](../ROADMAP.md) then, and divides the work so that several agents can
build it.

Nova is meant to be **the Redis for time-series data**. The first half built a careful storage engine. The issues
below are ordered by how much they make Nova as pleasant to use as Redis, and not by milestone number. An issue
keeps its number when the order changes.

**In short**

- **138 of 163 items are finished, and 25 are open.** 11 of these are in issues, and the other 14 have to wait for real
  users, long tests, special hardware, or money.
- **What is left in most issues is a measurement, or a run on GitHub,** and not code. [The table
  below](#what-exists-of-the-open-items) says what is missing in each.
- **The largest piece of code that is left** is object storage (N-46).
- **Replicas and failover are built, but not finished.** Their designs still wait for the owner's answers, and failover
  isn't [ready to be relied on](rfcs/0026-automatic-failover.md).
- **What holds up the first release** is its version and date (decision 3), and what [section
  6](#6-the-first-version-to-try) lists before the tag.

Contents: [1. What is open](#1-what-is-open) · [2. Issues](#2-issues) · [3. What comes next](#3-what-comes-next) ·
[4. Decisions for the owner](#4-decisions-for-the-owner) · [5. Not yet](#5-not-yet) ·
[6. The first version to try](#6-the-first-version-to-try) · [7. How this was checked](#7-how-this-was-checked) ·
[8. Suggested edits to the roadmaps](#8-suggested-edits-to-the-roadmaps)

## 1. What is open

The three lines of the status legend are not counted. One item is marked `[~]`, partitioning in Milestone 12, and counted as open.

| Milestone | Items | Done | Open | In issues | Not yet |
| --- | ---: | ---: | ---: | ---: | ---: |
| 0 Foundation | 15 | 14 | 1 | 1 | |
| 1 Durable single node | 19 | 19 | 0 | | |
| 2 Benchmarks and observability | 10 | 9 | 1 | | 1 |
| 3 Memory segments | 11 | 10 | 1 | 1 | |
| 4 Segment storage | 11 | 11 | 0 | | |
| 5 Compression | 11 | 11 | 0 | | |
| 6 Labels and index | 11 | 11 | 0 | | |
| 7 Queries | 13 | 13 | 0 | | |
| 8 Retention and compaction | 10 | 9 | 1 | 1 | |
| 9 Protocols and integrations | 11 | 11 | 0 | | |
| 10 Production operations | 12 | 8 | 4 | 1 | 3 |
| 11 Replication | 10 | 9 | 1 | 1 | |
| 12 Clustering and tiering | 10 | 1 | 9 | 2 | 7 |
| 13 Nova 1.0 | 9 | 2 | 7 | 4 | 3 |
| **Total** | **163** | **138** | **25** | **11** | **14** |

### What exists of the open items

The code of 2026-12-28 was read to find out what really exists. These are the 11 open items that are in issues. [Section
5](#5-not-yet) has the other 14.

| Milestone | Item | Issue | What exists | What is missing |
| ---: | --- | --- | --- | --- |
| 0 | Sanitizer and Miri | N-32 | A weekly job for each | A complete run of the sanitizer. All Miri jobs passed by schedule on 2026-12-28 |
| 3 | Background work | N-25 | A thread of its own. It waits for room on a full disk, and syncs large files in parts | Writes no longer wait for the sync of the old log when a new one begins. They still wait for that of the new file. [Creating it before it is needed](rfcs/0012-full-and-slow-disks.md#a-new-log-without-waiting) is the next step |
| 8 | Throttling of merges | N-25 | Metrics for the work that waits, and `EXPLAIN MERGE` | A decision about `always` on slow disks. At 20 MB/s, 99% of writes took up to 54 ms during merges, and 0.8 ms without |
| 10 | Capacity and runbooks | N-40 | [The guide](guides/capacity.md), and a page for each problem | The guide's numbers that are marked as to be measured. Most pages weren't followed with a real problem |
| 11 | Replication between versions | N-41 | Servers agree on a version, and refuse with a clear message. Tests pretend to be the next version | A second version, and a test with both |
| 12 | Object storage, two items | N-46 | Nothing | All of it |
| 13 | Stable storage format | N-38 | [The promise](COMPATIBILITY.md), `migrate`, and test databases | It takes effect with 1.0 |
| 13 | Published results | N-47 | Comparisons on shared machines | A dedicated server |
| 13 | Complete documentation | N-40 | Guides, which CI follows, and references for commands and settings | What N-40 lists as missing |
| 13 | Test suites that pass all the time | N-39 | Weekly jobs, and issues that open by themselves if one fails | Several weekly runs in a row that pass |

**Built, but outside of what the items ask for:**

- **Failover** has a weekly test with real processes and a failing network. It passed on 2026-12-22, 2026-12-24, and
  2026-12-28. Since the second of these, it also checks that a replaced primary follows the new one by itself.
- **Replication** lacks what [RFC 0021](rfcs/0021-replication.md#changes-while-building-it) lists as not built yet.
- **Notes about lost points** can last for good in some cases. [RFC
  0020](rfcs/0020-backup-and-restore.md#open-questions) has the question.

**Facts that matter for the plan**

1. **`QUERY` has to name a metric.** `Selector` always has a metric name. `TS.MRANGE` and `TS.MGET` select by labels
   alone in a way of their own, and PromQL needs the same.
2. **A batch can't be larger than 16 KiB in the log**, which is about 600 points. Larger requests, from
   Prometheus for example, have to be split and are then not stored as one unit.
3. **The log notes the time at least once a second,** in its marks. [Restoring to a chosen
   moment](OPERATIONS.md#restoring-to-a-chosen-moment) stops at one of them.
4. **Series IDs change at each restart.** Nothing stored, and nothing sent to a replica, can use an ID.
   [RFC 0025](rfcs/0025-store-the-index.md) explains why it stays this way.
5. **A setting is declared once,** in `crates/server/src/config.rs`. Everything else about it follows from that.

## 2. Issues

An issue is done when its checks pass, its behavior is documented, the changelog has an entry, and the full
workspace checks pass. As [the policy](policies/maintainers.md#merging-a-change) says, changes to file formats,
guarantees, the protocol, query results, and replication need an accepted RFC first. These issues say
**RFC**. Give an RFC its number when it is merged, so that two agents don't choose the same one.

Sizes: **small** is one pull request in a few files. **Medium** is one area with a short design. **Large** is
an RFC and several pull requests.

| ID | Issue | Closes | Size | Needs |
| --- | --- | ---: | --- | --- |
| [N-14](#n-14-data-expires) | Data expires (**done**) | 3 | Large | N-11 |
| [N-15](#n-15-redis-clients-can-connect) | Redis clients can connect (**done**) | 1 | Large | N-14 |
| [N-23](#n-23-upgrade-nova-cli) | Upgrade `nova-cli` (**done**) | 1 | Large | N-15 |
| [N-16](#n-16-install-nova-in-one-step) | Install Nova in one step (**done**, not published) | 1 | Medium | |
| [N-17](#n-17-use-nova-from-python-typescript-go-and-java) | Use Nova from Python, TypeScript, Go, and Java (**done**) | 1 | Medium | N-15 |
| [N-18](#n-18-passwords-and-encryption) | Passwords and encryption (**done**) | 1 | Large | N-15 |
| [N-19](#n-19-delete-points-and-series) | Delete points and series (**done**) | 1 | Large | N-14, N-15 |
| [N-20](#n-20-see-and-limit-what-is-stored) | See and limit what is stored (**results of the benchmark missing**) | 3 | Medium | N-15 |
| [N-21](#n-21-a-rust-client) | A Rust client (**done**) | 1 | Medium | N-15 |
| [N-22](#n-22-rollups) | Rollups (**done**) | 2 | Large | N-14 |
| [N-24](#n-24-settings-that-are-checked) | Settings that are checked (**done**) | 1 | Medium | N-18 |
| [N-25](#n-25-keep-working-when-the-disk-is-full-or-slow) | Keep working when the disk is full or slow (**built**; `always` on slow disks is open) | 3 | Medium | N-14 |
| [N-26](#n-26-back-up-and-restore) | Back up and restore (**done**, except for faster backups) | 2 | Large | N-25 |
| [N-27](#n-27-write-and-query-over-http) | Write and query over HTTP (**done**) | 1 | Medium | N-18, N-24 |
| [N-28](#n-28-receive-data-from-prometheus) | Receive data from Prometheus (**done**) | 1 | Medium | N-27 |
| [N-29](#n-29-answer-promql-queries) | Answer PromQL queries (**done**) | 1 | Large | N-20, N-27 |
| [N-30](#n-30-show-nova-in-grafana) | Show Nova in Grafana (**done**) | 1 | Small | N-29 |
| [N-31](#n-31-check-and-repair-segments) | Check and repair segments (**done**) | 1 | Medium | |
| [N-32](#n-32-close-the-gaps-in-testing) | Close the gaps in testing (**a weekly run that passes is missing**) | 5 | Medium | |
| [N-33](#n-33-segment-format-version-2) | Segment format, version 2 (**done**) | 3 | Large | N-14, N-31 |
| [N-34](#n-34-faster-reads) | Faster reads (**done**) | 4 | Medium | N-33 |
| [N-35](#n-35-store-the-index) | Store the index (**measured, and not worth it**) | 2 | Large | N-19 |
| [N-36](#n-36-preview-and-record-administrative-commands) | Preview and record administrative commands (**done**) | 2 | Medium | N-18, N-19, N-25, N-26 |
| [N-37](#n-37-protocol-versions) | Protocol versions (**done**; its jobs in CI wait for the first release) | 2 | Medium | N-17, N-27 |
| [N-38](#n-38-upgrades-and-format-promises) | Upgrades and format promises (**built**; the format promise waits for 1.0) | 4 | Medium | N-33, N-37 |
| [N-39](#n-39-cause-failures-on-purpose) | Cause failures on purpose (**tests built**; several weekly runs in a row are missing) | 2 | Large | N-12, N-26, N-38 |
| [N-40](#n-40-guides-for-operators-and-users) | Guides for operators and users (**most guides done**) | 2 | Medium | N-26, N-38 |
| [N-41](#n-41-the-replication-stream) | The replication stream (**done**, no second version to test) | 2 | Large | N-19, N-26 |
| [N-42](#n-42-copy-a-database-to-a-replica) | Copy a database to a replica (**done**) | 3 | Large | N-18, N-41 |
| [N-43](#n-43-read-from-replicas) | Read from replicas (**done**) | 2 | Medium | N-42 |
| [N-44](#n-44-promote-a-replica) | Promote a replica (**done**) | 2 | Large | N-43 |
| [N-45](#n-45-decide-how-failover-should-work) | Decide how failover should work (**built**, not ready to be relied on) | 2 | Small | N-41 |
| [N-46](#n-46-move-old-data-to-object-storage) | Move old data to object storage (**not begun**) | 2 | Large | N-33, N-38 |
| [N-47](#n-47-compare-nova-on-a-dedicated-server) | Compare Nova on a dedicated server (**measured on shared machines**) | 1 | Large | A server |

N-12, the crash matrix, is in the [internal roadmap](INTERNAL_ROADMAP.md) and is done. It closes no open item, so it
isn't listed here.

### N-14: Data expires

**Done.** [RFC 0008](rfcs/0008-data-expiry.md) describes it.

**Goal:** Old points disappear and their disk space is freed, without anyone deleting them by hand.

**Closes:**

- "Per-database and per-series retention policies" (Milestone 8)
- "Expiration scheduling and tombstone semantics" (Milestone 8)
- "Index compaction and garbage collection" (Milestone 6, `[~]`). Expiry is what removes series in normal use, so
  this belongs here. If it is left out, it moves to N-19.

**Changes:** `crates/engine` (`checkpoint.rs`, `view.rs`, `memory.rs`, `lib.rs`), `crates/storage`,
`crates/protocol`, the server's settings. **RFC**.

**Needs first:** N-11.

**Done when:**

- A query never returns a point that is older than its retention, even if its file still exists.
- Expired data frees its disk space within a documented time, including in segments of 512 MiB and more.
- A series without points leaves the index, and no longer counts towards the limits on series.
- A crash at any step of removal brings back no expired point and loses no other.
- Writes are not measurably slower while data is removed.

**Size:** Large. **Main risk:** Segments mix points of different ages. Deleting whole files is cheap but leaves
much behind, and rewriting files costs disk traffic.

**For others:** Keep rules such as a retention period in one stored file that can later hold rollup rules (N-22)
too. Make the choice of what to remove a separate function, as `merge_policy.rs` does for merges, so that N-36
can show a preview.

### N-15: Redis clients can connect

**Done.** [RFC 0009](rfcs/0009-redis-clients.md) describes it, and [REDIS.md](REDIS.md) every difference from Redis.
CI tests the clients of four languages. `redis-cli` was tried by hand.

**Goal:** A program that uses a normal Redis client can write to and query Nova.

**Scope, decided by the owner:**

1. The RESP protocol, so that any Redis client can connect and send Nova's own commands.
2. The most used time-series commands of Redis: create a series with retention and labels (`TS.CREATE`), add one
   point or many (`TS.ADD`, `TS.MADD`), the latest value (`TS.GET`), a range (`TS.RANGE`), and a range or the latest
   value by label (`TS.MRANGE`, `TS.MGET`).

Any other command gets a clear error. General Redis commands, such as `GET`, `SET`, lists, and messages between
clients, are out of scope. Nova's own text protocol stays the main one and keeps working.

**Closes:**

- "RESP3 compatibility where semantics fit Nova cleanly" (Milestone 9)

**Changes:** `crates/protocol` (a new module for RESP), `crates/server` (`lib.rs`), `crates/types` and
`crates/index` (selecting by labels alone). **RFC**.

**Needs first:** N-14, and decision [1](#4-decisions-for-the-owner).

**Done when:**

- `redis-cli` and one Redis client library connect with RESP2 and RESP3, including what they send when they
  connect, such as `HELLO` and `CLIENT SETINFO`.
- Nova's own commands, such as `QUERY`, work over the same connection.
- The seven `TS.*` commands give the documented answers, and all others fail with a clear error.
- 10,000 writes sent at once on one connection share syncs, and take seconds instead of a minute.
- An idle connection isn't closed as long as there is room for others.
- A fuzz target covers the new parser, and oversized or deeply nested input is refused.
- The present text protocol works as before.

**Size:** Large. **Main risk:** Commands that look like Redis but behave differently. Every difference has to be
documented, above all for labels and for writing the same timestamp twice.

### N-23: Upgrade `nova-cli`

**Done.** Two points were tested by hand, because automated tests have no terminal and should be short: the live
views, and exporting and importing a million points. CI does the latter with 60,000. The live views weren't tried on
Linux.

**Goal:** `nova-cli` is as good to use as `redis-cli`, and shows time series better.

**Closes:**

- "Import/export tools for CSV and line-oriented formats" (Milestone 9)

The rest of this issue has no item in the roadmap. Section 8 suggests items for it.

**Includes:**

- Completion with the Tab key, and hints while typing
- Reconnecting by itself
- A live view of the server, a latency test, and a live view of one metric
- Charts in the terminal
- Relative times such as `-1h`
- Import and export, with output as a table, JSON, or CSV

**Changes:** `crates/cli`. It uses Nova's own protocol.

**Needs first:** N-15, only because of the order the owner set.

**Done when:**

- Commands and their arguments are completed. Names of metrics and labels follow when N-20 can list them.
- After a restart of the server, the next command works without starting the tool again. A write whose answer was
  lost isn't repeated without saying so.
- The live views leave the terminal as it was when they end, also after Ctrl-C.
- Relative times work wherever a command takes a time, and are turned into milliseconds before they are sent.
- Output that isn't going to a terminal has no colors or control characters. JSON and CSV are tested by reading them
  back.
- Exporting and importing a million points gives the same points, bit for bit apart from kinds of NaN. Memory stays
  the same however large the file is, and a wrong line is reported with its number.
- The line format of InfluxDB can be imported. The roadmap item asks for line-oriented formats, so without this it
  stays open.

**Size:** Large. **Main risk:** Many small features at once. Each should be a pull request of its own. Imports need
batches that fit in a request of 8,192 bytes, and several at once, or every batch waits for the disk alone.

### N-16: Install Nova in one step

**Done, but nothing is published.** CI follows the README's steps for Docker on a fresh machine for every change,
and has built the programs for all four systems. The release checklist repeats the quick start on a machine with
nothing but Docker. Only the first release will run the jobs that prepare a draft and publish the image. It needs
decision [3](#4-decisions-for-the-owner).

**Goal:** Someone without Rust can start Nova with one command.

**Closes:**

- "Docker image, Compose example, and package artifacts" (Milestone 9)

**Changes:** New `Dockerfile`, `.dockerignore`, `compose.yaml`, and `.github/workflows/release.yml`.
`crates/server/build.rs`, the quick start in `README.md`, and
`docs/policies/releases.md`.

**Needs first:** Nothing for building. Publishing needs N-14, N-15, the first part of N-18, and decision
[3](#4-decisions-for-the-owner).

**Done when:**

- CI builds images for `amd64` and `arm64`, starts one, writes a point, stops it with `SIGTERM`, starts it again,
  and reads the point.
- The process doesn't run as root, and the data is on a volume.
- `INFO` in the image shows the real commit. Without a `.git` directory, `build.rs` reports "unknown" today.
- A tag produces binaries for Linux and macOS on both processors, with checksums.
- The Compose example only opens its port on the local machine.
- The quick start was followed on a clean machine with nothing but Docker.

**Size:** Medium. **Main risk:** In a container, Nova has to listen on all addresses, and it has no password yet.
That is why publishing waits for N-18.

### N-17: Use Nova from Python, TypeScript, Go, and Java

**Done.** [clients/](../clients/README.md) has the guides and tests. The Python package `nova-timeseries` isn't
published, and its name and version belong to decision [3](#4-decisions-for-the-owner).

**Goal:** Developers in the four most requested languages have a tested way to use Nova.

**Closes:**

- "Go, Python, Java, and TypeScript clients based on demonstrated demand" (Milestone 9)

**Changes:** New `clients/` directory, a new workflow file, and `examples/`. Nothing in `crates/`.

**Needs first:** N-15, which lets existing Redis clients connect, and decision
[2](#4-decisions-for-the-owner). Nothing has to be written that such a client already does.

**Done when:**

- In all four languages, the usual Redis client passes the same test list against a real server: connect, write,
  write many at once, read ranges, read by label, set retention, handle errors, and reconnect.
- Each language has a short guide whose code is run in CI.
- Python has a small package of its own on top of its Redis client, with batching, retries, and
  `QUERY`. Others follow when people ask.
- Retries are documented as safe, because writing a point again doesn't change the result.

**Size:** Medium. **Main risk:** The clients' own time-series helpers can expect answers that Nova doesn't give.
Run these tests while N-15 is still being reviewed, since fixing the protocol is cheap until then.

### N-18: Passwords and encryption

**Done.** [RFC 0010](rfcs/0010-passwords-and-encryption.md) describes passwords, users with rights, and encrypted
connections. [OPERATIONS.md](OPERATIONS.md#passwords) says how to use them. The status address asks for a login too.

**Goal:** Nova can be reached over a network without letting everyone in.

**Closes:**

- "Authentication, authorization, and TLS" (Milestone 10)

**Changes:** New `auth.rs` and `tls.rs` in `crates/server/src`, its `lib.rs` and `status.rs`,
`crates/protocol` (`AUTH`), and `crates/cli`. **RFC**.

**Needs first:** N-15, so that `AUTH` and `HELLO` work as Redis clients expect. Encryption needs decision
[8](#4-decisions-for-the-owner).

**Done when:**

1. First pull request, needed for the first version:
   - Without a password, the server refuses to listen on an address that other machines can reach, unless a
     setting with a clear name allows it.
   - With a password, every command but `AUTH`, `HELLO`, and `QUIT` is refused until it is given.
   - Passwords never appear in logs, errors, or the command history, and wrong ones slow down further attempts.
2. Second pull request:
   - Users can be limited to reading, or to reading and writing. Administration is a right of its own.
   - Connections can be encrypted, and certificates are renewed without a restart.
   - The status address can require a password too.

**Size:** Large. **Main risk:** A mistake here exposes data. It needs a careful review, and an outside one before
1.0 (see [Not yet](#5-not-yet)).

### N-19: Delete points and series

**Done.** [RFC 0013](rfcs/0013-deleting-points.md) describes it, and [COMMANDS.md](COMMANDS.md#deleting-points) how to
use it. Deleting also works on a full disk. The manifest records that the list of deletions must exist, and since then
also the files with limits and with the descriptions of series. Without a file that it needs, Nova doesn't start, and
says what to do. [N-36](#n-36-preview-and-record-administrative-commands) added a preview.

**Goal:** A user can delete a wrong value, a time range, or a whole series, and it stays deleted.

**Closes:**

- "Tombstones for deleted or expired series" (Milestone 6)

**Changes:** `crates/wal` (a new kind of record), `crates/engine`, `crates/storage` (deletions that apply to older
segments), `crates/protocol`, and `crates/server` (a `DELETE` command). **RFC**: it changes the log and
the manifest.

**Needs first:** N-14, whose rules for removed series it extends, and N-15.

**Done when:**

- Deleted points don't come back after a restart, a crash at any step, a merge, or a repair of the log.
- A point that is written after a deletion is visible, even at the same timestamp.
- A query that was running when the deletion arrived sees either all of the points or none of them.
- Their disk space is freed after a documented time.
- Random writes, deletions, merges, and restarts agree with a simple model.

**Size:** Large. **Main risk:** A deletion has to apply to everything older and nothing newer. Only the order of
segments and logs tells which is which.

`TS.DEL` isn't part of the Redis commands that were decided on. Ask the owner before adding it.

### N-20: See and limit what is stored

**Built.** [RFC 0011](rfcs/0011-listing-names.md) describes the lists, with measurements for 1,000,000 series. Nova
doesn't limit how fast series are created, only how many there are (`max_series`) and the memory that they take, of
which some is always kept for points. [`nova-bench --flood`](../benchmarks/README.md) measures how writes to existing
series go on meanwhile. **Missing** are published results of it.

**Goal:** A user can find out which metrics and labels exist and what uses memory, and one client can't fill the
index.

**Closes:**

- "APIs for cardinality discovery and top label values" (Milestone 6, `[~]`)
- "Per-series and global memory accounting" (Milestone 3, `[~]`)
- "Protections against adversarial label explosions" (Milestone 6)

**Changes:** `crates/index` (`discovery.rs`, `memory.rs`), `crates/engine` (`lib.rs`, `memory.rs`),
`crates/protocol`, `crates/server`, and tables in `crates/cli`.

**Needs first:** N-15. It belongs before N-29, which needs lists of labels and values.

**Done when:**

- Commands list metrics, the labels of a metric, the values of a label, and matching series, each with a limit
  on the answer.
- A command lists the metrics and labels with the most series, and the memory of a metric or series.
- With 1,000,000 series, none of them keeps writes waiting for longer than a documented time. Today,
  `label_names` visits every series of a metric.
- A client that creates new series as fast as it can is slowed down or refused, while writes of others to existing
  series keep their speed. A benchmark shows this.

**Size:** Medium. **Main risk:** Long lists that are built while writes wait for the same lock.

### N-21: A Rust client

**Done.** [`nova-client`](../crates/client/README.md) has tests for every point, and `nova-bench` uses it. For that,
the client got a password, batches that are stored completely or not at all, `INFO`, and an option to never connect
again, so that a measurement can't hide a failure.

**Goal:** Rust programs can use Nova with a client that handles connections, batches, and failures.

**Closes:**

- "Rust client with connection pooling, batching, retries, and timeouts" (Milestone 9)

**Changes:** New `crates/client`, the list of members in the root `Cargo.toml`, and examples.

**Needs first:** N-15, which makes the server accept many commands at once. The client uses Nova's own protocol,
since that is the main one, and Rust programs that prefer RESP can use a Redis client.

**Done when:**

- Tests against a real server cover a restart, a lost connection, a slow server, and a full pool.
- Batches are sent by size or after a time, and never exceed the server's limits.
- A write that may have been stored is only repeated where that is harmless. The documentation says when.
- `nova-bench` uses the client, so that it has a real user from the start.

**Size:** Medium. **Main risk:** A public interface is hard to change later. Keep it small.

### N-22: Rollups

**Done.** [RFC 0019](rfcs/0019-rollups.md) describes it, and [COMMANDS.md](COMMANDS.md#rollups) how to use it. All
three parts are built: Nova's own commands, reading by the name of a rollup, and `TS.CREATERULE`, which was compared
with Redis.

**Goal:** Nova keeps summaries, such as one value per minute, for longer than the raw points, by itself.

**Closes:**

- "Automatic rollups such as 1 second → 1 minute → 1 hour" (Milestone 8)
- "User-defined rollup functions and retention windows" (Milestone 8)

**Changes:** `crates/engine` (a new module and the stored rules), `crates/query` (shared functions),
`crates/protocol`, and `crates/server` (commands for the rules). **RFC**.

**Needs first:** N-14. `TS.CREATERULE` isn't part of the Redis commands that were decided on, so plan for Nova's own
command, and ask the owner before adding it.

**Done when:**

- For random input, a rollup has the same values as the same query over the raw points.
- Points that arrive late correct the rollup within a documented window. Later ones are counted as a metric.
- Raw points don't expire before they are in every rollup that needs them.
- Averages of averages are right, because sums and counts are stored.
- A crash at any step neither skips a period nor counts it twice.

**Size:** Large. **Main risk:** Late points and replaced values. RFC 0002 defines what a query returns, and
rollups have to match it.

### N-24: Settings that are checked

**Done.** [OPERATIONS.md](OPERATIONS.md#configuration-file) describes the settings and `nova-server check-config`.

**Goal:** A wrong setting is reported before the server starts, and names of settings stay the same.

**Closes:**

- "Stable configuration schema and validation" (Milestone 10)

**Changes:** `crates/server`: a new `config.rs` with what is now in `lib.rs` and `main.rs`.

**Needs first:** Nothing technical. It moves code that N-15 and N-18 also change, so it comes after them.

**Done when:**

- A setting is declared once, and the file, the environment, the options, and the documentation follow from that.
- Values that can't work, such as `max_connections = 0`, stop the server with the setting's name and its range.
- Unknown environment variables that start with `NOVA_` are reported.
- `nova-server check-config` checks a file without starting. Existing files still work.

**Size:** Medium. **Main risk:** It touches code that everyone else adds to. Merge it quickly, and alone in
`crates/server`.

### N-25: Keep working when the disk is full or slow

**A full disk is done.** [RFC 0012](rfcs/0012-full-and-slow-disks.md) describes it, and
[OPERATIONS.md](OPERATIONS.md#disk-space) the limits.

**A slow disk was measured.** Merges made writes wait for up to 51 seconds at 20 MB/s. Since large files are synced in
parts, it is some tenths of a second. Metrics show the merges that wait. A limit on merging isn't built, because the
measurements with the default durability show no need. Two ways to make waits shorter were tried and left out.

**Missing:** with `always`, merges make 99% of writes take up to 54 ms on a disk with 20 MB/s. And when a new log begins,
writes wait for the sync of the new file, though no longer for that of the old one.

**Goal:** A disk that fills up leads to early warnings and refused writes, and background work doesn't slow down
clients.

**Closes:**

- "Disk-space watermarks and emergency backpressure" (Milestone 8)
- "Compaction throttling and observable debt" (Milestone 8)
- "Background worker scheduling isolated from foreground latency" (Milestone 3)

**Changes:** `crates/engine` (`checkpoint.rs`, `merge_policy.rs`, `lib.rs`, `metrics.rs`), and metrics in
`crates/server/src/monitor.rs`.

**Needs first:** N-14, which adds more background work.

**Done when:**

- Free space is a metric. Below one limit a warning appears, and below a second one writes are refused with a code
  of their own, while reads, expiry, and deletion continue.
- Nova starts with a full disk, and can free space by expiry.
- Merging has a limit on bytes per second, and the amount of work that waits is a metric.
- On a slowed-down disk, the longest waits of writes with and without background work are measured and
  published, as in RFC 0004.

**Size:** Medium. **Main risk:** Slowing down merges too much lets the number of segments grow. Asking for free
space needs a dependency, because Nova's own code doesn't use `unsafe`.

### N-26: Back up and restore

**Complete backups are done,** with a check, a restore, and `--allow-damage` for backups that lack something. [RFC
0020](rfcs/0020-backup-and-restore.md) describes them, and [a guide](guides/backups.md) how to use them. CI backs up
and restores for every change. **Restoring to a chosen moment is built too,** with an archive of logs, and
[OPERATIONS.md](OPERATIONS.md#restoring-to-a-chosen-moment) says how to use it and how exact it is. **Missing** are faster
backups that only copy what is new.

**Goal:** A running database can be copied, and the copy is known to work.

**Closes:**

- "Online backup and verified restore" (Milestone 10)
- "Point-in-time recovery boundaries" (Milestone 10)

**Changes:** New `backup.rs` in `crates/engine/src`, `crates/wal` (the time in log records), and subcommands in
`crates/server`. **RFC**.

**Needs first:** N-25, because a backup takes up disk space.

**Done when:**

- A backup of a server under load holds everything that was confirmed before it began, and passes a full check.
- Writes and queries continue during a backup, with a measured effect.
- A restore refuses a damaged or incomplete backup, and a directory that isn't empty.
- With archived logs, a database can be restored to a chosen moment. The documentation says how exact this is.
- CI backs up, restores, and compares in every run.

**Size:** Large. **Main risk:** Files are deleted by checkpoints, merges, and expiry while they are copied.
Segments never change, so holding on to them is enough, but logs need the same care.

### N-27: Write and query over HTTP

**Done.** [RFC 0015](rfcs/0015-http.md) has the design, and [HTTP.md](HTTP.md) is the guide. HTTP has an address of its
own and is off by default. The measurements that the RFC asks for are still to come.

**Goal:** Any program that can send an HTTP request can write points and run queries.

**Closes:**

- "HTTP ingestion and query API" (Milestone 9)

**Changes:** New `http.rs` in `crates/server/src`. The present `status.rs` can't read request bodies, so it either
moves onto the same base or stays separate. **RFC**.

**Needs first:** N-18 and N-24. Decision [8](#4-decisions-for-the-owner).

**Done when:**

- Points can be written and queries run with `curl`, and errors have the same codes as elsewhere.
- Limits on queries, passwords, and memory apply as they do to other clients.
- Bodies have a size limit, and slow clients are closed.
- A write through HTTP is confirmed under the same durability rules.

**Size:** Medium. **Main risk:** An HTTP library brings many dependencies, which Nova has avoided so far.

### N-28: Receive data from Prometheus

**Done.** [RFC 0017](rfcs/0017-receive-data-from-prometheus.md) has the design, and [PROMETHEUS.md](PROMETHEUS.md) is
the guide. In CI, a real Prometheus sends its data to Nova.

**Goal:** A Prometheus server can use Nova as its long-term storage.

**Closes:**

- "Prometheus remote write ingestion" (Milestone 9)

**Changes:** New `crates/prometheus`, and one route in `crates/server/src/http.rs`.

**Needs first:** N-27.

**Done when:**

- In CI, a real Prometheus sends its data to Nova, and the values match.
- Restarting Nova loses nothing, because Prometheus repeats what wasn't confirmed.
- Errors that can be repeated and those that can't have different status codes, or Prometheus would drop data or
  repeat it forever.
- Compressed input can't expand beyond a limit, and a fuzz target covers the decoder.

**Size:** Medium. **Main risk:** Nova accepts 32 labels and 255 bytes for a value, and Prometheus can send more.
A request larger than 16 KiB in the log is stored in parts, which is only safe because repeating it is.

### N-29: Answer PromQL queries

**Done.** [RFC 0018](rfcs/0018-promql.md) has the design, and [PROMQL.md](PROMQL.md) lists what is supported. CI asks
Nova and a real Prometheus the same random queries for every change, and more of them each week, also about series that
end with a stale marker. **Missing** are two tests of the RFC with material of the Prometheus project: its test files with
data and answers, of which only the examples of its parser are used, and its official test for compatibility.

**Goal:** Dashboards made for Prometheus work with Nova, as far as a documented list says.

**Closes:**

- "PromQL-compatible query surface or a clearly documented supported subset" (Milestone 9)

**Changes:** New `crates/promql`, which translates to `crates/query`, and routes in `crates/server/src/http.rs`.
`crates/query` needs arithmetic between series. **RFC**.

**Needs first:** N-20 and N-27, and decision [7](#4-decisions-for-the-owner).

**Done when:**

- The supported functions are listed, and anything else is refused by name. Nothing is approximated silently.
- For every supported function, a real Prometheus and Nova give the same answers to the same data.
- The limits on queries apply.
- The Prometheus paths for queries, labels, and series work.

**Size:** Large. **Main risk:** PromQL estimates rates up to the edges of a window, and Nova's `RATE` doesn't. The
two need separate functions.

### N-30: Show Nova in Grafana

**Done.** [deploy/grafana](../deploy/grafana/README.md) starts Nova with Grafana and Prometheus, and has two
dashboards: one for a server's data, and one for Nova's own metrics. CI checks that every panel shows data.

**Goal:** A user sees a chart of Nova's data in Grafana within minutes.

**Closes:**

- "Grafana data-source integration" (Milestone 9)

**Changes:** New `deploy/grafana` with the settings and a dashboard, and the Compose example.

**Needs first:** N-29. Grafana's own Prometheus data source then works without a plugin.

**Done when:**

- `docker compose up` shows a dashboard with data, and CI checks its queries.
- A second dashboard shows Nova's own metrics.

**Size:** Small. **Main risk:** Grafana can send queries outside the supported part of PromQL.

There is also a Redis data source for Grafana that uses `TS.*` commands. It can be tried now. If it still
works and is maintained, Nova has a chart much earlier.

### N-31: Check and repair segments

**Done.** [OPERATIONS.md](OPERATIONS.md) describes `nova-server segments` and `nova-server repair`.

**Goal:** An operator can see what is wrong with a damaged database and save everything that is intact.

**Closes:**

- "Segment inspection and repair CLI" (Milestone 4)

**Changes:** New `repair.rs` in `crates/storage/src`, `crates/engine` (a function next to `repair_logs`), and
`repair_command.rs` and `main.rs` in `crates/server/src`.

**Needs first:** Nothing. `verify_segment` already finds damaged blocks.

**Done when:**

- A command lists segments with their series, points, times, and sizes, without changing anything.
- `repair` reports damaged blocks and, with `--apply`, writes new segments without them. Originals are kept.
- It says which series and times are lost, and which earlier values become visible again.
- Damage at every byte of a test segment is either repaired or clearly refused.

**Size:** Medium. **Main risk:** Leaving out a damaged block can bring back older values. The order of segments
must not change.

### N-32: Close the gaps in testing

**Partly done.** The coverage limits, the random tests, and the jobs exist. **Missing:**

- A complete weekly run on GitHub that passes. On 2026-12-28, the Miri jobs, the comparison of PromQL with Prometheus,
  failover, clocks and networks, and 24 of 26 fuzz targets passed. The targets `manifest` and `backup_check` and the long
  tests failed, and the sanitizer didn't finish
- A flame graph. The script needs the program `samply`, which wasn't installed on the test machine

**Goal:** Every parser and file format is tested with random and damaged input, automatically.

**Closes:**

- "Code coverage reporting with meaningful thresholds for storage and recovery code" (Milestone 0)
- "Property-based tests for parsers and persistent formats" (Milestone 0)
- "Fuzz targets for protocol, WAL, segment, and snapshot decoders" (Milestone 0)
- "Sanitizer and Miri jobs for critical unsafe-free code paths" (Milestone 0)
- "Flamegraph and allocation profiling scripts" (Milestone 2)

**Changes:** `fuzz/`, `.github/workflows/ci.yml` and `scheduled.yml`, new test files in `crates/wal/tests`,
`crates/index/tests`, and `crates/storage/tests`, and results in `benchmarks/`. No product code, except to fix what
is found.

**Needs first:** Nothing.

**Done when:**

- Fuzz targets exist for segments, the manifest, and index snapshots, and correct checksums let them reach the
  code behind.
- All targets have run once on GitHub, and what they found is fixed.
- Random logs, manifests, and snapshots survive being written and read.
- CI fails if the coverage of `wal`, `storage`, or the engine's checkpoints falls below its present value.
- Miri runs on `compression`, `index`, and `types`, and a sanitizer runs on the tests that use threads.
- Both profiling scripts were run once, and the results are in the repository.

**Size:** Medium. **Main risk:** Slow or unreliable checks in CI. Anything above a few minutes belongs in the
weekly run. On the shared 16 GB machine, only run single test files, and leave the rest to GitHub.

### N-33: Segment format, version 2

**Done.** [RFC 0014](rfcs/0014-segment-format-2.md) describes the format. Names, labels, and the index of a segment are
compressed, and `SUM`, `AVG`, and `LAST 1` use stored values. Files of version 1 can still be read.

**Goal:** Files are smaller, and sums and averages don't have to read every point.

**Closes:**

- "Dictionary encoding for repeated labels and metadata" (Milestone 5, `[~]`)
- "Optional LZ4/Zstandard compression for appropriate blocks" (Milestone 5, `[~]`)
- "Aggregate pushdown into segment scans" (Milestone 7)

**Changes:** `crates/storage` (`index.rs`, `segment.rs`, `segment_writer.rs`, `merge.rs`), `crates/compression`,
and the statistics in `crates/engine/src/view.rs`. **RFC**: it raises the version of the segment format.

**Needs first:** N-14, in case expiry changes the format too, and N-31, so that new files can be checked.
Every reason to change the format should be collected first, because version 1 has to stay readable.

**Done when:**

- Files of version 1 open, and are rewritten as they are merged. A golden file of version 2 is checked in.
- Names and labels are stored once per file, and compressed where that makes them smaller.
- `SUM`, `AVG`, and `LAST 1` use stored values, with the order of additions that RFC 0002 defines.
- The size of files, the memory for their indexes, and the time of queries are published before and after.
- Corruption tests and the fuzz target cover the new version.

**Size:** Large. **Main risk:** Two formats to support for a long time, and sums whose last digits differ from
those of a full read.

### N-34: Faster reads

**Done.** Runs of equal values are added up without being unpacked, and reads decode into memory that they use again.
Ways to read files and wide loops were measured. [ADR 0003](adr/0003-reading-blocks.md) says what was chosen: positioned
reads, and wide loops only where they gain something.

**Goal:** Reading history uses less memory and time, and measurements show which methods are worth it.

**Closes:**

- "Memory-mapped or buffered historical reads selected through benchmarks" (Milestone 4)
- "Zero-copy or low-copy decoding interfaces" (Milestone 5, `[~]`)
- "Compression-aware scans" (Milestone 7)
- "Vectorized/SIMD execution where benchmarks justify it" (Milestone 7)

**Changes:** `crates/storage/src/segment.rs`, `crates/compression`, `crates/query`, the reader in
`crates/engine/src/view.rs`, and new benchmarks.

**Needs first:** N-33, since it changes what is read.

**Done when:**

- A benchmark compares ways to read files, and a decision record states the result. Memory mapping needs `unsafe`
  code, which Nova forbids, so it would need a very clear advantage.
- Decoding reuses its buffers. The functions for that exist but are only used by benchmarks.
- Runs of equal values are added up without being unpacked.
- Loops are written so that the compiler can use wide instructions. More than that only follows a measurement.
- Results stay the same as those of the reference executor.

**Size:** Medium. **Main risk:** Complicated code for small gains. A result of "not worth it" closes an item too,
if it is measured and written down.

### N-35: Store the index

**Done on 15 December 2026: the index isn't stored.** It was measured, and a start became slower with it.
[RFC 0025](rfcs/0025-store-the-index.md) has the numbers and what would change this. The rest of this section is the
plan as it was.

**Goal:** A series keeps its number for good, and a restart with many series is fast.

**Closes:**

- "Stable internal series IDs" (Milestone 6, `[~]`)
- "Index persistence and recovery" (Milestone 6)

**Changes:** `crates/engine` (`lib.rs`, `checkpoint.rs`), `crates/index/src/snapshot.rs`, and the manifest in
`crates/storage`. **RFC**.

**Needs first:** N-19, because deletion and expiry decide when a number is given up.

**Done when:**

- IDs are the same after a restart and after a crash at every step, and are never used for another series.
- Nothing stored refers to an ID that isn't safely stored itself.
- A damaged or missing index file is rebuilt from the segments, with a warning.
- The start with 1,000,000 series is measured before and after.

**Size:** Large. **Main risk:** Two records of which series exist that can contradict each other. A restart
is short today, so the only strong reason is a smaller replication stream.

**Measured on 14 December 2026** on an Apple M4 laptop, with three points for each series: a start takes about 0.2 to 0.3
seconds with 100,000 series, 0.8 to 0.9 with 300,000, and 3 to 8 with 1,000,000. The time grows with the number of series.
Two thirds of it create the index. `scripts/restart.py` repeats this.

### N-36: Preview and record administrative commands

**Done.** [RFC 0027](rfcs/0027-previews-and-record.md) describes it, and
[COMMANDS.md](COMMANDS.md) how to use `EXPLAIN DELETE`, `EXPLAIN RETENTION`, `EXPLAIN MERGE`, and `AUDIT`.

**Goal:** An operator can see what a command would remove before it does, and who ran it afterwards.

**Closes:**

- "Administrative dry-run and explain commands" (Milestone 8)
- "Audit logging for administrative actions" (Milestone 10)

**Changes:** `crates/server` (a new `admin.rs`), `crates/protocol`, and functions without side effects in
`crates/engine`.

**Needs first:** N-18 for who is asking, and N-14, N-19, N-25, and N-26 for what there is to preview.

**Done when:**

- Expiry, deletion, and merging can be previewed, with the files, points, and bytes concerned.
- The preview uses the same code as the real run, and a test compares the two.
- Changes to rules and users, deletions, backups, and repairs are recorded with the time, user, and address.
- The record holds no passwords, and its size is limited.

**Size:** Medium. **Main risk:** A preview that differs from what happens, because data changed in between.

### N-37: Protocol versions

**Built,** as [RFC 0022](rfcs/0022-protocol-versions.md#what-was-built) says. The policy is
[What stays the same](COMPATIBILITY.md).

**Goal:** Clients can find out what a server supports, and know what won't change. This is about Nova's own text
protocol first, and RESP second.

**Closes:**

- "Versioned native protocol with capability negotiation" (Milestone 9)
- "Stable protocol and client compatibility policy" (Milestone 13)

**Changes:** `crates/protocol`, `crates/server`, a new policy in `docs/policies`, and the tests in `clients/`.
**RFC**.

**Needs first:** N-17 and N-27, so that the promise covers what people use.

**Done when:**

- A command of Nova's own protocol reports its version and a list of features, and refuses a version it doesn't know.
  `HELLO` does the same for Redis clients.
- The policy says which parts are stable, and for how long an old client keeps working.
- CI runs the client tests of the last release against the new server.

**Size:** Medium. **Main risk:** Promising too much too early. Until 1.0, the promise should be short.

A binary protocol isn't planned. Reading a one-point write takes 82 ns, and storing it durably about 5 ms, so the text
isn't what limits writes. Only a measurement that shows otherwise should change this.

### N-38: Upgrades and format promises

**Built,** as [RFC 0023](rfcs/0023-upgrades.md) says, which the owner accepted on 24 December 2026: the note `NEEDS`,
`nova-server migrate`, the test databases, and [the guide](guides/upgrades.md). The two items of Milestone 13 take
effect with 1.0, and going back can be tested once there are two releases.

**Goal:** Users know that a new version opens their data, and how to go back.

**Closes:**

- "Upgrade, downgrade, and rollback procedures" (Milestone 10)
- "Storage migration tooling" (Milestone 10)
- "Stable storage format and published compatibility window" (Milestone 13)
- "Semantic versioning and deprecation policy" (Milestone 13)

**Changes:** New policy and guide in `docs/`, a `nova-server migrate` command, `crates/storage`, golden files, and
CI.

**Needs first:** N-33, which changes a format, and N-37.

**Done when:**

- CI opens a database of every earlier release that the policy covers, and compares its contents.
- Opening a database with a newer format is refused with the version that is needed. Today, an earlier version
  can call such a log damaged.
- `migrate` rewrites all files in the newest format, can be interrupted, and shows what it would do.
- Going back is tested for one version, with a backup where the format changed.

**Size:** Medium. **Main risk:** Declaring the format stable before enough people have used it. The text can be
ready before, and take effect with 1.0.

### N-39: Cause failures on purpose

**The tests are built.** A server's clock jumps forward and back in [`clock.rs`](../crates/server/tests/clock.rs), set
with libfaketime for that process alone. In [`network.rs`](../crates/server/tests/network.rs), a proxy makes links
slow, stall, or break in the middle of a message, between a client and a server or between a primary and its replica. A
failed weekly run opens an issue by itself.

Both first passed by schedule on 2026-12-28, so the item of Milestone 10 is done. **Missing** for the one of Milestone 13
are several weekly runs in a row in which everything passes. There are no containers in `tests/faults`, since the tests
need none.

**Goal:** Nova's behavior under failure is tested all the time, and not only described.

**Closes:**

- "Failure injection for disk-full, slow I/O, clock changes, memory pressure, and network faults" (Milestone 10)
- "Recovery, backup, upgrade, and fault-injection suites passing continuously" (Milestone 13)

**Changes:** Tests in `crates/engine` and `crates/server`, a new `tests/faults` with containers, and the scheduled
workflow.

**Needs first:** N-12, whose tools it extends, N-26, and N-38.

**Done when:**

- Each of the five kinds of failure has a test on Linux that checks what clients see and what is stored.
- A clock that jumps forward doesn't make fresh data expire. This one matters most, because expiry trusts the clock.
- Losing power is simulated for checkpoints, merges, expiry, deletion, and backups.
- All suites run every week, and a failure opens an issue.

**Size:** Large. **Main risk:** Tests that fail at random and are then ignored.

### N-40: Guides for operators and users

**Most is done:** [Two examples](../examples/README.md), in Python and Rust, run in CI for every change. Eleven
[guides](guides/README.md) cover installing, settings, expiry, deleting, a full disk, backups, capacity, upgrades, two
servers that take over from each other, sharing a server between teams, and Redis clients. CI follows all but the first. Of installing, CI runs the
steps for Docker that copy the data and go back to it. The jobs `service` and `service-replication` install Nova as a
service of systemd on Linux, alone and as a primary, a replica, and a witness. Each problem that `/status` can show names
[its page](guides/problems/README.md), and a test fails if one has none. **Missing:**

- Measurements for the [guide to capacity](guides/capacity.md), where it marks a number as to be measured: the memory of
  a million series and of the segments' indexes, the log's bytes for each point, and slow disks with `group`
- Following the pages about [damaged blocks](guides/problems/damaged-blocks.md) and a
  [replica that can't follow](guides/problems/replica-not-following.md) with the real problem. The pages about a damaged
  log, a certificate, too many series, and unusable segments are followed in CI with the real problem; those about a
  full disk and a failed backup were tried with a real one

**Goal:** Someone can plan, run, and repair Nova with the documentation alone.

**Closes:**

- "Capacity-planning guide and production runbooks" (Milestone 10)
- "Complete operator, architecture, client, and contributor documentation" (Milestone 13)

**Changes:** New `docs/guides`, `README.md`, and `ARCHITECTURE.md`.

**Needs first:** N-26 and N-38, or much of it would have to be written twice.

**Done when:**

- The guide to capacity gives memory and disk for a number of series and points, from published measurements.
- There is a page for each problem that `/status` and the metrics can show, and each was followed once.
- Commands and settings have a complete reference, which CI compares with the code.

**Size:** Medium. **Main risk:** Documentation that falls behind. Examples have to run in CI.

### N-41: The replication stream

**Built** with N-42 to N-44, as [RFC 0021](rfcs/0021-replication.md) describes. It follows the recommendation of decision
[6](#4-decisions-for-the-owner). The RFC lists [what isn't built
yet](rfcs/0021-replication.md#changes-while-building-it).

**Goal:** There is a numbered stream of all changes that another server can follow.

**Closes:**

- "Ordered replication log with monotonic offsets" (Milestone 11)
- "Cross-version replication compatibility" (Milestone 11)

**Changes:** `crates/replication`, which only had a number type then, and `crates/wal` for reading a log while it
is written. **RFC** for all of replication, N-41 to N-44.

**Needs first:** N-19 and N-26, so that the log has all its kinds of records, and decision
[6](#4-decisions-for-the-owner).

**Done when:**

- Every confirmed write, deletion, and change of rules has a position, also across log files and restarts.
- A write that was rolled back never appears in the stream.
- Two versions agree on what both understand when they connect, or refuse with a clear message.
- The stream can be read from any position that is still kept, and reports when it isn't.
- Tests run without a network, and a fuzz target covers the messages.

**Size:** Large. **Main risk:** Logs are deleted as soon as their data is in segments. A replica that is behind
needs them for longer, which uses disk space and needs a limit.

### N-42: Copy a database to a replica

**Done.** A short interruption only transfers what was missed, and a long one starts a new copy by itself. The space
for kept logs has a limit (`replication_log_bytes`).

**Goal:** A second server gets a full copy of the first and then follows it, also after interruptions.

**Closes:**

- "Full snapshot plus incremental catch-up" (Milestone 11)
- "Primary-to-replica streaming" (Milestone 11)
- "Reconnect and partial resynchronization" (Milestone 11)

**Changes:** `crates/replication`, `crates/engine`, and `crates/server`.

**Needs first:** N-41, and the passwords and encryption of N-18. The copy uses what N-26 built.

**Done when:**

- After random writes, deletions, disconnections, and kills of either server, both hold the same points.
- A short interruption only transfers what was missed. A long one starts a new copy by itself.
- Writes on the first server don't wait for the replica, however slow it is.
- The space for logs that are kept for replicas has a limit.

**Size:** Large. **Main risk:** Merging and expiry on both sides. A replica should run its own, and still give
the same answers.

### N-43: Read from replicas

**Done.** [What a client sees on a replica](COMMANDS.md#what-a-client-sees-on-a-replica) says what to expect after a
write, and each statement has a test. `/ready` answers 503 while a replica is further behind than `max_replica_lag_ms`.

**Goal:** Queries can be spread over replicas, and everyone can see how current they are.

**Closes:**

- "Read-only replicas and documented consistency" (Milestone 11)
- "Replica lag, health, and durability metrics" (Milestone 11)

**Changes:** `crates/server` (`monitor.rs` and the handling of commands), and the documentation.

**Needs first:** N-42.

**Done when:**

- A replica refuses writes with a code that names the first server.
- The distance in writes and in seconds is a metric on both, and correct while nothing is written.
- `/ready` can require a replica to be close enough.
- The documentation says what a client can see after its own write, with a test for each statement.

**Size:** Medium. **Main risk:** Promising more than a delayed copy can give.

### N-44: Promote a replica

**Done.** [COMMANDS.md](COMMANDS.md#promoting-a-replica) describes how to promote a replica, and [RFC
0021](rfcs/0021-replication.md#what-can-be-lost) what can be lost.

**Goal:** An operator can turn a replica into the main server without two of them accepting writes.

**Closes:**

- "Manual promotion with fencing" (Milestone 11)
- "Split-brain prevention" (Milestone 11)

**Changes:** `crates/replication`, `crates/engine` (a stored number that rises with each promotion), and
`crates/server`.

**Needs first:** N-43.

**Done when:**

- A server that was replaced refuses writes as soon as it learns of its successor, also after a restart.
- What an old server confirmed and the new one lacks is kept in a file and reported, never dropped silently.
- The documentation says how much can be lost in each durability mode.
- A test with interrupted connections between all servers checks these statements.

**Size:** Large. **Main risk:** With two servers, one that is cut off can't know that it was replaced. The
documentation has to say so, and how an operator makes sure.

### N-45: Decide how failover should work

**Built,** beyond the goal below, as [RFC 0026](rfcs/0026-automatic-failover.md) describes: votes and leases among the
servers, with a witness as the third voter. It is off by default. The weekly test with a cut network passed on
2026-12-22, 2026-12-24, and 2026-12-28. **It isn't ready to be relied on yet:** it needs more such runs, and the owner's answers.

**Goal:** There is a reviewed design for automatic failover before anyone builds it.

**Closes:**

- "Automated failover design and failure model" (Milestone 11)
- "Evaluate Raft or another consensus mechanism for metadata and failover coordination" (Milestone 12)

**Changes:** An RFC, and nothing else. Building it would be a new issue.

**Needs first:** N-41.

**Done when:**

- The RFC lists the failures it covers and those it doesn't.
- It compares a separate watcher as in Redis Sentinel, Raft, and leaving the decision to other tools.
- It recommends one, with what it costs to run.

**Size:** Small. **Main risk:** Designing for a cluster that nobody has asked for.

### N-46: Move old data to object storage

**Not begun.**

**Goal:** Old segments can live in cheap storage such as S3, and stay readable.

**Closes:**

- "Local SSD to object-storage tiering" (Milestone 12)
- "Object immutability, checksums, caching, and lifecycle rules" (Milestone 12)

**Changes:** `crates/storage` (where a segment is read from, and the manifest) and `crates/engine`. **RFC**.

**Needs first:** N-33 and N-38.

**Done when:**

- With an S3-compatible server in a container, queries give the same results over local and remote segments.
- A crash at any step of a move loses nothing and leaves no file that is never removed.
- A missing, damaged, or slow object leads to an error or a wait with a limit, and never to missing points.
- Local copies are limited in size, and expiry deletes remote files too.

**Size:** Large. **Main risk:** Slow reads, and a large library for access to object storage. It is last because
nobody has more data than a disk holds yet.

### N-47: Compare Nova on a dedicated server

**Goal:** Nova is very fast by itself, on any machine, as Redis is. This issue has two parts:

1. **What a request costs in Nova itself:** the processor time for each write and each point, with no disk in the way.
   This needs no server, and comes first.
2. **The comparison** with the databases that people would use instead, on a Linux server. Every database runs under two
   promises, confirmed before the data is on the disk and after it. Only numbers with the same promise stand next to
   each other. Pipelines of Redis are part of it.

**Closes:**

- "Published performance results and honest comparison methodology" (Milestone 13)

**What exists:** [The plan for the comparison](../benchmarks/comparison/README.md), with the rules, the other databases,
and the server it needs. Scripts measure the disks, start every database with the same limits, run the tests, and write
the report. They were only tried with stand-ins for Docker and `nova-bench`, so the workflow "Comparison" has to run on
GitHub first.

**Steps:**

1. Run that workflow, and repair what it finds.
2. Let `nova-bench` write to Redis, then to the databases with HTTP, and then to TimescaleDB and Prometheus. Let it run
   the six kinds of queries on each.
3. On the server: measure the disks, then Nova alone, then everything else.
4. Measure again [what only holds for the laptop](../benchmarks/comparison/README.md#what-has-to-be-measured-again).
   Most important is **whether one writer is still the best,** then how many writes share a sync, and everything that
   follows from a sync of 4 to 5 ms.
5. Replace the numbers in the README.

**Changes:** `crates/bench`, `benchmarks`, and the README. If the results call for another design, that gets an issue of
its own.

**Needs first:** A server for the second part, which the owner gets. The first part and steps 1 and 2 don't need it.

**Done when:**

- The report compares only databases that make the same promise about a loss of power, and names every setting.
- Anyone can repeat it with the published scripts.
- It says where another database wins.
- The README has no more numbers from a laptop.

**Size:** Large. **Main risk:** An unfair comparison, for example because a setting was missed. So the other projects
see their results before they are published.

## 3. What comes next

**Five sessions can work at once, but only one can build or test at a time,** because they share a machine. So one
session builds, and the others write, review, or prepare an RFC. The lanes exist because of which files are shared:

- **Engine lane:** whoever changes `crates/engine`, the log, or the manifest. Only one session at a time.
- **Server lane:** whoever changes `crates/server` or `crates/protocol`. Only one session at a time.
- **Separate lane:** new directories, new crates, and crates that nobody else is changing.

**Can go on now,** the most useful first. Nothing in this table waits for a decision:

| What | Issue | Lane |
| --- | --- | --- |
| A complete weekly run, and what it finds | N-32, N-39 | Separate |
| Publishing what new series cost others, with `nova-bench --flood` | N-20 | Separate |
| The numbers in the guide to capacity that are still to be measured | N-40 | Separate |
| Creating a new log before it is needed | N-25 | Engine |

**Wait for the owner:**

| What | [Decision](#4-decisions-for-the-owner) | What waits for it in turn |
| --- | ---: | --- |
| The first release | 3 | Everyone who wants to try Nova |
| A dedicated server, for N-47 | Decided. The owner gets it | Results that don't depend on a shared machine, and whether one writer stays |
| How replication and failover behave, which is built as recommended | 6, and the questions of [RFC 0021](rfcs/0021-replication.md#questions-for-the-owner) and [RFC 0026](rfcs/0026-automatic-failover.md#questions-for-the-owner) | Announcing them as finished |

**Waits for the first release:** the jobs that test today's programs with the server of the last release, and going
back by one version (N-37, N-38).

**File formats must change in this order,** so that each version is released and tested before the next:

| Order | Issue | What it changes |
| ---: | --- | --- |
| 1 | N-14, N-15 (done) | Stored retention rules, and what `TS.CREATE` stores |
| 2 | N-19 (done) | Stored deletions, and which files must exist, in the manifest |
| 3 | N-33, and longer names (**done**) | Segments, version 2, and how long names can be |
| 4 | N-26 (**done**) | Restoring to a moment needs an archive of logs |
| 5 | N-22 (**done**) | Stored rollup rules |
| 6 | N-46 | The location of segments in the manifest |

**On the shared machine,** every build and test waits for the same lock. GitHub runs the full checks. Nobody leaves
a server running.

## 4. Decisions for the owner

**Already decided,** and not open any more:

- The order of the first steps: expiry (N-14), Redis clients (N-15), and `nova-cli` (N-23). All three are done.
- How far Redis support goes. [N-15](#n-15-redis-clients-can-connect) has the list.
- Nova's own text protocol stays the main one, with Redis support next to it. There is no binary protocol unless
  measurements show that the text limits Nova.

**Answered on 2026-12-14:** 7, 8, 10, 11, 12, and 13, each as recommended. Part of 3 is answered too. The texts below
stay, since they say what was decided. Decisions 1, 2, and 4 were built as recommended, and 5 is settled.

**Still open:** the rest of 3, which the first release needs, 6, which was built as recommended but not confirmed, and 9.

**1. What is a Redis key in Nova, and what happens when a timestamp is written twice?** (N-15)

In Redis, a key names one series, and labels only describe it. In Nova, the name and the labels together are the
identity. Recommendation: a key is the metric name, and may contain labels in Nova's own form, such as
`temperature{room="kitchen"}`. Labels that are given with `TS.CREATE` are stored as a description of that key, and
used for filters. This needs a small stored table, and N-14's file for rules is a good place for it. Nova's names
allow letters, digits, `_`, `-`, `.`, and `:`, so most Redis keys work unchanged.

Writing the same timestamp twice is an error in Redis by default, and replaces the value in Nova. Recommendation: keep
Nova's rule, since it makes repeating a write safe, and document the difference.

**2. Which languages come first?** (N-17)

Existing Redis clients will connect, so every language has a first client without new code. Recommendation: test and
describe all four, and write a small package for Python first, because sensors, finance, and machine learning mostly
use it. TypeScript comes next. Go and Java get a package when people ask.

**3. What is the first release called, and where is it published?** (N-16)

Recommendation: version 0.1.0, described as a preview that shouldn't hold the only copy of anything. Publish on
GitHub and in GitHub's container registry, which need no new account. Wait with crates.io and PyPI: `nova-cli` is
taken on both and `nova-client` on PyPI. `nova-tsdb` was free on both on 2026-12-13. The owner has to create any
accounts and publish under them.

Decided: Nova and its packages always have the same version and are released together. The packages are called
`nova-timeseries` on npm and PyPI. Open: the version, the date, and creating the accounts.

**4. Is a setting that can lose writes ever the default?** (N-15, N-18)

Decided by the owner on 15 December 2026: yes, fast by default. A write is confirmed before it is on the disk, as in
Redis, and losing power loses at most the last second. If only Nova ends, nothing is lost. `group` stays as a setting,
and the mode `unsafe` is called `fast`. It became the default once Nova started by itself after losing power.

**5. Does the crash matrix have to be finished before the first release?** (N-12)

It is finished. It found three rare ways to lose confirmed writes, which are fixed, so the first release will have the
fixes.

**6. How should replication behave?** (N-41 to N-45)

Recommendation: as in Redis. One server takes writes and doesn't wait for replicas. Replicas can be read and may
be slightly behind. An operator decides when to promote one. A command to wait for a number of replicas can come
later. This is the smallest design that protects against losing a machine, at the price that the last moments
before a failure can be lost. Automatic failover (N-45) is built too, and off by default.

**7. How much of PromQL?** (N-29)

Recommendation: a documented part that covers common dashboards: selecting by labels, `rate`, `increase`, the
`*_over_time` functions, `sum`, `avg`, `min`, `max`, and `count` with `by` and `without`, and arithmetic with
numbers. Leave out subqueries and joins at first.

**Decided:** yes, with small additions that dashboards need often. Anything else is an error, and never an approximate
answer. [RFC 0018](rfcs/0018-promql.md) has the list and the order of what follows.

**8. Are larger dependencies acceptable?** (N-18, N-27, N-28)

Recommendation: yes for encryption and HTTP, where writing our own would be the greater risk, and only as options
that can be left out of a build. The [policy](policies/dependencies.md) leaves licenses to a maintainer.
`rustls` needs a cryptography library, and both usual ones include code under the ISC license. The common library
for Prometheus's compression, `snap`, is under BSD-3-Clause. Both licenses are permissive.

**Decided:** yes, including both licenses. They are added to `deny.toml` with the first package that needs them.

**9. Who else can maintain Nova?**

One person can merge, release, and answer security reports today. Recommendation: invite a second person once
someone contributes regularly. Until then, RFCs that wait for the owner are the narrowest point of this plan, so
set aside time for them.

**10. May new files be unreadable for earlier builds?** (N-19, N-33)

After the first deletion, earlier builds would refuse to open the database, and the same is true once there is a
segment in the new format. New builds keep reading old files. Recommendation: yes, and both before the first
release, as nobody depends on going back yet.

**Decided:** yes.

**11. What should happen when the disk is almost full?** (N-25)

Recommendation: warn when less than 5 GiB is free, and refuse writes below 512 MiB, with lower limits on small disks.
Reading, expiry, and deleting go on. This is on by default, and the limits are settings.

**Decided:** yes, and built.

**12. How many new series may a client create in a short time?** (N-20)

Recommendation: a limit that is on by default, is so high that ordinary programs never notice it, and can be changed.

**Decided:** first yes. Later, the owner chose to limit only the number of series and their memory, and not how fast
they are created.

**13. How should rollups and backups work?** (N-22, N-26)

Each design had six questions with a recommendation.

**Decided:** all of them. [RFC 0019](rfcs/0019-rollups.md#decisions) and [RFC
0020](rfcs/0020-backup-and-restore.md#decisions) have the answers.

## 5. Not yet

These 14 items can't be finished by writing code now. Each has a reason, and what would change that.

| Item | Milestone | Why not yet | When |
| --- | ---: | --- | --- |
| "Soak tests lasting hours and days" | 2 | A run of five hours passed on 2026-12-24 (`scripts/soak.py`). Days need a machine that runs without other work | With a rented or donated server, or the owner's Linux server |
| "Per-tenant quotas and resource isolation where multi-tenancy is enabled" | 10 | Nova has no tenants, and nobody has asked for them | When a user wants to share one server between customers |
| "Kubernetes manifests, Helm chart, and operator" | 10 | [Manifests and a small chart](../deploy/kubernetes/README.md) exist, and CI follows them on a small cluster. An operator is missing | When users run Nova on Kubernetes |
| "Release candidates and long-running upgrade tests" | 10 | Needs several releases and days of running | From the second release on |
| "Deterministic series-based partitioning" | 12 | One machine is enough for now. On a laptop, splitting the log made synchronized writes about three times slower, which N-47 measures again | When a user outgrows one machine |
| "Cluster metadata and membership model" | 12 | Same, and it follows N-45 | With partitioning |
| "Rebalancing without unbounded ingestion pauses" | 12 | Same. Believable tests need several machines | With partitioning |
| "Query fan-out, partial failure, and result merging" | 12 | Same | With partitioning |
| "Tenant-aware placement and quotas" | 12 | Needs both tenants and a cluster | After both |
| "Disaster recovery across failure domains" | 12 | Needs machines in several places, which cost money | After N-44 and N-46 |
| "Multi-region architecture only with explicit latency and consistency tradeoffs" | 12 | Needs several regions, and users who can say what they would give up | After 1.0 |
| "At least one production-proven deployment profile" | 13 | Only a real user can provide this | When someone has run Nova for months |
| "Security review of exposed and persistent-format surfaces" | 13 | Needs an independent expert, which costs money or goodwill | After N-18 and N-27, before 1.0 |
| "Governance and maintainer succession documented" | 13 | [Governance](../GOVERNANCE.md) says who decides today. Nobody has been named as a successor | With a second maintainer |

## 6. The first version to try

People will try Nova if this works in five minutes, on a machine that has only Docker and Python:

1. Start Nova with one command.
2. Connect with the Redis client they already use.
3. Write points with a retention period, and read them by label.
4. Stop and start it, and find everything still there.

**This takes five issues:**

| Order | Issue | What is needed of it | State |
| ---: | --- | --- | --- |
| 1 | N-14 Data expires | All of it | Done |
| 2 | N-15 Redis clients can connect | All of it, including many commands at once | Done |
| 3 | N-18 Passwords and encryption | Only the first pull request: a password, and no open port without one | Done |
| 4 | N-17 Other languages | Only the tests and guide for Python and TypeScript | Done, for all four |
| 5 | N-16 Install in one step | Building, and then publishing | Publishing is left |

N-31 and N-23 weren't required, but are done too.

**Left out on purpose:** rollups, HTTP, Prometheus, Grafana, and replicas. Deleting was on this list too, and is done.
The first people to try Nova should tell us which of these they miss. What they say can change the order after that.

**Before the tag:** longer names and segment format 2 (both built), because they change files, everything in the [release
checklist](policies/releases.md#checklist), a complete weekly run on GitHub, and a sentence in the README that this is a
preview.

## 7. How this was checked

**On 2026-12-28,** the items were counted again: 163, of which 137 were done. New were restoring to a chosen moment, and
causing failures on purpose. Their states, and those of the weekly run, were compared with the code, the documentation,
and the runs on GitHub. What comes next, its order, and the decisions weren't changed, except that what is done left the
list. Nothing was measured for this update.

**On 2026-12-29,** the protections against floods of labels were done, with the published results of the benchmark: 138.

**On 2026-12-24,** each open item, and each issue that wasn't marked as done, was compared with the code, the tests,
the RFCs, and the runs on GitHub. A script counted the items again: 163, of which 135 are done. Decoding into memory
that is used again, and the versions of the protocol, were done and still marked as open. Nothing was measured for this
update.

**Later on 2026-12-14,** against `196c8d3`, the issues that changed since were compared with the code, the changelog,
the RFCs, and the pull requests. The script counted everything again. A new item, the codec for decimal numbers, makes
162. Nothing was built or run for this update.

**On 2026-12-14,** against `35d7b76`, each point under "Done when" of the issues that were built was compared with the
code, the tests, the descriptions of the pull requests, and the runs on GitHub. What nobody has shown to work is named
as missing. A script counted the items again: every open one is still in exactly one issue or in section 5, and the
tables match. Nothing was built or run for this update.

**On 2026-12-13,** for the first version:

A script read every list item of `ROADMAP.md` after the status legend and joined lines that were wrapped. It then
collected every quoted item under "Closes" in section 2 and in the table of section 5, and compared the two lists.

- 161 items: 79 marked as finished, 75 as open, and 7 as `[~]`. Without the two that N-11 closes, 80 are open.
- All 80 appear exactly once, word for word: 65 in issues and 15 in section 5. None is missing or repeated, and
  nothing is quoted that isn't an open item.
- The table in section 1 and the number of items for each issue in section 2 match these lists.

What exists in the code was checked by reading and searching it at the commit named above. Nothing was built, run,
or measured for this plan, so speeds quoted here come from results that were already published. The behavior
described for N-11, and the result about four logs, come from the session that is working on them.

## 8. Suggested edits to the roadmaps

**`ROADMAP.md`,** for the owner to decide, since they change what an item asks for:

1. Extend the explanation of `[ ]` or add a mark for "partly done". Several items are, as section 1 shows.
2. Change "Aggregate pushdown into segment scans" to say that `min`, `max`, and `count` already work that way.
3. Change "Go, Python, Java, and TypeScript clients based on demonstrated demand" to "Tested support for existing
   Redis clients in Go, Python, Java, and TypeScript, and packages where there is demand". That is what was built.
4. Add to "Versioned native protocol with capability negotiation" that this is the text protocol, and that a binary
   one depends on measurements.
5. Merge "Tenant-aware placement and quotas" with the tenant item of Milestone 10, or say how they differ.
6. Add what Redis users expect and no item names. Many commands at once on one connection, and selecting series by
   labels alone, and deleting a time range are done.
7. Add the upgrade of `nova-cli` (N-23), which is done, for example to Milestone 9. It would be new, and isn't part of
   the 162 items that are counted here:
   - Completion, hints, and automatic reconnection in `nova-cli`
   - Live views of the server and of a metric, and a latency test
   - Charts in the terminal, and relative times such as `-1h`
   - Output as a table, JSON, or CSV
8. Change the item about RESP3 to name what was built: RESP for Nova's own commands, and the most used time-series
   commands of Redis.

**Other files:**

1. Done: [`examples/README.md`](../examples/README.md) has the first programs, and links the guides for each language.
2. `ARCHITECTURE.md` names Zstandard nowhere but the roadmap does. Only LZ4 is built. Decide in N-33 whether a
   second method is worth it.
