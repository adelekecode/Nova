# RFC 0014: Segment format, version 2

- Status: implemented in `crates/storage`, `crates/engine`, `crates/query`, and `crates/types`
- Roadmap: Milestones 5 and 7

## Problem

- **Keys can take more space than data.** Version 1 stores the metric and every label in full for each series of each
  segment. With four labels, a key takes about 125 bytes. 1,000 equal values at a fixed interval take about 25.
- **Sums read everything.** `SUM`, `AVG`, and the last point read each block, because an index holds neither a sum nor a
  last value. `MIN`, `MAX`, and `COUNT` already skip blocks.
- **A repair can't name what it loses.** One checksum covers the times and the values of a block. If only the values are
  damaged, the exact times are still there, but can't be trusted.

## Goals

- Each name and label is stored once per file, and compressed if that makes it smaller.
- `SUM`, `AVG`, and the last point use stored values and follow RFC 0002.
- Files of version 1 stay readable, and become version 2 when their points are written again.
- A file that is shorter or longer than when it was written is always noticed.

## Non-goals

- Reading indexes on demand, or repairing a segment with a damaged index. The format only has to allow them,
  see [What the directory is for](#what-the-directory-is-for).
- Deletions and rollups. Neither needs anything in a segment: deletions have a file of their own, see
  [RFC 0013](0013-deleting-points.md), and a rollup is a series of its own.
- Statistics for `RATE`, see [Alternatives](#alternatives-considered).

## Layout

```text
header (88 bytes) | blocks | strings | series | directory | pages
```

Numbers are little-endian, checksums are CRC-32 (IEEE), and floating-point numbers are stored as their bits, as in
RFC 0001. A `varint` is the one in `crates/compression/FORMAT.md`, always in its shortest form.

### Header

The first 12 bytes keep their meaning, so earlier builds refuse the file with `UNSUPPORTED_VERSION`.

| Offset | Size | Field |
| ---: | ---: | --- |
| 0 | 12 | Magic `NVSG`, version 2, and their checksum, as before |
| 12 | 8 | Length of the whole file |
| 20 | 8 | Where the blocks end and the strings start |
| 28 | 8 | Strings: length and checksum, `u32` each |
| 36 | 8 | Series: length and checksum |
| 44 | 8 | Directory: length and checksum |
| 52 | 8 | Number of points |
| 60 | 16 | First and last timestamp of all series, `i64` each |
| 76 | 4 | Number of series, at least 1 |
| 80 | 4 | Number of blocks |
| 84 | 4 | Checksum of bytes 0 to 83 |

There is no footer. The writer leaves room for the header, writes the rest, fills in the header, synchronizes the file, and
only then renames it. A reader compares the stored length with the real one before it uses anything else. The sections
follow each other and end where the file does.

### Sections

Strings and series are cut into parts of at most 1 MiB, and no part is empty. A part is its stored length as a `u32`, then a
block as in `FORMAT.md`, which is LZ4 or unchanged, whichever is smaller. A row of them is never divided between two parts.
The checksum of a section covers the stored bytes.

**Strings** hold every distinct metric name, label name, and label value, in strictly ascending byte order. Each is its
length as a varint, then its bytes. A string is referred to by its position, starting from 0.

**Series** are in ascending key order. Each is a row of varints: the metric, the number of labels, the name and the value
of each label in ascending order of names, and the number of blocks, which is at least 1.

#### Which names are valid

**Readers accept more than any version of Nova writes so far.** Nova still refuses a series with 33 labels, a value of
256 bytes, or one with a line break. These limits will be raised before the first release. As readers of version 2 know
the new rule already, that won't need another version:

- The metric name, all label names, and all values of a series have at most **12,800 bytes** together. Each label counts
  2 bytes more, for `=` and `,`. Clients will be able to write at most 12,288 of them. The 512 in between are for names
  that Nova makes longer itself, such as `cpu:1m:count` for a summary of `cpu`.
- A series has at most **256 labels**, each name only once.
- The name and the value of a label can be any UTF-8 that isn't empty, also with control characters. They have no limit
  of their own. A metric name has the same characters as before.
- The names of all series of a file have at most 2^32 - 1 bytes together, counted in the same way. A name that several
  series share counts for each. Version 1 could not hold more either, as the length of its index has 32 bits.

`SeriesKey::from_stored` in `crates/types` has the first three. Anything beyond them is damage. Opening, checking,
merging, and repairing keep such names as they are. Version 1 keeps its old limits, so there a longer name is still
damage.

**Pages** describe the blocks in file order, 512 in each. Only the last one can have fewer. A page is stored as one block as in
`FORMAT.md`, and the next one follows it. They fill the file exactly up to its end.

**The directory** has a row of 32 bytes for each page, in the same order, and isn't compressed. Its length follows from the
number of blocks.

| Offset | Size | Field |
| ---: | ---: | --- |
| 0 | 4 | Length of the page as it is stored |
| 4 | 4 | Checksum of these bytes |
| 8 | 8 | Where the first of its blocks starts in the file |
| 16 | 16 | Earliest and latest timestamp in its blocks, `i64` each |

The first page starts with the first block of the file, and each of the others where the blocks of the page before it end. A
reader checks all of this against the pages.

#### What the directory is for

The pages are most of an index, up to 98% with few series. The directory makes it possible to read one page without the
others, and to know whether it is intact:

- **Less can be lost.** If a page is damaged, the series section still says which series its blocks belong to, and the rows
  say where the blocks of all other pages are. So at most 512 blocks would be lost.
- **Not everything has to stay in memory.** A query could read the pages that it needs.

**Nova does neither yet.** It reads all pages when it opens a file, and one damaged byte in any of them still makes the whole
segment unreadable, also for `repair`. Both can be added later without a new version of the format, which is why the directory is
part of it now.

#### What a page holds

A page is a sequence of columns. The first ten each start with their length as a varint, and reuse the codecs for points:

| Column | Encoding |
| --- | --- |
| First timestamp | Timestamp codec |
| Last timestamp minus the first, wrapping around | Timestamp codec |
| Number of points | Timestamp codec |
| Number of those that are stale markers | Timestamp codec |
| Length of the timestamps | Timestamp codec |
| Length of the values | Timestamp codec |
| Minimum | Value codec |
| Maximum | Value codec |
| Sum | Value codec |
| Last value | Value codec |
| Checksum of the timestamps | 4 bytes each |
| Checksum of the values | 4 bytes each |

The codecs are those with numbers up to 8. One that is added later can be used in blocks as RFC 0001 says, but not
here, since an earlier build would report the whole segment as damaged. That needs a new version.

Offsets are not stored. The blocks fill the space from the header to the strings exactly.

### Blocks

A block holds the same two columns as before, with 1 to 4,096 points. Only their checksums are separate now.

### Stale markers

When a series ends, Prometheus sends one more sample whose value is a *stale marker*: a NaN with exactly the bits
`0x7FF0000000000002`. It is a note and not a measurement. Every other NaN, also one that differs from it in a single bit,
is a value like before.

**Nothing writes markers to Nova on purpose yet.** Receiving data from Prometheus is work for later. The format is prepared
for it because the sum of a block is NaN as soon as one value is. If a marker counted as a value, a query that leaves
markers out couldn't use the stored sum of any block in which a series ended. Adding this later would need a version 3,
and files of version 2 would have to stay readable as well.

| In the index | What markers do |
| --- | --- |
| Number of points, first and last timestamp | They are points like all others |
| Number of markers | Counts them, from 0 up to the number of points |
| Minimum and maximum | Ignored, like every NaN |
| Sum | Left out. 0 if a block has nothing else |
| Last value | Can be a marker, with its exact bits |

With this, a query that leaves markers out can calculate its count and sum without reading the block. It only has to read a
block for the last value if that is a marker.

**Queries don't change with this RFC.** RFC 0002 knows no markers, so they count as points, and `SUM` and `AVG` with one are
NaN. Therefore a query only uses the stored sum if a block has no markers, and reads the block otherwise. Merges and repairs
keep markers as they are, and count them again for each block they write.

**It is decided that all of Nova's functions will leave markers out**, also `COUNT` and plain points. That changes RFC 0002,
so it is a change of its own. The format has everything that it needs.

**Data without markers** gets the same answers as without this section. The column takes 3 to 5 bytes for each page
of up to 512 blocks, however many blocks there are in it, and no additional memory. With a marker in every fifth
block or so, it takes less than a byte for each block.

### Sum and last value

- **The sum** adds all values but markers in ascending time with the compensated summation of RFC 0002, starting from zero, and is
  rounded once at the end. It is NaN if any of these values is, always with the bits `0x7FF8000000000000`, and infinite or NaN if the
  total was at any step.
- **The last value** keeps its exact bits, including those of a NaN.

RFC 0002 already says how a query uses a stored sum: as one value, in the place of the block's points. So it doesn't
change, but this answers its open question, **whether a sum has to be the same before and after a merge: no.** Each stored
sum was rounded once. So **`SUM` and `AVG` from stored sums can differ in the last digits from adding up every point
again**, and can change when points move from memory to disk or when blocks are merged. This is limited:

- Sums of whole numbers stay exact, as long as every total on the way is below 2^53. That covers most counters.
- Otherwise the difference is at most 3 × 2^-52 times the sum of the absolute values. For values of one sign, about 15
  digits stay the same. It is only large compared with the result if large values cancel each other out.
- If a total leaves the range of floating-point numbers, about 1.8 × 10^308, the result is infinite or NaN. Adding in parts
  can avoid that or cause it, so for such values the result can depend on the blocks.

No other function depends on where the points are.

**The owner accepted this on 14 December 2026**, within the bound above. The alternative was that sums always read every
point.

## Reading and writing

- Nova looks at the version and reads either index into the same structure. In version 1 the sum and the last value are
  unknown, and a query reads the block, as before.
- **Only version 2 is written**: when memory is moved to disk, when segments are merged or cleaned of expired and deleted
  points, and when they are repaired. A merge can have inputs of both versions.
- **Deleted points never count.** What is stored about a block includes them until it is written again. So if a part of a
  block is deleted, a query uses nothing of that and reads the block, as RFC 0013 says. Whatever writes the block again
  leaves them out first, and calculates everything from the points that are left.
- A segment with no series is never written, and version 2 doesn't allow one.
- **A backup keeps the version of each segment.** It copies the header and the index as they are if all of their checksums
  match. Otherwise it writes both again from memory, so a backup of a damaged segment can be opened (RFC 0020).
- Minimum, maximum, the two counts, times, and the last value are compared with the points each time a block is read, as
  before. Adding up the values again would make reading about 8% slower, so queries leave that out. The sum is compared
  when blocks are merged, checked, or repaired.

## Measurements

The same points in both versions, with four labels for each series, on an Apple M4. "Changing" values have one decimal
place.

| Points | File before | File now |
| --- | ---: | ---: |
| 4,000 series of 60 equal values | 604 KB | 101 KB |
| 4,000 series of 60 changing values | 728 KB | 258 KB |
| 4,000 series of 1,000 changing values | 2,668 KB | 2,204 KB |
| 40 series of 100,000 changing values | 2,136 KB | 2,098 KB |
| 40 series of 100,000 values with full precision | 14,759 KB | 14,735 KB |

Small files, which every move from memory to disk creates, gain the most. Opening a file took at most 1.7 ms before and
1.5 ms now. To add up 4 million points, a query read and decoded every block in 57 ms. Adding the stored sums takes 0.001 ms.

In memory, the description of a block takes 80 bytes instead of 64, also for segments of version 1. Names aren't part of that,
because all segments share them with the index of all series.

The directory and the smaller pages are included. Compared with one checksum for all descriptions, in pages of 4,096 blocks, they
add this much:

| Points | File without | With |
| --- | ---: | ---: |
| 100,000 series of 10 changing values | 3,912,701 bytes | 3,960,753 bytes (+1.23%) |
| 4,000 series of 60 equal values | 100,538 | 101,413 (+0.87%) |
| 4,000 series of 1,000 changing values | 2,203,556 | 2,204,470 (+0.04%) |
| 10 series of 1,000,000 changing values | 5,234,852 | 5,239,447 (+0.09%) |
| 40 series of 100,000 values with full precision | 14,734,756 | 14,735,659 (+0.01%) |

## Failure modes

| Failure | Result |
| --- | --- |
| A crash before the rename | A `.tmp` file, which the next start deletes |
| Damaged header, section, or page, or a wrong length | `CORRUPT`, and the server doesn't start, as with version 1 |
| Damaged block | Only reads that need it fail. With statistics, fewer reads need it |
| Statistics that don't match an intact block | The block counts as damaged. A repair keeps its points and describes them again |
| Valid checksums, but impossible contents | `CORRUPT`, and never a panic |

Damage to the header, a section, or a page still costs the whole segment, and `repair` refuses it. Together they are smaller than
in version 1, so this is less likely.

**Answers from statistics.** A damaged block goes unnoticed for longer if queries don't read it: **a query that works
doesn't show that a block is intact.** `repair` without `--apply` reads every block.

## Compatibility

- A segment of at least `max_segment_bytes` that isn't merged anymore stays in version 1 until some of its points
  expire or it is repaired. **Version 1 therefore has to stay readable** until there is a way to convert a whole database.
- Earlier builds refuse to open the database once the first segment of version 2 is live, which is soon after the
  upgrade. Going back needs a copy of the data directory from before. The manifest doesn't change.
- `repair --apply` writes version 2 as well. **Repairing a database with the new build is enough to make going back
  impossible**, even if the server never started with it.

## Security

- Every number is checked against the bytes that are there before memory is reserved for it. Parts and pages are unpacked one at
  a time, to at most 4 MiB.
- Each block has at least one byte in each column, so a short file can't describe more blocks than it could hold.
- A name that many series have is once in the file, but in the key of each series in memory. So this memory isn't in proportion
  to the length of the file, and a file made up for it, with valid checksums, could use far more. As RFC 0001 says, checksums
  detect accidents, not tampering.
- This memory has limits: one name and one series have at most 12,800 bytes, and all series together 4 GiB.
  Labels take up to 80 bytes more each. A series is only copied once its size is known, no more series are read than the
  header announces, and a header can't announce more series than blocks.

## Testing

- `tests/storage/layout.rs` builds files by hand from this document. What the writer produces is compared with them
  byte for byte, also for indexes with several parts and pages.
- `tests/golden/v2` holds a store that must stay readable, like the one for version 1.
- Every byte is damaged in turn, and files are cut at every length and extended.
- Every field of the header and of the directory is changed with checksums that match. Pages change places, and the directory
  has a row too few or too many.
- Names exactly at each limit open, merge, and are found. One byte or one label more is damage, and so is each of them in
  version 1. A value with a line break survives a merge and a repair.
- Merges and repairs with inputs of both versions agree with an ordered map.
- Random queries get the same answer from memory, from disk, and after merges, as from an ordered map: `SUM` and `AVG`
  within the limit above, everything else bit for bit.
- Blocks with markers, with NaN values that differ from one in a few bits, and with both have fixed expected statistics.
  A wrong number of markers is found when a query reads the block.
- Sums of NaN, of both infinities, of totals that overflow, and of negative zero have fixed expected bits.
- The fuzz target `segment` builds both versions, also with names that only version 2 accepts, and changes blocks,
  sections, and headers.

## Alternatives considered

**A footer, as in version 1.** The file could be written from start to end. But its length couldn't be at the start, where
a shortened file still has it. Filling in the header costs one more write before the file is synchronized.

**Fixed rows for entries.** Simpler, and entries could be read without unpacking a page. In an estimate with 40,000 blocks
of changing values they take 2.7 MB, against 1.7 MB as columns.

**Pages of another size.** Between 256 and 4,096 blocks in a page, the size of an index changes by about 5%. With 512 it is close
to the smallest, for few and for many series, and a page is read in 13 to 26 µs. With 4,096 it takes ten times as long.

**No directory.** Reading every page at the start is fast enough without one. But with one checksum for all pages, damage
would always cost the whole segment, and only version 3 could change that.

**Zstandard for names.** In an estimate, it would save less than 0.1% of a file with changing values. The usual library
wraps C code, which `docs/policies/dependencies.md` asks to weigh.

**Statistics for `RATE`.** They need the first value and the increase of each block, and a new rule in RFC 0002. A full block
is 11 hours of data at one point every 10 seconds. The steps of most charts are shorter, so they would rarely help. Rollups
fit long ranges better.

**Sums with their rounding error.** 8 more bytes for each block would halve the error but not remove it.

**No stale markers.** The format would be a column smaller, and there would be no rule for something that isn't used yet. But
queries would have to read every block in which a series ended, or the next version would come soon.

**The number of NaN values instead of markers.** It wouldn't tell whether the sum leaves anything out that a query needs.

**A second copy of the index.** It would save a segment whose index is damaged. Backups and replicas are the better
answer, as in RFC 0001.

**Numbers of series from the index on disk instead of keys.** Segments would be smaller, but unreadable without another file,
which should be possible to rebuild from them.
