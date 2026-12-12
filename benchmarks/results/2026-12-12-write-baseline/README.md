# Write baseline, 2026-12-12

How fast Nova acknowledges durable writes when every request is synchronized on its own.

**One disk sync takes about 5 ms whether it covers 1 record or 10,000, and it accounts for almost
all of the time a write takes.** Requests are synchronized one after another, so adding clients adds
waiting time and no throughput.

## End-to-end results

Median of three runs, with the range across runs in parentheses. Every client keeps one request in
flight, so these are saturation figures.

| Points per request | Clients | Requests/s | Points/s | p50 ms | p95 ms | p99 ms | p999 ms |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 1 | 210 (207–215) | 210 | 4.9 | 5.1 | 6.9 | 10.0 |
| 1 | 4 | 212 (202–223) | 212 | 19.1 | 20.6 | 24.1 | 30.0 |
| 1 | 16 | 221 (213–229) | 221 | 73.9 | 80.0 | 82.8 | 85.1 |
| 10 | 1 | 232 (218–234) | 2,324 | 4.1 | 5.1 | 5.7 | 9.4 |
| 10 | 4 | 234 (219–238) | 2,340 | 17.0 | 20.0 | 21.9 | 25.0 |
| 10 | 16 | 225 (224–236) | 2,252 | 70.0 | 79.9 | 83.4 | 88.7 |
| 37 | 1 | 232 (223–232) | 8,573 | 4.1 | 5.1 | 5.9 | 10.0 |
| 37 | 4 | 225 (225–234) | 8,340 | 17.0 | 20.2 | 22.2 | 25.9 |
| 37 | 16 | 225 (221–237) | 8,325 | 71.0 | 78.0 | 84.5 | 93.8 |

Each scenario has only about 2,200 requests, so p999 rests on two or three samples.

## Where the time goes

| Stage | Time |
| --- | ---: |
| Parse a one-point `WRITE` | 82 ns |
| Parse a 37-point `BATCH` | 1.9 µs |
| Checksum 1,024 bytes | 77 ns |
| Insert one point in memory | 43 ns |
| Append a 39-byte record without syncing | 1.0 µs |
| Append and sync 1 record | 4.87 ms |
| Append and sync 100 records | 5.00 ms |
| Append and sync 10,000 records | 4.85 ms |
| Complete one-point engine write | 4.98 ms |

On macOS, Rust's `sync_data` uses `F_FULLFSYNC`, which makes the drive write its cache to permanent
storage. A plain `fsync` of the same append took 0.016 ms here, because on macOS it stops at the
drive's cache. Sync cost varies widely between drives and operating systems, so these figures don't
carry over to other machines.

## Conditions

- **Nova:** storage and server code from commit `132efcf`, release build, Rust 1.90.0
- **Hardware:** Apple M4 (10 cores), 16 GB RAM, internal SSD at 93% capacity, on AC power
- **System:** macOS 26.5.2, APFS, in normal desktop use (load average about 2.5)
- **Dataset:** one metric per client with a 9-character name, ascending timestamps, constant value,
  empty database at the start of each scenario
- **Durability:** synchronized before every acknowledgment
- **Protocol:** line protocol over loopback TCP, with client and server in one process on separate
  runtimes
- **Duration:** 10 seconds per scenario after a 1-second warm-up
- **Resources:** about 1 second of user and 4 seconds of system CPU time, and 8 MB of peak memory,
  over each 99-second run, including the load generator

Database size and recovery time were not measured.

## Reproduce

```bash
cargo run --release -p nova-bench -- --json results.json
cargo bench -p nova-bench
```
