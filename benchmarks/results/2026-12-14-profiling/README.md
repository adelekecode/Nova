# First profiles, 2026-12-14

What the server's memory is used for, as recorded by `scripts/allocations.sh`.

**A series with one point takes about 600 bytes, and almost two thirds of that is the index.** The names
and labels alone take 208 bytes in six separate allocations. With a single series, the server allocates
less than 2 MB, whatever the number of points in this short test.

**The flame graph is still missing.** `scripts/flamegraph.sh` needs samply, which isn't installed on the test
machine. The script stopped with a message that says so, and how to install it.

## Many series

After 11 seconds, the server had 96,320 series with one point each, all in memory.

| What | Bytes | Bytes per series | Share |
| --- | ---: | ---: | ---: |
| Names and labels | 20,034,560 | 208 | 35% |
| Table from series to their points | 10,633,216 | 110 | 18% |
| Points | 9,246,720 | 96 | 16% |
| Lists of series for each metric and label | 6,452,160 | 67 | 11% |
| Objects that hold the names of one series | 6,164,480 | 64 | 11% |
| Tables between names and identifiers | 4,915,200 | 51 | 9% |
| Everything else | 204,640 | 2 | 0% |
| **Total** | **57,650,976** | **599** | **100%** |

The process used 68 MB according to the operating system.

## One series

| What | Bytes |
| --- | ---: |
| Points | 1,575,936 |
| Everything else | 210,944 |
| **Total** | **1,786,880** |

The process used 7.6 MB according to the operating system.

## Reading the results

- **Both totals leave out the stacks of 24 threads.** The recording lists them as 27.7 MB, but that is reserved
  address space, and hardly any of it is used.
- **This is memory in use at the end,** not everything that was ever allocated. On macOS, the recording
  can't show short-lived allocations, such as those for parsing a request.
- **The table from series to points is at its largest here.** Tables double in size when they are full. It has
  space for more series than there are.
- **More points per series change the shares.** A point takes 16 bytes before it moves to a segment, and
  everything else stays the same.
- **Throughput isn't given.** Recording slows the server down, and other programs were compiling at the time.

## Conditions

- **Nova:** server code from commit `c972c6a`, release build with debugging symbols, Rust 1.90.0
- **Hardware:** Apple M4 (10 cores), 16 GB RAM, internal SSD at 97% capacity, on AC power
- **System:** macOS 26.5.2, APFS, load average about 4.7
- **Load:** 16 clients over loopback TCP, one second of warm-up, then 10 seconds with the `many-series`
  dataset and 20 points per request, or 5 seconds with the `constant` dataset and 10 points per request
- **Runs:** one of each. The figures are sums of the recorded allocations, not samples

Each client writes its own 10,000 series in turn, so none of them got a second point in this time.

## Reproduce

```bash
scripts/allocations.sh --dataset many-series --clients 16 --batch-sizes 20 --seconds 10
scripts/allocations.sh --clients 16 --batch-sizes 10 --seconds 5
```

Each line of the result is one place that allocates, with its bytes and the functions that led there. The tables
group these lines by the line of Nova's code that comes last.
