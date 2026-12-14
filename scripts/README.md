# Nova development scripts

Small helpers for development. They fail clearly, document what they need, and change nothing outside
`target/` unless this page says so. Building and testing only need standard Cargo commands.

## Charts in the README

`python3 scripts/readme_charts.py` draws `docs/images/writes-*.svg` and `storage-*.svg` again from the published
results that it names. It only needs Python.

## Profiling

Both scripts build Nova with debugging symbols in `target/profiling`, put it under load with
`nova-bench`, and save their output in `target/profiles`. Options are passed on to `nova-bench`.
Without any, they run 16 clients writing 10 points per request for 10 seconds.

| Script | Shows | Needs |
| --- | --- | --- |
| `flamegraph.sh` | Where processor time goes, as a flame graph | [samply](https://github.com/mstange/samply) |
| `allocations.sh` | Which code allocated the server's memory | macOS: nothing else. Linux: [heaptrack](https://github.com/KDE/heaptrack) |

```bash
scripts/flamegraph.sh --clients 64 --batch-sizes 1 --seconds 10
scripts/allocations.sh --dataset many-series --clients 4 --batch-sizes 20 --seconds 30
```

Most of a durable write is spent waiting for the disk, which a processor profile doesn't show.
Recording allocations slows the server down a lot, so ignore the throughput that `nova-bench` prints
during it.

On Linux, recording processor time needs `kernel.perf_event_paranoid` to be 1 or less. The script checks
this and explains how to change it, but doesn't change it.
