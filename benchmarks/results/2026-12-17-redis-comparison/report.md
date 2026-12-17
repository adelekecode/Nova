
### pipeline: 1 clients, 1 commands in a pipeline. Confirmed after it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, after | nothing | 5,901 (5,787–5,990) | 97.02 | 0.159 | 0.303 |  |  | 21 | 3 | 0.17 | 0.16 |
| redis, after | nothing | 7,057 (6,457–7,666) | 61.86 | 0.135 | 0.287 |  |  | 172 | 4 | 0.30 | 0.29 |

### pipeline: 1 clients, 1 commands in a pipeline. Confirmed before it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 25,028 (24,262–25,217) | 22.71 | 0.039 | 0.071 |  |  | 40 | 4 | 0.24 | 0.21 |
| redis, before | 1 second | 21,522 (19,532–22,969) | 26.09 | 0.047 | 0.079 |  |  | 270 | 7 | 0.44 | 0.44 |

### pipeline: 50 clients, 1 commands in a pipeline. Confirmed after it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, after | nothing | 80,063 (75,512–84,040) | 15.51 | 0.551 | 1.327 |  |  | 57 | 33 | 0.83 | 0.83 |
| redis, after | nothing | 67,903 (54,172–70,505) | 12.34 | 0.631 | 1.455 |  |  | 540 | 23 | 1.04 | 1.00 |

### pipeline: 50 clients, 1 commands in a pipeline. Confirmed before it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 144,640 (103,421–167,407) | 12.87 | 0.311 | 0.751 |  |  | 57 | 32 | 0.80 | 0.76 |
| redis, before | 1 second | 108,822 (94,617–115,475) | 9.87 | 0.383 | 0.903 |  |  | 623 | 85 | 1.11 | 1.12 |

### pipeline: 500 clients, 1 commands in a pipeline. Confirmed after it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, after | nothing | 117,090 (117,083–149,831) | 12.16 | 3.311 | 9.519 |  |  | 125 | 8 | 0.26 | 0.24 |
| redis, after | nothing | 92,479 (62,014–101,620) | 10.51 | 4.831 | 10.695 |  |  | 543 | 55 | 1.73 | 1.59 |

### pipeline: 500 clients, 1 commands in a pipeline. Confirmed before it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 137,888 (116,996–167,836) | 11.61 | 2.863 | 10.599 |  |  | 120 | 8 | 0.23 | 0.22 |
| redis, before | 1 second | 105,140 (93,512–108,832) | 9.50 | 3.975 | 9.727 |  |  | 543 | 55 | 1.76 | 1.72 |

### pipeline: 1 clients, 16 commands in a pipeline. Confirmed after it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, after | nothing | 72,083 (66,601–78,047) | 9.17 | 0.207 | 0.383 |  |  | 50 | 23 | 0.63 | 0.66 |
| redis, after | nothing | 83,549 (76,816–86,532) | 6.98 | 0.183 | 0.343 |  |  | 533 | 41 | 1.16 | 1.22 |

### pipeline: 1 clients, 16 commands in a pipeline. Confirmed before it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 217,027 (197,913–247,287) | 3.38 | 0.071 | 0.111 |  |  | 58 | 34 | 0.85 | 0.97 |
| redis, before | 1 second | 171,848 (170,813–195,887) | 4.50 | 0.087 | 0.159 |  |  | 540 | 62 | 1.68 | 1.77 |

### pipeline: 50 clients, 16 commands in a pipeline. Confirmed after it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, after | nothing | 570,515 (487,586–683,241) | 2.94 | 1.207 | 3.775 |  |  | 119 | 67 | 0.86 | 0.91 |
| redis, after | nothing | 299,232 (298,098–299,398) | 3.48 | 2.391 | 5.663 |  |  | 543 | 45 | 1.45 | 1.49 |

### pipeline: 50 clients, 16 commands in a pipeline. Confirmed before it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 398,541 (336,654–436,718) | 3.14 | 1.871 | 4.751 |  |  | 101 | 20 | 0.53 | 0.55 |
| redis, before | 1 second | 313,161 (298,885–332,010) | 3.96 | 2.231 | 6.047 |  |  | 544 | 70 | 1.93 | 2.00 |

### pipeline: 500 clients, 16 commands in a pipeline. Confirmed after it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, after | nothing | 553,355 (552,896–605,203) | 2.86 | 11.591 | 30.783 |  |  | 138 | 36 | 0.51 | 0.50 |
| redis, after | nothing | 243,738 (243,038–305,227) | 3.97 | 23.407 | 66.239 |  |  | 546 | 32 | 1.36 | 1.34 |

### pipeline: 500 clients, 16 commands in a pipeline. Confirmed before it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 475,591 (454,687–475,727) | 3.28 | 14.807 | 44.959 |  |  | 140 | 36 | 0.63 | 0.59 |
| redis, before | 1 second | 296,289 (222,046–324,453) | 4.08 | 24.175 | 61.215 |  |  | 546 | 63 | 1.69 | 1.87 |

### pipeline: 1 clients, 100 commands in a pipeline. Confirmed after it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, after | nothing | 185,369 (177,512–189,822) | 3.86 | 0.511 | 0.975 |  |  | 72 | 41 | 0.95 | 0.93 |
| redis, after | nothing | 185,947 (185,900–193,589) | 4.45 | 0.479 | 1.175 |  |  | 541 | 54 | 1.68 | 1.79 |

### pipeline: 1 clients, 100 commands in a pipeline. Confirmed before it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 436,362 (396,285–478,148) | 2.14 | 0.207 | 0.391 |  |  | 91 | 49 | 0.93 | 1.00 |
| redis, before | 1 second | 298,195 (295,585–334,133) | 3.74 | 0.279 | 0.711 |  |  | 542 | 55 | 1.64 | 1.64 |

### pipeline: 50 clients, 100 commands in a pipeline. Confirmed after it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, after | nothing | 808,250 (746,751–844,473) | 2.22 | 5.591 | 15.495 |  |  | 130 | 74 | 1.20 | 1.20 |
| redis, after | nothing | 351,398 (293,447–365,070) | 3.46 | 11.159 | 33.791 |  |  | 544 | 57 | 1.77 | 1.78 |

### pipeline: 50 clients, 100 commands in a pipeline. Confirmed before it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 743,293 (743,275–808,358) | 2.27 | 5.559 | 17.407 |  |  | 134 | 73 | 1.06 | 1.12 |
| redis, before | 1 second | 376,301 (338,797–379,503) | 3.63 | 10.527 | 31.343 |  |  | 545 | 43 | 1.43 | 1.42 |

### pipeline: 500 clients, 100 commands in a pipeline. Confirmed after it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, after | nothing | 679,591 (626,094–709,546) | 2.43 | 60.287 | 132.223 |  |  | 168 | 69 | 1.01 | 1.10 |
| redis, after | nothing | 274,659 (274,518–295,193) | 3.62 | 133.375 | 270.591 |  |  | 548 | 49 | 1.66 | 1.64 |

### pipeline: 500 clients, 100 commands in a pipeline. Confirmed before it is on the disk

| Database | A loss of power takes | Points/s (range) | CPU µs per point | p50 ms | p99 ms | p999 ms | Unsent | Memory MiB | Disk MiB | Restart s | After a kill s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 709,641 (678,739–709,910) | 2.44 | 62.015 | 131.583 |  |  | 179 | 70 | 1.06 | 1.04 |
| redis, before | 1 second | 295,004 (294,798–318,809) | 3.31 | 122.367 | 255.359 |  |  | 548 | 47 | 1.53 | 1.62 |

## queries

2,000 series, each with a point every 20 s for 24 hours: 8,640,000 points, the same in every database, loaded with TS.MADD. The answers are compared with what the data gives, computed by the script, to 1e-9 of each value.

| Database | Points/s while loading | Settled after s | Memory MiB | Disk MiB | Its own metrics |
| --- | ---: | ---: | ---: | ---: | --- |
| nova, before, run 1 | 1,444,809 | 3.0 | 25 | 32 | nova_segments_waiting 0, nova_segments 1, nova_points 8,640,000, nova_memory_bytes 20,513,984, nova_segment_file_bytes 10,266,778 |
| nova, before, run 2 | 1,411,600 | 3.0 | 25 | 32 | nova_segments_waiting 0, nova_segments 1, nova_points 8,640,000, nova_memory_bytes 20,513,984, nova_segment_file_bytes 10,262,948 |
| nova, before, run 3 | 1,498,116 | 3.0 | 25 | 32 | nova_segments_waiting 0, nova_segments 1, nova_points 8,640,000, nova_memory_bytes 20,513,984, nova_segment_file_bytes 10,262,948 |
| redis, before, run 1 | 1,476,602 | 3.0 | 94 | 52 |  |
| redis, before, run 2 | 1,449,338 | 3.0 | 89 | 74 |  |
| redis, before, run 3 | 1,401,741 | 3.0 | 92 | 66 |  |

### get: Latest value of one series. Confirmed before it is on the disk

`TS.GET bench:__rand_int__`, with 2000 values in place of __rand_int__.

| Database | A loss of power takes | p50 ms, 1 client | p99 ms, 1 client | Queries/s, 50 clients (range) | CPU µs per query, 1 / 50 clients | Queries timed, 1 / 50 clients |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 0.039 | 0.063 | 149,872 (140,041–174,996) | 19.6 / 12.9 | 239,716 / 2,399,200 |
| redis, before | 1 second | 0.039 | 0.063 | 174,895 (169,408–205,644) | 18.7 / 5.7 | 281,465 / 2,006,750 |

### mget: Latest value of every series of one region. Confirmed before it is on the disk

`TS.MGET FILTER region=r__rand_int__`, with 8 values in place of __rand_int__.

| Database | A loss of power takes | p50 ms, 1 client | p99 ms, 1 client | Queries/s, 50 clients (range) | CPU µs per query, 1 / 50 clients | Queries timed, 1 / 50 clients |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 0.207 | 0.407 | 10,744 (9,311–11,595) | 192.6 / 165.7 | 32,473 / 153,300 |
| redis, before | 1 second | 0.199 | 0.351 | 5,410 (5,407–5,853) | 188.6 / 180.1 | 33,028 / 51,500 |

### range: One series over the last 10 minutes, every point. Confirmed before it is on the disk

`TS.RANGE bench:__rand_int__ 1765929000000 1765929599999`, with 2000 values in place of __rand_int__.

| Database | A loss of power takes | p50 ms, 1 client | p99 ms, 1 client | Queries/s, 50 clients (range) | CPU µs per query, 1 / 50 clients | Queries timed, 1 / 50 clients |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 0.047 | 0.079 | 75,681 (74,853–86,102) | 30.5 / 26.1 | 190,878 / 757,400 |
| redis, before | 1 second | 0.047 | 0.079 | 80,886 (78,314–90,697) | 28.9 / 12.1 | 210,071 / 764,300 |

### range-hourly: One series over all its data, average of each hour. Confirmed before it is on the disk

`TS.RANGE bench:__rand_int__ - + AGGREGATION avg 3600000`, with 2000 values in place of __rand_int__.

| Database | A loss of power takes | p50 ms, 1 client | p99 ms, 1 client | Queries/s, 50 clients (range) | CPU µs per query, 1 / 50 clients | Queries timed, 1 / 50 clients |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 0.079 | 0.127 | 33,426 (32,744–33,744) | 62.7 / 58.8 | 118,583 / 334,550 |
| redis, before | 1 second | 0.103 | 0.143 | 15,568 (15,519–15,916) | 84.6 / 62.9 | 97,331 / 151,750 |

### mrange-hourly: Every series of one region, average of each hour. Confirmed before it is on the disk

`TS.MRANGE - + AGGREGATION avg 3600000 FILTER region=r__rand_int__`, with 8 values in place of __rand_int__.

| Database | A loss of power takes | p50 ms, 1 client | p99 ms, 1 client | Queries/s, 50 clients (range) | CPU µs per query, 1 / 50 clients | Queries timed, 1 / 50 clients |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 8.823 | 10.367 | 222 (216–222) | 8,842.8 / 8,761.4 | 1,584 / 2,000 |
| redis, before | 1 second | 13.831 | 16.111 | 70 (68–70) | 13,828.8 / 14,054.9 | 1,026 / 700 |

### mrange-all: Every series, average of all its data. Confirmed before it is on the disk

`TS.MRANGE - + AGGREGATION avg 86400000 FILTER metric=cpu`.

| Database | A loss of power takes | p50 ms, 1 client | p99 ms, 1 client | Queries/s, 50 clients (range) | CPU µs per query, 1 / 50 clients | Queries timed, 1 / 50 clients |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| nova, before | 1 second | 2.975 | 4.615 | 534 (486–566) | 2,968.1 / 3,649.1 | 3,052 / 7,800 |
| redis, before | 1 second | 101.311 | 110.527 | 10 (10–10) | 101,404.4 / 101,216.0 | 93 / 100 |
