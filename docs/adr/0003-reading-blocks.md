# 0003: Read blocks with positioned reads into reused memory, and check them with wide loops

- Status: accepted
- Date: 2026-12-24

## Context

A query reads each block it needs from a segment file: its bytes, a check of their checksum, then the columns of
timestamps and values, which are checked once more (timestamps ascend, the bounds match the index). Three ways to make
that faster were open:

1. Decode into memory that the blocks read before leave behind, instead of new vectors for each block.
2. Let the compiler use wide instructions in the loops that run over every point, such as the check that timestamps
   ascend.
3. Map segment files into memory instead of reading their bytes.

Redis reads files only when it loads them, through buffered `read` calls; a request of a whole buffer or more goes
straight into its destination, without the extra copy. It doesn't map its data files. RedisTimeSeries keeps every
chunk in memory and reads disk only when Redis loads.

The numbers below come from the `read_path` benchmark of `nova-bench` on a Mac (Apple silicon), single-threaded, with
one series of a million points, a point every 10 seconds. Each change was measured in three rounds back to back
against the build without it, while other work ran on the machine. The figures are medians over rounds, in
microseconds per query, and the ratios are new against old.

| Query | Before | Reused memory | Ratio | Wide loops too | Ratio |
| --- | ---: | ---: | ---: | ---: | ---: |
| All points, values with decimals | 9,350 | 8,863 | 0.95 | 8,648 | 0.97 |
| All points, values that rarely change | 9,305 | 8,774 | 0.94 | 8,665 | 0.97 |
| Hourly maximum, decimals | 2,989 | 2,984 | 1.00 | 2,671 | 0.90 |
| Hourly maximum, rarely changing | 2,992 | 2,984 | 1.00 | 2,664 | 0.89 |
| Average by minute, decimals | 11,949 | 11,969 | 1.00 | 11,533 | 0.97 |
| Rate, decimals | 9,042 | 9,017 | 1.00 | 8,738 | 0.97 |
| One block of 4,096 points, decimals | 7.9 | 7.1 | 0.90 | 6.5 | 0.91 |
| One block of 4,096 points, one value | 4.2 | 3.6 | 0.86 | 2.9 | 0.81 |

The "wide loops" columns compare against "reused memory", measured in their own three rounds.

The check that 4,096 timestamps ascend took 1.0 µs with `is_sorted_by`, which stops at the first pair out of order,
and 0.3 to 0.4 µs comparing eight pairs at a time without stopping in between. Finding the bounds of a block's values
already had no branches, and took 1.7 µs.

For mapped files, the benchmark reads the 245 blocks of the series from a file in the cache of the operating system:

| Way of reading | Values with decimals | Precise values |
| --- | ---: | ---: |
| Read, check and decode each block, as queries do | 1,620 | 3,461 |
| Only read each block's bytes | 91 | 233 |
| Only read all of them at once | 24 | 170 |
| Only read them through a 64 KiB buffer | 42 | 279 |

This is the first of three rounds. The other two ran at half the speed while the machine was busy, with the same
ratios: reading the bytes took 5.3 to 5.6% of the whole for decimals, and 6.6 to 6.9% for precise values.

## Decision

- Queries read a block's bytes with one positioned read into a buffer that the file handle keeps, and decode its
  columns into vectors that the blocks read before gave back through `Source::recycle`.
- The check that timestamps ascend compares eight pairs at a time without stopping, in
  `nova_types::is_strictly_ascending`, which storage and the merge of a query both use.
- Segment files stay read with positioned reads. They are not mapped.
- Sums stay one value after the other. RFC 0002 sets their order, so that every way of reading gives the same bits, and
  adding in wide lanes would change that order.

## Consequences

- Reading a block takes 10 to 30% less time, and queries over many blocks 3 to 11% less. Aggregations of values stored
  as runs gain nothing more from either change, because they don't unpack points.
- The code has no `unsafe`, and needs no instructions of one processor: the compiler picks wide instructions for the
  machine it builds for.
- A query holds a few spare columns (at most four pairs of a full block's size) while it runs.
- Reasons to reconsider mapping: a benchmark where reading the bytes takes much more than a tenth of a query, for
  example files that are rarely in the cache on fast disks, together with a way to map files without `unsafe` code.

## Alternatives

- **Mapping segment files into memory.** It would save at most the copy from the cache, which is 5 to 7% of reading
  and decoding a block and about 1% of a query over a million points. It would add a fault for each page that is read
  for the first time, make a file cut short by another process crash the server instead of failing a read, and need
  `unsafe` code, which the crates forbid.
- **A buffered reader over the file.** It copies the bytes once more, and took longer than positioned reads of each
  block for precise values.
- **Explicit SIMD instructions.** They need `unsafe` code or code for each processor. The loops that run over every
  point already compile to wide instructions where that helps.
- **Adding sums in wide lanes.** Faster, but the answers would depend on the way of reading, which RFC 0002 rules out.
