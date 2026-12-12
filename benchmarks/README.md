# Nova benchmarks

This directory holds published results. The tools that produce them live in `crates/bench`:

- `cargo run --release -p nova-bench` measures acknowledged write throughput and latency over TCP. By
  default it starts a temporary server on an empty database; `--address` targets a running one, and
  `--json` saves the results. See `--help` for client counts, batch sizes, and durations.
- `cargo bench -p nova-bench` times each stage of a durable write separately.

Dataset fixtures, read workloads, and comparison harnesses are still to come.

## Results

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

