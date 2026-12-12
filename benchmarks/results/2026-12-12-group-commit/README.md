# Group commit, 2026-12-12

How much write throughput improves when concurrent writes share each disk sync.

**With 64 clients, durable writes rose from 213 to 7,206 per second (34 times), and the median wait
fell from 310 ms to 8.8 ms.** A single client is unchanged, because it has nobody to share a sync
with. Every write is still synchronized before it is acknowledged.

![Writes confirmed per second and median wait, before and after group commit](group-commit.png)

## Results

Median of three runs, with the range across runs in parentheses. Every client keeps one request in
flight, so these are saturation figures.

| Points per request | Clients | Requests/s before | Requests/s after | Points/s after | p50 ms before | p50 ms after | p99 ms after | p999 ms after |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 1 | 210 | 209 (207–215) | 209 | 4.9 | 4.9 | 5.9 | 7.2 |
| 1 | 4 | 212 | 439 (435–448) | 439 | 19.1 | 9.0 | 12.1 | 19.9 |
| 1 | 16 | 211 | 1,796 (1,764–1,798) | 1,796 | 78.9 | 8.9 | 11.6 | 17.2 |
| 1 | 64 | 213 | 7,206 (7,034–7,211) | 7,206 | 310.0 | 8.8 | 12.1 | 18.0 |
| 10 | 1 | 232 | 222 (204–225) | 2,220 | 4.1 | 4.2 | 6.4 | 8.3 |
| 10 | 4 | 234 | 444 (268–454) | 4,440 | 17.0 | 8.9 | 13.3 | 22.6 |
| 10 | 16 | 225 | 1,726 (1,030–1,733) | 17,261 | 70.0 | 9.1 | 13.3 | 15.1 |
| 10 | 64 | – | 6,605 (5,062–6,714) | 66,048 | – | 9.7 | 12.1 | 15.5 |
| 37 | 1 | 232 | 224 (196–228) | 8,292 | 4.1 | 4.1 | 6.1 | 8.7 |
| 37 | 4 | 225 | 444 (350–450) | 16,443 | 17.0 | 9.0 | 11.9 | 15.7 |
| 37 | 16 | 226 | 1,630 (1,180–1,674) | 60,325 | 70.6 | 9.9 | 12.1 | 15.3 |
| 37 | 64 | 230 | 5,961 (5,724–6,024) | 220,553 | 278.0 | 10.8 | 13.5 | 24.0 |

## Reading the results

- **Writes usually wait for two syncs.** The median is about 9 ms, or two 5 ms syncs, as soon as more
  than one client is writing. The likely cause is that the first client to send again starts the
  next sync almost alone, and the rest have to join the one after. Throughput is therefore about
  half of what one sync per round of clients would give.
- **The third run was slower with 10 and 37 points per request.** Even a single client slowed down,
  which points to other activity on the machine. The ranges include it.

## Conditions

The same machine, system, and dataset as the
[write baseline](../2026-12-12-write-baseline/README.md#conditions).

- **Before:** commit `132efcf`. The rows for 16 and 64 clients with 1 and 37 points were measured
  alternately with the new build. The others come from the write baseline, measured about 10 minutes
  earlier.
- **After:** commit `6596e4a`
- **Resources:** about 11 seconds of user and 23 seconds of system CPU time, and 97 MB of peak
  memory, over each 132-second run, including the load generator

Database size, recovery time, and read latency during writes were not measured.

## Reproduce

```bash
cargo run --release -p nova-bench -- --clients 1,4,16,64 --json results.json
```
