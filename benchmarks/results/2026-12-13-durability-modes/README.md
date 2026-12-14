# Durability modes and sharded writers, 2026-12-13

What each [durability mode](../../../docs/rfcs/0007-durability-modes.md) costs, whether several logs would be
faster than one, and how much space points take on disk.

- **`group`, the default, grows with the number of clients.** 64 clients store 36 times as many single points
  per second as with a sync for each write, and wait 8 ms instead of 292 ms.
- **`unsafe` stores single points 21 to 160 times as fast as `group`,** because clients don't wait for the disk.
- **Syncing twice a second in `unsafe` costs nothing that can be measured** here, compared with hardly ever.
- **Sharding makes safe writes slower.** With four logs, 64 clients store less than a third as much, because the
  syncs of the logs compete for the disk.

## Modes

Median of three runs, with the range in parentheses. Every client sends its next request once the last is
confirmed, so these are saturation figures.

| Mode | Points per request | Clients | Requests/s | Points/s | p50 ms | p95 ms | p99 ms | p999 ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `always` | 1 | 1 | 204 (199–212) | 204 | 5.0 | 5.5 | 7.1 | 9.2 |
| `always` | 1 | 16 | 216 (184–216) | 216 | 76.0 | 85.5 | 112 | 115 |
| `always` | 1 | 64 | 219 (211–233) | 219 | 292 | 326 | 331 | 334 |
| `always` | 37 | 1 | 227 (185–238) | 8,414 | 4.1 | 5.1 | 6.3 | 8.9 |
| `always` | 37 | 16 | 236 (220–239) | 8,747 | 67.0 | 79.7 | 87.2 | 91.8 |
| `always` | 37 | 64 | 232 (223–239) | 8,569 | 277 | 297 | 307 | 316 |
| `group` | 1 | 1 | 218 (215–222) | 218 | 4.9 | 5.1 | 6.9 | 8.0 |
| `group` | 1 | 16 | 2,016 (1,958–2,041) | 2,016 | 8.0 | 10.0 | 12.0 | 17.0 |
| `group` | 1 | 64 | 7,846 (7,601–8,154) | 7,846 | 8.0 | 10.5 | 13.0 | 17.0 |
| `group` | 37 | 1 | 234 (228–237) | 8,651 | 4.0 | 5.1 | 6.9 | 7.2 |
| `group` | 37 | 16 | 1,985 (1,904–2,011) | 73,430 | 8.0 | 9.9 | 11.1 | 13.9 |
| `group` | 37 | 64 | 7,349 (7,324–7,412) | 271,898 | 8.8 | 10.0 | 15.0 | 21.0 |
| `unsafe` | 1 | 1 | 34,421 (34,172–36,578) | 34,421 | 0.03 | 0.04 | 0.07 | 0.12 |
| `unsafe` | 1 | 16 | 153,006 (132,930–161,497) | 153,006 | 0.10 | 0.16 | 0.19 | 0.28 |
| `unsafe` | 1 | 64 | 167,209 (153,143–183,662) | 167,209 | 0.37 | 0.53 | 0.63 | 3.5 |
| `unsafe` | 37 | 1 | 21,496 (9,738–25,921) | 795,337 | 0.04 | 0.07 | 0.12 | 0.27 |
| `unsafe` | 37 | 16 | 66,727 (61,728–78,431) | 2,468,892 | 0.19 | 0.34 | 0.67 | 5.2 |
| `unsafe` | 37 | 64 | 89,106 (86,861–89,648) | 3,296,907 | 0.57 | 1.0 | 4.7 | 13.1 |

## Sharded writers

64 clients, divided among independent databases in one server process, each with its own log and writer.

| Mode | Logs | Points per request | Requests/s | Points/s | p50 ms | p95 ms | p99 ms | p999 ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `group` | 1 | 1 | 7,846 (7,601–8,154) | 7,846 | 8.0 | 10.5 | 13.0 | 17.0 |
| `group` | 2 | 1 | 3,906 (3,681–3,988) | 3,906 | 16.6 | 20.2 | 22.0 | 23.4 |
| `group` | 4 | 1 | 2,359 (2,138–2,372) | 2,359 | 27.0 | 36.9 | 45.0 | 53.0 |
| `group` | 1 | 37 | 7,349 (7,324–7,412) | 271,898 | 8.8 | 10.0 | 15.0 | 21.0 |
| `group` | 2 | 37 | 3,777 (3,648–3,808) | 139,764 | 16.8 | 21.1 | 23.9 | 30.0 |
| `group` | 4 | 37 | 2,090 (2,037–2,275) | 77,330 | 29.5 | 40.0 | 55.3 | 80.7 |
| `unsafe` | 1 | 1 | 167,209 (153,143–183,662) | 167,209 | 0.37 | 0.53 | 0.63 | 3.5 |
| `unsafe` | 2 | 1 | 167,587 (166,513–177,592) | 167,587 | 0.37 | 0.55 | 0.66 | 4.1 |
| `unsafe` | 4 | 1 | 137,840 (114,466–179,216) | 137,840 | 0.42 | 0.71 | 1.2 | 4.8 |
| `unsafe` | 1 | 37 | 89,106 (86,861–89,648) | 3,296,907 | 0.57 | 1.0 | 4.7 | 13.1 |
| `unsafe` | 2 | 37 | 104,744 (99,839–106,880) | 3,875,535 | 0.48 | 0.93 | 4.5 | 16.0 |
| `unsafe` | 4 | 37 | 68,430 (51,810–77,086) | 2,531,910 | 0.66 | 2.2 | 5.7 | 16.5 |
| `unsafe`, rarely synced | 1 | 1 | 135,476 (129,738–135,622) | 135,476 | 0.44 | 0.69 | 1.0 | 4.6 |
| `unsafe`, rarely synced | 1 | 37 | 88,983 (80,836–90,438) | 3,292,386 | 0.57 | 1.1 | 4.7 | 13.9 |

The runs with `unsafe` vary too much to say whether two logs help. Four don't.

The last two rows sync every five minutes instead of twice a second. The difference for single points is in the
wrong direction, so it is noise.

## Space on disk

Two clients wrote a [realistic dataset](../../../crates/bench/src/dataset.rs) in batches of 20 for 30 seconds.
Sizes were read once Nova had stopped writing and merging files. They include names, labels, and indexes. Points
that were still in memory are not counted.

| Dataset | Series | Points on disk | Files | Size | Bytes per point |
| --- | ---: | ---: | ---: | ---: | ---: |
| `infrastructure`: gauges, counters, and errors every 10 s | 160 | 18 million | 4 | 52.0 MB | 2.9 |
| `iot`: slowly drifting sensors at irregular times | 2,000 | 17 million | 3 | 69.4 MB | 4.1 |
| `financial`: prices at irregular times | 100 | 15 million | 8 | 101.6 MB | 6.8 |

A timestamp and a value take 16 bytes without compression. The data is generated, and real data can compress
better or worse.

## Conditions

- **Nova:** commit `5c0fa0d` with the changes that add durability modes, which were committed with these results.
  Release build, Rust 1.90.0
- **Hardware:** Apple M4 (10 cores), 16 GB RAM, internal SSD at 96% capacity, on AC power
- **System:** macOS 26.5.2, APFS, in normal desktop use (load average 2.7 before the runs)
- **Dataset:** for the modes and shards, one metric per client with a 9-character name, ascending timestamps,
  a constant value, and an empty database for each scenario. Constant values are the best case for `unsafe` with
  batches, where moving points to disk is part of the work
- **Protocol:** line protocol over loopback TCP, with client and server in separate processes on one machine
- **Duration:** 5 seconds per scenario after a 1-second warm-up, in three rounds that alternate between modes
- **Resources:** in the JSON files. With `unsafe` and batches from 64 clients, the server stored about 16 million
  points, used at most 46 MB of memory, and opened the database again in 46 to 184 ms

Each scenario with `always`, or with one client and `group`, has about 1,100 requests, so its p999 rests on one or
two samples. On macOS, a sync reaches the drive's permanent storage (`F_FULLFSYNC`) and takes about 5 ms. Other
drives and systems differ a lot.

## Reproduce

```bash
cargo run --release -p nova-bench -- --durability group --clients 1,16,64 --batch-sizes 1,37 --seconds 5
cargo run --release -p nova-bench -- --durability unsafe --shards 4 --clients 64 --batch-sizes 1,37 --seconds 5
```

For the space on disk, start a server with `--durability unsafe --status-listen 127.0.0.1:7423`, and run
`nova-bench --address 127.0.0.1:7422 --dataset iot --clients 2 --batch-sizes 20 --seconds 30 --warmup-seconds 0`.
With the default settings, each segment that is written from memory has one million points, up to the batch that
completes it. `nova_checkpoint_duration_seconds_count` in `/metrics` is their number, and `nova_segment_file_bytes`
the size of all files.
