These are Nova's own measurements, with everything that you need to judge and repeat them. They are about Nova itself, as you get it when you [run it yourself](run).

> **The databases of the console are slower.** They have little memory, share a machine with others, and have [limits](limits) for requests. Every request also travels over the internet, which takes much longer than anything on this page.

## Against VictoriaMetrics, QuestDB and TimescaleDB

The four took the same day of 1,000 series on one shared cloud machine and answered the same three questions. Nova wrote the most: 2.53 million points a second when the last second may be lost, 4% more than VictoriaMetrics, and 2.26 million with the promise to lose nothing, which VictoriaMetrics can't make. It used the least memory and the least disk, and answered the fastest in four of the six measures of reads. [All the results](/benchmarks) show every number, where Nova is behind, and how to repeat it.

## Against Redis

Nova and Redis 8.12.2 with its time series, on the same shared GitHub machine, with the same load and the same promise about a loss of power. Clients send `TS.ADD`, which both understand, to 100,000 series, and some send several writes before they wait for the answers. The figures are Nova's writes per second as a share of Redis's:

| Clients | Writes sent together | A second may be lost | Nothing may be lost |
| ---: | ---: | ---: | ---: |
| 1 | 1 | **1.15×** | 0.89× |
| 50 | 1 | **1.54×** | **1.22×** |
| 500 | 1 | **1.48×** | **1.71×** |
| 1 | 16 | **1.26×** | 0.91× |
| 50 | 16 | **1.63×** | **1.45×** |
| 500 | 16 | **1.81×** | **1.61×** |
| 1 | 100 | **1.48×** | 0.79× |
| 50 | 100 | **1.86×** | **1.77×** |
| 500 | 100 | **1.38×** | **1.48×** |

"A second may be lost" is Nova with `--durability fast` against Redis with `appendfsync everysec`. "Nothing may be lost" is Nova with `--durability group` against Redis with `appendfsync always`, so every write is on disk before it is confirmed. Redis's default setting doesn't write each change to disk, so it isn't compared.

If a second may be lost, Nova writes faster in every case, at up to 519,000 points per second. If nothing may be lost, a single client waits for the disk with every write in both databases, and Redis is a little ahead. With more clients, Nova saves the writes that arrive together at once, and is up to 1.77 times as fast. In batches, Nova also takes less processor time for each point than Redis: 3.3 µs against 4.8 µs with 50 clients sending 100 writes together.

This ran once, on 16 December 2026, on a shared GitHub runner (ubuntu-24.04), with both databases in Docker and Nova from that day. A shared machine varies, so the ratios matter more than the exact figures. Every figure, the setup, and the raw results are in the [full report](https://github.com/adelekecode/Nova/blob/dev/benchmarks/results/2026-12-16-redis-comparison/README.md), and the [run itself](https://github.com/adelekecode/Nova/actions/runs/49687838065) is on GitHub. A comparison with other databases on a dedicated Linux server comes next.

## On a laptop

The rest of this page is from an Apple M4 laptop with 16 GB of memory, on 13 December 2026, with programs and server on the same computer. Nova has become faster since, and these will be measured again on a server.

### Writing

By default, Nova answers a write once it is on disk. That takes about 5 ms on this laptop, however little is written. Writes that arrive in the meantime go to disk together, so more programs are served without waiting much longer:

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

- **Other databases.** So far Nova has only been compared with Redis, [above](#against-redis). Others follow on the same computer, with the same data, and with the same promise about what is on disk.
- **A server.** The comparison ran on a shared machine, and the rest is from one laptop.

## Measure it yourself

You need the source and Rust, as in [Install and start](run). This starts a server with an empty database, measures, and removes it again:

```bash
cargo run --release -p nova-bench -- --durability group --clients 1,16,64 --batch-sizes 1,37 --seconds 5
```

Use `fast` in place of `group` for the fast mode. Every result with its details is in [the repository](https://github.com/adelekecode/Nova/blob/main/benchmarks/README.md), and we would like to see yours.
