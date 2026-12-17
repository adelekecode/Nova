
### pipeline: 1 clients, 1 commands in a pipeline. Confirmed after it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, after | nothing | 5,178 (4,623–6,094) | 112.25 | 0.183 | 0.351 |  |  | 13 | 2 | 0.17 | 0.17 |

### pipeline: 1 clients, 1 commands in a pipeline. Confirmed before it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 23,077 (20,175–23,730) | 23.94 | 0.039 | 0.071 |  |  | 27 | 4 | 0.23 | 0.23 |

### pipeline: 50 clients, 1 commands in a pipeline. Confirmed after it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, after | nothing | 67,689 (53,809–80,812) | 18.75 | 0.679 | 1.415 |  |  | 62 | 33 | 0.75 | 0.82 |

### pipeline: 50 clients, 1 commands in a pipeline. Confirmed before it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 103,505 (87,877–109,240) | 15.64 | 0.431 | 1.039 |  |  | 62 | 32 | 0.94 | 0.72 |

### pipeline: 500 clients, 1 commands in a pipeline. Confirmed after it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, after | nothing | 101,714 (98,497–112,861) | 13.90 | 4.135 | 9.711 |  |  | 82 | 8 | 0.22 | 0.26 |

### pipeline: 500 clients, 1 commands in a pipeline. Confirmed before it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 132,142 (73,786–144,308) | 12.07 | 3.063 | 12.599 |  |  | 83 | 8 | 0.27 | 0.27 |

### pipeline: 1 clients, 16 commands in a pipeline. Confirmed after it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, after | nothing | 62,627 (56,001–65,941) | 10.34 | 0.239 | 0.439 |  |  | 54 | 21 | 0.68 | 0.65 |

### pipeline: 1 clients, 16 commands in a pipeline. Confirmed before it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 216,643 (201,938–217,804) | 3.65 | 0.071 | 0.111 |  |  | 62 | 33 | 0.83 | 0.84 |

### pipeline: 50 clients, 16 commands in a pipeline. Confirmed after it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, after | nothing | 298,242 (270,654–367,124) | 4.99 | 2.543 | 5.607 |  |  | 84 | 44 | 1.16 | 1.24 |

### pipeline: 50 clients, 16 commands in a pipeline. Confirmed before it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 270,145 (269,910–297,060) | 4.58 | 2.703 | 5.575 |  |  | 70 | 43 | 1.25 | 1.00 |

### pipeline: 500 clients, 16 commands in a pipeline. Confirmed after it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, after | nothing | 243,445 (222,117–280,190) | 5.32 | 24.863 | 45.631 |  |  | 76 | 37 | 0.98 | 1.04 |

### pipeline: 500 clients, 16 commands in a pipeline. Confirmed before it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 243,704 (243,563–324,770) | 5.03 | 25.103 | 42.783 |  |  | 76 | 37 | 0.77 | 0.92 |

### pipeline: 1 clients, 100 commands in a pipeline. Confirmed after it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, after | nothing | 160,938 (146,229–169,126) | 4.96 | 0.567 | 1.151 |  |  | 84 | 30 | 0.56 | 0.61 |

### pipeline: 1 clients, 100 commands in a pipeline. Confirmed before it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 279,709 (269,121–301,876) | 3.39 | 0.303 | 1.415 |  |  | 114 | 53 | 0.89 | 1.17 |

### pipeline: 50 clients, 100 commands in a pipeline. Confirmed after it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, after | nothing | 397,320 (287,704–409,206) | 3.88 | 11.231 | 45.439 |  |  | 115 | 67 | 1.20 | 1.01 |

### pipeline: 50 clients, 100 commands in a pipeline. Confirmed before it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 351,604 (279,258–361,882) | 4.34 | 12.359 | 43.295 |  |  | 119 | 64 | 0.36 | 0.41 |

### pipeline: 500 clients, 100 commands in a pipeline. Confirmed after it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, after | nothing | 274,629 (256,911–380,318) | 4.66 | 145.023 | 247.167 |  |  | 102 | 46 | 1.07 | 1.04 |

### pipeline: 500 clients, 100 commands in a pipeline. Confirmed before it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 274,811 (257,163–346,557) | 4.90 | 156.543 | 231.807 |  |  | 101 | 46 | 1.11 | 1.21 |

## queries

2,000 series, each with a point every 20 s for 24 hours: 8,640,000 points, the same in every database, loaded with TS.MADD. The answers are compared with what the data gives, computed by the script, to 1e-9 of each value.

| Database | Points/s while loading | Settled after s | Memory MiB | Disk MiB | Its own metrics |
| --- | ---: | ---: | ---: | ---: | --- |
| nova, before, run 1 | 1,299,230 | 3.0 | 97 | 32 | nova_segments_waiting 0, nova_segments 1, nova_points 8,640,000, nova_memory_bytes 20,531,984, nova_segment_file_bytes 10,269,950 |
| nova, before, run 2 | 1,370,948 | 3.0 | 70 | 32 | nova_segments_waiting 0, nova_segments 1, nova_points 8,640,000, nova_memory_bytes 20,531,984, nova_segment_file_bytes 10,269,950 |
| nova, before, run 3 | 1,417,653 | 4.0 | 99 | 32 | nova_segments_waiting 0, nova_segments 1, nova_points 8,640,000, nova_memory_bytes 20,531,984, nova_segment_file_bytes 10,269,950 |

### get: Latest value of one series. Confirmed before it is on the disk

`TS.GET bench:__rand_int__`, with 2000 values in place of __rand_int__.

| Database | A loss of power takes | p50 ms, 1 client | p99 ms, 1 client | Queries/s, 50 clients (range) | CPU µs per query, 1 / 50 clients | Queries timed, 1 / 50 clients |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 0.079 | 0.127 | 44,103 (40,437–47,731) | 65.7 / 40.2 | 107,163 / 404,700 |

### mget: Latest value of every series of one region. Confirmed before it is on the disk

`TS.MGET FILTER region=r__rand_int__`, with 8 values in place of __rand_int__.

| Database | A loss of power takes | p50 ms, 1 client | p99 ms, 1 client | Queries/s, 50 clients (range) | CPU µs per query, 1 / 50 clients | Queries timed, 1 / 50 clients |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 0.863 | 1.383 | 1,408 (1,123–1,548) | 829.0 / 1,236.4 | 10,138 / 19,400 |

### range: One series over the last 10 minutes, every point. Confirmed before it is on the disk

`TS.RANGE bench:__rand_int__ 1765929000000 1765929599999`, with 2000 values in place of __rand_int__.

| Database | A loss of power takes | p50 ms, 1 client | p99 ms, 1 client | Queries/s, 50 clients (range) | CPU µs per query, 1 / 50 clients | Queries timed, 1 / 50 clients |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 0.111 | 0.175 | 31,110 (26,114–33,399) | 92.9 / 59.9 | 98,753 / 300,900 |

### range-hourly: One series over all its data, average of each hour. Confirmed before it is on the disk

`TS.RANGE bench:__rand_int__ - + AGGREGATION avg 3600000`, with 2000 values in place of __rand_int__.

| Database | A loss of power takes | p50 ms, 1 client | p99 ms, 1 client | Queries/s, 50 clients (range) | CPU µs per query, 1 / 50 clients | Queries timed, 1 / 50 clients |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 0.151 | 0.231 | 18,962 (16,167–20,215) | 129.6 / 97.3 | 71,353 / 303,600 |

### mrange-hourly: Every series of one region, average of each hour. Confirmed before it is on the disk

`TS.MRANGE - + AGGREGATION avg 3600000 FILTER region=r__rand_int__`, with 8 values in place of __rand_int__.

| Database | A loss of power takes | p50 ms, 1 client | p99 ms, 1 client | Queries/s, 50 clients (range) | CPU µs per query, 1 / 50 clients | Queries timed, 1 / 50 clients |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 10.903 | 14.223 | 142 (142–150) | 10,966.6 / 12,984.5 | 1,322 / 1,350 |

### mrange-all: Every series, average of all its data. Confirmed before it is on the disk

`TS.MRANGE - + AGGREGATION avg 86400000 FILTER metric=cpu`.

| Database | A loss of power takes | p50 ms, 1 client | p99 ms, 1 client | Queries/s, 50 clients (range) | CPU µs per query, 1 / 50 clients | Queries timed, 1 / 50 clients |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 17.471 | 21.871 | 82 (82–100) | 17,534.2 / 21,773.1 | 437 / 700 |
