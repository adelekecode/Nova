# RFC 0008: Data expiry

- Status: implemented in `crates/engine`, `crates/storage`, `crates/protocol`, and `crates/server`
- Roadmap: Milestones 6 and 8

## Problem

Nova keeps every point forever. Most metrics are only interesting for days or weeks, so the disk fills up with
data that nobody reads. Series that nothing writes to anymore keep their place in the index and count towards
the limits, so a database whose containers come and go stops accepting new series in the end.

## Goals

- Points older than a limit disappear, and their disk space is freed, without anyone deleting them.
- One limit for the whole database, and others for some series, which can be changed while the server runs.
- No mistake in a setting or a clock deletes data at once.
- Writes don't get slower.

## Non-goals

- Deleting points or series by command, which is issue N-19.
- Rolling old points up into averages. The stored rules leave room for that.
- Limits on the number of points or on the size of a database.

## Limits

A limit is `forever`, or a whole number with a unit: `ms`, `s`, `m`, `h`, `d`, `w`, or `y` (365 days). Zero is
refused, since it could be meant as either extreme. A point is expired once its timestamp is older than now
minus the limit.

- **The default limit** is the setting `retention`, which is `forever` unless it is set.
- **Rules** are limits for the series that match a selector, such as `cpu{env="test"}`. The command `RETENTION SET`
  stores them in the database. They take precedence over the default.

If several rules match a series, the one with the most conditions applies, since it was made for fewer series.
Of those with as many, the one that keeps points for longer applies, so a tie never deletes more. There can be
1,000 rules, with 100 regular expressions in all of them.

| Command | Answer |
| --- | --- |
| `RETENTION` | `RETENTION <default> <count>`, followed by the selector and limit of each rule |
| `RETENTION SET <selector> <limit>` | `OK`. Changes the rule if there is one with the same conditions |
| `RETENTION REMOVE <selector>` | `OK`, or `UNKNOWN_RULE` |

A rule is durable and in effect when the command returns. It also applies to points that exist already.

## Reads and writes

Reads leave out expired points from the moment they expire, by the system's clock. This doesn't depend on
whether they were deleted. A query calculates the limit of each series once, when it starts.

A point that has already expired when it is written is accepted, and never visible. Refusing it would make
clients that send old data again fail for the whole batch.

## When points are deleted

Hiding can be undone, but deleting can't. So points are only deleted if all of this holds:

- **Nothing changed recently.** The clock hasn't been set and no rule was changed for `expiry_delay_ms`, 10 minutes
  by default. This also counts from when the server starts. The clock counts as set if it moves 60 seconds more
  or less than a second clock that can't be set.
- **There are newer points.** For deleting, "now" is never later than the newest point in the database. A clock
  that is a year ahead hides everything, but doesn't delete what is recent compared with the newest point.
  Timestamps of writes that were refused because [the disk is full](0012-full-and-slow-disks.md#on-a-full-disk) count
  as well.

The second condition has two consequences. If nothing is written to the database anymore, expired points stay
hidden but their files remain. And one point with a timestamp in the far future makes it useless, so only the
first one protects then.

Raising a limit, or removing a rule, makes every point visible again that wasn't deleted yet. Points that the new
limit keeps are never deleted after the command returned: right before files are replaced, the limits and the clock
are checked again, and a result that relied on old ones is thrown away. A change of a rule waits for that moment.

## How points are deleted

The background thread that moves points to disk looks for expired ones every minute:

1. **Segments in which every point has expired** are removed from the manifest, all in one step, and their files
   are deleted. This reads nothing, and works for damaged files and on a full disk too.
2. **A segment in which some have expired** is written again without them. This costs disk traffic, so it
   happens if at least half of it has expired, or if any point has been expired for 24 hours.
3. **Merges** leave expired points out, since they write every point anyway.

If one segment can't be written again, the others still are. Moving points from memory to disk goes first, also in
between. Segments of any size are covered, including those that are too large to be merged. Disk space is therefore
freed at most 24 hours, the delay, and a few minutes after points expire. If expired points are a large share,
it is minutes. Points in memory are moved to disk after 24 hours if anything can expire, so that they are
covered too.

Replacing a segment follows [RFC 0004](0004-merging-segments.md): the new file is complete and synchronized before
one change of the manifest swaps it for the old one. Reads that started earlier keep the old file until they
end.

### No markers for deleted points

Databases often write tombstones, which say that older values are gone. Nova doesn't need them here, because it
removes values in order. If a point was written twice, two segments can hold different values, and reads use the
newer one. If that one were deleted first and the limit raised later, the older value would be back, although it
had been replaced. So before anything is removed from a segment, the same time of the same series is removed
from every older segment, or in the same step. If an older one is damaged and can't be written again, the newer one waits, until
everything in the damaged one has expired.

### Series

A series without any points leaves the index, and no longer counts towards the limits. A series to which a write
is being stored stays, and leaves if that write fails.

## Stored rules

The file `RULES` in the data directory, with numbers in little-endian order:

| Part | Contents |
| --- | --- |
| Header, 12 bytes | `NVRL`, the version 1 as a `u32`, and the checksum of both, as in [RFC 0001](0001-segment-storage.md) |
| Each rule | The limit in milliseconds as a `u64`, where 0 means forever. The length of the selector as a `u32`, and its text |
| End | CRC-32 of all rules as a `u32` |

Every change writes a new file and swaps it in, and then does the same for its [second
copy](0001-segment-storage.md#second-copies) `RULES.2`. Without the file, there are no rules. If both copies are
damaged, the server doesn't start, because guessing a rule could delete data. The same is true if a file that existed
is [missing](#a-lost-file), so a backup has to include it.

**Version 2** has several kinds of entries. It is only written if it is needed, so that earlier builds can open every
other database. After the header come 8 bytes that are 0. Each entry then starts with a byte for its kind:

| Kind | Contents |
| --- | --- |
| 1 | A rule, as in version 1 |
| 3 | The default limit in milliseconds as a `u64`, where 0 means forever. It comes last |

[RFC 0019](0019-rollups.md#rules-next-version) describes the others.

The default limit is whatever the server was started with, and isn't stored. Only a [restored
database](0020-backup-and-restore.md#points-that-have-expired) has one, which applies if the setting isn't given.

## Failure modes

| What happens | Result |
| --- | --- |
| A crash while points are deleted | The manifest lists either the old segment or the new one. No expired point becomes visible, and no other is lost |
| The clock jumps ahead | Reads hide points until it is corrected. Nothing is deleted for the delay, and then only what is expired compared with the newest point |
| The clock jumps back | Expired points that still exist are visible again until it is corrected |
| A limit is too short by mistake | Points are hidden. Raising it within the delay loses nothing |
| `retention` is missing at a restart | Points that still exist are visible again, and nothing expires except by rules |
| The disk is full | Whole segments are deleted, also with [no space left](0012-full-and-slow-disks.md#the-reserve). Writing others again waits until there is room |
| `RULES` is lost | The server doesn't start, with `MISSING_RULES`, [see below](#a-lost-file) |
| A change of a rule can't be stored | The command fails, and the earlier rules stay. If even that can't be made certain, either may be found after a restart |
| A segment is damaged | It can't be written again, and is deleted once every point in it has expired |

### A lost file

Without `RULES`, only the default limit would apply, and points that a rule kept for longer would be deleted after the
delay. So the manifest says that the file must exist, and `DESCRIPTIONS` too, which has the limits of single series.
Everything that uses limits checks this before it changes anything, including `nova-server repair`.

- **The first change of a rule** writes the file first, and then the manifest. If that fails, the rule still counts, since
  it is durable. The next manifest records it then, and until that, a loss wouldn't be noticed.
- **Databases that have the files already** get it with the next manifest that is written anyway. Opening one changes
  nothing.
- **The only way to start without the file** is `nova-server repair --without RULES --apply`, which puts an empty one in its
  place. A setting of the server would stay in the configuration and hide the next loss. A file that exists is never replaced,
  even if it is damaged. There is no such option for `DELETIONS`, since deleted points would be visible again. The
  rollups in `RULES` are given up too. The manifest forgets them before the empty file is written, so that the file is
  still missing after a crash in between, and can be given up again.

## Compatibility

Nothing expires unless a limit is set. Databases without `RULES` work as before, and segments don't change. With the first
rule, the manifest gets [version 2](0001-segment-storage.md#manifest), so **earlier builds refuse to open the database**.
They would show expired points that weren't deleted yet.
`INFO` has the new fields `retention` and `retention_rules` after `durability`.

## Observability

- `/status` shows the default limit and the number of rules.
- `nova_points_expired_total` and `nova_series_expired_total` count what was removed.
- Rewriting segments counts as merging, in `nova_merge_duration_seconds` and the metrics next to it.
- `nova_points` includes expired points until they are removed.

## Security

A limit deletes data after the delay, so setting one needs the right `admin` of [RFC
0010](0010-passwords-and-encryption.md). Without a password, everyone who can connect has it. The limits on rules and
on regular expressions bound what matching costs.

## Testing

- Random writes, limits, restarts, and steps of time are compared with a model, while every few steps of the
  background thread fail. No expired point may be visible, no other may be missing, and every visible value
  must be the one written last.
- The database is copied at every step of deleting, and each copy is opened, as after a crash.
- The clock is set forward and back, and rules are changed, right before the delay ends.
- Four threads write to series that expire between their writes.
- A real server deletes points with its own clock.
- `RULES` has a fuzz target, and random round trips with damage.
- Limits and the clock are changed while points are being removed, writes fail while their series expires, and the
  disk is full for everything but deleting.
- Expiry was broken on purpose in 28 ways, to see whether a test notices.

## Measurements

On an Apple laptop with other programs running, so these are rough. Four clients wrote batches of 10 points for 8
seconds, while 9 of 12 million points expired in four segments of which each had some to keep.

| Durability `group` | Points per second | 99 % of writes within | Longest write |
| --- | ---: | ---: | ---: |
| Nothing expires, two runs | 4,065 and 4,000 | 13 and 17 ms | 33 and 49 ms |
| 9 million points are removed, two runs | 4,011 and 4,010 | 16 and 20 ms | 25 and 24 ms |

Removing them took about a second, and the database shrank from 84 to 22 MiB. With `fast`, where writes don't wait
for the disk, runs of the same kind differed by more than the two kinds did, so no effect could be seen.

Many series that expire at once do cause a pause. The index is cleaned up in one go, and writes and reads wait for
that: in a separate test with 400,000 series, up to 166 ms, and the slowest write took 256 to 387 ms. Expect two to
three times as much with a million.

## Alternatives

- **Divide segments by time,** so that only whole files have to be deleted. It makes every late point start a file
  of its own, and different limits for series in the same file still need rewriting. It can be added later for
  databases where rewriting costs too much.
- **Store the default limit in the database too.** A setting is easier to review and to repeat on other machines,
  and Redis does the same.
- **Refuse expired writes.** See [above](#reads-and-writes).
- **Trust the clock.** Other databases do, and a machine that starts with a wrong one can lose everything.

## Open questions

- How a large index can be cleaned up in smaller steps. Series are removed from it in parts, so that writes go on in
  between. But once more than half of its entries are of removed series, it is cleaned up in one step.
