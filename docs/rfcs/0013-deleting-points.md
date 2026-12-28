# RFC 0013: Deleting points and series

- Status: accepted on 14 December 2026, and implemented
- Roadmap: Milestone 6 (issue N-19)

## Problem

A wrong value can be replaced by writing it again, but it can't be removed. Neither can a time range that a broken
sensor filled, or the series of a machine that no longer exists. Expiry ([RFC 0008](0008-data-expiry.md)) only
removes what is old.

## Goals

- Delete one point, a time range, or a whole series. It stays deleted after a restart, a crash at any step, a merge,
  and a repair.
- A deletion applies to everything written before it and to nothing written after it, even at the same timestamp.
- A query sees all of what a deletion removes, or none of it.
- The values are gone from Nova's files within 24 hours, except from the logs that are kept for replicas or for
  restores.
- Databases that delete nothing are as fast as before, and earlier builds can still open them.

## Non-goals

- Undoing a deletion.
- Deleting by value, such as everything above 100.
- Removing points from backups, or from the copies that `nova-server repair` keeps.
- Removing points from the logs in `kept-logs/`, which came later, for [replicas](0021-replication.md#keeping-logs) and
  for [restores](0020-backup-and-restore.md). They go by size and not by age, so they can have deleted points for
  longer.
- `TS.DEL` for Redis clients. See [Open questions](#open-questions).

## Commands

| Command | Deletes |
| --- | --- |
| `DELETE <series> <start-ms> <end-ms>` | The points of exactly this series from start to end, including both |
| `DELETE <series> ALL` | Every point of exactly this series |
| `DELETE MATCHING <selector> <start-ms> <end-ms>` | The same range in every series that the selector matches |
| `DELETE MATCHING <selector> ALL` | Every point of these series |

`cpu` is one series for `RANGE` and `WRITE`, but every series of that metric for `QUERY`. For a command that can't be
undone, that difference has to be visible, hence the word `MATCHING`. A whole series needs the word `ALL`, so a
forgotten range is an error. `MATCHING` as the first word is always the keyword, never a metric with that name:
`DELETE MATCHING 1 2` is refused instead of guessing.

`nova-cli` takes no relative times here, because `-1h now` would be a later range than in the query before it. Its Tab key
doesn't offer `ALL` or `MATCHING` before their first letter was typed.

The answer is `OK` once the deletion is durable and in effect, whatever the [durability mode](0007-durability-modes.md)
is. It is also `OK` if there was nothing to delete, so a deletion can be repeated. To see what a deletion would
remove, use `QUERY` with the same selector and range first. `LIST SERIES` is no replacement, because it also knows labels
from `TS.CREATE`, and so it can find more or fewer series ([RFC 0011](0011-listing-names.md#what-counts-in-a-list)).

| Error | Reason |
| --- | --- |
| `INVALID_RANGE` | The start is after the end |
| `INVALID_METRIC`, `INVALID_LABELS`, `INVALID_MATCHER`, `INVALID_REGEX` | As for other commands |
| `DELETION_LIMIT` | Too many deletions wait to be carried out, see [Limits](#limits). The message says after about how many seconds to try again |
| `CHECKPOINT_FAILED` | Too many segments in memory wait for the disk, and the last attempt to move them there failed |
| `IO` | The deletion couldn't be stored. In rare cases it still takes effect, see [Failure modes](#failure-modes) |

## Design

In short: a deletion starts a new log, so everything before it is in older files and everything after it is in newer
ones. It is then stored in a small file, `DELETIONS`. Reads hide the points from then on, and the background thread
leaves them out of every file that it writes, and later writes the rest again.

### Accepting a deletion

While it holds the lock that writes need, a deletion does this:

1. **Cut.** If the active log has any writes, start the next one, and seal the points in memory. This is what already
   happens when memory is full ([RFC 0001](0001-segment-storage.md#checkpoints)).
2. **Store.** Write `DELETIONS` with the new deletion, the number of the now active log, and the next number that a
   segment can get.
3. **Apply.** Add it to the list in memory, under the lock that queries use to capture their view.

The engine can take several deletions at once. They share one cut, one write of `DELETIONS`, and one step in which they
apply, and mean the same as if they came one after the other. Each is checked by itself, against the list with those
before it. One that is refused gets its error, and the others go on. With replication, the log gets a record of each, and
they become durable [in one step](0021-replication.md#two-places-for-one-change).

### What it applies to

A stored deletion has two numbers, and nothing else has to be recorded about files:

| Points | The deletion applies if |
| --- | --- |
| In a log, or in memory, where each segment knows the log that it came from | The log's number is lower than that of the **first log** |
| In a segment on disk | The segment's number is lower than that of the **first segment** |

Every confirmed write is in a log before the first one, or already in a segment. Later writes go to the first log or
one after it, and never into the points that were sealed.

Every segment that is started after a deletion leaves its points out, whether it is written from memory, merged, or
repaired. Its number is the next free one, so it is not lower than the first segment, and the deletion doesn't apply
anymore. A merge that was started earlier has a lower number. Its result may contain deleted points, and they stay
hidden. Taking the number and the list of deletions is one step that no deletion can come between.

Numbers never go back. After a crash, files that are not in the manifest are deleted, and their numbers could be free
again. So when a database is opened, the next number is at least the first segment of every stored deletion.

### Reads

A read takes the list of deletions together with the segments, at one moment. For each series, it calculates which
ranges are hidden in which segments:

- A block with only hidden points is not read.
- A block with some hidden points is read, and they are left out. Its stored minimum, maximum, and sum include them,
  so they are not used.
- An older value of the same point stays hidden too, because it is in an older segment or log.

Finding the deletions of a series is one lookup by its name, and one comparison with each selector that names its
metric. For queries with many series, this happens before the memory is locked. Only the deletions that were added in
the meantime are compared under the lock.

### Removing the points

The background thread that removes expired points ([RFC 0008](0008-data-expiry.md#how-points-are-deleted)) also does
this. A segment is

- **deleted** if all of its points were deleted or have expired. This reads nothing, so it works for damaged files and
  on a full disk too.
- **written again** if at least as much of it was deleted as is left, if one of its deletions is 23 hours old, or if
  deletions have reached half of any [limit](#limits).

The thread looks for such segments once a minute, and at once when half of a limit is reached or a deletion is refused.
If a look for room frees less than a tenth of every limit, for example because a segment is damaged, the next one waits
for its minute, or for as long as the last one took if that is more. Otherwise a client that goes on deleting would keep
the disk busy with the same segments. There is one look at a time, and writes go on beside it. While it writes segments
to make room, it takes finished deletions off the list each time that they are a tenth of a limit, since every time
writes the whole list.

Merges leave deleted points out as well. A deletion is **finished**, and leaves the list and the file, when the log that
was active before it is no longer needed, and no segment that it applies to has a block of its series in its range.

The 23 hours count from when the deletion was accepted, by the system's clock. If the clock is earlier than that, it was
set back, and the segment is written again at once. A deletion that includes earlier ones replaces them, but
keeps the time of the first, so repeating a deletion never delays it.

A series without any points leaves the index, so it no longer counts towards the limits. What a Redis client stored
about it with `TS.CREATE`, such as its labels, stays.

### Limits

Every read has to consider the deletions that wait, and the whole file is written for each one.

| What | Most |
| --- | --- |
| Deletions that wait | 10,000 |
| Of these, with a selector | 1,000 |
| Regular expressions in all selectors together | 100 |
| Length of all series and selectors | 4 MiB |
| Segments in memory that wait for the disk | 8. A deletion waits for them without the lock that writes need, with it only after 4 tries, and is refused with `CHECKPOINT_FAILED` if the last attempt to write one failed |

Beyond the others, a deletion is refused with `DELETION_LIMIT`, and nothing changes. The message estimates when there is
room, from the time until the next look and how long the last one for room took, between a second and 5 minutes.

## Files

`DELETIONS` is in the data directory. All integers are little-endian.

| Size | Field |
| --- | --- |
| 12 | Magic `NVDL`, version 1, and checksum, as for [all files](0001-segment-storage.md) |
| | For each deletion, oldest first: |
| 8 | First log that it doesn't apply to |
| 8 | Number of the first segment that it doesn't apply to |
| 8 | When it was accepted, in Unix milliseconds |
| 8, 8 | First and last deleted timestamp |
| 1 | 0 for one series, 1 for a selector |
| 4 | Length of the next field |
| | The series or selector, as text |
| 4 | CRC-32 of all deletions |

It is replaced like the manifest: written under another name, synchronized, renamed, and the directory synchronized.
Then the same happens to its [second copy](0001-segment-storage.md#second-copies) `DELETIONS.2`.
The numbers of logs and segments never decrease from one deletion to the next. Anything else is damage.

**The manifest gets [version 2](0001-segment-storage.md#manifest)** when a database has its first deletion. It names the
files that must exist, as it does [for limits](0008-data-expiry.md#a-lost-file). The file is written first, so there is
never a manifest that needs a missing one. It stays required even if no deletion waits anymore, since the file then exists and is empty.

## Failure modes

The manifest, the logs, and `DELETIONS` are three files that can't be changed in one step, so their order matters.

| Event | Result |
| --- | --- |
| A crash before `DELETIONS` is replaced | The deletion never happened. The client has no answer |
| A crash after that | The deletion is in effect, whether or not the client got the answer |
| A crash while points are removed | The manifest lists either the old segment, in which they are hidden, or the new one |
| A crash before a finished deletion leaves the file | It is found again, applies to nothing, and is removed again |
| `DELETIONS` can't be written | The client gets an error, and the points stay visible. On a full disk, this first uses [the space that is kept for that](0012-full-and-slow-disks.md#the-reserve) |
| The directory can't be synchronized afterwards | The client gets `IO`, and the points stay visible. The file may have the deletion, see below |
| `DELETIONS` is damaged | The server doesn't start, and names the file. Deleted points would be visible otherwise |
| `DELETIONS` is missing, but needed | The same, with `MISSING_DELETIONS` |
| The last log is missing | The server starts and notes it like any [missing log](../OPERATIONS.md#a-damaged-log). New writes go to a log with a higher number, since those with a lower one would be deleted |
| A segment is damaged | It can't be written again, but its points stay hidden. `nova-server repair` leaves them out |
| The disk is full | Deletions are accepted, and whole segments can be deleted. Writing one again waits [until there is room](0012-full-and-slow-disks.md#on-a-full-disk). The points stay hidden, possibly for longer than 24 hours, and `/status` says that something waits |

**A deletion that failed but may be stored** must not take effect for only some of its points. Segments that are written
from then on have a number that says that it was carried out, but they still contain the points. So the file is
written again without it before the manifest changes in any way. If that fails as well, points stay in memory and in
the logs until it works. If the process ends before that, the deletion can take effect at the next start, for exactly
the points that it would have removed. COMMANDS.md says so. This also holds for deletions that were stored together:
the file has all of them or none, so all get the error, and each can take effect at the next start.

## Compatibility

- Databases without deletions don't change, and earlier builds can open them.
- With the first deletion, the manifest has version 2. Earlier builds refuse it with `UNSUPPORTED_VERSION`, and change
  nothing. They would show deleted points again.
- **Backups must include `DELETIONS`**, and be copies of one moment, as for all files. Older backups still have the
  points.
- `nova-server repair` needs the file too. A segment that it writes again gets a new number, so deleted points are left
  out for good, and don't count as lost.

## Observability and security

| Metric | Meaning |
| --- | --- |
| `nova_deletions_total` | Deletions that were accepted |
| `nova_deletions_waiting` | Deletions whose points may still be in a file |
| `nova_points_deleted_total` | Points that were removed from memory and files because of a deletion |
| `nova_series_deleted_total` | Series that were removed with the last of their points |
| `nova_command_duration_seconds{command="delete"}` | Time until a deletion was answered |

`/status` shows how many deletions wait. Each one is logged with its target and range. `nova_points` and `nova_series`
include deleted points until they are removed.

A point that was deleted and has expired counts as either of them, never as both.

**Anyone who can connect can delete everything**, at once and for good. That is new: a limit only deletes after a delay.
The same clients can already replace every value, so a [password](0010-passwords-and-encryption.md) matters as much as
before. Separate rights are part of N-18.

Names of series can be personal data too. They leave the segments and logs together with the last of their points, and
`DELETIONS` when the deletion is finished. What `TS.CREATE` stored about a series stays until there is a command to
remove that.

"Gone" means that no file of the database has the values. An SSD or a filesystem with snapshots can keep the old
content of freed space for longer.

## Testing

- Random writes, deletions, limits, restarts, crashes, and failing steps agree with a map in memory, for points and for
  aggregates. At the end, no segment has a deleted value.
- A value is written, deleted, and written again at the same timestamp, with every combination of a move to disk, a
  merge, a restart, or a crash between these steps.
- The database is copied at every step of storing and carrying out deletions, and each copy is opened. The steps of
  that recovery are copied and opened in the same way.
- Deletions arrive in the middle of a merge, and while queries of many series are running.
- Losing power is [simulated](0001-segment-storage.md#testing) before every synchronization, with deleted points in the
  log and in segments. Confirmed deletions stay, and nothing else is gone.
- Storing a deletion fails at each step, followed by writes and a crash.
- The same for deletions that are stored together: after a crash, a start finds all of them or none.
- Files that don't belong together are refused.
- Fuzzing reads `DELETIONS` and manifests of both versions.
- Planted mistakes, such as hiding points before the file is stored, taking the number of a segment too early, or
  using it twice, each make a test fail.

### Measurements

On an Apple laptop with other programs running, so the numbers are only rough. One thread wrote batches of 100 points as
fast as it could for 15 seconds, and waited until each was on disk. Another deleted points at the same time.

| Deletions per second | Write, median | Write, 99% | Write, longest | Deletion, median |
| --- | --- | --- | --- | --- |
| 0 | 15 ms | 30 ms | 69 ms | |
| 1 | 11 ms | 36 ms | 117 ms | 45 ms |
| 9 | 10 ms | 58 ms | 97 ms | 28 ms |
| 18, as fast as one client could | 11 ms | 52 ms | 105 ms | 55 ms |

Without other work, a deletion took 20 ms. Most of that is synchronizing two files and their directory.

Reading one million points in 1,000 series, with deletions that were spread over all series and not carried out yet:

| Deletions that wait | `SUM` of everything | Last point of each series | `RANGE` of 100 points |
| --- | --- | --- | --- |
| 0 | 27.1 ms | 2.7 ms | 0.02 ms |
| 100 | 27.6 ms | 2.7 ms | 0.02 ms |
| 4,900 | 30.1 ms | 3.4 ms | 0.02 ms |
| 314 with selectors | 29.9 ms | 5.7 ms | 0.03 ms |

### A possible next step

While it holds the lock that writes need, a deletion synchronizes the disk several times: the new log and its directory,
and both copies of `DELETIONS` with their directory. With replication or an archive of logs, the end of the old log and
the deletion's record in the new one come before `DELETIONS`. Otherwise the old log is synchronized [in the
background](0012-full-and-slow-disks.md#a-new-log-without-waiting). On 2026-12-24, `nova-bench --flood churn`, a debug
build on an Apple laptop for 3 seconds, deleted about 18 times a second with `DELETE MATCHING ... ALL`, and the 95th
percentile of the other clients' writes rose to 60-70 ms. A release build hasn't measured this yet.

Storing `DELETIONS` after the lock is released would leave writes waiting only for the new log and the record. A start
would then have to carry out a deletion whose record isn't the only change of its log, because writes could follow it
before `DELETIONS` is stored. Redis's `UNLINK` takes a key out at once and frees its memory in a thread of its own,
with nothing to synchronize but its command in the log.

## Alternatives

- **Deletions as records in the log.** They would be ordered by themselves, and need no new log. But segments don't
  know which part of a log they came from, earlier builds would stop at the record, and logs would have to be kept until
  all points are gone. A file of its own was also the simplest to check.
- **A number of the first deletion for each segment, in the manifest.** It is an equivalent design. It needs a new
  layout of the manifest for every database, while comparing the numbers of the segments needs nothing.
- **Markers in segments**, as LSM databases have them. They would have to be merged with the points, and every reader
  and every check of a segment would have to know them.
- **Writing every affected segment again before answering.** Deleting one point could rewrite 4 GiB, and writes or the
  client would have to wait.
- **One command without `MATCHING`**, in which `cpu` means either one series or all of a metric. Either choice
  surprises someone, and the surprise can't be undone.
- **Answering with the number of deleted points.** They would have to be read and compared with newer values first,
  which can take as long as a large query. `QUERY ... COUNT` does that.

## Open questions

- **Should `TS.DEL` be supported?** It answers with the number of points, which Redis clients may rely on. It would
  need that count, or a wrong one.
- **Should there be a delay in which a deletion can be undone**, as for expiry? It would contradict deleting data
  because someone has to, and needs another command.
- **Should `nova-server repair` be able to start a new `DELETIONS`?** If the file is lost and there is no backup, a
  database can't be opened. A new one would show the points that were still waiting to be removed.
