# A flood of new series, 2026-12-29

What a client that creates new series as fast as it can does to the server's memory and to other clients, on Linux.

**The limits hold.** In every round, each kind of flood was refused with `SERIES_MEMORY_LIMIT` once the server had
409,600 of its series, after 4.5 seconds, or 13.3 when it also deleted. The server's resident memory stayed at 317 to
363 MiB, at most 0.71 times the limit of 512 MiB, and every other client went on writing and reading throughout.

**Other clients notice it.** While the flood ran, the others' writes per second fell by 37% when it went on after
being refused (`keep`), and by 18% when it stopped at the first refusal (`stop`); the 99th percentile of their writes
went from 0.28 to 0.54 and 0.51 ms. Part of that is the machine: the flooding client, `nova-bench` with its other
clients, and Nova share four cores, and `nova-bench` alone used more than one of them. The clients wait for each answer
before they send the next request, so a slower server shows as fewer requests per second. In each kind of flood, a few
requests waited about 125 ms once, against at most 8 ms without a flood; what they waited for isn't known yet.

**Deleting while flooding costs much more.** With `churn`, which deletes the series of an older request after each new
one with `DELETE MATCHING ... ALL`, the others' writes per second fell by 65% and their 99th percentile rose to 4 ms,
and afterwards they stayed 21% slower for the rest of the run. `DELETE` needs the right `admin`, so a client that may
only write can't do this. Each deletion makes a segment of its own, and about 9 of 10 deletions were refused. The run
didn't record why; the list of deletions has room for 10,000, so most likely because 8 such segments were still
waiting for the disk. A deleted series also counts against the limit until its points have left the files, see
[deleting](../../../docs/guides/deleting.md), so `churn` reached the limit too. Deletions are being worked on.

## How it was measured

- Nova 54ecc320 (`overnight-batch-15`), release build, which uses jemalloc on Linux. `durability fast`, the default.
- GitHub's hosted `ubuntu-24.04` runner, shared with others: AMD EPYC 7763, 4 processors, 16 GB of memory, Linux
  7.0.0-1020-azure. The data went to the runner's temporary directory; its file system and disk weren't recorded.
- [`scripts/flood.py`](../../../scripts/flood.py) in the workflow `capacity.yml` with `measure: flood`, run
  52402439654. For each way of flooding, it starts `nova-server` on an empty database with `max_memory_bytes` 512 MiB,
  and runs `nova-bench --address ... --clients 4 --batch-sizes 10 --readers 1 --flood <way> --seconds 45`: 4 clients
  write batches of 10 points of the dataset `constant` with `BATCH`, one client asks `RANGE`, and a further client
  creates 50 new series in each request in the middle 15 seconds. Three rounds of the four ways, a fresh server for
  each. The tables give the median of the three rounds, with the lowest and highest in brackets.
- Memory is sampled every quarter of a second, from `/proc` and from `/metrics`.
- Not measured: the server's processor time, disk use, size of the database, and recovery.

## Results

### The flood

| | `keep` | `stop` | `churn` |
| --- | --- | --- | --- |
| Series created | 409,600 | 409,600 | 409,600 (409,600–409,650) |
| First refusal, `SERIES_MEMORY_LIMIT` | 4.61 s (4.55–4.62) | 4.53 s (4.52–4.53) | 13.32 s (13.15–13.67) |
| Requests refused | 23,619 (23,409–23,698) | 1 | 1,762 (1,369–1,917) |
| Deletions asked, refused | – | – | 9,934 (9,542–10,089), 8,934 (8,542–9,089) refused |
| Highest resident memory | 363 MiB (354–363) | 353 MiB (346–356) | 317 MiB (316–318) |
| Highest that jemalloc held | 336 MiB (332–355) | 331 MiB (325–331) | 319 MiB (318–322) |
| Highest `nova_memory_bytes` | 349 MiB (339–351) | 351 MiB (351–352) | 309 MiB (309–316) |
| Series at the end | 409,604 | 409,604 | 403,254 (403,204–403,304) |

Without a flood, the server's resident memory was at most 41 MiB.

### Other clients' writes

| Way | Third | Requests per second | p50 ms | p95 ms | p99 ms | p99.9 ms | Longest ms |
| --- | --- | --- | --- | --- | --- | --- | --- |
| none | whole run | 30,139 (30,074–30,176) | 0.12 | 0.23 (0.22–0.23) | 0.29 (0.29–0.29) | 0.57 (0.57–0.58) | 8.3 (7.9–11.2) |
| keep | before | 30,296 (30,260–30,510) | 0.12 (0.12–0.12) | 0.22 (0.22–0.22) | 0.28 (0.28–0.28) | 0.55 (0.54–0.56) | 3.5 (3.2–7.7) |
| keep | during | 18,935 (18,926–18,997) | 0.17 (0.17–0.17) | 0.42 (0.42–0.42) | 0.54 (0.54–0.54) | 0.96 (0.96–0.96) | 127.2 (124.2–128.9) |
| keep | after | 30,263 (30,208–30,575) | 0.12 (0.12–0.12) | 0.23 (0.22–0.23) | 0.29 (0.29–0.29) | 0.56 (0.56–0.57) | 7.2 (1.8–7.5) |
| stop | before | 30,350 (30,348–30,355) | 0.12 | 0.22 (0.22–0.22) | 0.28 (0.28–0.28) | 0.56 (0.55–0.57) | 6.9 (6.2–8.1) |
| stop | during | 24,820 (24,787–24,932) | 0.12 (0.12–0.13) | 0.38 (0.37–0.38) | 0.51 (0.50–0.51) | 0.91 (0.90–0.93) | 125.5 (124.0–126.8) |
| stop | after | 30,231 (30,185–30,301) | 0.12 (0.12–0.12) | 0.23 | 0.29 (0.29–0.29) | 0.58 (0.56–0.59) | 7.8 (7.3–8.0) |
| churn | before | 30,463 (30,145–30,466) | 0.12 (0.12–0.12) | 0.22 (0.22–0.22) | 0.28 (0.28–0.28) | 0.53 (0.51–0.54) | 7.8 (5.2–8.2) |
| churn | during | 10,680 (10,334–10,804) | 0.22 (0.22–0.23) | 0.73 (0.72–0.74) | 3.97 (3.91–4.06) | 5.00 (4.91–5.03) | 123.5 (121.3–126.0) |
| churn | after | 23,924 (23,353–24,321) | 0.13 (0.13–0.13) | 0.40 (0.39–0.40) | 0.54 (0.53–0.54) | 1.09 (1.05–1.09) | 107.1 (92.3–109.6) |

### Other clients' reads

| Way | Third | Requests per second | p50 ms | p95 ms | p99 ms | p99.9 ms | Longest ms |
| --- | --- | --- | --- | --- | --- | --- | --- |
| none | whole run | 5,281 (5,278–5,286) | 0.18 | 0.29 (0.29–0.29) | 0.39 (0.39–0.40) | 1.07 (1.04–1.10) | 4.0 (3.3–4.1) |
| keep | before | 5,337 (5,310–5,379) | 0.17 (0.17–0.18) | 0.28 (0.28–0.29) | 0.39 (0.38–0.39) | 0.99 (0.95–1.07) | 3.5 (3.1–3.9) |
| keep | during | 3,701 (3,700–3,734) | 0.24 (0.23–0.24) | 0.47 (0.47–0.47) | 0.65 (0.65–0.65) | 1.22 (1.21–1.35) | 127.3 (124.2–128.7) |
| keep | after | 5,100 (5,070–5,170) | 0.18 (0.18–0.18) | 0.30 (0.29–0.30) | 0.43 (0.42–0.44) | 1.06 (1.05–1.12) | 3.0 (2.9–3.3) |
| stop | before | 5,364 (5,340–5,369) | 0.17 (0.17–0.17) | 0.28 (0.28–0.28) | 0.38 (0.38–0.39) | 0.99 (0.97–1.00) | 3.2 (3.1–4.0) |
| stop | during | 4,383 (4,381–4,391) | 0.19 | 0.43 (0.43–0.44) | 0.65 (0.65–0.66) | 1.55 (1.49–1.56) | 125.7 (124.1–126.7) |
| stop | after | 5,097 (5,097–5,117) | 0.18 (0.18–0.18) | 0.30 (0.30–0.30) | 0.43 (0.43–0.44) | 1.12 (1.11–1.14) | 3.6 (3.2–4.0) |
| churn | before | 5,362 (5,311–5,376) | 0.17 (0.17–0.18) | 0.28 (0.28–0.28) | 0.38 (0.38–0.39) | 1.03 (1.00–1.03) | 3.5 (3.3–7.5) |
| churn | during | 2,245 (2,242–2,273) | 0.40 (0.40–0.41) | 0.81 (0.80–0.81) | 1.08 (1.04–1.08) | 2.08 (1.93–2.28) | 124.4 (121.9–126.9) |
| churn | after | 1,906 (1,885–1,944) | 0.47 (0.47–0.48) | 0.73 (0.72–0.76) | 1.30 (1.28–1.33) | 3.16 (3.13–3.24) | 108.3 (92.4–110.7) |
