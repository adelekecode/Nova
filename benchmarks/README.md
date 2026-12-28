# Nova benchmarks

This directory holds published results. The tools that produce them live in `crates/bench`:

- `cargo run --release -p nova-bench` measures acknowledged write throughput and latency over TCP. By
  default it starts a temporary server on an empty database; `--address` targets a running one, and
  `--json` saves the results. See `--help` for client counts, batch sizes, and durations.
- `cargo bench -p nova-bench` times each stage of a durable write separately.

By default, every client sends its next write as soon as the last one is acknowledged. Other workloads:

- `--dataset` picks the series and values to write, and `--order out-of-order` makes some points late.
- `--rate` and `--burst` send on a schedule. Latency then counts from when a write was due, so a stalled
  server can't hide the writes that had to wait.
- `--readers` adds clients that run `RANGE` during the writes.
- `--disk-readers` adds clients that read older points of data written before, such as by an earlier run with
  `--dataset financial`, a random series at a random time each, so that they come from the disk. `--disk-span-ms` says
  how far that data goes.
- `--flood keep,stop,churn` adds a client that creates new series as fast as it can, 50 in each request, in the middle
  third of the measurement. With `keep` it goes on after it is refused, with `stop` it stops at the first refusal, and
  with `churn` it deletes older series so that only the newest 1,000 stay. The results show the others' writes and
  reads before, during, and after it, when it was first refused, and how much memory the server's process had then,
  at most, and at the end. `--max-memory-mib` gives the temporary server a limit, for example
  `--max-memory-mib 512 --flood none,keep,stop,churn --readers 1`. [`scripts/flood.py`](../scripts/flood.py) runs it
  against the release server, as [the published results](results/2026-12-29-label-flood/README.md) do.
- `--durability` and `--max-unsynced-ms` set when the temporary server acknowledges writes.
- `--longest-waits` saves the longest wait of every second, to find out what the server did then.
- `--shards` divides the clients among several databases, to compare with a single writer.
- `--pipeline 10` keeps 10 requests of each client in flight. It sends them together, and the next ones once all are
  answered.
- `--command` sends other requests than `WRITE`: `ts-add` writes one point with `TS.ADD`, as clients of Redis do,
  `latest` reads the newest point of a series with `QUERY ... LAST 1`, `range` reads 10,000 points at once with
  `RANGE`, `ts-range` reads them with `TS.RANGE`, `ts-mrange` reads 1,000 points of each of 10 series with
  `TS.MRANGE ... FILTER`, and `ping` sends `PING`, which shows what a request costs without any data. `connect` opens a new connection
  for each request, logs in, and sends `PING`, which shows what a handshake costs. Their batch size is 1.
- `--tls-ca cert.pem` encrypts the connections to `--address`, which then is the server's
  [`tls_listen`](../docs/OPERATIONS.md#encryption). `--no-resumption` begins each one with the whole handshake.

**What encryption costs** shows when the same measurement runs against `listen` and against `tls_listen` of one server:

```bash
cargo run --release -p nova-bench -- --address 127.0.0.1:7422 --command write --pipeline 100
cargo run --release -p nova-bench -- --address 127.0.0.1:7425 --tls-ca cert.pem --command write --pipeline 100
cargo run --release -p nova-bench -- --address 127.0.0.1:7425 --tls-ca cert.pem --command connect
cargo run --release -p nova-bench -- --address 127.0.0.1:7425 --tls-ca cert.pem --command connect --no-resumption
cargo run --release -p nova-bench -- --address 127.0.0.1:7425 --tls-ca cert.pem --command range
```

These are many small writes over one connection, new connections each second with and without resuming a session, and
large reads.

Results include memory, processor time, database size, and restart time when `nova-bench` starts the
server itself. Processor time is also shown for each request, for the server and for `nova-bench`. `nova-bench compare before.json after.json --threshold 10` fails if any figure got worse
by more than 10%.

**Latency includes the [Rust client](../crates/client/README.md),** which checks the answers and reads the numbers in
them. With `--pipeline` or `--command`, `nova-bench` writes the requests itself and only checks how each answer starts,
which costs less. `--rate` and `--readers` need the client. Nothing is repeated, and a lost connection ends the measurement. The results below are older, and come from
simpler code that did less. Where the disk isn't involved, they look about 2 µs faster for each write, and 5 µs for
each read of 100 points. With the default durability, writes show no difference. So measure both versions of Nova
with the same version of `nova-bench`, as `--address` allows.

## Comparing with other databases

[Everything for a comparison](comparison/README.md) with Redis, InfluxDB, TimescaleDB, QuestDB, VictoriaMetrics,
ClickHouse, and Prometheus is prepared. It needs a dedicated Linux server and hasn't run there yet. Two parts have run on
shared machines: Nova and Redis, writes and reads, [on a cloud machine](results/2026-12-17-redis-comparison/README.md)
and [earlier on GitHub](results/2026-12-16-redis-comparison/README.md), and
[Nova, VictoriaMetrics, QuestDB and TimescaleDB](results/2026-12-16-four-databases/README.md) on a cloud machine, and
[the same again after faster writes](results/2026-12-16-faster-writes/README.md) and
[after reading lines from their end](results/2026-12-17-reading-lines/README.md), with
[`comparison/http_compare.py`](comparison/http_compare.py) and [`comparison/tsload`](comparison/tsload). The website shows
the last of each at `/benchmarks`, from its `summary.json`.

## Measurements that decide

[`decisions/run.py`](decisions/README.md) makes every measurement that a change waits for before it ships, on the Linux
server, with one command. It builds each version from its commit, takes turns between them, and writes one table with
each threshold next to its result.

## Results

- [2026-12-29: a flood of new series](results/2026-12-29-label-flood/README.md), on Linux: the limits hold, at most
  0.71 times the memory limit; other clients notice it, and much more when the flood also deletes.

**The results below come from a laptop with macOS.** They show what a change did there. What a server does can be very
different, and [some conclusions](comparison/README.md#what-has-to-be-measured-again) have to be checked again.

- [2026-12-14: first profiles](results/2026-12-14-profiling/README.md)
- [2026-12-13: durability modes and sharded writers](results/2026-12-13-durability-modes/README.md)
- [2026-12-12: group commit](results/2026-12-12-group-commit/README.md)
- [2026-12-12: write baseline](results/2026-12-12-write-baseline/README.md)

## Publishing results

Every published result must record:

- Nova commit and build profile
- Hardware, operating system, filesystem, and storage device
- Dataset shape, cardinality, ordering, and compression characteristics
- Durability settings and synchronization policy
- Client concurrency, batch size, and request protocol
- Throughput plus p50, p95, p99, and p999 latency
- CPU, memory, disk use, database size, and recovery time
- Competitor version and equivalent configuration for comparisons

Benchmark work begins before storage optimization so changes can be evaluated against a stable
baseline.

