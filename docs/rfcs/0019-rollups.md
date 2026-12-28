# RFC 0019: Rollups

- Status: accepted on 14 December 2026. [Part 1](#rollout-of-part-1), [part 2](#part-2-reading-by-name), and the
  commands of [part 3](#part-3-tscreaterule) are implemented, and [COMMANDS.md](../COMMANDS.md#rollups) describes
  them. Part 3 was compared with Redis 7.4.7 and RedisTimeSeries 1.12.6 on 24 December 2026, see
  [below](#compared-with-redis). The [decisions](#decisions) were made by the owner
- Roadmap: Milestone 8 (issue N-22)

## Problem

Points that are a month old are rarely needed one by one, but their minimum, maximum, and average per minute often
are. Without rollups, there is only the choice between keeping every point and losing everything. A query over a year also
has to read every point of that year.

## Goals

- Nova keeps summaries per period by itself, for longer than the points they come from.
- A value in a rollup is what a query over the points would return for that period. As [for any
  query](0002-query-semantics.md#sum-and-average), the last bits of a sum can depend on how the points are stored.
- No point is deleted before it is in every rollup that needs it, unless someone deletes it with `DELETE`.
- A point that arrives late, or replaces an older one, corrects the rollup if it arrives within the time that its
  points are kept.
- Deleted points are gone from the rollups too.
- A crash at any step neither skips a period nor counts anything twice.
- A full disk still recovers by itself once data expires.
- Databases without rollups are as fast as before.

## Non-goals

- Rollups of rollups. Several rollups of the same points do the same: one per minute and one per hour.
- Using rollups by itself when a query asks for points that have expired. A query says which rollup it wants.
- Summaries that combine several series into one. `QUERY … BY` does this when reading.
- Periods that depend on a time zone or a calendar, such as months.

## Parts

Each part is worth merging on its own:

1. **Rollups that work.** Rules, values that are calculated and corrected, own limits, and points that wait for
   their rollup before they expire. Each function is read under a name of its own, such as `cpu:1m:max`.
2. **Easy to read.** `QUERY cpu:1m …` with every function, also `AVG`, and including the latest minutes, which are
   calculated from the points.
3. **More.** `TS.CREATERULE` for Redis clients, and rates and other functions.

## Rules

| Command | Answer |
| --- | --- |
| `ROLLUP` | `ROLLUPS <count>`, followed by each rule and its state |
| `ROLLUP SET <selector> EVERY <width> [OF <function>,…] [KEEP <limit>] [AS <name>]` | `OK` |
| `ROLLUP REMOVE <name>` | `OK`, or `UNKNOWN_ROLLUP` |

For example, this keeps points for a week, a value per minute for a year, and a value per hour forever:

```text
ROLLUP SET cpu EVERY 1m KEEP 1y
ROLLUP SET cpu EVERY 1h
RETENTION SET cpu 7d
```

- **The width** uses the units of [RFC 0008](0008-data-expiry.md), from `1s` to `31d`. Periods are the buckets of
  [RFC 0002](0002-query-semantics.md#buckets), so they are aligned to timestamp zero.
- **The functions** are `MIN`, `MAX`, `SUM`, and `COUNT`. All four are kept if none are given. The average isn't
  one of them, because averages of averages are wrong. It is calculated from the sum and the count.
- **The limit** is how long the values are kept, `forever` if it isn't given. It belongs to the rule. Neither the
  default limit of the database nor a rule of `RETENTION` applies to rollups.
- **The name** is the metric and the width if it isn't given, such as `cpu:1m`. With the function, a name can
  have at most 512 bytes more than the metric of its series, because of the
  [labels that it is stored with](#names-that-get-longer).

The values are ordinary series with the labels of the series they come from. The metric is the name and the
function: `cpu:1m:max{host="web-01"}`. The timestamp is the start of the period. They are stored, compressed,
merged, and queried like all others. Labels that a Redis client gave a series with `TS.CREATE` aren't part of its
name, so rules can't select by them, and the values don't have them.

With the same name, `ROLLUP SET` can only change the limit. Anything else is refused with `ROLLUP_EXISTS`, since
the values would no longer fit together.

| Also refused | Code |
| --- | --- |
| There are series already whose metric is the name, or the name with a function. Or it is too long | `ROLLUP_NAME` |
| The selector is for the values of another rollup | `INVALID_ROLLUP` |
| More than 100 rollups, or more than 100 regular expressions in all rules | `RULE_LIMIT` |
| The values of all series that exist now [wouldn't fit](#what-it-costs) | The code of the limit, such as `SERIES_LIMIT` or `SERIES_MEMORY_LIMIT` |
| The disk has too little space for writes, since a new rollup has much to write | `DISK_FULL` |
| `WRITE`, `DELETE`, or `RETENTION SET` for the values of a rollup or its name | `ROLLUP_OUTPUT` |

The last row holds for every protocol. Prometheus has names with colons too, for its recording rules. If it sends a
series whose name a rollup has, only that series is refused, as RFC 0017 describes.

**A new rollup covers what is there already.** It starts with the first period that lies entirely within the limit for
the points when the rule is created. Until it has caught up, its values are hidden, and `ROLLUP` shows how far it is.
Nova doesn't know which points an earlier, shorter limit has removed. Right after a limit was raised, some of the old
periods therefore only have what is left.

**Removing a rule keeps the values.** They become ordinary series. So that the default limit doesn't delete them,
the same step adds rules for `RETENTION` with the limit that they had. From then on, deleting points of `cpu`
doesn't change them anymore.

### Kept forever

This is the default, and the documentation has to say clearly what it means:

- `retention` and `RETENTION SET` don't shorten it. Who has to delete data after some time, for example for legal
  reasons, needs `KEEP`. The sum over a period with one point is that point.
- **Series that come and go add up.** If a server has a new name every day, its points expire and their series
  leaves the index. Its four series in the rollup stay, and count towards the limits forever. With 1,000 new names
  a day, `cpu:1m:max` reaches the usual limit of 100,000 series for a metric after 100 days. `KEEP` solves this,
  and `ROLLUP` and `/status` warn from 80% of any limit on.

### What it costs

Each function is a series of its own, and counts towards the limits of the index. With all four, one rollup turns
100,000 series into 500,000. How many points it adds depends on the width:

| Interval of the points | Width | Values for 1,000 points, four functions |
| --- | --- | ---: |
| 1 second | 1 minute | 67 |
| 10 seconds | 1 minute | 667 |
| 10 seconds | 1 hour | 11 |

A width of a few points saves little, so the documentation recommends at least 30 points per period.

**Memory is the larger price.** A series takes about 0.6 KB in the index, and its name again in every segment that
has points of it: 0.6 KB with version 1 of the format, and 0.4 KB with version 2. With 100,000 series, all four
functions, and five segments, that is 0.25 + 5 × 0.17 = 1.1 GB for one rollup. The usual limit is 2 GiB for
everything, and above three quarters of it, segments are
[merged earlier](0004-merging-segments.md#merging-earlier-when-memory-is-short), which rewrites points more often. So:

- `ROLLUP SET` calculates this for the series that exist, and refuses a rollup that doesn't fit, with the limit to
  raise.
- New series for values meet the same limits on series and memory as those of clients, which refuse what doesn't fit.
  How fast they are created isn't limited, as it isn't for clients: a rollup that is catching up rests as long as it
  works, and the memory is what has to be protected.
- [Measurements](#cost) decide whether segments have to share names with the index before part 1. That would save more
  than half of this memory.

## How values are calculated

### Always from the whole period

**A value is never added to. It is always calculated again from all points of its period,** and written over the
one that was there. So it doesn't matter how often that happens, or in which order. Late points, replaced values,
and repeated work after a crash are all the same case, and nothing can be counted twice.

Values that don't count in queries don't count here: the markers with which Prometheus ends a series (RFC 0017). A
period that only has markers has no value. If it had one before, because a marker replaced its only point, then a
marker is written over each of its values. Reads leave it out, so nothing else has to know about this.

**This rule has to be in queries before the first rollup is stored.** Values that were calculated without it can't
be corrected once their points have expired.

### Which periods

A thread of its own does this, `nova-rollup`. It follows the segments on disk. New ones are always added at the end
of the list, so for each rule it is enough to know how many at the start are done.

It works in rounds. Each takes the segments that aren't done yet, up to 16 of them. For every series in them that
the rule selects:

1. Take the periods that the blocks of the series in these segments touch.
2. Capture a view of the database, together with the [frozen time](#which-points-can-expire) of the rule and the
   [deletions](#deleting-points). Leave out the periods before the frozen time.
3. Read all points in the other periods, from all segments and from memory, as a query would see them. One
   difference: expired points that still exist count too.
4. Calculate the functions and write the values through the same path as any write, in batches. If a deletion of
   these points was accepted since step 2, the batch is refused, and the thread goes back to step 2.

When all series are done, the thread makes the log durable, and the manifest records that the segments are done.
The first step matters with the durability `fast`: otherwise, losing power could lose the values, but not the
note that they exist. Only the background thread changes the manifest, as before, so it does that for this one.

A point that arrives in the meantime is in a later segment, whose turn comes later. A period that two rounds touch
is calculated twice, with the same result or a better one.

**A round only starts once a period has ended** since the last one. Otherwise, a rollup with one value per day
would read the whole day again every few minutes. In this way, each period is usually read once. There are two
exceptions: while a new rollup catches up, and while the disk is low and expired points wait for the round. Then it
starts right away.

### How fast

With a rule, points that it selects stay in memory for at most 10 minutes, instead of until memory is full. Then
they move to disk, and the rollup follows. This makes more small segments, which are merged as usual. Since
`max_segment_age_ms` came, all points move to disk 10 seconds after they arrive by default, so the 10 minutes and the
15 minutes below only matter if that is set to 0. Otherwise a value usually appears within a minute.

Each rule has a **complete time**: every point that arrived before it is in the rollup. It is

- now, if every segment is done and no points of the rule are in memory,
- otherwise the moment when the last segment that is done was closed for writes. For segments from before a
  restart, that moment isn't known, so the time stays as it was until all of them are done.

Reads never take it as later than the newest timestamp in the database, in case the clock is ahead. In part 1, they
hide periods that end after it. So a value appears once its period is over, up to 15 minutes later, and not half
finished. If nothing is written to the database anymore, its last period stays hidden. Before points of a period are
removed, its value is shown in any case, since it can't be calculated from then on. A late point corrects its
period in the next round, so within the width of one period and 15 minutes.

In part 2, `QUERY cpu:1m` calculates the periods after the complete time from the points. Earlier periods that got
points since are calculated from the points too, or old points of one series would be missing until the next round
once another series has newer ones. Which periods these are isn't kept for each series: the points that a rollup
lacks are in memory, or in the segments that it isn't done with, so a read finds the periods there. It looks for them
only if one of these has a point from before the complete time. Memory keeps the frozen time and the number of done
segments of each rollup next to the list of segments, so that a read sees all three as they belong together. Periods
before the frozen time keep their stored values. However many of these periods there are, and however far apart, a read
goes through each block once for all of them, and what it calculates for them counts toward the limits of the query.

### On a replica

The values reach a replica as writes. After those of a round, the primary writes a **record of the finished round**
into its log, which replicas store like every change: the values of this rollup have every change up to a position in
the stream. Both servers have the same changes at the same positions, but their segments don't end at the same ones.
So each server notes for a new segment at which position it ended, and a replica is done with those of its segments
that end at or before the position in the record. It takes over the complete and the frozen time as well. From then on,
the same code answers queries on both: it reads what the values have, and calculates from the points what came later.
A replica that becomes the primary goes on from there, and calculates only what came after the last record.

| Size | Field of the record |
| ---: | --- |
| 1 | 9, the kind of the [command](0021-replication.md) |
| 4 and variable | Length and text of the name |
| 8 | The position after the `ROLLUP SET` that added the rollup, `u64`, or 0 if the primary doesn't know it |
| 8 | The position that the values cover, `u64`, or 0 if the primary doesn't know it |
| 8 | The complete time, `i64` |
| 8 | The frozen time, `i64` |
| 1 | 1 if no deletion before the record waits for values of this rollup, otherwise 0, or if the record doesn't say |

- **The name alone doesn't say which rollup it is**, since one can be removed, and another one set with its name. Its
  position in the stream does, and `RULES` keeps it. A record that doesn't fit the rollup of the replica changes
  nothing, and neither does one about a rollup that the replica doesn't have, or about changes that come after the
  record. The next changes are stored as ever.
- **The primary writes it with the log locked**, after it has looked whether the rollup is still the same. So in the
  log, it always comes between the `ROLLUP SET` and the `ROLLUP REMOVE` of its rollup.
- **There is one for each round** that finished segments, about 50 bytes and the name. A primary that started again
  doesn't know where its earlier segments ended, so its first record comes with the next segment. The records of all
  rollups that finished together go into the log with one write.
- **A rollup whose series get no points** gets one once its last period with points has ended, since a replica hides the
  values of that period until then. After that, it gets one only when its complete time has moved on by an hour, or by a
  period if that is longer, and never past the newest point of the database. Until then, nothing more can expire. These
  records go into the log with the next points that a client writes, so they need no synchronization of their own, and a
  server that gets no writes writes none. A command or a new log before that drops them, because they are about the time
  before.
- **Only servers with replication** write them, and note positions in `RULES`. If a rollup is older than that, neither
  the primary nor its replica knows its position, and the name is enough: a record always comes before a later change.
- **Until the first record**, after a start, with a new copy, or when a primary has become a replica, a replica goes by
  its manifest. That says with which segments the rollup was done when the last record came, the copy was made, or the
  server was the primary itself. What came later is calculated from the points. A replica must not take a stored value
  for complete because newer points have arrived: a round also stores the period that hasn't ended, which then has only
  a part of its points. A start also finds the records in the logs that it replays.
- **An older primary writes no records.** Queries of the rollup are still right on its replicas, but read all points in
  their range that came since the last record or copy, instead of the stored values. That grows with every hour, up to
  the retention of the points, and a query can reach the limit on scanned points. The values of single functions, such
  as `cpu:1m:max`, stay hidden from the last period that is known to be complete on. Both end with the upgrade of the
  primary, in the round after it.
- **After a deletion**, the last field says that the primary has calculated the values again that it removed, and that
  they came before the record.

## Which points can expire

[RFC 0008](0008-data-expiry.md) stays as it is for reads: a point that is older than its limit is hidden at once.
For **deleting** points of a series that a rollup selects, four conditions are added:

1. **The segment is done** for every rule that selects the series.
2. **Whole periods only.** The time before which points are deleted is rounded down to the start of a period, and
   the earliest of these counts if there are several rules. So with a limit of one hour and a width of one day,
   points stay on disk for up to two days longer, since the next round has to come first as well.
3. **Nothing that could still be on its way.** The time is calculated from the complete time of the rule, if that
   is earlier than the clock. A point that was within the limit when it arrived is therefore in the rollup before
   anything of its period is deleted. The complete time alone says that only while the clock never goes back. So
   segments also note the earliest time that the clock had when one of their points arrived, and it counts as well for
   each segment that the rule isn't done with. After a restart, or if that time is still to come, nobody knows when
   the points arrived. Then their own timestamps count.
4. **No period that waits** to be calculated again after a [deletion](#deleting-points).

Since segments are done soon after their periods end, points that are a week old practically never wait. They do
wait if the rollup is still catching up, or can't be written. `/status` says so then.

**On a replica,** the same conditions hold with what the [records](#on-a-replica) of its primary say, so that it has
the points if it becomes the primary before their values have arrived. There are two exceptions:

- **Before the first record of a rollup**, its points don't wait. An older primary never sends one, and they would stay
  forever.
- **If the disk is almost full**, room goes first. A primary calculates the values at once then, but a replica can't make
  its primary do that.

In both, points can go whose period the replica would otherwise calculate itself. **The stored value then counts**,
also if other points of the period are left, since its primary calculated it from all of them. Removing points moves
the frozen time in the same change of the manifest, and only periods that lie entirely after it are calculated. That
includes the period that the limit of the retention falls into.

**Periods that a deletion cut** are different, since the deletion removed their stored value, and the one that becomes the
primary calculates them from what is left. So their points always wait on a replica too, also before the first record.
That takes at most two periods for each series, rollup and deletion, and what expires after them meanwhile. If the disk is
almost full, everything else goes first. If that isn't enough by the next look, a minute later, the replica takes these
periods off its list, says so in its log, and only then lets the points go. It has to, since it takes no values from its
primary until there is room. From then on, it calculates nothing for them: their values come from the primary, and if it
becomes the primary before that, they have none. Redis replicas evict nothing by themselves either, and take more memory
than their limit instead.

A record of a quiet rollup waits for the next points of the primary. So if the primary gets none for long, the last points
that expired can stay on the disk of a replica until then. Reads don't show them. If a replica has such points, and hears
nothing about their rollup for two periods, and at least a day, its `/status` says so.

**The frozen time.** Once something of a period was deleted, its value can't be calculated again: the result would
only cover what is left. So each rule has a time before which values never change anymore. It is raised to the time
before which points are deleted, in the same change of the manifest that deletes them.

**If series of one rule have different limits, the shortest counts for all.** With 30 days for `cpu` and 12 hours
for `cpu{env="test"}`, a rollup of `cpu` can't be corrected anymore after 12 hours, although most points are still
there. The same happens if a Redis client creates one series with a short `RETENTION`. The documentation recommends
a rollup for each limit, such as `cpu{env="test"}` and `cpu{env!="test"}`. `ROLLUP` shows the frozen time.

| A point arrives | In the rollup |
| --- | --- |
| While its period is open | Yes |
| Late, but within the shortest limit of the rule | Yes, with the next round. Not if a limit was shorter before and the period is frozen since then |
| Older than that | Only if nothing of its period was deleted yet. Otherwise it is counted in `nova_rollup_late_points_total` |
| Any time, if points are kept forever | Yes |

To add old data later, set the limit for points to `forever` before the import, and create a new rollup with
another name afterwards. The documentation shows the steps.

## On a full disk

[RFC 0012](0012-full-and-slow-disks.md) promises that a full disk recovers by itself once data expires. Rollups add
conditions to that, so they could prevent it. This is why they don't:

- **Values may be written below the second limit,** until half of it is left, 256 MiB for most disks. Otherwise,
  the last points before the disk was full would never get into the rollup. Their segments would never be done, so
  nothing would expire anymore. Writes of clients are still refused, so there is only this last round to write,
  which is small. That space is there for moving points from memory to disk, so this goes first, and the round waits
  for it.
- **The complete time goes on.** Without writes, there are no new segments. If it stood still, condition 3 would
  stop every deletion. But once everything is done and memory has no points of the rule, nothing can be on its way.
  As in RFC 0012, the timestamps of refused writes count as well.
- **The round doesn't wait for its period to end,** or a width of 31 days could keep the disk full for that long.

One case remains. If a new rollup is still catching up and half of the second limit isn't enough for its values,
then points wait for it, and the disk stays full. `/status` says so, with both ways out: make room, or
`ROLLUP REMOVE`.

## Deleting points

This is about `DELETE` (RFC 0013). Someone who deletes points expects that they are gone from the averages too.

- **Periods that lie entirely in the deleted range:** their values are deleted as well, in the same step. This also
  works if the points have long expired.
- **Periods that are partly in it:** for each series, at most the first and the last. Their values are deleted in
  the same step, and calculated again from what is left. Until that is done, the deletion stays in its list, so a
  crash can't forget it, and these periods have no value.
- **Periods that are partly in it and frozen:** this can't be corrected. The command is refused with
  `ROLLUP_FROZEN`, deletes nothing, and names a range that works: the next larger one that consists of whole
  periods of every rule concerned. If there is none, it names `ALL`. Redis refuses this too.

**Only the server that a client asks refuses it.** A replica carries out whatever its primary accepted, as Redis replicas
do, and so does a start with a deletion that its log has. Each server removes expired points at its own pace, so a replica
can lack points of such a period that its primary still has. Then it removes the values of the period as well, but doesn't
note that they have to be calculated again, since what it has left would give a wrong value, and nobody would notice. The
primary calculates the new value and sends it as a write after the deletion. Until then, the period has no value on the
replica, which says so in its log, once for each deletion. Other periods that the same deletion cut wait as usual.

If the replica becomes the primary before the value has come, the period keeps none. So a primary that hands over in a
planned promotion first calculates what deletions have removed, for at most 2 seconds, while it still accepts writes.
Which periods a server can calculate is decided while the files are locked, in the same step that stores the deletion, so
it always fits the points that are there.

Deleting a whole series always works, and removes all of its values from rollups.

Whether a period is frozen is checked under the lock with which files change, so that points can't expire in
between. Rules only count if they have values for a series that the command selects.

**A value that is being calculated must not bring deleted points back.** A deletion applies to everything that was
written before it. But a value that was calculated before it, and is written after it, would count as new, and
stay. Hence [step 4 of each round](#which-periods): batches of values and deletions take the same lock, and each
batch knows the last deletion that it has seen.

## Crashes

| A crash during or after | On disk | Recovery |
| --- | --- | --- |
| Creating a rule, before `RULES` is replaced | No rule | The client had no answer |
| Creating a rule, completed | The rule, without any state in the manifest | Starts from the beginning |
| Calculating, or writing some of the values | Some values | Does the whole round again, and writes the values again |
| Writing all values | All values. The segments aren't done | The same |
| Recording that the segments are done | Either manifest | The same, or goes on with the next round |
| Deleting expired points | Either manifest. The frozen time is in the same one | As in RFC 0008. The frozen time always fits the points |
| `DELETE`, completed | The deletion, with the periods to calculate again | Calculates them again |
| Writing the values of these periods | The same, and some or all values | The same. They are newer than the deletion, so it doesn't apply to them |
| Removing a rule | The rule is first marked as removed in `RULES`, then its state leaves the manifest, then the rule leaves `RULES` | Goes on with the next of these steps. A removed rule never starts again, because it would replace values whose points are gone |

## Files

Each of these files is only written in its new version if a database uses rollups. Other work may need a new
version of them as well. Whoever comes second takes the next number, and keeps what the one before added.

### `RULES`, next version

Version 1 only has limits. In version 2, the header is followed by the next free number for a rollup (`u64`), or 0 if
there are none, and then by entries that each start with their kind (one byte). They are in the order of their kinds:

| Kind | Fields |
| ---: | --- |
| 1 | A limit, as in version 1 |
| 2 | A rollup, see below. They are in the order of their numbers |
| 3 | The default limit of a [restored database](0020-backup-and-restore.md), `u64`. At most one |
| 4 | Where a rollup was added: its number, `u64`, and the position in the stream of replication after its `ROLLUP SET`, `u64`. Only with replication, in the order of the numbers |

| Size | Field of a rollup |
| ---: | --- |
| 8 | Its number, `u64`. Not used again as long as there is any rollup |
| 1 | 1 if it is being removed, otherwise 0 |
| 8 | Width in milliseconds, `u64` |
| 8 | Limit in milliseconds, `u64`, where 0 means forever |
| 8 | When it was created, `i64`, but not later than the newest point at that time |
| 4 | Functions, `u32`, one bit each: 1 `MIN`, 2 `MAX`, 4 `SUM`, 8 `COUNT`, and 16 `AVG` for an output of 1 |
| 1 | What the output is, 0 for a name with the labels of the source, 1 for one series of part 3 |
| 4 and variable | Length and text of the selector |
| 4 and variable | Length and text of the name |

The checksum stays at the end. Unknown bits, kinds, or outputs are an error.

### Manifest, next version

Version 3 starts like version 2, with the files that the database needs. `RULES` is always one of them. The number of
segments (`u64`) is now in front of their list. The state of each rollup follows it, up to the checksum, in the order
of their numbers:

| Size | Field |
| ---: | --- |
| 8 | The number of the rollup, `u64` |
| 8 | How many segments at the start of the list are done, `u64` |
| 8 | The complete time, `i64`. Afterwards it only goes on in memory, until the manifest changes for another reason |
| 8 | The frozen time, `i64` |

It has to be in the manifest, because merges and expiry change the list that these numbers refer to.

**Every rollup in the manifest must be in `RULES`.** Otherwise, the server doesn't start (`MISSING_RULES`): the
file is from another time, and without the rollup points would expire that it still needs. That the file was lost is
[noticed already](0008-data-expiry.md#a-lost-file). Rules are created in `RULES`
first and leave it last, so a crash never leads to this.

### `DELETIONS`, next version

In version 2, each deletion has a second list after its own fields, so that it stays one entry, with one selector:

| Size | Field |
| ---: | --- |
| 4 | Number of rollups, `u32` |
| 4 and variable | For each: length and text of its name |
| 4 | Its functions, as in `RULES` |
| 8, 8 | First and last deleted timestamp of the values, both `i64` |
| 1 | What has to be calculated again: 1 for the first period, 2 for the last one, 3 for both, 0 for none. 4 more if the rollup is into one series of part 3, whose key the name is then |

Giving each output an entry of its own would need no new version. But with four functions and three rollups, one
deletion would take 13 of the 1,000 places for selectors, and 13 of 100 regular expressions.

The entry is finished when the conditions of RFC 0013 hold for the values too, and nothing has to be calculated
again. `nova-server repair` has to know the list as well, or it would bring back values.

### Names that get longer

`cpu:1m:count` is longer than `cpu`. When this was written, a metric had at most 255 bytes, which `ROLLUP SET` could
check. RFC 0016 replaced that with one limit for the name and all labels together, 12,288 bytes. Then it depends on
the labels of each series, and a series at the limit would have values that are too long to be stored.

So Nova may write up to 512 bytes more for its own values, and **everything that reads has to accept 12,800
bytes**: the log, segments, `DESCRIPTIONS`, and clients. A point then needs at most 13,336 of the 16,384 bytes of a
frame in the log. RFC 0016 has to include this from the start, because a reader that only knows 12,288 would take
such a log for damaged.

### Merges

Segments that are done and those that aren't are never merged with each other, for any rule, nor are those that are
being worked on. All others are merged as before. The numbers of segments that are done are adjusted in the same
change of the manifest.

This also holds for the merges that free memory. They still find enough: each rule splits the list of segments in only
two places, so what is on either side can be merged.

## Failure modes

| What happens | Result |
| --- | --- |
| The disk is full | [See above](#on-a-full-disk) |
| The index is full | New series for values are refused, as for clients. All other series go on: the thread continues with later segments, and remembers in memory what it has done. The segment with points of the refused series isn't done, so its points and all later ones wait before they expire. `nova_failing{task="rollup"}` is 1, and `/status` names the limit to raise and the two ways out, `KEEP` and `ROLLUP REMOVE` |
| Memory is full | The thread tries again later, as a client would |
| A block of points is damaged | Periods that need it are skipped and keep the value that they had. This is logged and counted. All others go on. Queries for these points fail anyway |
| A damaged segment is repaired | What is done stays done, so the values still include the points that were lost. Only if another point of such a period arrives late, its values are calculated from what is left |
| The clock jumps ahead | Reads don't go beyond the newest point. Periods can become visible before they are complete only if timestamps are ahead too. Nothing is deleted early, as in RFC 0008 |
| The clock is set back | Rounds go on by the new time at once. Points that arrive from then on are in the rollup before anything of their period is deleted, even if the complete time is still to come |
| `RULES` is damaged | The server doesn't start, as before |
| The server was off for a month | Points from the logs are first put into the rollups, also if they expired meanwhile, and then deleted |

## Part 2: Reading by name

`cpu:1m` can be used like a metric in `QUERY`, through every protocol:

```text
QUERY cpu:1m{region="eu"} <start> <end> AVG EVERY 3600000 BY host
```

| Function | Calculated from |
| --- | --- |
| `MIN`, `MAX` | The smallest minimum, the largest maximum |
| `SUM`, `COUNT` | The sum of the sums, the sum of the counts |
| `AVG` | The sum of the sums, divided by the sum of the counts |
| `RATE`, `FIRST`, `LAST`, and points | `NOT_IN_ROLLUP` until part 3 |

- `EVERY` must be a multiple of the width. Otherwise, the error says which widths work.
- A period counts if it starts in the range, and then as a whole. A query over points can cut a period, but a
  rollup can't.
- All rules of RFC 0002 for NaN, infinity, and groups hold, because they allow results to be combined in this way.
- The last bits of a sum can differ, since each stored sum has been rounded once: by at most 3 × 2⁻⁵² times the sum
  of the absolute values, as for stored sums of blocks. There is one exception. If a total passes the largest
  float, about 1.8 × 10³⁰⁸, it becomes infinite and stays so, and which totals there are depends on the periods.
  One of the two results can then be infinite or NaN and the other one finite.
- A function that the rule doesn't keep is refused with `NOT_IN_ROLLUP`, which names those that it has.

PromQL (RFC 0018) finds the series of part 1, such as `cpu:1h:max`, like any others. But it looks back for 5
minutes only, so a rollup with a wider period needs a window, such as `max_over_time(cpu:1h:max[1h])`. The start of
a period is its timestamp, where Prometheus uses the end in its own recording rules.

## Part 3: `TS.CREATERULE`

`TS.CREATERULE <source> <destination> AGGREGATION <aggregator> <width> [<align>]` becomes a rollup from exactly one
series to exactly one other, with one function. The `1` in the field for the output stands for that. It needs part
2, because Redis clients expect a value as soon as its period is over.

| | Redis | Nova |
| --- | --- | --- |
| Names | Both keys have to exist | The same. The name of the destination is used as it is, without a function |
| How long values are kept | `RETENTION` of the destination | The same. It becomes the limit of the rule |
| Points from before the rule | Not included | The same for this command: it starts with the first period after the newest point of the source, [decision 7](#decisions) |
| A destination with points | Allowed, with a warning that the data can disagree | Allowed if all of them are older than the first period of the rule, [decision 8](#decisions) |
| Late points, all points still there | Calculated again | The same |
| Late points, some already expired | Calculated from what is left | The value stays as it is |
| A rule on a destination | Refused | The same |
| Writing to the destination | Allowed, with a warning in the documentation | Refused |
| `avg` | The average is stored | The same, and the same warning: it can't be combined into wider periods |
| Aggregators | 15 | `avg`, `sum`, `min`, `max`, and `count` at first. Others get a clear error |
| `align` | Any | Only 0 at first |
| NaN | Left out, also by `count` | As in RFC 0002. Documented as a difference |

### Compared with Redis

On 24 December 2026, the same commands went to Redis 7.4.7 with RedisTimeSeries 1.12.6 and to Nova. They agree on
what `TS.RANGE`, `TS.GET`, and `TS.MGET` show of a destination, with and without `LATEST` and with `AGGREGATION`, on
points with old timestamps that are written after a rule on an empty source, and on the words of each refusal of
`TS.CREATERULE` and `TS.DELETERULE`. They differ in these, as decided:

- A point that is written after the rule into a period from before it gives that period a value in Redis, from all its
  points, also those from before the rule. In Nova, that period has no value.
- Redis accepts a destination with any points, and mixes them with the values. Nova refuses a point that isn't older
  than the first value.
- Redis deletes the rule when the destination is deleted. Nova refuses to delete it.
- Redis accepts any `alignTimestamp`, and more aggregators. Nova refuses them as not supported.
- `TS.INFO` of Redis also has `memoryUsage`, `chunkCount`, `chunkSize`, `chunkType`, `ignoreMaxTimeDiff`, and
  `ignoreMaxValDiff`, and `duplicatePolicy` is nil unless it was set. Nova leaves those out, and its policy is `last`.

The rows about Redis come from its documentation for `TS.CREATERULE`, `TS.ADD`, and `TS.DEL`. Nova's behavior has
to be compared with a real Redis before this part is accepted. Each such rule is one of at most 100 rollups, which
can be too few for people who come from Redis, where every series needs its own.

**Rates** need more than one number per period. To combine periods, the increase within each, and its first and
last point have to be kept. That is five more functions, so they should only be kept if asked for.

## Compatibility

- Nothing changes without a rollup. Files are then written as before.
- **Going back** isn't possible while there are rollups: earlier builds refuse the files as too new, and change
  nothing. That is intended, since they would delete points that a rollup still needs. After `ROLLUP REMOVE` for
  each, it works again.
- Names such as `cpu:1m:max` are ordinary metric names. If one is already in use, `ROLLUP SET` is refused instead
  of mixing them.
- `ROLLUP SET` and `REMOVE` need the right `admin` of [RFC 0010](0010-passwords-and-encryption.md), and `ROLLUP`
  needs `read`.
- A backup needs `RULES`, `DELETIONS`, and the manifest from the same moment, and no segment may be recorded as done
  while its values are only in a log. [RFC 0020](0020-backup-and-restore.md#what-belongs-together) has the details.

## Observability

- `ROLLUP` shows for each rule its complete time and its frozen time, or how many segments are left while it
  catches up. `/status` shows the same, and whether points wait for a rollup before they can expire.
- `nova_rollup_lag_seconds{rollup="cpu:1m"}`, the age of the complete time.
- `nova_rollup_points_total`, `nova_rollup_late_points_total`, and `nova_rollup_skipped_periods_total`.
- `nova_failing{task="rollup"}`.

## Security

Whoever can create a rule can multiply the number of series and make the server read all points of a metric. Limits
on rules and series bound this. One thread reads one series at a time, as a stream, so it needs little memory.

## Cost

To be measured before part 1 is merged, with 1, 10, and 100 thousand series and one and three rollups:

- **How much memory it takes** over days, with the segments that this makes, and how often points are rewritten because
  memory is short. This is the largest risk.
- How many points per second the server stores, and its slowest writes, with and without rollups.
- How long the thread needs for a round with a million points. It should be much less than it takes to write them.
- How long a new rollup takes for 100 million points, and what queries and writes notice of it. While it catches
  up, the thread should rest as long as it works.
- How much space the values take.

Writes don't do any more work, except for a look at the metric's name to refuse writes to rollups.

## Testing

- **Random writes, late points, replaced values, markers, deletions, limits, steps of time, merges, and restarts**
  are compared with a simple model. It keeps every point forever, and knows which were expired when they arrived,
  and which were deleted. Each period must have the value that a query over the model's points returns.
- **Combining:** for random points, any wider `EVERY` over a rollup is compared with the same query over the
  points.
- The data directory is copied at each step of the table about crashes, and each copy is opened. With `fast`,
  what wasn't synchronized is removed from the copy.
- Points expire while their rollup is held up by a full disk, a full index, or a damaged block.
- **A really full disk recovers** with a rollup of each width, as RFC 0012 tests it without one.
- A deletion arrives between reading the points of a period and writing its value. No file may have the deleted
  value 24 hours later, also not as a sum over one point.
- A late point arrives right before, during, and after its period is deleted.
- Rules are created, changed, and removed during all of this, and while the thread works.
- The new versions of the files get golden files, random damage, and fuzz targets. A manifest and a `RULES` that
  don't fit together are refused.
- Things are broken on purpose, to see whether a test notices: the order of the manifest and the log, the frozen
  time, rounding down to whole periods, the complete time for expiry, and the check for deletions before a value is
  written.

## Rollout of part 1

Each step is a pull request of its own:

1. `crates/query`: calculate all four functions in one pass, and prove that combining them is right.
2. `crates/storage`: the new versions of `RULES`, the manifest, and `DELETIONS`.
3. `crates/engine`: the thread, the conditions for expiry, deletions, and the rules for merging. This is the
   largest step.
4. `crates/protocol`, `crates/server`, and `crates/cli`: the command, metrics, and documentation.

Step 1 has no effect for users. Steps 2 and 3 can't be used without step 4. Before step 3, `DELETE` has to be
merged, and queries have to leave out the markers of RFC 0017.

## Alternatives

**Adding each point to a running value when it is written,** as Redis does. The value is there at once. But a
replaced value would have to be taken out again, which isn't possible for a minimum. After a crash, it has to be
known for every point whether it was added already. And every write would pay for it.

**Calculating rollups when segments are merged.** That would save reading the points twice. But not every segment
is ever merged, and how late a value appears would depend on the size of the database.

**Storing several numbers in one point.** It needs a quarter of the series and of [the memory for
them](#what-it-costs), and would compress better. But it changes the format of segments, memory, the log, and the
protocols. It can be done later in a new version of the segments, without changing the commands. If the
measurements show that memory is the problem and sharing names doesn't solve it, this is the next thing to look at.

**Storing the four numbers as points one millisecond apart** in a single series. This works with today's files, but
raw reads would be confusing, and neighboring values so different that they compress badly.

**Rollups of rollups.** Less to read for wide periods. But a late point would have to pass through all levels, each
with its own frozen time. Reading the points again is simpler, and they are still there.

**Choosing the rollup by itself** when points have expired. Convenient for dashboards, but the same query would
then return something else without saying so, for example with the period cut differently. It can be added later as
an option of a query.

**A separate file for the state.** It would have to change together with the manifest, which two files can't do.

**Leaving out the values of series for which the index has no room,** so that points never wait. This would lose
history without anybody having decided it.

## Decisions

The owner decided these on 14 December 2026:

1. **All four functions are kept if none are named.** Leaving one out can't be undone once the points have expired,
   while the space for it can be freed at any time.
2. **Rollups are kept forever unless a limit is set.** The default limit of the database doesn't apply. The
   documentation has to [say this clearly](#kept-forever), also for people who must delete data for legal reasons.
3. **They are named like `cpu:1m`,** with `AS` for another name.
4. **`DELETE` refuses a range that cuts a frozen period,** deletes nothing, and names a range that works.
5. **In part 1, values may appear up to 15 minutes after their period.** Part 2 shows them at once, but part 1 already
   solves the problem of keeping history.
6. **`TS.CREATERULE` is part 3,** after part 2.

These were decided on 24 December 2026, for part 3:

7. **A rule starts with the first period after the newest point of its source** when it is made, and with every
   period if the source has no points. Points from before the rule stay out, and points that are written after it
   count whatever their timestamps, as in Redis, whose documentation says that only samples added after the rule are
   aggregated, by their timestamps. An import or an example that creates both series and the rule before it writes
   points with older timestamps then works. The start is stored with the rule, so a restart or a replica doesn't move
   it. The server's clock isn't used, since then such points would never count.
8. **A destination may have points if all of them are older than the first period of the rule,** since none of them
   can be replaced. Otherwise the rule is refused, with the first timestamp in the way. So a rule can be deleted and
   made again on the same destination, which keeps its values, as rules are changed in Redis.
9. **Every period that has ended has its value at once,** calculated from the source until the rollup has stored it.
   A period has ended once the source has a point after it, as in Redis. With `LATEST`, the period of the newest point
   has a value too, from the points so far.
10. **Deleting the destination is refused while the rule is there,** where Redis deletes the rule. `TS.DELETERULE`
    keeps the values.
11. **Deleting points of the source reaches the destination,** as with every other rollup: the values of periods that
    lie entirely in the deleted range go in the same step, and the others are calculated again from the points that
    are left. Whoever deletes points expects them to be gone from the averages too. Redis calculates them again as
    well, and refuses `TS.DEL` if points of such a period have expired, which a test with RedisTimeSeries 1.12.6
    confirmed. Nova refuses it with `ROLLUP_FROZEN` and a range that works, as for a rollup with a name, which keeps
    that rule. Points of the destination from before the rule are no values of it, and stay.

## Open questions

- A rule for every metric at once, such as one value per minute of everything. It needs selectors without a metric.
- Whether 10 minutes in memory is right, or should be a setting. It only matters with `max_segment_age_ms = 0`.
- Whether each limit should have a frozen time of its own within a rule, so that one series with a short limit
  doesn't affect the others. It can be added without changing what the commands mean.
