# RFC 0004: Merging segments

- Status: implemented in `crates/engine` and `crates/storage`
- Roadmap: Milestone 8

## Problem

Every checkpoint adds a segment ([RFC 0001](0001-segment-storage.md)). Their number grows with the
database, and with it three costs:

- Each segment's index stays in memory and repeats the key of every series. With many series, the
  indexes fill the memory limit in the end, and writes are refused.
- A read looks at every segment that has points in its time range.
- A series with few points per segment has many tiny blocks, which compress badly.

Points that were replaced by later writes also stay on disk forever.

## Goals

- The number of segments depends on the logarithm of the database's size, up to a size from which
  segments are no longer merged.
- Each point is rewritten only a few times.
- A crash or a failure at any moment loses no acknowledged write and never brings back a replaced
  value.
- Merging never refuses or holds up writes, except that they wait for a merge instead of being refused when
  memory is full. Reads that started before a merge finish correctly.

## Non-goals

- Retention, downsampling, and deleting points.
- Keeping indexes out of memory.
- Repairing damaged segments.

## Design

### Which segments are merged

Only segments that follow each other in the manifest are merged, because that order decides which of
two points with the same series and timestamp is newer.

A segment's level is the base-8 logarithm of its file size, rounded down. From the oldest segment on,
take everything up to the last segment of the highest level. If that is at least 8 segments, the
first 8 of them can be merged. Then do the same with the segments after those. If there are several
candidates, the last one is merged first, because it is the smallest.

A merge therefore takes 8 segments of one level, and any smaller ones between them. The result is
usually one level higher, so a point is rewritten about once per level. Once nothing can be merged,
there are at most 7 segments for each level.

Segments of at least 512 MiB are finished. They are not merged again, and separate the segments on
either side of them. This limits a merged segment to 4 GiB.

### Merging earlier when memory is short

The index of every segment is in memory. It takes 32 bytes for each of its series, and 64 for each block. The keys are
shared with the index of all series, so they don't take up memory for every segment. With many series, the 7 segments
of each level can still take up more memory than there is, and nothing but a merge frees it.

So segments are merged earlier once the index of all series and the indexes of segments take up three quarters of
`max_memory_bytes`. The rest has to be enough for the points of one segment and for its index. Any 2 to 8 segments
that follow each other can then be merged, unless one is finished. What a merge frees is an
entry for each series that neighboring segments have in common, and the blocks that it fills up. Nova chooses the merge that frees the most memory
for each byte that it writes. It doesn't start one that frees less than 1/64 of the limit.

A write that finds no room for its points or its new series waits for this. It is refused once there is nothing left to
merge, or merging fails.
Until something changes, further writes are refused at once and start no work. Every merge leaves at least one segment
less, so this always ends.

A failed merge is tried again after a pause, which doubles up to an hour. If writes find no room, one of them starts the
next attempt sooner: after 10 seconds, or after as long as the failed attempt took if that is more.

Points are rewritten more often this way: about 3 to 6 times instead of once or less, by a calculation with
100,000 to 500,000 series.

### Writing the merged segment

The merge walks through the inputs' series in key order, and through the blocks of each series in time
order. It holds one block of each input, the block being written, and the new index in memory. Where
several inputs have the same timestamp, it keeps the point of the last one. Every block is checked
against its checksum when it is read, and written again in blocks of 4,096 points.

The file format does not change.

### Putting it in place

1. Write the merged segment under a temporary name.
2. Publish it under a new number, as RFC 0001 describes.
3. Commit a manifest that lists it in the place of its inputs.
4. Let new reads use it.
5. Delete each input once no read uses it any more.

| Crash during or after | On disk | Recovery |
| --- | --- | --- |
| 1 | A `.tmp` file | Deletes it |
| 2 | The complete segment, not listed | Deletes it |
| 3, before the rename is durable | Either manifest, and every file | Deletes whichever files are not listed |
| 3, completed, or later | The new manifest, and some of the inputs | Deletes the inputs |

In each case, the manifest lists either all the inputs or the merged segment. Both hold the same
points, except for those that were replaced.

### Giving way

Merges run on the thread that moves points from memory to disk. After each block, or each series if
that is shorter, the merge checks whether there are points to move, and moves them first. Those
segments are added after all others, so the merge can go on afterwards. It gives up if the engine
closes or if moving points fails.

## Failure modes

| Failure | Result |
| --- | --- |
| Disk full, or another I/O error | The merge is discarded and repeated after a wait, which doubles from 1 second to 1 hour. Writes and reads are not affected, except that the unfinished file takes up space until it is discarded |
| The manifest cannot be written | All files are kept, and only this step is repeated |
| Damaged block in an input | The merge is discarded, a warning names the block, and the segment is left as it is until the next start. Segments on both sides of it are still merged |
| An input cannot be deleted | It is an orphan, and the next start deletes it |

A merge needs free disk space for its result, at most as much as its inputs take. That is up to 4 GiB.

## Compatibility

Builds since RFC 0001 was implemented can open a database with merged segments.

## Observability

`INFO` reports the number of segments. Each merge is logged at the `debug` level, and each failure as a
warning. While writes are refused because memory is full, a warning once per minute says how much the series, the
indexes of segments, and the points take. The error says the same.

## Testing

- Merging random segments gives the same points as writing them to an ordered map, bit for bit.
- The data directory is copied at every step, as a crash there would leave it. Each copy must recover
  exactly the acknowledged writes, and so must copies taken during that recovery.
- Every step is made to fail, and must succeed when repeated.
- A merge is paused while points move to disk, and a read is held open across a merge.
- With little memory, writes go on far beyond the point where the indexes of unmerged segments would fill it, and
  answers are those of an engine with much memory. With too many series, writes are refused without endless work.
- A real server is killed again and again while it merges, and must catch up afterwards.

The simulated loss of power in RFC 0001 covers merges too.

## Measurements

On an Apple M4 laptop, 8 million points of 20,000 series were written to 80 segments and then opened
by builds that merge a different number of segments at a time. Reads fetched all 400 points of one
series.

| Segments merged at a time | Segments left | Memory | Disk | Median read |
| --- | ---: | ---: | ---: | ---: |
| Never merged | 80 | 526 MB | 157 MiB | 0.86 ms |
| 4 | 2 | 23 MB | 29 MiB | 0.10 ms |
| 8 | 3 | 29 MB | 31 MiB | 0.10 ms |
| 16 | 5 | 41 MB | 34 MiB | 0.12 ms |

With 64 clients writing 10 points at a time, throughput was the same within 2% for all four, even with a
segment for every 20,000 points. Merging 32 million points took about 11 seconds while 64 clients kept
writing 1% to 3% fewer points, with a longest pause of 20 to 28 ms, compared with 37 ms without merging.

Merging 8 at a time is a compromise: 4 would rewrite each point more often, which matters once a
database is larger than in these tests, and 16 would leave more segments to read.

## Alternatives

**Merging in a thread of its own.** A merge would never wait for a checkpoint, but both would change the
manifest at the same time. One thread is simpler, and merging is many times faster than writing.

**Levels without overlap, as in LevelDB.** Reads would look at fewer segments, but every point would be
rewritten more often. Points mostly arrive in time order, so segments overlap little to begin with.
This has not been measured.

**One segment for each period of time.** This makes retention cheap, since whole files can be deleted.
It needs segments to be split when they are written, and is left to the change that adds retention.

**Copying full blocks without decoding them.** This would save processor time, but decoding also checks
that the points match the index.

## Open questions

- Indexes of finished segments still grow with the database, at about 64 bytes for 4,096 points and
  the key of each series for each segment. Very large databases need them to be read on demand.
- The limit of 512 MiB is a starting value.
- Merging has no limit on its disk or processor use. It has not affected writes in measurements on a
  fast disk, but it might on a slow one.
