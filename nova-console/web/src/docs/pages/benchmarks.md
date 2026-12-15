These are Nova's own measurements, with everything that you need to judge and repeat them. They are about Nova itself, as you get it when you [run it yourself](run).

> **The databases of the console are slower.** They have little memory, share a machine with others, and have [limits](limits) for requests. Every request also travels over the internet, which takes much longer than anything on this page.

## Writing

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

### If you can lose the last second

With `durability` set to `unsafe`, Nova answers before a write is on disk. If the power fails, about the last second of points can be lost. In return, nobody waits for the disk:

| Programs | Points in a request | Points per second | Typical wait | 99 of 100 wait at most |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 1 | 34,421 | 0.03 ms | 0.07 ms |
| 64 | 1 | 167,209 | 0.37 ms | 0.63 ms |
| 64 | 37 | 3,296,907 | 0.57 ms | 4.7 ms |

## Reading

From 8 million points in 2,000 series, 7 million of them on disk:

| Question | Points read | Time |
| --- | ---: | ---: |
| Newest value of one series | 1 | 0.06 ms |
| Newest value of all 2,000 series | 2,000 | 4.7 ms |
| Average of the last 10 minutes for each region | 120,000 | 7 ms |
| Hourly average of 200 series | 800,000 | 22 ms |
| Hourly average for each region, all points | 8,000,000 | 244 ms |

## Space

A time and a value take 16 bytes as plain numbers. On disk, with names, labels, and indexes:

| Data | Points | Bytes for each point |
| --- | ---: | ---: |
| Server metrics, every 10 seconds | 18 million | 2.9 |
| Sensor readings at irregular times | 17 million | 4.1 |
| Prices at irregular times | 15 million | 6.8 |

This data was generated to look like the real thing. Yours can take more or less.

## How we measured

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

- **Other databases.** We haven't compared Nova with any yet. That is only fair on the same computer, with the same data, and with the same promise about what is on disk.
- **A server.** All of this is from one laptop.

## Measure it yourself

You need the source and Rust, as in [Install and start](run). This starts a server with an empty database, measures, and removes it again:

```bash
cargo run --release -p nova-bench -- --durability group --clients 1,16,64 --batch-sizes 1,37 --seconds 5
```

Use `unsafe` in place of `group` for the fast mode. Every result with its details is in [the repository](https://github.com/adelekecode/Nova/blob/main/benchmarks/README.md), and we would like to see yours.
