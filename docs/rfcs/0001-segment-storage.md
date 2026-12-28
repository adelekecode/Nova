# RFC 0001: Segment storage

- Status: implemented. The formats are in `crates/storage` and checkpoints in `crates/engine`.
- Roadmap: Milestone 4

## Problem

Nova keeps every point in memory and in one write-ahead log (WAL) that only grows. Restart replays
the whole log, so recovery takes longer the longer a database has existed. The log is also a poor
long-term format: it repeats the metric name for every point, cannot be searched by time, and
cannot be compressed by column.

## Goals

- Older data lives in immutable files that can be read without the log.
- Opening a file costs reading its index, not its data. A narrow query reads only the blocks it needs.
- Any damage is reported with the file, and the block if only one is affected. Damaged points are
  never returned.
- A crash at any moment loses no acknowledged write.
- Files stay readable by later releases.

## Non-goals

- Retention, compaction, and downsampling (Milestone 8). [RFC 0004](0004-merging-segments.md) adds
  compaction without changing the formats.
- Finding series by label. A segment's index is ordered by series key, and nothing more.
- Reconstructing a segment whose index is damaged.
- Protection against someone who can write to the data directory.

## Files

```text
<data directory>/
├── nova.wal                          log 0, or a marker once its data is in segments
├── nova-00000000000000000001.wal     log 1
└── segments/
    ├── MANIFEST                      which segments are live
    ├── MANIFEST.2                    its second copy
    ├── 00000000000000000001.seg
    └── 00000000000000000002.seg
```

A segment's name is its number, padded to 20 digits. Numbers are assigned in ascending order, and
never to a file whose number is present in the directory or the manifest. A file being written has
`.tmp` added to its name. `.tmp` files are never read.

### Conventions

Integers are little-endian. `i64` is two's complement. `f64` is stored as its IEEE 754 bits, so that
every NaN keeps its payload. Checksums are CRC-32 (IEEE 802.3, as in zlib) stored as `u32`.

Timestamps are `i64` Unix milliseconds. A `text` is a `u16` length in bytes followed by that many
bytes of UTF-8.

### Header

Segments and manifests start with the same 12 bytes. This layout is fixed for all versions.

| Offset | Size | Field |
| ---: | ---: | --- |
| 0 | 4 | Magic: `NVSG` for a segment, `NVMF` for a manifest |
| 4 | 4 | Format version, `u32`: 1 for manifests, and 1 or 2 for segments |
| 8 | 4 | Checksum of bytes 0 to 7 |

The checksum distinguishes a damaged version number from a file written by a newer release.

### Segment

This is version 1, which Nova still reads. [RFC 0014](0014-segment-format-2.md) describes version 2, which it writes.
Blocks and columns are the same in both.

```text
header | blocks | index | footer
```

**Blocks** follow each other without gaps, in the order of the index. A block holds 1 to 4,096 points
of one series:

| Size | Field |
| ---: | --- |
| `timestamps_len` | Timestamp column |
| `values_len` | Value column |

Columns are encoded by `nova-compression`. The first byte of a column names its codec, so the segment
format does not depend on which codecs exist. `crates/compression/FORMAT.md` specifies them.

**The index** is a sequence of series that ends where the footer starts. Each series is:

| Size | Field |
| ---: | --- |
| `text` | Metric name |
| 2 | Number of labels, `u16` |
| 2 × `text` per label | Label name, then value, in ascending name order |
| 4 | Number of blocks, `u32`, at least 1 |
| 48 per block | Block entries |

Series are in strictly ascending order of their keys. Keys compare by the bytes of the metric name,
then label by label, by name and then by value. A key whose labels are a prefix of another's comes
first.

Each block entry is:

| Offset | Size | Field |
| ---: | ---: | --- |
| 0 | 8 | Timestamp of the first point, `i64` |
| 8 | 8 | Timestamp of the last point, `i64` |
| 16 | 4 | Number of points, `u32` |
| 20 | 8 | Minimum value, `f64` |
| 28 | 8 | Maximum value, `f64` |
| 36 | 4 | `timestamps_len`, `u32` |
| 40 | 4 | `values_len`, `u32` |
| 44 | 4 | Checksum of both columns |

The blocks of a series are in ascending time order and do not overlap. Timestamps within a block are
strictly ascending.

The minimum and maximum ignore NaN values and order `-0.0` below `0.0`. If every value is NaN, both
are the NaN with bits `0x7FF8000000000000`. The number of points includes NaN values.

Offsets are not stored. The first block starts at byte 12 and each block starts where the previous
one ends. The last must end where the index starts, so an index that disagrees with the file is always
noticed.

**The footer** is the last 16 bytes of the file:

| Offset | Size | Field |
| ---: | ---: | --- |
| 0 | 4 | Length of the index, `u32` |
| 4 | 4 | Checksum of the index |
| 8 | 4 | Checksum of bytes 0 to 7 of the footer |
| 12 | 4 | Magic: `NVSF` |

### Manifest

| Offset | Size | Field |
| ---: | ---: | --- |
| 0 | 12 | Header |
| 12 | 8 | Generation, `u64` |
| 20 | 8 | First log, `u64` |
| 28 | 8 per segment | Numbers of the live segments, `u64` |
| end − 4 | 4 | Checksum of everything after the header |

The generation increases by one with every replacement. The first log is the number of the first log
file that has to be replayed: everything in the logs before it is in the live segments.

Segments are listed in the order they were committed. Where two segments hold a point for the same
series and timestamp, the later one in the list wins. Segment numbers do not decide this, so a merged
segment, which has a new number, can take the place of its inputs.

A manifest lists at most 1,048,576 segments, each at most once.

**Version 2** has one field more, directly after the header: the files that must exist next to the segments, as a `u32`
with one bit for each. Without one of them, the database doesn't open.

| Bit | File |
| ---: | --- |
| 0 | `DELETIONS`, see [RFC 0013](0013-deleting-points.md#files) |
| 1 | `RULES`, see [RFC 0008](0008-data-expiry.md#a-lost-file) |
| 2 | `DESCRIPTIONS`, see [RFC 0009](0009-redis-clients.md#the-file-descriptions) |
| 3 | `GAPS`, notes about points that can't be read, see [Operations](../OPERATIONS.md#repairing-damaged-segments) |

A file is always durable before a manifest requires it, and Nova never deletes it. So a file can exist without its bit, but a
bit without its file means that the file was lost. Every new manifest has the bits of the one before it.

A bit that a build doesn't know is an error with `UNSUPPORTED_VERSION`, like a newer version, and not damage. As long as no
file is required, version 1 is written, and version 2 without any bit is damage.

**Version 3** also has the state of each rollup. [RFC 0019](0019-rollups.md#manifest-next-version) describes it. It is only
written if there are any.

### Times of the segments

The file `TIMES`, next to the segments, says when the points of each live segment are and how many it has. That is for a
segment that can't be read when the copy of its index can't be read either: Nova then knows at least which answers can
lack something. [RFC 0020](0020-backup-and-restore.md#the-times-of-each-segment) says why it is a file of its own.

| Offset | Size | Field |
| ---: | ---: | --- |
| 0 | 12 | Header, with the magic `NVTM` and version 1 |
| 12 | 8 | Generation of the manifest that it was written after, `u64` |
| 20 | 8 | Next number: no segment has had it or a higher one yet, `u64` |
| 28 | 32 per segment | Number `u64`, first and last timestamp `i64`, points `u64` |
| end − 4 | 4 | Checksum of everything after the header |

Nothing needs it. A file that is missing, damaged or of a newer version counts as missing.

## Reading

Opening a segment reads its header, footer, and index. The index stays in memory, and the file is opened
again for every read, so the number of segments isn't limited by open files. Queries find a
series by binary search, then the blocks that overlap the time range, and read each with one
positional read.

Every block that is read is checked against its checksum, decoded, and compared with its index entry:
the timestamps must ascend, and their range, the count, the minimum, and the maximum must match. This
also catches damage that happened before the checksum was computed.

An aggregate can use a block's statistics instead of reading it if the block is entirely within the
time range and nothing newer, in memory or in a later segment, has points in the block's time span.
Otherwise a point counted by the statistics may have been overwritten.

## Writing

Segments and manifests are published the same way:

1. Write the complete file under its temporary name.
2. Synchronize the file.
3. Rename it to its final name.
4. Synchronize the directory.

A crash before step 3 leaves a `.tmp` file. A crash between steps 3 and 4 leaves either that or the
complete file. A partial file never has a final name. A segment is also never written over an existing
one.

A new store writes an empty manifest before it can create a segment. Segments without a manifest
therefore mean that the manifest was lost, which is an error. Treating it as a new database would hide
the data.

### Second copies

The manifest has a second copy, `MANIFEST.2`, and so do `RULES`, `DELETIONS`, and `DESCRIPTIONS` in the data
directory. Each change replaces the first copy as above, and then the second. So both hold the same, or the second is one
change behind. The bytes of both are those of the file, so builds that don't know the copies ignore the second.

- **Reading** takes the intact copy that the file says is newer: the manifest with the higher generation, and
  `DESCRIPTIONS` with more records. Otherwise it takes the first, which is written first. A copy that is found damaged is
  read once more first, after asking the system to forget its cached pages.
- **At a start**, before anything else, every copy that is missing, damaged, or older is written again from the other
  one. A damaged copy is read again after a second and after ten more first, and then kept in `damaged/` before it is
  replaced. A file that has no intact copy, or a copy from a newer version, stops the start, and nothing is changed.
  The log names each copy, and `nova_copies_healed_total` counts them.
- **A backup** has one copy of each file. A database restored from it writes the second at its first start.

This helps against one copy that is damaged or deleted, but not against a disk that confirms writes it never made: it can
lose the newest version of both, which are written milliseconds apart.

## Checkpoints

Moving data from the log to segments needs the log to be split into numbered files. `nova.wal` is
log 0, and later logs are named `nova-<number>.wal` with the number padded to 20 digits. Nothing but
the engine's existing lock on the data directory keeps two processes from using one store.

A checkpoint starts when the points in memory fill a segment, and runs in the background.

A checkpoint that moves the data of logs up to N does this, in order:

1. **Rotate.** Once every write in log N is synchronized, create log N+1 and synchronize the
   directory. New writes go to log N+1 and to new memory. The old memory is sealed. It still serves
   reads.
2. **Write segments** from the sealed memory and publish them.
3. **Release** the sealed memory. Reads now use the segments, which are complete and durable.
4. **Commit** a manifest that adds the segments and has N+1 as its first log.
5. **Delete** the logs up to N.

Step 3 may come before step 4 because the logs still hold everything. Nothing is lost if the commit
never happens: the segments are then orphans, and the logs are replayed.

Checkpoints must commit in the order of the logs they cover, since a later segment wins over an
earlier one.

Step 5 must only happen after step 4 has succeeded, including its directory synchronization. If a
commit fails after the rename, the new manifest is visible but may not survive a power loss. The
store keeps its previous state in that case, so the logs stay and the checkpoint can be repeated.

If any step fails, the engine repeats it later, waiting up to a minute between attempts. Writes go on
until memory is full, and are then refused.

### The marker for log 0

Versions of Nova from before numbered logs only know `nova.wal`. If it were deleted, they would take
the directory for an empty database and accept writes that are lost later. Step 5 therefore replaces
it with a log that holds one frame, whose payload is the two bytes `FD FF`. [RFC 0003](0003-labels.md)
reserves that value. Older versions refuse to open it, although they call it damaged or too new.

### Recovery

1. Open the manifest and every segment in it. A missing or damaged one stops startup.
2. Delete the orphans: segment files the manifest does not list, and `.tmp` files.
3. Delete logs before the first log.
4. Replay the remaining logs in order. There must be no gap, and the first log must exist unless the
   database is new. An unfinished frame may be truncated only if every later log is empty. Rotation
   happens after a synchronization, so anywhere else it is damage. A later log can exist and be empty
   if an attempt to rotate failed and writes to the earlier one continued. "Empty" means that it has no writes:
   since December 2026, every log [begins with 4,108 bytes](0003-labels.md#salted-logs) of its own.

Recovered points go to memory, which wins over segments. If they fill a segment, it is written to disk
during the replay, so a log can be larger than memory. Such segments are committed together once the
whole log is in segments. What recovery does depends on how far the
checkpoint got:

| Crash during or after | On disk | Recovery |
| --- | --- | --- |
| 1, before the rotation is durable | Old manifest, log N, perhaps an empty log N+1 | Replays log N, then N+1 if present |
| 1, completed | Old manifest, logs N and N+1 | Replays both |
| 2, partly written | As above, with a `.tmp` file | Deletes it, replays both |
| 2 or 3, published | As above, with complete orphans | Deletes them, replays both. The data is still in log N |
| 4, before the rename is durable | Either the old or the new manifest, always complete | Old: as above. New: as below |
| 4, completed | New manifest, its segments, logs N and N+1 | Deletes log N, replays N+1 |
| 5, partly deleted | New manifest, its segments, some old logs | Deletes the rest, replays N+1 |

In every row, each acknowledged write is in a live segment or in a log that is replayed. The time
recovery takes depends on the logs since the last checkpoint and on the size of the segment indexes,
not on the number of points ever written.

Replaying a log whose data is already in a segment would also be safe, because writes are upserts and
are replayed in their original order, up to and including the newest.

### Orphans

Opening a store lists orphans and does not delete them. Removing them is a separate call that only
covers files found when the store was opened, so it cannot affect a segment that is being written or
waiting for its commit.

## Failure modes

| Failure | Result |
| --- | --- |
| Damaged block | Reads of that block fail and name the file, series, block, and byte range. Other blocks stay readable |
| Damaged segment header, index, or footer | The segment cannot be opened, so the store cannot either |
| Damaged, shortened, or extended manifest | The store cannot be opened |
| Listed segment missing | The store cannot be opened |
| Unlisted or temporary file | Ignored and reported as an orphan |
| Disk full or failed synchronization | The segment or commit fails. Live data and the logs are unaffected |

Damage to an index costs access to a whole segment. That is accepted because the index is small, and
because a store that started without one of its segments would answer queries with missing data.

A CRC-32 detects any damage confined to four consecutive bytes. Other damage goes unnoticed with a
probability of about 1 in 4 billion, before the comparison with the index entry.

## Compatibility

- A build reads every format version up to the newest it knows, and writes only the newest. A file
  with a newer version is refused with an error that names the version. It is never guessed at.
- Any change to the layouts above increases the version. The header layout never changes.
- A new column codec does not change the segment version. An older build reports a block that uses one
  as having an unknown codec, rather than as failing its checksum. [Codecs added later](#codecs-added-later)
  says what that means for going back to an older build.
- Limits that are checked while reading can be raised but not lowered: the length of names, the number
  of labels, and the points per block. Raising them increases the version, so that older builds refuse
  the file instead of reporting damage.
- `crates/storage/tests/golden/` holds a store for every version, which tests read. Released golden
  files never change.

Until Nova 1.0, a version may be dropped in a release that says so and explains how to migrate.

### Codecs added later

| Codec | Used for | Added |
| --- | --- | --- |
| 8, decimal | Values with few decimal places, and counters | December 2026, before the first release |

A build from before a codec was added still opens the database. This was tried with the decimal codec:

| The older build | Result |
| --- | --- |
| Starts, and accepts writes | Works |
| Counts points, or finds the smallest or largest value | Works where it uses the statistics of blocks |
| Reads the points of such a block, also for sums and averages | Fails with `CORRUPT`, names the file and the block, and says `unknown column codec` |
| Merges a segment that holds such a block | Skips the segment, keeps its file, and reports a failed merge |
| Repairs the database | Leaves the segment as it is |

No data is lost or changed, and a build that knows the codec reads everything again, including what the older one
wrote. Nothing converts blocks back, so anyone who may want to go back needs a copy of the data directory from
before the upgrade.

The decimal codec is only used where it makes a column smaller than every other codec does. If another one is
equally small, that one is used, so that older builds can read the block. Columns of 4,096 values, on an Apple M4:

| Values | Before | Now | Read before | Read now |
| --- | ---: | ---: | ---: | ---: |
| Sensor with one decimal place | 5.35 | 0.52 | 277 | 710 |
| Price with two decimal places | 5.34 | 0.77 | 377 | 780 |
| Counter that grows by 0 to 50 | 1.70 | 0.83 | 325 | 769 |
| Percentage without decimal places, jumping around | 1.49 | 0.90 | 368 | 1,085 |
| Quarter degrees that rarely change | 0.27 | the same | 871 | 871 |
| Average with full precision | 6.16 | the same | 412 | 412 |

Sizes are in bytes for each value, and speeds in million values per second on one core. For the data of
`nova-bench`, timestamps and values together shrink from 2.87 to 1.36 bytes per point for `infrastructure`, from
4.05 to 1.95 for `iot`, and from 6.75 to 1.90 for `financial`. That leaves out names and indexes.

Encoding takes longer, since there is one more codec to try: 5 to 15 nanoseconds for a value instead of 2 to 11,
for the data in this table. The worst case found is whole numbers divided by 10^22, where every number of decimal
places has to be tried: two measurements gave 54 and 65 nanoseconds. Encoding happens in the background, when points
are moved to disk and when segments are merged.

## Security

Lengths and counts in a file are not trusted. Memory use is proportional to the part of the file being
read, apart from decoded columns, which are limited to 4,096 points. Index entries are decoded one at
a time, so a forged count runs out of data instead of reserving memory. The checksums detect
accidents, not tampering.

## Observability

Errors have stable codes: `IO`, `CORRUPT`, `UNSUPPORTED_VERSION`, `MISSING_SEGMENT`,
`MISSING_MANIFEST`, and `INVALID_INPUT`. `verify_segment` reads a whole segment and lists every
damaged block, and `nova-server repair` does that for every live one. The store exposes its generation, first log, live segments, and
orphans.

## Testing

- Files are built by hand from this document and compared byte for byte with what the writer produces
  and with the golden files.
- Every byte of a segment and of a manifest is damaged in turn, and both are cut at every length.
- Files with valid checksums but impossible contents are refused, and forged indexes never cause a
  panic.
- Range reads are compared with a filter over the same points.
- A store is opened with the leftovers of each interrupted step.
- The engine's data directory is copied at every step of several checkpoints, as a crash there would
  leave it. Each copy must recover exactly the acknowledged writes. So must every copy taken at the
  steps of that recovery.
- Every step is made to fail, and must succeed when repeated.
- A real server is killed again and again while it writes segments.

- Losing power is simulated before everything that the engine synchronizes while it writes, moves points to
  disk, merges, and deletes points. Each change to a file or a name that is not synchronized yet can be there or
  not, in combinations. Every state must open without a repair and hold all confirmed writes, labels, and limits,
  but no point whose deletion was confirmed.
  Power is also lost during that recovery, and during the one after the process was killed.

A write that was never confirmed can leave a gap in the log, which needs a repair. The simulation leaves that
out. It also doesn't cover:

- writes that arrive during a checkpoint or merge,
- expiry, which rewrites and deletes segments,
- repairs,
- a synchronization that fails,
- other durability modes than `group`. RFC 0007 covers `fast` with a simpler simulation.

No test cuts the power of a real machine.

This test found three ways to lose confirmed writes, all when a database is opened. Opening now synchronizes the
names in the directories that it relies on, and the descriptions. On a laptop whose disk takes about 4 ms for
each, creating a database takes 28 ms instead of 23, and opening one with 100 logs takes 109 ms instead of 104.
One with 200 segments doesn't open more slowly. Writes, checkpoints, and merges synchronize as often as before.

## Rollout

1. The formats and the store, as a library. This is done.
2. Numbered logs, and checkpoints in the engine. This is done.
3. Commands that list, check, and repair segments: `nova-server segments` and `nova-server repair`. This is done.

An existing database has only `nova.wal` and no `segments` directory. Opening the store creates an
empty manifest with 0 as its first log, so the existing log is replayed in full once and moved to
segments by the first checkpoint.

## Alternatives considered

**A byte offset into the log instead of a log number.** The log would not need to be split. But
removing the start of a file means rewriting it, and a crash between the commit and the rewrite leaves
an offset that no longer fits the file. Offsets also change when `nova-server repair` removes damaged
frames. Either could skip acknowledged writes. Whole files can be deleted in one step.

**One file per series.** Simple to read, but a checkpoint of 100,000 series would synchronize 100,000
files.

**An index at the start of the file.** It would have to be written before the blocks it describes, so
either the whole segment would be held in memory or the file written twice.

**A checksum and a description next to each block.** This would allow blocks to be recovered without
an index. It repeats the series key or a reference to it in every block, for a case where a backup or the
remaining replicas are a better answer. It can be added in a later version.

**Memory-mapped files.** Mapping needs `unsafe` code, which Nova forbids, and a read error or a
truncated file becomes a signal that ends the process instead of an error. Positional reads can be
shared by threads and fail normally. They have not been compared in a benchmark yet.

**Deriving the live segments from the directory.** Without a manifest, a checkpoint with several
segments could not become visible in one step, and the position in the log would need a file of its
own anyway.

**An append-only manifest.** Adding a record is cheaper than rewriting the list. With 8 bytes per
segment, rewriting costs little, and one complete file is easier to check and to recover.

**SQLite, RocksDB, or Parquet.** Each would bring a much larger format and dependency than the problem
needs, and make Nova's durability depend on code it does not control.

## Unresolved questions

- 4,096 points per block is a starting value. It has to be confirmed with benchmarks.
- Every live segment keeps its index in memory, which counts toward the memory limit. Merging segments
  keeps the indexes small, but very large databases need them to be read on demand.
- Whether to store a sum per block, so that averages can skip blocks too. [Version 2](0014-segment-format-2.md) of
  the format answered this: it stores sums, and RFC 0002 defines the order of the additions.
