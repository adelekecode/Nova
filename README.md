<div align="center">

<img src="docs/images/banner.svg" alt="Nova: the Redis for time-series data" width="100%">

[![CI](https://github.com/adelekecode/Nova/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/adelekecode/Nova/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-257de0)](LICENSE)
[![Rust 1.90+](https://img.shields.io/badge/rust-1.90%2B-e0609b)](docs/policies/rust-versions.md)
[![Status: pre-alpha](https://img.shields.io/badge/status-pre--alpha-f2a600)](#what-works-today)

### A small, fast database for numbers that never stop arriving.

[Quick start](#quick-start) · [Speed](#how-fast-is-it) · [Commands](docs/COMMANDS.md) · [Redis clients](docs/REDIS.md) ·
[HTTP](docs/HTTP.md) · [Prometheus](docs/PROMETHEUS.md) · [Running Nova](docs/OPERATIONS.md) · [Roadmap](ROADMAP.md) ·
[Contributing](CONTRIBUTING.md)

</div>

---

Nova stores streams of timestamped numbers, such as server metrics, sensor readings, and prices, and
answers questions about them quickly. It takes what made Redis last: one small server, a few clear commands,
predictable speed, and a design that a person can understand. Everything below the commands is built for
time series.

| **9 of 9** | **6 of 9** | **743,000** | **4 of 6** | **3 to 7 bytes** |
| :---: | :---: | :---: | :---: | :---: |
| cases in which Nova writes faster than Redis, if a second may be lost | cases in which it does, if nothing may be lost | points per second in batches on a shared Linux machine, 1.98 times Redis's | queries for which Nova gives more answers a second than Redis | on disk for a point that takes 16 uncompressed |

<div align="center"><sub>Writes and reads: Nova and Redis 8.12.2 on the same cloud machine. Storage: a laptop. <a href="#how-fast-is-it">How, and what it means</a></sub></div>

> [!WARNING]
> Nova is pre-alpha software and has no release yet. File formats and commands will change. Don't use it
> for data that you can't afford to lose.

## Quick start

You need [Rust](https://rustup.rs) 1.90 or newer. Start a server, which keeps its data in `./nova-data`:

```bash
git clone https://github.com/adelekecode/Nova.git
cd Nova
cargo run --release -p nova-server
```

Then open a session from another terminal:

```text
$ cargo run --release -p nova-cli
nova> WRITE cpu{host="web-01",region="lagos"} 1700000000000 42.5
OK
nova> WRITE cpu{host="web-02",region="lagos"} 1700000000000 58.5
OK
nova> QUERY cpu{region="lagos"} 0 1800000000000 AVG BY region
cpu{region="lagos"}
timestamp  value
0          50.5

(1 series, 1 points)
```

Times are in milliseconds since 1970, and `now` works too. That is the average of both hosts over the whole time.
`QUERY` can also filter by regular expression, give one value for each minute, and compute `MIN`, `MAX`, `SUM`, `COUNT`,
and `RATE`. [COMMANDS.md](docs/COMMANDS.md) describes every command, and [OPERATIONS.md](docs/OPERATIONS.md) how to
configure, monitor, and repair a server. [What stays the same](docs/COMPATIBILITY.md) says what you can rely on when
Nova is updated. The [guides](docs/guides/README.md) go through one task each, step by step, such as installing Nova or
making room on a full disk. The [examples](examples/README.md) are complete programs in Python and Rust.

### With Docker

You need Docker with Compose, and no Rust. This builds Nova from your copy of the repository, which takes a
few minutes the first time, and starts it:

```bash
git clone https://github.com/adelekecode/Nova.git
cd Nova
echo "NOVA_PASSWORD=$(openssl rand -hex 32)" > .env
docker compose up --detach --wait
docker compose exec nova nova-cli
```

The file `.env` now holds the password that programs need to connect. `nova-cli` in the container knows it already.

The data is in a volume, so it is still there after `docker compose down` and the next start. Adding `--volumes`
**deletes it**. After updating the code, start Nova with `--build`. To make `INFO` show the commit, build with
`NOVA_COMMIT="$(git rev-parse HEAD)" docker compose build`.

> [!CAUTION]
> Connections to this port aren't encrypted, so others on the network could read the password and the data on their way.
> That is why [`compose.yaml`](compose.yaml) opens the port on `127.0.0.1` only, where just this computer can connect.
> Don't remove that address: Docker opens ports past firewalls such as `ufw`. To reach Nova from other machines,
> [encrypt the connections](docs/OPERATIONS.md#on-a-network-that-you-dont-control).

## What works today

| Area | What you get |
| --- | --- |
| **Writes** | Single points and atomic batches, in any time order. Confirmed writes survive a crash of the server, and with [`durability = "group"`](docs/OPERATIONS.md#durability) a loss of power too |
| **Queries** | Select series by label, then read, aggregate, group, and split them by time, with limits that protect the server |
| **Data expiry** | Limits such as `30d` for the whole database or for some series, with time to undo a mistake |
| **Deleting** | [A point, a time range, or whole series](docs/COMMANDS.md#deleting-points), for good and also on a full disk |
| **Clients** | The usual [Redis clients](docs/REDIS.md), with guides for [Python, TypeScript, Go, and Java](clients/README.md), packages for [Node.js](clients/typescript/package/README.md) and [Python](clients/python/package/README.md), and a [library for Rust](crates/client/README.md) |
| **HTTP** | [Write and query](docs/HTTP.md) with lines or JSON, from anything that can send a web request. Off by default |
| **Prometheus and Grafana** | Keeps what [Prometheus](docs/PROMETHEUS.md) sends for as long as you like, and answers [queries in PromQL](docs/PROMQL.md), with [dashboards for Grafana](deploy/grafana/README.md) |
| **Command line** | [`nova-cli`](docs/COMMANDS.md#command-line-client) completes commands, imports and exports files, and draws charts and live views |
| **Rollups** | [Values per minute or hour](docs/COMMANDS.md#rollups) that Nova keeps up to date by itself, and keeps longer than the points |
| **Storage** | Bounded memory, compressed files on disk that merge in the background, and a tool to repair damaged files |
| **Backups** | [Copies of a database in use](docs/OPERATIONS.md#backups), which are checked before they are restored |
| **Replication** | [Replicas](docs/COMMANDS.md#replication) that follow a primary and answer queries, and [automatic failover](docs/COMMANDS.md#automatic-failover) with three voters. New, and off by default. Failover isn't ready to be relied on yet |
| **Operation** | Health checks, Prometheus metrics, and settings from a file, the environment, or the command line |
| **Safety** | A [password](docs/OPERATIONS.md#passwords), without which Nova only listens on this computer, [users with rights of their own](docs/OPERATIONS.md#users), and [encrypted connections](docs/OPERATIONS.md#encryption). Limits on memory, series, connections, and request size, so that a client can't exhaust the server |

**Which way to connect?**

| You have | Use |
| --- | --- |
| A program in Python, TypeScript, Go, or Java | The [Redis client](clients/README.md) of that language |
| A program in Rust | [`nova-client`](crates/client/README.md) |
| Another language, a shell script, or a small device | [HTTP](docs/HTTP.md), or the [protocol of lines](docs/COMMANDS.md#how-a-connection-works) over TCP |
| Machines and services that Prometheus watches | [Prometheus](docs/PROMETHEUS.md), which sends everything on |
| A question to answer now, or a file to import | [`nova-cli`](docs/COMMANDS.md#command-line-client) |

**Not yet:** data divided among several servers, and a release that can be installed without building it.

## What comes next

**A first release** needs what is still open in the [roadmap](ROADMAP.md), which lists everything, from what is done to
what is planned for a cluster.

## How fast is it?

### Against Redis

Nova and Redis 8.12.2 with its time series, on the same shared cloud machine, with the same load and the same promise
about a loss of power, in three rounds on 17 December 2026. Clients send `TS.ADD`, which both understand, to 100,000
series, and some send several writes before they wait for the answers. The figures are Nova's writes per second as a
share of Redis's:

| Clients | Writes sent together | A second may be lost | Nothing may be lost |
| ---: | ---: | ---: | ---: |
| 1 | 1 | **1.16×** | 0.84× |
| 50 | 1 | **1.33×** | **1.18×** |
| 500 | 1 | **1.31×** | **1.27×** |
| 1 | 16 | **1.26×** | 0.86× |
| 50 | 16 | **1.27×** | **1.91×** |
| 500 | 16 | **1.61×** | **2.27×** |
| 1 | 100 | **1.46×** | 1.00× |
| 50 | 100 | **1.98×** | **2.30×** |
| 500 | 100 | **2.41×** | **2.47×** |

If a second may be lost, Nova writes faster in every case, at up to 743,000 points per second, and up to 2.41 times as
fast as Redis. If nothing may be lost, a single client waits for the disk with every write, and Redis is a little
ahead or level. With more clients, Nova saves the writes that arrive together at once, and is up to 2.47 times as fast.
In batches, Nova also takes less processor time for each point than Redis, and while writing it used 22 to 187 MB of
memory against Redis's 180 to 653 MB.

Both then took the same day of 2,000 series, 8,640,000 points, and answered six queries. Every answer was checked
against the data first. The typical wait is with one client, and the last column is Nova's answers per second as a
share of Redis's, with 50 clients:

| Query | Typical wait, Nova | Typical wait, Redis | Answers per second |
| --- | ---: | ---: | ---: |
| Latest value of one series | 0.04 ms | 0.04 ms | 0.86× |
| Latest value of every series of one region | 0.21 ms | 0.20 ms | **1.99×** |
| One series over the last 10 minutes, every point | 0.05 ms | 0.05 ms | 0.94× |
| One series over all its data, average of each hour | 0.08 ms | 0.10 ms | **2.15×** |
| Every series of one region, average of each hour | 8.8 ms | 13.8 ms | **3.18×** |
| Every series, average of all its data | 3.0 ms | 101 ms | **54.89×** |

Nova answers the queries over many points or many series faster, up to 55 times as many a second for the average of
every series. For the latest value of one series and the last 10 minutes of one series, both answer one client as fast,
and Redis gives 7 to 17% more answers a second to 50 clients. With the day of data, Nova kept 26 MB in memory and 34 MB
on disk, Redis 96 MB and 69 MB.

The machine is shared, so the ratios matter more than the exact figures. Every figure, the setup, and the raw results
are in the [full report](benchmarks/results/2026-12-17-redis-comparison/README.md). The
[comparison with other databases](benchmarks/comparison/README.md) on a dedicated Linux server comes next.

### On a laptop

The rest are results from an Apple M4 with 16 GB of memory, from 13 December, with clients and server on the same
machine. Nova has become faster since, and these will be measured again on a server. Every result can be repeated with
the tools in this repository.

#### Writing

By default, a write is confirmed before it is on disk, as Redis does with its usual settings. If the machine loses
power, the writes of the last second can be lost; if only Nova ends, none are, and Nova starts again by itself either
way:

| 64 clients | `fast` (default) | `group` |
| --- | ---: | ---: |
| One point per request | 167,209 per second | 7,846 per second |
| 37 points per request | 3,296,907 per second | 271,898 per second |
| Typical wait, one point | 0.4 ms | 8 ms |

With `durability = "group"`, a write is confirmed once it is on disk. Writes that arrive together share that work, so
more clients are served without making anyone wait much longer:

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/writes-dark.svg">
  <img src="docs/images/writes-light.svg" alt="With 1, 16, and 64 clients, the mode group confirms 218, 2,016, and 7,846 writes per second with a typical wait of 5, 8, and 8 ms. With a disk sync for every write, it is 204, 216, and 219 writes per second, with a wait of 5, 76, and 292 ms." width="100%">
</picture>

Sending 37 points in each request raises `group` to 270,000 points per second.

#### Reading

From 8 million points in 2,000 series, most of them on disk:

| Query | Points read | Time |
| --- | ---: | ---: |
| Latest value of one series | 1 | 0.06 ms |
| Latest value of 2,000 series | 2,000 | 4.7 ms |
| Average of the last 10 minutes for each region | 120,000 | 7 ms |
| Hourly average of 200 series | 800,000 | 22 ms |
| Hourly average for each region, all data | 8,000,000 | 244 ms |

#### Storing

Compression depends on the data. Steady server metrics take the least space, and prices that jump around the most:

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/storage-dark.svg">
  <img src="docs/images/storage-light.svg" alt="Bytes on disk for each point: 16.0 as plain numbers, 2.9 for server metrics, 4.1 for sensor readings, and 6.8 for trades." width="100%">
</picture>

Full results and conditions: [writing and storing](benchmarks/results/2026-12-13-durability-modes/README.md),
[reading](docs/rfcs/0005-serving-queries.md#measurements). Run your own with
`cargo run --release -p nova-bench`, and please share what you find on other hardware.

## Why another time-series database?

| Nova's direction | What it means |
| --- | --- |
| Redis-inspired execution | A short, serialized command path before introducing concurrency only where measurements justify it |
| Time-series-native storage | Segments, timestamp compression, value compression, retention, and downsampling are foundational concerns |
| Rust from day one | Memory safety, explicit resource ownership, and performance without a garbage collector |
| Memory-first, not memory-only | Recent data remains immediately accessible while historical data moves through durable storage tiers |
| Small core, rich edges | Persistence, compaction, replication, integrations, and query interfaces evolve around a focused engine |

Nova is not a general-purpose database, and it doesn't try to win every benchmark. The goal is steady
throughput, predictable latency, compact files, and quick recovery. [The vision](docs/VISION.md) and
[the use cases](docs/USE_CASES.md) say more.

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

Points are grouped into segments, and compressed on disk with delta-of-delta encoding for timestamps and XOR
encoding for values. The server, its log, local segments, rollups, replication, and the clients and integrations at the
top exist. Tiers and object storage don't yet. [ARCHITECTURE.md](ARCHITECTURE.md) describes the
design in detail.

## Workspace

```text
crates/
├── server          Process lifecycle, networking, and scheduling
├── protocol        Wire command and response parsing
├── engine          Write/read semantics and in-memory state
├── storage         Segment and persistence coordination
├── index           Series identity and label lookup
├── query           Query planning, aggregation, and limits
├── prometheus      Reading what Prometheus sends
├── prometheus-api  Answering requests as Prometheus does, so that Grafana can use Nova
├── promql          Reading, checking, and computing queries in the language of Prometheus
├── metrics         Counters, histograms, and their text format
├── wal             Checksummed append-only log and recovery
├── compression     Timestamp, value, and metadata codecs
├── replication     Messages, terms, votes, and leases of replication and failover
├── types           Shared domain types and validation
├── cli             User and operator command-line client
├── client          Client library for Rust programs
└── bench           Write-load generator and microbenchmarks
```

The crates are separated around architectural boundaries so storage formats, scheduling, and
protocols can evolve without turning Nova into a monolith.

## Join the project

Nova is young, and contributors can still shape its foundations. Crash and corruption tests, realistic
datasets, benchmarks on other hardware, documentation, and careful reviews all help.

- [CONTRIBUTING.md](CONTRIBUTING.md) explains how to build, test, and propose a change, and
  [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md) what a change has to touch, the kinds of tests, and what CI checks.
- Decisions are made in the open. Large ones start as an [RFC](docs/rfcs/README.md), and others are kept as
  [decision records](docs/adr/README.md).
- [The changelog](CHANGELOG.md) lists what changed.
- Report a vulnerability [privately](SECURITY.md), not in an issue.

The project puts correctness before cleverness, measurements before claims about speed, and stable behavior
before broad compatibility.

## License

Nova is open source under the [MIT License](LICENSE).
