These are Nova's own measurements, with everything that you need to judge and repeat them. They are about Nova itself, as you get it when you [run it yourself](run).

> **The databases of the console are slower.** They have little memory, share a machine with others, and have [limits](limits) for requests. Every request also travels over the internet, which takes much longer than anything on this page.

## Against VictoriaMetrics, QuestDB and TimescaleDB

The four took the same day of 1,000 series on one shared cloud machine and answered the same three questions. Nova wrote the most: 2.53 million points a second when the last second may be lost, 4% more than VictoriaMetrics, and 2.26 million with the promise to lose nothing, which VictoriaMetrics can't make. It used the least memory and the least disk, and answered the fastest in four of the six measures of reads. [All the results](/benchmarks) show every number, where Nova is behind, and how to repeat it.

## Against Redis

Nova and Redis 8.12.2 with its time series, on the same shared cloud machine, with the same load and the same promise about a loss of power, in three rounds on 17 December 2026. Clients send `TS.ADD`, which both understand, to 100,000 series, and some send several writes before they wait for the answers. The figures are Nova's writes per second as a share of Redis's:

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

"A second may be lost" is Nova with `--durability fast` against Redis with `appendfsync everysec`. "Nothing may be lost" is Nova with `--durability group` against Redis with `appendfsync always`, so every write is on disk before it is confirmed. Redis's default setting doesn't write each change to disk, so it isn't compared.

If a second may be lost, Nova writes faster in every case, at up to 743,000 points per second, and up to 2.41 times as fast as Redis. If nothing may be lost, a single client waits for the disk with every write, and Redis is a little ahead or level. With more clients, Nova saves the writes that arrive together at once, and is up to 2.47 times as fast. In batches, Nova also takes less processor time for each point than Redis, and while writing it used 22 to 187 MB of memory against Redis's 180 to 653 MB.

Both then took the same day of 2,000 series, 8,640,000 points, and answered six queries. Every answer was checked against the data first. The typical wait is with one client, and the last column is Nova's answers per second as a share of Redis's, with 50 clients:

| Query | Typical wait, Nova | Typical wait, Redis | Answers per second |
| --- | ---: | ---: | ---: |
| Latest value of one series | 0.04 ms | 0.04 ms | 0.86× |
| Latest value of every series of one region | 0.21 ms | 0.20 ms | **1.99×** |
| One series over the last 10 minutes, every point | 0.05 ms | 0.05 ms | 0.94× |
| One series over all its data, average of each hour | 0.08 ms | 0.10 ms | **2.15×** |
| Every series of one region, average of each hour | 8.8 ms | 13.8 ms | **3.18×** |
| Every series, average of all its data | 3.0 ms | 101 ms | **54.89×** |

Nova answers the queries over many points or many series faster, up to 55 times as many a second for the average of every series. For the latest value of one series and the last 10 minutes of one series, both answer one client as fast, and Redis gives 7 to 17% more answers a second to 50 clients. With the day of data, Nova kept 26 MB in memory and 34 MB on disk, Redis 96 MB and 69 MB.

The machine is shared, so the ratios matter more than the exact figures. Every figure, the setup, and the raw results are in the [full report](https://github.com/adelekecode/Nova/blob/dev/benchmarks/results/2026-12-17-redis-comparison/README.md).

## On a laptop

The rest of this page is from an Apple M4 laptop with 16 GB of memory, on 13 December 2026, with programs and server on the same computer. Nova has become faster since, and these will be measured again on a server.

### Writing

With `durability` set to `group`, Nova answers a write once it is on disk. That takes about 5 ms on this laptop, however little is written. Writes that arrive in the meantime go to disk together, so more programs are served without waiting much longer:

@figure writes

| Programs | Points in a request | Points per second | Typical wait | 99 of 100 wait at most |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 1 | 218 | 4.9 ms | 6.9 ms |
| 16 | 1 | 2,016 | 8.0 ms | 12.0 ms |
| 64 | 1 | 7,846 | 8.0 ms | 13.0 ms |
| 1 | 37 | 8,651 | 4.0 ms | 6.9 ms |
| 16 | 37 | 73,430 | 8.0 ms | 11.1 ms |
| 64 | 37 | 271,898 | 8.8 ms | 15.0 ms |

One program that sends one point at a time is slow, because it waits for the disk every time. Put more points into each request, as in [Write points](write).

#### If you can lose the last second

With `durability` set to `fast`, the default, Nova answers before a write is on disk. If the power fails, about the last second of points can be lost. In return, nobody waits for the disk:

| Programs | Points in a request | Points per second | Typical wait | 99 of 100 wait at most |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 1 | 34,421 | 0.03 ms | 0.07 ms |
| 64 | 1 | 167,209 | 0.37 ms | 0.63 ms |
| 64 | 37 | 3,296,907 | 0.57 ms | 4.7 ms |

### Reading

From 8 million points in 2,000 series, 7 million of them on disk:

| Question | Points read | Time |
| --- | ---: | ---: |
| Newest value of one series | 1 | 0.06 ms |
| Newest value of all 2,000 series | 2,000 | 4.7 ms |
| Average of the last 10 minutes for each region | 120,000 | 7 ms |
| Hourly average of 200 series | 800,000 | 22 ms |
| Hourly average for each region, all points | 8,000,000 | 244 ms |

### Space

A time and a value take 16 bytes as plain numbers. On disk, with names, labels, and indexes:

| Data | Points | Bytes for each point |
| --- | ---: | ---: |
| Server metrics, every 10 seconds | 18 million | 2.9 |
| Sensor readings at irregular times | 17 million | 4.1 |
| Prices at irregular times | 15 million | 6.8 |

This data was generated to look like the real thing. Yours can take more or less.

### How we measured

| | |
| --- | --- |
| Date | 13 December 2026, so before the newest changes |
| Computer | Apple M4 laptop with 16 GB of memory and its own SSD, in normal use |
| Connection | Programs and server on the same computer, with Nova's own protocol and not over HTTP |
| Writing | 5 seconds for each row after a second to warm up. The middle one of three runs |
| Waiting | Every program sends its next request once it has the answer to the last one |
| Values | For writing, one series for each program and always the same value. That is the best case for the fast mode, where compressing points is part of the work |

A Mac waits until the drive has really stored the data, which takes longer than on many servers. Other computers will give other numbers, in both directions.

## What is missing

- **Other databases on a server.** Nova has been compared with Redis and with three time-series databases [above](#against-redis), on shared machines. The rest of the comparison follows on a dedicated server, with the same data and the same promise about what is on disk.
- **A server.** The comparison ran on a shared machine, and the rest is from one laptop.

## Measure it yourself

You need the source and Rust, as in [Install and start](run). This starts a server with an empty database, measures, and removes it again:

```bash
cargo run --release -p nova-bench -- --durability group --clients 1,16,64 --batch-sizes 1,37 --seconds 5
```

Use `fast` in place of `group` for the fast mode. Every result with its details is in [the repository](https://github.com/adelekecode/Nova/blob/main/benchmarks/README.md), and we would like to see yours.
