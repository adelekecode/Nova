# Commands

What clients can send to a Nova server, and what it answers. [OPERATIONS.md](OPERATIONS.md) describes how to
run one, [REDIS.md](REDIS.md) how to use Redis clients and the time-series commands of Redis, and [HTTP.md](HTTP.md) how
to write and query over HTTP.

| Command | Meaning |
| --- | --- |
| `AUTH [<user>] <password>` | [Log in](#logging-in), if the server has a password |
| `PING` | Check server health |
| `WRITE <series> <timestamp-ms> <value>` | Write one point |
| `BATCH <series> <timestamp-ms> <value> [<series> <timestamp-ms> <value> ...]` | Write multiple points as one atomic WAL frame |
| `RANGE <series> <start-ms> <end-ms>` | Read an inclusive time range of [one series](#queries) |
| `QUERY <selector> <start-ms> <end-ms> [<operation>]` | Read or [aggregate](#queries) every series that matches conditions on labels |
| `EXPLAIN QUERY ...` | Run a query and show what it cost instead of its result |
| `EXPLAIN DELETE ...`, `EXPLAIN RETENTION SET ...`, `EXPLAIN RETENTION REMOVE ...` | Show [what the command would remove](#seeing-what-a-command-would-remove), and change nothing |
| `EXPLAIN MERGE` | Show [which merges wait](#seeing-which-merges-wait) |
| `RETENTION` | Show [how long points are kept](#retention) |
| `RETENTION SET <selector> <limit>` | Set how long the points of some series are kept |
| `RETENTION REMOVE <selector>` | Remove such a rule |
| `ROLLUP` | Show the [rollups](#rollups), which keep values per period, such as the largest one each minute |
| `ROLLUP SET <selector> EVERY <width> ...` | Add a rollup, or change how long its values are kept |
| `ROLLUP REMOVE <name>` | Remove a rollup, and keep its values |
| `LIST METRICS` | [List](#lists) the names of all metrics |
| `LIST LABELS [<selector>]` | List the labels of all series, or of those that match |
| `LIST VALUES <label> [<selector>]` | List the values of a label |
| `LIST SERIES <selector>` | List the series that match |
| `TOP METRICS`, `TOP LABELS`, `TOP VALUES <label>` | Show [what most series have](#what-uses-memory) |
| `MEMORY [<selector>]` | Show how much memory the database uses, or the series that match |
| `DELETE <series> <start-ms> <end-ms>` | [Delete](#deleting-points) the points of one series in an inclusive time range |
| `DELETE <series> ALL` | Delete one series with all of its points |
| `DELETE MATCHING <selector> ...` | The same for every series that matches conditions on labels |
| `BACKUP START [<name>]` | [Copy the database](#backups) to the server's directory for backups |
| `BACKUP STATUS` | Show whether a backup is running, how the last one ended, and which is the newest |
| `AUDIT [<count>]` | Show [who carried out administrative commands](#who-did-what), and what was refused |
| `HELLO [<version>]` | Show [what the server can do](#asking-what-a-server-can-do), and choose a version of the protocol |
| `INFO` | Show version, build, metric, series, segment, and point counts, memory use, and [what is missing](#what-is-missing-in-info) |
| `REPLICA` | Show the [role](#replication) of this server, how far it is behind, and its replicas, on one line |
| `REPLICA PROMOTE [FORCE \| ALONE]` | Make a replica the [primary](#promoting-a-replica) |
| `REPLICA OF <address>` | Follow [another primary](#following-another-primary) of the same data |
| `REPLICATE <lowest> <highest>` | Only for replicas: turn this connection into a [replication](#replication) stream |

A series is a metric name with optional labels, such as `cpu.usage` or
`cpu.usage{host="web-01",region="lagos"}`. The order of labels doesn't matter. Values can contain
spaces, and `"` and `\` are written as `\"` and `\\`. The same metric with other labels, or without
any, is a different series. `RANGE` reads exactly the series it names.

The label `__name__` is reserved, because it stands for the name of the metric in Prometheus. Nova refuses to write to a
series that has it, however the write arrives, and `nova-cli` doesn't import such points. Databases from before this rule
still open, and all commands that read still find these series.

## Queries

`QUERY` selects every series of a metric, or those that match conditions on their labels:

```text
QUERY cpu.usage 0 1800000000000 LAST 1
QUERY cpu.usage{region="lagos",host!="web-01"} 0 1800000000000 MAX
QUERY cpu.usage{host=~"web-.*"} 0 1800000000000 AVG EVERY 60000 BY region
```

Conditions compare a label with a value (`=`, `!=`), compare its whole value with a [regular
expression](https://docs.rs/regex/latest/regex/#syntax) (`=~`, `!~`), which can't look ahead or behind, or ask whether
the label exists (`host`, `!host`). The operation is one of:

- nothing, for all points
- `FIRST <count>` or `LAST <count>`, for the oldest or the most recent points of each series
- `MIN`, `MAX`, `SUM`, `COUNT`, `AVG`, or `RATE`, for one value per series, with `<start-ms>` as its time. `RATE` is the
  increase per second of a counter, from its first to its last point. A value below the one before counts as a counter
  that started again from 0. A series with fewer than two points in the time, or in a period of `EVERY`, has no rate and
  is left out. `EVERY <ms>` gives one value for each period that has points, at the time it starts. Periods without
  points are left out. They begin at whole multiples of their length since 1970, so the first can begin before
  `<start-ms>`. It still only counts points from then on. `BY <label>,...` combines the series with the same values for
  these labels, and `COMBINED` combines all.

**The last digits of `SUM` and `AVG` can change**, because Nova adds up large amounts of data in parts, and these parts
change when it moves points to disk or merges files. Stored points never change, and `MIN`, `MAX`, and `COUNT` are always
exact. So are sums of whole numbers below about 9 × 10^15. For other sums, about 15 digits stay the same if all
values are positive or all are negative. If large positive and negative values nearly cancel out, what is left is small,
and the difference can be visible in it. It is at most 3 × 2^-52, or 7 × 10^-16, times the sum of all values without
their signs.

The response is `SERIES <count>`, and then for each series its key, its number of points, and that many
timestamps and values, all separated by spaces:

```text
SERIES 2 cpu.usage{region="accra"} 1 0 5 cpu.usage{region="lagos"} 2 0 20 60000 21.5
```

`RANGE` reads one series, so its answer is only `POINTS <count>` and the points, with `;` between them. Without any, it
is `POINTS 0`, followed by a space:

```text
POINTS 2 0 20;60000 21.5
```

If points that the answer needs can't be [read](OPERATIONS.md#repairing-damaged-segments), it comes without them, and
`INCOMPLETE <count>` follows, with the key of each series, the first and the last time in which points are missing, and
how many at most, or `-` if that isn't known. It lists at most 100 of them:

```text
SERIES 1 cpu.usage{region="accra"} 1 0 5 INCOMPLETE 1 cpu.usage{region="accra"} 60000 120000 -
```

Nova learns that a block is damaged when something reads it. Until then, answers that come from the totals Nova keeps of
each block, without reading it, as `COUNT`, `MIN`, `MAX`, and `SUM` over whole blocks do, still count its points. From
then on, every answer says that they are missing, whichever command, function, or periods ask for them. Nova reads
the block again after one and after ten seconds, and only then stores a note that survives a restart: a block found
damaged just before a stop counts again after the start, until a read finds it once more.

**A metric without labels there can stand for series that Nova doesn't know.** If a segment is damaged so badly that
nothing says which series it had, any answer about a metric may lack some of them. Usually nothing says when its points
were either, so every query of points says so, whatever its range, until the segment can be read again. After a backup
that lacks such a segment was restored, the notes in it can name the time. Then only queries of that time say so, until
the points would have expired. For a query of `cpu.usage{region="oslo"}`:

```text
SERIES 0 INCOMPLETE 1 cpu.usage -9223372036854775808 9223372036854775807 -
```

A sum or a count over that time can be too small, and an older value of a point can show instead of one that was lost.
`nova-cli` shows a line about it below the answer. The setting `incomplete_answers = "refuse"` turns such answers into
the error `INCOMPLETE`, also those of the following commands. `RANGE`, and commands of Redis such as `TS.RANGE`, have
no other way to say this, and come without the points that can't be read. With `AGGREGATION`, `TS.RANGE` and
`TS.MRANGE` also leave out each bucket that lacks some of them, rather than answer a sum that is too small.

A query sees all data as it was at one moment, and writes continue while it runs. It is refused, rather than answered in
part, if it needs more than the [limits](OPERATIONS.md#configuration-file) allow. By default, [one fewer than the
machine has cores](OPERATIONS.md#queries-at-once) run at once, but at least four, and others wait. [RFC
0005](rfcs/0005-serving-queries.md) describes the commands, and [RFC 0002](rfcs/0002-query-semantics.md) defines every
result.

## Lists

`LIST` shows which metrics, labels, values, and series exist. Selectors are those of [queries](#queries):

```text
LIST METRICS
LIST LABELS cpu.usage
LIST VALUES host cpu.usage{region="lagos"}
LIST SERIES cpu.usage
```

The answer is `LIST`, the number of names, `END` or `MORE`, and the names in ascending order. `MORE` says that the list
goes on. To read the next part, repeat the command with the last name:

```text
LIST METRICS LIMIT 2
LIST 2 MORE cpu.usage disk.free
LIST METRICS AFTER disk.free LIMIT 2
LIST 1 END mem.used
```

Without `LIMIT`, there are up to 1,000 names, and there are never more than `max_query_series`. The name after `AFTER`
doesn't have to exist.

A name is in quotes if it has spaces or other characters that the name of a metric can't have, such as `"room 1"`. Write
it in the same way in commands. A series is written as everywhere else.

Labels that were given with [`TS.CREATE`](REDIS.md) are listed, and can be in the selector. So are series that were
created and have no points yet. `QUERY` only knows the labels in the name of a series.

A series whose points have all expired or were [deleted](#deleting-points) is listed until they are removed from disk. That
takes some minutes, and up to a day after `DELETE`. What was given with `TS.CREATE` is always listed.

**Don't use a list to see what `DELETE MATCHING` would delete.** The same selector can find other series there, because only
lists know the labels from `TS.CREATE`. Use [`QUERY`](#queries).

A list is read in parts while others write. It always has the names that existed the whole time, and can have or miss
those that were created or removed meanwhile. Writes hardly wait for it: with 1,000,000 series, 999 of 1,000 writes
waited for less than 0.5 ms. [RFC 0011](rfcs/0011-listing-names.md) has the details.

## What uses memory

Every series needs memory, even while nothing is written to it. `TOP` shows where most of them come from:

```text
TOP METRICS LIMIT 2
TOP 2 http.requests 98210 cpu.usage 1200
TOP LABELS
TOP 3 host 99410 1200 request 98210 98210 region 1200 4
TOP VALUES region
TOP 2 lagos 700 accra 500
```

Each name is followed by the number of series that have it. Labels also have their number of values. A label with
almost as many values as series, such as `request` above, is usually a mistake: it holds something that is different each
time. Without `LIMIT`, there are up to 10 names. Only series with points count, and labels that were given with `TS.CREATE`.

`MEMORY` answers with estimates in bytes, for the whole database or for the series that a [selector](#queries) finds:

```text
MEMORY cpu.usage{region="lagos"}
MEMORY series=700 total_bytes=1023400 index_bytes=672000 point_bytes=288400 segment_index_bytes=63000 description_bytes=0
```

| Number | What it counts |
| --- | --- |
| `index_bytes` | The names and labels, and the tables to find series by. Text that several series share is divided among them |
| `point_bytes` | Points that aren't on disk yet |
| `segment_index_bytes` | Where the points on disk are |
| `description_bytes` | What was given with `TS.CREATE` |

`series` is the number of these series that have points. What follows the command is always a selector. So `MEMORY STATS`,
which Redis has, shows the metric `STATS`.

## What INFO and EXPLAIN QUERY show

`INFO` answers with one line of names and values. `nova-cli` shows one below the other. Redis clients get the form that
they know from Redis, with a line such as `points:14` for each. Names can be added later, so look for the one that you
need:

```text
INFO version=0.1.0 git=ab6433e1 rustc=1.90.0 profile=release durability=fast retention=forever retention_rules=0 metrics=3 series=3 memory_bytes=1719 segments=0 points=14 segments_unusable=0 gaps=0 points_missing=0 damaged_logs=0
```

`points` counts a point twice that was written twice, until its files are merged. To count exactly, use `QUERY … COUNT`.

`EXPLAIN QUERY` runs the query, and says what it cost in place of the result. A chunk is a part of a series in memory or
in a file, there also called a block:

```text
EXPLAIN series_considered=1 chunks_read=1 chunks_pruned=0 chunks_from_statistics=0 chunks_lost=0 points_scanned=1 points_returned=1 peak_memory_bytes=470 duration_us=248
```

| Name | Meaning |
| --- | --- |
| `series_considered` | Series that the selector matched |
| `chunks_read` | Those whose points were read, which takes the most time |
| `chunks_pruned` | Those that were skipped, because they are outside the range or not needed for `LAST` |
| `chunks_from_statistics` | Those that were answered from the totals that Nova keeps of each, without reading them |
| `chunks_lost` | Those that [can't be read](OPERATIONS.md#repairing-damaged-segments), so the result lacks them |
| `points_scanned`, `points_returned` | Points that were read, and points in the result. If the first is much larger, a [rollup](#rollups) can help |
| `peak_memory_bytes` | The most memory that it took at once, which `max_query_memory_bytes` limits |
| `duration_us` | How long it took, in millionths of a second |

## What is missing in INFO

The last facts of `INFO` tell whether the database lost anything. All of them are 0 while it is whole:

| Name | Meaning |
|---|---|
| `segments_unusable` | Files of points that can't be opened, or are gone |
| `gaps` | Blocks of points in other files that can't be read |
| `points_missing` | The points in those blocks |
| `damaged_logs` | [Damaged logs](guides/problems/damaged-log.md) that were kept. Writes in them can be missing |

`/status` has the same names and says more about each. A server from before these names shows none of them, which doesn't
mean that nothing is missing.

## Retention

Points are kept forever unless there is a limit. The server's [setting](OPERATIONS.md#data-expiry) is the default
for all series, and rules set other limits for some of them:

```text
RETENTION SET cpu.usage 30d
RETENTION SET cpu.usage{env="test"} 12h
RETENTION SET billing.total forever
RETENTION REMOVE cpu.usage
```

A limit is `forever`, or a whole number with a unit: `ms`, `s`, `m`, `h`, `d`, `w`, or `y` (365 days). Selectors are
those of [queries](#queries). If several rules match a series, the one with the most conditions applies, and of
those with as many, the one that keeps points for longer. Setting a rule with the same conditions again changes
it, and `REMOVE` needs exactly its conditions.

**Look first at what a rule would remove**, with [`EXPLAIN`](#seeing-what-a-command-would-remove) in front of the command.

A rule is stored and in effect when `OK` arrives. It also applies to points that exist already: **those that are
too old disappear from results at once, and are deleted a little later**. Until then, raising the limit brings
them back. [When that is](OPERATIONS.md#data-expiry) depends on the server's settings.

`RETENTION` answers with the default, the number of rules, and the selector and limit of each:

```text
RETENTION forever 2 cpu.usage 30d cpu.usage{env="test"} 12h
```

## Rollups

A rollup keeps a value per period, such as the largest one each minute, for longer than the points themselves. This
keeps points for a week, a value per minute for a year, and a value per hour forever:

```text
ROLLUP SET cpu EVERY 1m KEEP 1y
ROLLUP SET cpu EVERY 1h
RETENTION SET cpu 7d
ROLLUP REMOVE cpu:1h
```

`ROLLUP SET <selector> EVERY <width> [OF <function>,...] [KEEP <limit>] [AS <name>]` takes the options in any order:

- **The width** is from `1s` to `31d`, with the unit `s`, `m`, `h`, `d`, or `w`. Periods are aligned to timestamp zero,
  like the buckets of [queries](#queries).
- **The functions** are `MIN`, `MAX`, `SUM`, and `COUNT`, such as `OF MAX,COUNT`. All four are kept if none are given.
  An average is the sum divided by the count.
- **The limit** is how long the values are kept, `forever` if it isn't given. Neither the default limit nor a rule
  of [`RETENTION`](#retention) applies to them. **Who has to delete data after some time needs `KEEP`.**
- **The name** is the metric and the width if it isn't given, such as `cpu:1m`.

The values are ordinary series, which queries read like all others. Their metric is the name and the function, and
they have the labels of the series they come from: `cpu:1m:max{host="web-01"}`. The timestamp is the start of the
period. Only Nova writes them: `WRITE`, `DELETE`, and `RETENTION SET` for them are refused with `ROLLUP_OUTPUT`.

**A query can use the name like a metric,** with any function that can be calculated from what is kept:

```text
QUERY cpu:1m{region="eu"} 1765800000000 1765886400000 AVG EVERY 3600000 BY host
```

`MIN` is the smallest minimum, `MAX` the largest maximum, `SUM` the sum of the sums, `COUNT` the sum of the counts,
and `AVG` the sum of the sums divided by the sum of the counts. The answer is what the same query over the points would
return, except for these:

- A period counts if it starts in the range, and then as a whole. A query over the points can cut a period.
- `EVERY` must be a multiple of the width, or the query is refused with `INVALID_BUCKET`. Without `EVERY`, all periods
  in the range are one value.
- Each stored sum was rounded once, so the last bits of a sum or an average can differ, by at most 3 × 2⁻⁵² times the
  sum of the absolute values. A sum that passes about 1.8 × 10³⁰⁸ can be infinite in one answer and finite in the other.
- The periods that the rollup doesn't have yet are calculated from the points, so nothing is missing or late. That
  includes points that have expired, but are still kept because the rollup doesn't have them yet. A point that
  comes late, or that is older than the newest ones of other series, counts at once too. The values of each function,
  such as `cpu:1m:max`, get it with the next round, within a period and a few minutes. If points of its period are
  gone already, the value stays as it is. The same holds for the destination of `TS.CREATERULE`. A replica
  answers the same way.
- The values stay after their points have expired.
- If a stored sum or count can't be read, an average leaves out the periods of both, and says what it lacks.

Points, `FIRST`, `LAST`, `RATE`, and a function that the rollup doesn't keep are refused with `NOT_IN_ROLLUP`, which
names what it keeps. The values of each function can also be read one by one, such as `cpu:1m:max`.

A new rollup also covers the points that exist already. Until it has caught up, its values are hidden, and a query by
its name calculates everything from the points. Points wait
for every rollup that selects them before they are deleted, so a rollup that falls behind keeps them on disk for
longer. With the same name, `ROLLUP SET` can only change the limit. `ROLLUP REMOVE` keeps the values: they become
ordinary series, and rules of `RETENTION` with their limit are added for them.

Each function is a series of its own, and counts towards the limits of the index. With all four, a rollup turns
1,000 series into 5,000, so `ROLLUP SET` refuses one whose values wouldn't fit with the code of the limit. A period
should have at least about 30 points, or a rollup saves little.

| Refused | Code |
| --- | --- |
| There are series already with the name, or the name and a function | `ROLLUP_NAME` |
| The selector is for the values of another rollup, or the width is out of range | `INVALID_ROLLUP` |
| A rollup has the name, and differs in more than the limit | `ROLLUP_EXISTS` |
| More than 100 rollups, or more than 100 regular expressions in all rules | `RULE_LIMIT` |
| `ROLLUP REMOVE` for a name that no rollup has | `UNKNOWN_ROLLUP` |
| `DELETE` of part of a period whose points are partly gone already | `ROLLUP_FROZEN`, with a range that works |

`ROLLUP` answers with the number of rollups and, for each, its name, selector, width, functions, limit, the time
before which every point is in it, the time before which its values can't change anymore, and how many segments
still have points that may not be in it. A time that isn't set is `-`, and a limit of years is written in days. The
segments are `-` for a [user that may only use some metrics](OPERATIONS.md#users), since they
have the points of all series:

```text
ROLLUPS 1 cpu:1m cpu 1m MIN,MAX,SUM,COUNT 365d 1765800000000 - 0
```

**`TS.CREATERULE`** of [Redis](REDIS.md#what-is-different) makes a rollup from one series into another that exists, with
one function, which can also be `AVG`. Its values are the points of the destination. Its first value is that of the
first period after the newest point that the source has when the rule is made, or of any period if the source is empty,
so points that are written later count whatever their timestamps. The destination may already have points that are older
than that first value, and the rule is refused if one of them isn't, with its timestamp. `ROLLUP` lists it under the
name of the destination, with the source as its selector, and `ROLLUP REMOVE` of that name works like `TS.DELETERULE`:
the destination keeps its values, and can be written again. Its limit is that of the destination when the rule was made.
`TS.RANGE`, `TS.GET`, and `TS.MGET` show the value of each period as soon as the source has a later point, and with
`LATEST` also that of the period so far. `RANGE`, `QUERY`, and PromQL only read what the rollup has stored. A rollup
reads points once they are on disk, which is 10 seconds after they arrive by default, so there a value usually appears
within a minute after its period has ended. With `max_segment_age_ms = 0`, it can take up to 15 minutes. A point that
arrives late can take the length of a period longer to count. Redis deletes the rule when the destination is deleted,
and Nova refuses `DELETE` of the destination with `ROLLUP_OUTPUT` until `TS.DELETERULE`. `DELETE` of points of the
source does what Redis does after `TS.DEL`: the values of periods that lie entirely in the range go at once, and the
others are calculated again from the points that are left. If points of such a period are gone already, the deletion is
refused with `ROLLUP_FROZEN` and deletes nothing, as Redis refuses it. The points of the destination from before the
rule stay. A rollup with a name keeps its own rule, which is the same: its values follow a deletion, and a deletion that
cuts a period whose points are gone is refused with a range that works.

## Deleting points

`DELETE` removes points for good. **It can't be undone**, so look at them with the same series and range first:

```text
RANGE cpu.usage{host="web-01"} 1700000000000 1700000060000
DELETE cpu.usage{host="web-01"} 1700000000000 1700000060000
```

The range includes both ends. For all points of the series, write `ALL` instead of the two times. Without a range,
nothing is deleted. `nova-cli` refuses relative times such as `-1h` here, because they would be later than in the command that
you looked at the points with.

This deletes from exactly the series that is named, as `RANGE` reads it. `DELETE cpu.usage ALL` leaves
`cpu.usage{host="web-01"}` alone. With `MATCHING`, it deletes from every series that [`QUERY`](#queries) would find:

```text
QUERY cpu.usage{env="test"} 1700000000000 1700000060000 COUNT
DELETE MATCHING cpu.usage{env="test"} 1700000000000 1700000060000
DELETE MATCHING cpu.usage{host=~"old-.*"} ALL
```

**Check the selector with `QUERY`, not with [`LIST`](#lists).** `DELETE` and `QUERY` only know the labels in the name of a
series. `LIST` also knows those from [`TS.CREATE`](REDIS.md). If a series got `room="hall"` in that way, `LIST SERIES cpu{!room}`
doesn't show it, but `DELETE MATCHING cpu{!room} ALL` **deletes its points**.

[`EXPLAIN`](#seeing-what-a-command-would-remove) in front of the command counts what it would delete, with the same rules.

- When `OK` arrives, the points can't be read anymore, also not after losing power and with every `durability`. The
  answer is also `OK` if there was nothing to delete.
- It applies to everything that was written before it, and to nothing after it. New points at the same times are kept.
- Queries see all that a deletion removes, or nothing of it.
- The values are [gone from the files](OPERATIONS.md#deleted-points) within 24 hours, except from logs that are kept for
  replicas or for restores, which go by size. Until then, a series without any other points is still [listed](#lists),
  although `QUERY` doesn't find it anymore.
- Also until then, such a series counts as existing for Redis clients: `TS.CREATE` is refused, and `TS.ADD` stores the
  point, but not the `LABELS` and `RETENTION` that come with it.
- If the answer is `IO`, nothing is deleted. In rare cases, the deletion takes effect after all when the server starts
  the next time. Send it again if the points should be gone, or restart the server and look at them if they shouldn't.
- While some deletions are carried out, those of all other clients wait, however long that takes. Then all that wait are
  carried out together, and each client gets its own answer: one that is refused doesn't affect the others, but if
  storing them fails, all of them get `IO`. If the server stops while one waits, it gets `IO` and nothing is deleted.
- At most 10,000 deletions can wait until their points are gone from the files, 1,000 of them with `MATCHING`, and with
  at most 100 regular expressions in all of them. Further ones are refused with `DELETION_LIMIT`. Once half of any limit
  is reached, Nova makes room by writing the files again, and the answer says after about how many seconds to try again.
- One deletion of a long range is faster than many of single points that a client sends one by one, because it waits for
  the disk each time.
- If points can't be moved from memory to disk, deletions that have to wait for that are refused with
  `CHECKPOINT_FAILED`. Nova keeps trying, so the same deletion works once
  [the disk does](guides/problems/checkpoint-failed.md).

## Seeing what a command would remove

With `EXPLAIN` in front, `DELETE`, `RETENTION SET` and `RETENTION REMOVE` only count what they would remove:

```text
EXPLAIN DELETE MATCHING cpu.usage{env="test"} ALL
EXPLAIN series=12 points=34000 segments=3 bytes=81920 returning_points=0 rollups=1 blocks_lost=0 periods_removed=1440 periods_recalculated=2
```

| Field | Meaning |
| --- | --- |
| `series`, `points` | How many series would lose points, and how many points that can be read now couldn't be read afterwards |
| `segments` | How many files on disk have some of these points |
| `bytes` | The parts of these files that have nothing else. The disk gets about as much back, once the files were [written again](OPERATIONS.md#deleted-points) |
| `returning_points` | For a rule that keeps points for longer: how many that have expired could be read again |
| `rollups` | How many [rollups](#rollups) would lose values too, or have some calculated again |
| `blocks_lost` | How many damaged parts of files can't be read. Their points aren't counted |
| `periods_removed` | How many periods of these rollups the deletion covers whole, so that their values go. Each counts once for each rollup, whatever the number of series |
| `periods_recalculated` | How many it covers in part, whose values are calculated again from the points that are left. At most two for each rollup |

- It needs the same right as the command, `admin`, and changes nothing. It also works on a replica.
- The points are counted by a query, which has the same [limits](OPERATIONS.md#configuration-file). One that would need
  more is refused, rather than answered in part.
- **Periods are counted without reading points,** from the times alone, between the earliest and the latest point of the
  database. Some may have no values, so they are the most that can change. A deletion that `DELETE` would refuse with
  `ROLLUP_FROZEN`, because a period would have to be calculated again whose points have expired, is refused here too.
- **It shows the points of this moment.** Those that arrive before you send the command itself are removed as well. For a
  rule, it doesn't count what expires later.

## Seeing which merges wait

Nova merges files on disk by itself, so there is no command for it. `EXPLAIN MERGE` shows what it would do now if no new
files came:

```text
EXPLAIN merges=4 segments=24 points=1200000 bytes=5898240
```

| Field | Meaning |
| --- | --- |
| `merges` | How many merges would run, one after the other. The same as `nova_merges_waiting` |
| `segments`, `points` | How many files that are there now would be replaced, and the points in them |
| `bytes` | What the merges would read, the same as `nova_merge_waiting_bytes`. What one writes and a later one reads counts again |

- A merge that is running still counts. Files that can't be merged now, such as damaged ones, don't.
- A few waiting merges are normal after many writes. If the numbers keep rising, the disk doesn't keep up.
- When memory is short, Nova may merge other files first, to need less of it.
- It needs the right `admin`.

## Who did what

`AUDIT` shows the newest administrative commands, the newest first. Without a count, it shows 100 at most.

```text
AUDIT 2 8 1766540000000 anna 10.0.0.7 OK 1 "DELETE cpu.usage ALL" 7 1766539990000 sensors 10.0.0.9 NOPERM 12 DELETE
```

After the number of entries, each has seven words: its number since the server started, the time in milliseconds since
1970, the user, the address of the client, the result, how many commands it stands for, and the command. A user or an
address that isn't known is `-`. `nova-cli` shows a table.

- **Recorded are** `DELETE`, `RETENTION SET`, `RETENTION REMOVE`, `ROLLUP SET`, `ROLLUP REMOVE`, `BACKUP START`,
  `REPLICA PROMOTE` and `REPLICA OF`, a promotion by [automatic failover](#automatic-failover), and changed users.
- **So are refusals:** failed logins, logins that a [`max_connections`](OPERATIONS.md#users) refused, and commands that
  the user has no right to, by their name alone. Equal ones within a minute are one entry with their number.
- The result is `OK`, the code of the error, or `UNANSWERED` if the connection ended before the answer. Such a command may
  have been carried out.
- There is never a password in it or the value of a point. A failed login only shows a user that exists, since people
  type passwords in place of names.
- It needs the right `admin`. Nobody can empty the record. It is in memory, so it starts again with the server.
  [A file](OPERATIONS.md#who-did-what) can keep it for longer.

## Backups

`BACKUP START` copies the whole database while it is in use, to the directory that the server has for this.
[OPERATIONS.md](OPERATIONS.md#backups) describes how to set it up, how to restore a backup, and how to make one every
night.

```text
BACKUP START
BACKUP 2026-12-14T021500Z 86400000 135266304 0 0 0
```

The answer comes **once the backup is complete, which can take hours**. It has everything that was confirmed before the
command. The words are its name, the number of points, its size in bytes, how many blocks in it are
[damaged](OPERATIONS.md#damage-in-a-backup), how many files of the database are damaged so that it can't be opened
again, and how many segments the backup lacks because the server couldn't read them. Servers before the last word
leave it out. Programs should accept more words after these.

- **The name** is the time of the command in UTC unless you give one. It can have letters, digits, `-`, `_`, and `.`,
  but can't start with a dot or end with `.partial`. A client can't choose another directory.
- **Only one backup can run at a time.** A second one is refused with `BACKUP_RUNNING`. While a primary makes a copy of
  the database for a replica, a backup is accepted and starts as soon as the copy is made. A name that can't be or is
  taken, and a lack of room that the wait can't change, are refused at once. One backup can wait like that, and
  replicas that ask for a copy meanwhile come after it. A server that stops forgets a backup that waits, as it gives up
  one that runs.
- If the connection is lost, the backup goes on, or waits on. `BACKUP STATUS` tells how it ended.
- **Most client libraries give up long before that**, and some send the command again. Use `nova-cli`, which waits, or
  set a longer time limit for this command. With a name of your own, a command that is sent twice can't make a second
  backup.

`BACKUP STATUS` answers with fields, and leaves out those that don't apply:

```text
BACKUPS running=none last=2026-12-14T021500Z last_ended=1765678743000 last_took_ms=243000 last_result=complete ...
```

| Field | Meaning |
| --- | --- |
| `running` | The name of the backup that is being made, or `none`. A copy for a replica has a name such as `copy-2026-12-14T021500Z` |
| `running_since` | When it started |
| `copied_bytes`, `total_bytes` | How far it is. The second is 0 until all points are in files |
| `waiting` | The name of a backup that was accepted, but hasn't started yet |
| `waiting_since`, `waiting_for` | Since when, and for what: `replica_copy`, a copy that is being made for a replica |
| `last` | The name of the last one since the server started, or `none` |
| `last_ended`, `last_took_ms` | When it ended, and how long it took |
| `last_result` | `complete`, or the code of the error |
| `last_unusable_segments` | How many segments of the database were so damaged that their points [can't be read anymore](OPERATIONS.md#damage-in-a-backup) once the server stops |
| `newest` | The name of the newest complete backup, also from before the server started, or `none` |
| `newest_time` | It has everything that was confirmed before this time |
| `newest_points`, `newest_bytes`, `newest_damaged_blocks` | What is in it |
| `newest_left_out_segments` | How many segments of the database it lacks, because they couldn't be read |
| `message` | Why the last one failed. It is at the end, and can have spaces |

Times are in milliseconds since 1970. `nova-cli` shows them as dates.

## Replication

A replica connects to its primary like any client, logs in as a user with the right `replicate`, and sends
`REPLICATE <lowest> <highest>`, the versions of replication that it speaks, which are `1 1` for now. If the primary has
the setting `replication`, it answers `OK <version> <version of Nova>` with the highest version that both speak, and
from then on both send binary messages in it on that connection, as [RFC 0021](rfcs/0021-replication.md#the-protocol)
describes. No other client needs this command.

[Two servers that take over from each other](guides/pairs.md) shows how to set it up. **Automatic failover isn't ready
to be relied on yet**: [RFC 0026](rfcs/0026-automatic-failover.md) says what is missing.

A replica answers reads as usual, but refuses everything that changes data with `READ_ONLY`, and names the address of
its primary in the message. Over Redis, the code is `READONLY`, as Redis clients expect.

`REPLICA` shows on one line the role of the server (`primary`, `replica`, `handing_over`, `replaced`, `installing`, or
`witness`), the position of its last change and the bytes of logs that it keeps. A replica adds its primary, whether
it is connected, how many changes and milliseconds it is behind, how many copies it got, and `clock_off_ms`: how far
its clock is ahead of the primary's, behind if negative. `fits_primary=false` means that its clock differs from the
primary's by more than a minute, or its default `retention` from the primary's; `/status` says which. A primary adds one
`replica=<name>,<confirmed position>,<changes behind>,<ms behind>` for each replica. A replica whose copy from the
primary doesn't fit on its disk adds `copy_needs_bytes`, `copy_free_bytes` and `copy_next_try_ms`, a Unix time in
milliseconds. One that waits after copies that failed their check adds `copy_failed_checks`, how many in a row, and
`copy_next_try_ms`, and says why in its failure. A replaced server that can't follow the new primary yet adds `rejoin_failing` with the code, and
`rejoin_next_try_ms` unless only a person can go on. A server that hands over adds `handover=running` while a replica
takes over, or `handover=waiting` once it can't know whether one did, with `handover_to`, the replica's name, and
`handover_term`, the term in which that replica follows it again if it didn't take over. A new primary adds
`old_primary_writes`, the address of the primary that it followed, if that one answered its call that it never began
to hand over and still accepts writes, or `old_primary_unknown`, if it can't tell that one, as when it is an older
build or its address can't be used, so that it isn't known whether it accepts writes. `state_unstored=true` shows while
the file `REPLICATION` holds another role than the server keeps, which it writes again every second; see
[the problem page](guides/problems/state-unstored.md). `replaced_changes` and `replaced_restored` count the files in
`replaced/`. With [automatic failover](#automatic-failover), names that start with `failover` show its mode, the term, and
the primary that the voters chose, `voters_reachable` how many of them answer, and `lease_ms` how much longer the lease
of a primary lasts. The last failure, if any, comes at the end. It needs the right `admin`, and without the setting
`replication`, the answer is the error `REPLICATION_OFF`.

A replica can refuse a change of its primary that it can't store with what it has, such as a rollup whose name its own
series use already. It then gets a new copy, which has the change, by itself, and the failure says which change it
refused and why. If the same happens again after that copy, it waits before the next one: a minute, doubling up to an
hour, and the failure says when the next copy comes. Meanwhile it keeps its data and answers reads. Nothing needs doing;
the note goes once the replica follows past that change.

### Upgrading

**Upgrade the replicas first, then the primary.** A newer primary can write kinds of records that an older replica
can't read, such as series with [long names](#formats-and-limits). So when a replica joins, it says which kinds it
knows, and a primary refuses one that knows fewer, with `REPLICA_TOO_OLD`. The message names the primary's version, and
says to upgrade the replica. Such a replica keeps its data, answers reads with it, and tries again as after a lost
connection. Once it runs the primary's version or a later one, it follows by itself. Nothing has to be done on the
primary. `REPLICA` and `/status` on the replica show the refusal as its last failure until then.

With automatic failover, a primary may have taken over in a term far above the one before, after many elections that
nobody won. Its terms then rise by more than 1,000 at once, which builds before version 3 of the replication protocol
took for damage, so such a primary refuses an older replica with `REPLICATION_VERSION`, which says to upgrade it. As
above, the replica keeps its data and follows by itself once it is upgraded.

### What a client sees on a replica

The primary confirms a write before any replica has it, as Redis does. So what a client reads depends on where it reads:

- **The primary shows a write at once.** Once it confirmed a write, every later read on the primary has it, also on
  other connections.
- **A replica shows it a little later,** once the change has reached it and is stored. How long that takes depends on
  the network and the load. `REPLICA`, `/status`, and the metrics `nova_replica_lag_changes` and
  `nova_replica_lag_seconds` say how far behind a replica is. If the link stalls, only the primary knows the number of
  changes, but the distance in seconds grows on both. Until it has the change, a read on the replica answers without
  it, and doesn't say so.
- **A replica shows changes in the order in which the primary made them.** Once it shows a write, it also shows every
  change that the primary made before it.
- **A replica without its primary still answers reads,** from what it has, however old that gets. `REPLICA` then says
  `connected=false`, and the distance in seconds keeps growing. With the setting
  [`max_replica_lag_ms`](OPERATIONS.md#replicas-and-load-balancers), `/ready` answers 503 then, so that a load balancer
  stops sending it reads.
- **While nothing is written, an up-to-date replica is 0 to 1 second behind,** because the primary says where it is once
  a second. The primary shows 0 for it.
- **Nova has nothing like Redis's `WAIT` yet,** which waits until replicas have a write. To read a write of your own at
  once, read it from the primary.
- **Clients of Redis can find the primary from a replica, but not the replicas from the primary.** On a replica, `INFO`
  says `role:slave` with `master_host` and `master_port`, and `HELLO` says `replica`. A primary doesn't know at which
  address its replicas take clients, so its `INFO` lists none, and Redis's `ROLE` isn't supported. A server that another
  one replaced says `role:slave` without `master_host`, since it doesn't say which server took over. So a client like
  Lettuce can't start from it until [`REPLICA OF`](#following-another-primary) makes it follow the new primary: give
  such a client an address that leads to the primary. [Over Redis](REDIS.md) lists what else differs.
- **A promotion with `REPLICA PROMOTE` loses no confirmed write.** One with `REPLICA PROMOTE FORCE`, and [automatic
  failover](#automatic-failover), can lose the last writes that only the old primary had, as [RFC
  0021](rfcs/0021-replication.md#what-can-be-lost) explains. [`REPLICA OF`](#following-another-primary) sets them aside
  on the old primary.
- **A change that was answered with `NO_MAJORITY` may have been carried out.** Once a primary accepts writes, writing a
  point again with its time is [safe](REDIS.md#writing-again). Before you send any other change again, such as
  a deletion, look whether it was carried out.

### Promoting a replica

`REPLICA PROMOTE`, sent to a replica, makes it the primary without losing a write:

1. The replica asks its primary to hand over. If a deletion has just cut periods of rollups, the primary first calculates
   their values, for at most 2 seconds. From then on, it refuses writes with `READ_ONLY`.
2. The primary sends its last changes, and the replica stores them.
3. The replica begins a new term, accepts writes, and answers `OK`. A *term* is the time from one promotion to the next,
   and has a number that only grows, so that servers can tell who is the primary now.
4. The old primary hears of it, and refuses writes with `REPLACED` from then on, also after a restart.

If the primary doesn't send its last changes within 30 seconds, the replica gives up with `PROMOTE_FAILED`, and the
primary accepts writes again. If the connection breaks after the primary stopped accepting writes, it keeps refusing
them, since it can't know whether the replica took over.

When the primary doesn't answer, `REPLICA PROMOTE` is refused with `PRIMARY_UNREACHABLE`, which says how recent the data
of the replica is. **Make sure that the old primary is off**, then send `REPLICA PROMOTE FORCE`: the replica becomes the
primary with what it has. Writes that only the old primary had are lost, and two primaries that both accept writes
would part ways for good. A replica that is still receiving a copy of the data can't be promoted at all.

After a promotion, the new primary deletes expired points by its own clock and its own default `retention`, once
`expiry_delay_ms` is over. If its clock differs from the old primary's by more than a minute, or its default `retention`
does, the answer is `OK` followed by what differs, for example `OK its default limit is forever, and the primary's is
30d`. A replica that hasn't heard from its primary since it started says that it couldn't compare.

`REPLICA PROMOTE FORCE` sent to a server that was replaced, or that stopped while handing over, makes it the primary
again, in a new term. A server that stopped while handing over also goes on by itself once the replica that asked
follows it again in the same term, and steps aside once that replica calls it as the new primary. A server that took
over calls the one that it followed until it answers, also after `FORCE`, with pauses that grow from a second to a
minute. A primary that never began to hand over refuses the call and goes on accepting writes, since it can't tell the
caller from a copy of a replica's disk promoted elsewhere; the new primary then shows the problem
[two servers accept writes](guides/problems/two-primaries.md), and `REPLICA OF` on the old one ends it. Without [automatic failover](#automatic-failover), other replicas don't follow the new primary by
themselves: send them `REPLICA OF`. Both
commands need the right `admin`.

### Following another primary

`REPLICA OF <address>` makes a replica follow another primary, and makes an old primary a replica of the new one, also
one that still accepts writes because it never heard of the promotion, or one that stopped while handing over. While a
handover runs, it answers `NOT_REPLICA` with the seconds to wait. First it asks the other server whether it has
every change of this one. An old primary stops accepting writes before it asks, and accepts them again if the answer is
an error.

- **If it does,** the answer is `OK`, and this server follows it from where it is, also after a restart.
- **If this server has changes that the other one lacks,** such as the last writes of an old primary that weren't
  copied before a forced promotion, it writes them to a file of their own in the directory `replaced` of its data
  directory, such as `replaced/3-20261216T104500Z.changes`, and gets a new copy of the other server's data. The answer
  is `OK`, then how many changes and points there are, over which time, and the name of the file. The log says the
  same. Until the copy is in place, for which this server starts again by itself, it doesn't stand by itself, and
  `REPLICA PROMOTE` is refused. `REPLICA PROMOTE FORCE` or `ALONE` makes it the primary with the data that it has, also
  while it receives the copy: the copy is dropped, and the file of changes is renamed to end in `.restored`, since the
  data has them again. The answer says what is lost, such as `OK this server goes on with its own data, up to position
  48215 of term 3. It lacks what 10.0.0.6:7422 confirmed after position 48210, in term 4, up to at least position
  51377, 3167 changes, at 2026-12-16 10:47:12 UTC. 10.0.0.6:7422 keeps those changes, and sets them aside when it
  follows this server`. Once the copy is complete, the answer is `COPY_INCOMPLETE`, and the copy goes in place at once.
- **If its logs don't have all of those changes anymore,** they can't be set aside, and the answer is `CHANGES_LOST`.
  Nothing changed. Keep the data directory if they matter, and start a new replica with an empty one.
- **If the other server doesn't answer or refuses,** the answer is `PRIMARY_UNREACHABLE`.

`nova-server changes <file>` prints what such a file has as commands, such as `WRITE` and `DELETE`, one change after
another. Nothing is sent: somebody may have written a newer value since, so you decide which to send again to the
primary. It needs no setting, and the file stays as it is:

```
$ nova-server changes /var/lib/nova/replaced/3-20261216T104500Z.changes
# The changes after position 48210 that only this server had, as commands. ...
# change 48211
WRITE cpu{host="a"} 1797417900000 0.42
# change 48212
DELETE cpu{host="b"} 1797417000000 1797417900000
# 2 changes with 1 point from 2026-12-16 10:45:00 UTC to 2026-12-16 10:45:00 UTC
```

A file whose name ends in `.restored` has changes that are part of the server's data again, since it was promoted
before its copy was in place: nobody needs to send them, and `nova-server changes` says so.

With failover on, a primary can't follow another server, since the voters choose the primary; a server that the voters
replaced can. It needs the right `admin`.

### Automatic failover

With the setting [`failover`](OPERATIONS.md#configuration-file) `"on"` and three voters, such as a primary, a replica,
and a witness, the voters take a replica for the primary once the old one is gone, usually within 7 seconds, as [RFC
0026](rfcs/0026-automatic-failover.md) describes:

- The primary accepts writes only while a majority of the voters confirm it, and refuses them with `NO_MAJORITY`
  otherwise. A primary that is cut off stops within `failover_lease_ms`.
- The replica that wins becomes the primary in a new term, and the other replicas follow it by themselves. The settings
  `primary_user`, `primary_password_file`, and `primary_tls` count for every voter on every server with data, since any
  of them may follow another one.
- The old primary refuses writes with `REPLACED` once it reaches a voter, also after a restart. Then it follows the new
  primary by itself, as `REPLICA OF` would. What it had confirmed and the new primary lacks goes to a file in
  `replaced/`, and it gets a new copy, which needs room for a second copy of the data beside the first. If its logs lack
  some of those changes, it stays replaced with `rejoin_failing=CHANGES_LOST`, for a person.
- A primary whose disk has kept writes waiting for `failover_stall_ms` asks for no lease, so a replica takes over once
  the lease is over. If the disk answers again before that, the primary gets a lease again.
- A replica doesn't stand while its clock differs from the primary's by more than a minute, or its default `retention`
  does, since it would delete points by them after a promotion. `REPLICA` shows `fits_primary=false` then.
- `REPLICA PROMOTE` on a replica asks the voters: the primary hands over its last changes and gives up its lease, and
  the voters elect the replica at once, so no write is lost. If they don't, because the replica leaves or can't win, the
  primary accepts writes again by itself, about 10 seconds later with the default lease, and the replica follows it. A
  server that restarts while it hands over takes over by itself only in the term right after the last one it has data
  of, in which nobody else can have confirmed a write. If another voter stood in that term, it waits: `REPLICA` names
  that voter as `failover_waits_for`, and `/status` says why.
- A replica doesn't take over by itself if its data may be older than `max_failover_lag_ms`: it was further behind at
  its last contact with the primary, or another voter heard from the primary for longer after that contact, so the
  replica lacks what the primary confirmed meanwhile. A voter that has heard from no primary since it started can't
  tell, and votes as before. `REPLICA` lists the voters that refused the replica in its last election, with the code of
  each reason, such as `failover_refused=OLD_DATA@10.0.0.7:7422`, and `/status` shows the same as `failover_refused`.
  The codes are `OLD_TERM`, `VOTED_ELSEWHERE`, `LEASE_HELD`, `SHORTER_HISTORY`, `BETTER_REPLICA`, and `OLD_DATA`. The
  replica judges itself too, and lists its own address with `OLD_DATA` if it knows that the primary went on. When
  `REPLICA PROMOTE` fails because voters refused, the answer names them; with `OLD_DATA`, `REPLICA PROMOTE FORCE`
  takes over without the changes that the replica lacks. They stay in the old primary's log, which helps only if its
  disk survived.
- `REPLICA PROMOTE FORCE` asks the voters too, without the primary and without the limit of `max_failover_lag_ms`; they
  still wait until the old primary's lease is over, and so does the replica itself: **`FORCE` doesn't override a
  lease**. While the old primary still reaches the replica, its lease may rest on the replica, so the replica can't win,
  and the answer says so. Sent to a server that isn't a replica, `REPLICA PROMOTE` is refused with `FAILOVER_ON`, with
  `FORCE` or without. With failover on, `REPLICA PROMOTE` without `FORCE` is refused at once on a replica whose clock or
  default `retention` doesn't fit, since the voters wouldn't elect it.
- If two of three voters are lost for good, no majority is left and nothing is promoted, since the survivor can't know
  whether the others are off. **Make sure that they are**, then send `REPLICA PROMOTE ALONE`: it turns failover off on
  this server, and makes a replica the primary without votes. Sent to a primary that refuses writes with `NO_MAJORITY`,
  it only turns failover off, so that the primary accepts writes again. Failover stays off after a restart, until you
  delete the file `FAILOVER_OFF` in the data directory; the other servers have to follow this one again first.

## Logging in

If the server [has a password](OPERATIONS.md#passwords), `AUTH` has to be the first command of each connection:

```text
AUTH 3f1c...
OK
```

Until then, every other command is refused with `NOAUTH` and not carried out, and a request can have 1 KiB. The user
`default` doesn't have to be named. [Others](OPERATIONS.md#users) do, as in `AUTH grafana 3f1c...`, and may be allowed to send
only some commands. The rest is refused with `NOPERM`. The answer to a wrong password takes a second, and the third ends the connection.
A client can send `AUTH` and more commands without waiting: they are carried out if the password was right.

## Asking what a server can do

`HELLO` says which versions of Nova's protocol a server speaks, and what it can do:

```text
HELLO
HELLO server=nova version=0.2.0 protocol=1 protocols=1-1 features=audit,backup,batch,delete,describe,http,lists,previews,query,replication,retention,rollup-names,rollups,rules,timeseries
```

- **`protocol`** is the version that this connection speaks, and **`protocols`** are the oldest and the newest that the
  server speaks. There is only version 1 so far.
- **`HELLO <version>`** chooses the version for this connection. One that the server doesn't speak is refused with
  `PROTOCOL_VERSION`, and nothing changes. A connection that never asks speaks version 1.
- **`features`** are names for what the server can do. More can follow, and more names after `features`, so ignore what
  you don't know.
- With a [password](#logging-in), `HELLO` needs a login first. Send `AUTH`, and `HELLO` right after it.
- Every connection can reach another server, for example through a proxy, so ask again after connecting again.

**Ask for a feature before you use it, instead of comparing versions of Nova.** Every server has `PING`, `WRITE`,
`RANGE`, `INFO`, `AUTH`, and `HELLO`. Everything else belongs to a feature:

| Feature | What it stands for |
| --- | --- |
| `audit` | [`AUDIT`](#who-did-what) |
| `backup` | [`BACKUP`](#backups) |
| `batch` | `BATCH` |
| `delete` | [`DELETE`](#deleting-points) |
| `describe` | Labels that aren't part of the name of a series: `TS.CREATE`, and the options of `TS.ADD`, for [Redis clients](REDIS.md) |
| `http` | [HTTP](HTTP.md), [data from Prometheus](PROMETHEUS.md), and [PromQL](PROMQL.md). They need the setting `http_listen` |
| `lists` | [`LIST`, `TOP`](#lists), and [`MEMORY`](#what-uses-memory) |
| `previews` | [`EXPLAIN`](#seeing-what-a-command-would-remove) in front of `DELETE`, `RETENTION SET`, `RETENTION REMOVE`, or `MERGE` |
| `query` | [`QUERY` and `EXPLAIN QUERY`](#queries) |
| `replication` | [`REPLICA`](#replication), and servers that follow a primary. It has to be turned on in the settings |
| `retention` | [`RETENTION`](#retention) |
| `rollup-names` | [Queries](#rollups) by the name of a rollup, such as `cpu:1m`. A server without them answers that there are no series |
| `rollups` | [`ROLLUP`](#rollups) |
| `rules` | Rollups from one series into another, for [Redis clients](REDIS.md): `TS.CREATERULE`, `TS.DELETERULE`, and `TS.INFO` |
| `timeseries` | The other commands of Redis for time series, such as `TS.ADD` and `TS.RANGE`, for [Redis clients](REDIS.md) |

A feature that was left out when the server was built is missing. The list says what the server can do, not what your
user may do: without the [right](OPERATIONS.md#users), a command still gets `NOPERM`. A witness only has `replication`.

[What stays the same](COMPATIBILITY.md) says what you can rely on when Nova is updated. If you write a client, the
[requests with their exact answers](../crates/server/tests/protocol/version-1.txt) that Nova is tested with help to test
yours too.

## Formats and limits

### How a connection works

Commands and answers are lines of UTF-8 that end with a line break. **Each command gets exactly one line as its
answer**, in the order of the commands:

- Names of commands can have small letters, spaces around a command don't matter, and a line may end with `\r\n`. An
  empty line is an unknown command, and gets an answer too.
- **The first byte decides the protocol for the whole connection.** With `*`, it is the [protocol of
  Redis](REDIS.md), in which commands are sent as lists of arguments. Otherwise, it is this one.
- **A client can send many commands before it reads the answers.** That is much faster than waiting for each one, and
  Nova stores writes that arrive together in one go. Read the answers meanwhile: once 16 MiB of them wait for a client,
  Nova reads no more of its commands, and closes the connection if it takes none of them for 60 seconds.
- An error is an answer like any other, and the commands after it are carried out. A few close the connection, since
  Nova can't tell where the next command begins: `REQUEST_TOO_LARGE` and `INVALID_TEXT`, and those below that say so.
- One line can come without a command: `IDLE_TIMEOUT`, right before Nova closes a connection that was idle. So if a
  client finds it in place of an answer, its command wasn't carried out.

### Numbers

- **Times** are whole numbers of milliseconds since 1970, from -9223372036854775808 to 9223372036854775807. Nova can't
  know that a program sent seconds: such points are in January 1970, and with a [limit](#retention) they are gone at
  once.
- **Values** are 64-bit floating-point numbers, such as `42`, `-0.5`, `.5`, and `1e300`. `NaN`, `inf`, and `-inf` are
  values too, and so is `infinity`, in any case. A number that is too large for 64 bits becomes `inf`.
- **Answers** have the shortest digits that give the same value again, and `NaN`, `inf`, and `-inf`. `QUERY` writes very
  large and small numbers as `1e300`, and `RANGE` writes all of their digits.

### Limits

**The name of the metric and all labels have at most 12,288 bytes together, where each label counts two more. There are
at most 256 labels.** A single name or value has no limit of its own. That is about the length of the series as it is
written, without quotes, so the longest has about 12,000 letters of English, 6,000 of Cyrillic or Arabic, or 4,000 of
Chinese. A longer one is refused with `INVALID_LABELS`, or `INVALID_METRIC` if the name of the metric alone is far too
long, and the message says both sizes: "the series has 13,001 bytes of
names and labels, and at most 12,288 are allowed". [Rollups](#rollups) may add up to 512 bytes to the names that they
make, and queries take those. The labels of a description (`TS.CREATE … LABELS`) have the same limit, counted on their
own. [RFC 0016](rfcs/0016-longer-names-and-labels.md) explains the numbers.

**Values, and names of labels, can be any text** that isn't empty, also with line breaks. In quotes, `\"` and `\\` stand
for themselves, `\n`, `\r`, and `\t` for a line break, a carriage return, and a tab, and `\u{1b}` for any character by
its number in hexadecimal. Nova writes control characters, U+0080 to U+009F, U+2028, and U+2029 that way in answers, so
an answer stays one line. A name of a label without quotes starts with a letter or `_`, and only letters, digits, `_`, and
dots follow, as in `service.name`. Any other is in quotes: `requests{"http route"="/cart"}`. Two names are the same only
if their bytes are, so `a.b` and `a_b` are two labels. Names of metrics have letters, digits, `_`, `-`, `.`, and `:`.

Other limits: WAL frame payloads are capped at 32 KiB, requests are capped at 256 KiB, the server
allows up to 10,000 active TCP connections, and clients are closed if they don't accept any of a pending
response for 60 seconds. Idle clients stay connected, but those idle for more than 60 seconds are closed when
all connections are in use and another client needs one. While requests of more than 8 KiB wait for
[memory](OPERATIONS.md#queries-at-once) that others hold, so is a client that began such a request and doesn't send the
rest for 60 seconds.

By default the server accepts 1,000,000 series, 100,000 of them for one metric, and 100,000 distinct
values for one label name. All series together can also take at most three quarters of the memory below, where each
counts twice, because files need an index of them too. A write that would create a series beyond that is refused,
while existing series stay writable. This stops a label holding something unique, such as a request ID, from using
up memory.

New points are kept in memory and in the log. After every 1,000,000 points or 64 MiB, and at the
latest [10 seconds](OPERATIONS.md#configuration-file) after the first of them, Nova moves them to an immutable, compressed
file in the `segments` directory and deletes the log. Reads use both. Small
files are merged into larger ones in the background. That needs free space for the merged file, which
can be as large as 4 GiB. A log also ends once it has 1 GiB, even if its points take less than 64 MiB in memory.

Memory for points and series is limited to about 2 GiB (`max_memory_bytes`). The process takes
more, also for queries, so [plan for twice the limit](guides/capacity.md#memory). On Linux, Nova
[lowers it by itself](OPERATIONS.md#queries-at-once) if the machine or container has less than 8 GiB. **Elsewhere, set a
lower limit yourself**, or the system can end Nova when many series or points arrive. Writes that reach the limit
wait for points to move to disk. Nova keeps an index of every file in memory, with all of its series. If series
and indexes take up three quarters of the limit, files are merged earlier, which rewrites more and frees memory.
Writes are refused with `MEMORY_LIMIT` if the disk is failing, or if series and indexes fill the memory although
nothing is left to merge. The message and the log say how much each takes. Then raise `max_memory_bytes`, or
[keep points for a shorter time](#retention). A start reads the logs within the same limit, and moves points to disk
on the way as writes do.

Reads have [limits of their own](OPERATIONS.md#configuration-file). `RANGE` has those of a query: it returns at most
`max_query_result_points` points, and is refused with `RESULT_LIMIT` otherwise, so read a long range in parts. The text
of an answer counts toward `max_query_memory_bytes` together with the result. An answer that waits for its client counts
toward the memory for such answers, and if those of other clients leave no room for it, it is refused with
`MEMORY_LIMIT`. Try it again later then. The same goes for a read that has to wait for others while those that wait
already leave no room for what it asks for, and for the commands that set or remove [rules](#retention) and that delete
points.

`WRITE` is an upsert keyed on `(series, timestamp)`: writing an existing timestamp again replaces
the previously visible value. Points may be written in any timestamp order — Nova does not require
monotonically increasing timestamps per series — and `RANGE` always returns results in ascending
timestamp order regardless of the order they were written or replayed from the WAL in.

`BATCH` validates every point before execution, persists the batch in one checksummed WAL frame,
and makes the points visible only after that frame is stored. Duplicate `(series, timestamp)` pairs
inside a batch use the last value in command order. A batch must fit in one 32 KiB frame, where
each point takes 18 bytes plus its metric name and labels: about 1,200 points with 9-character names.
That is usually reached long before the limit on requests.

### Errors

Failures respond with `ERR <CODE> <message>`, where `<CODE>` is a stable, machine-readable
identifier that a client can match on without parsing the human-readable message. For a program that writes, there are
four kinds:

| Codes | What to do with the points |
| --- | --- |
| `DISK_FULL`, `MEMORY_LIMIT`, `MEMORY_SHORT`, `TOO_MANY_CONNECTIONS`, `USER_CONNECTION_LIMIT`, `TOO_MANY_ATTEMPTS`, `IDLE_TIMEOUT` | Nothing of this command was stored. Keep them, and send them again after a pause that grows |
| `READ_ONLY`, `REPLACED` | Nothing was stored. Send them to the primary, which the message names |
| `NO_MAJORITY`, `IO`, and a connection that ends before the answer | They may be stored. Keep them, and send them again after a pause |
| All others | Sending the same again doesn't help. Correct what the message says |

Sending points again changes nothing if they were stored. But if somebody else wrote another value for the same time
meanwhile, or deleted the point, the repeated write replaces that. So let one program write each series, and send points
in their order.

All codes:

| Code | Meaning |
| --- | --- |
| `UNKNOWN_COMMAND` | The command name isn't recognized |
| `WRONG_ARITY` | The command was sent with the wrong number of arguments |
| `INVALID_ARGUMENT` | A Redis client sent several words as one argument; nothing was carried out. [What an argument can be](REDIS.md#commands) |
| `INVALID_METRIC` | The metric name is empty, too long, or contains unsupported characters |
| `INVALID_LABELS` | The labels are malformed, repeated, too long, or too many, or a write has the label `__name__`, which is [reserved](#commands) |
| `INVALID_NAME` | A name in quotes isn't written correctly |
| `INVALID_NUMBER` | A timestamp, value, or count couldn't be parsed |
| `INVALID_RANGE` | `start` was greater than `end` |
| `INVALID_MATCHER`, `INVALID_REGEX` | A condition on a label is malformed |
| `INVALID_OPERATION`, `INVALID_LAST`, `INVALID_BUCKET`, `INVALID_GROUPING` | What a query should compute is malformed |
| `INVALID_RETENTION` | A limit isn't `forever` or a positive whole number with a unit |
| `INVALID_RULE`, `RULE_LIMIT`, `UNKNOWN_RULE` | A retention rule uses an invalid label name, would be one too many, or doesn't exist |
| `INVALID_ROLLUP`, `ROLLUP_NAME`, `ROLLUP_EXISTS`, `UNKNOWN_ROLLUP` | A [rollup](#rollups) can't be added or removed like this |
| `NOT_IN_ROLLUP` | A query by the name of a [rollup](#rollups) asks for something that can't be calculated from what it keeps |
| `ROLLUP_OUTPUT` | Only Nova writes the values of a [rollup](#rollups); nothing was changed |
| `ROLLUP_FROZEN` | A deletion would split a period of a [rollup](#rollups) whose points are partly gone already |
| `DELETION_LIMIT` | Too many deletions wait for their points to be removed from the files; nothing was deleted. Nova is making room, and the message says after about how many seconds to try again |
| `CHECKPOINT_FAILED` | [Points can't be moved from memory to disk](guides/problems/checkpoint-failed.md), and the deletion has to wait for that; nothing was deleted. Nova keeps trying, so try again later |
| `BATCH_TOO_LARGE` | A `BATCH` didn't fit in one WAL frame; nothing was written, so split it and retry |
| `SERIES_EXISTS` | A series that should be created exists already |
| `SERIES_LIMIT`, `METRIC_SERIES_LIMIT`, `LABEL_VALUES_LIMIT` | The write would create a series beyond a [limit](OPERATIONS.md#configuration-file); nothing was written |
| `SERIES_MEMORY_LIMIT` | The write would create a series, and the existing ones leave [only enough memory](#formats-and-limits) for their points; nothing was written |
| `MEMORY_SHORT` | The write would create a series, and memory is [short on the machine](OPERATIONS.md#when-memory-gets-short); nothing was written. This passes by itself, so the same write works later. Writes to existing series work all the time |
| `MEMORY_LIMIT`, for a write | Memory is full and points can't be moved to disk; nothing was written. It has other reasons for [reads](#formats-and-limits) and for a request that arrives too slowly, below |
| `NO_BACKUP_DIRECTORY` | The server has no [`backup_dir`](OPERATIONS.md#backups), so there are no backups |
| `INVALID_INPUT` | A [backup](#backups) can't have this name |
| `BACKUP_RUNNING`, `BACKUP_EXISTS` | Another backup is being made or waits already, or there is one with this name. A backup during a copy for a replica [waits](#backups) instead |
| `BACKUP_DISK_FULL` | There is too little space for the backup, or the database needs it. Nothing is left of the backup |
| `BACKUP_FAILED` | Points can't be moved to disk, so the backup would miss some. [What to do](OPERATIONS.md#other-ways-to-copy-a-database) |
| `BACKUP_STOPPED` | The server is stopping, so the backup was given up |
| `READ_ONLY` | The server is a [replica](#replication) and accepts no writes. The message names the primary. A primary that hands over to a replica answers the same |
| `REPLACED` | A replica [took over](#promoting-a-replica) from this server, which accepts no writes. The message names it |
| `NOT_REPLICA` | `REPLICA PROMOTE` was sent to a server that isn't a replica, or `REPLICA OF` to one that can't follow another now |
| `CHANGES_LOST` | `REPLICA OF`: this server has changes that the other one lacks, and its logs don't have all of them anymore, so they can't be set aside. Nothing changed |
| `REPLICA_OF_FAILED` | `REPLICA OF` couldn't set changes aside or store the new role. The message says why |
| `PRIMARY_UNREACHABLE` | The primary doesn't answer, so a replica can't take over without losing writes. The message says how recent its data is. For `REPLICA OF`, the other server doesn't answer or refuses |
| `COPY_INCOMPLETE` | The replica doesn't have all the data of its primary yet, so it can't be promoted: it has none yet, or a copy that is complete goes in place now. Without `FORCE`, also while it waits for a copy: the answer then says that `REPLICA PROMOTE FORCE` promotes it with the data that it has, and says what it lacks |
| `PROMOTE_FAILED` | The primary didn't hand over in time, or the connection broke during the handover. The message says what to do |
| `REPLICATION_OFF` | `REPLICATE` or `REPLICA` was sent to a server without the setting `replication` |
| `REPLICATION_VERSION` | Two servers have no version of replication in common. The message says which to upgrade |
| `REPLICA_TOO_OLD` | A replica of an older version can't read what its primary writes. [Upgrade it](#upgrading): it follows by itself then |
| `FAILOVER_OFF` | `VOTE` was sent to a server without the setting `failover`, or on which `REPLICA PROMOTE ALONE` turned it off |
| `FAILOVER_ON` | `REPLICA PROMOTE` was sent to a server that isn't a replica, or `REPLICA OF` to a primary, while [automatic failover](#automatic-failover) chooses the primary |
| `NO_MAJORITY` | With [automatic failover](#automatic-failover), the primary can't reach a majority of the voters, so it accepts no writes or other changes until it can. A write or other change with this answer may have been carried out |
| `WITNESS` | The server is a witness for [automatic failover](rfcs/0026-automatic-failover.md), which has no data. It only answers logging in, `PING`, `VOTE`, and `REPLICA` |
| `NOT_PRIMARY` | `REPLICATE` was sent to a replica. The message names its primary |
| `TOO_MANY_REPLICAS` | The primary has 8 replicas already |
| `DISK_FULL` | The disk has [too little space](OPERATIONS.md#disk-space) left; nothing was written, so try again later |
| `SERIES_LIMIT`, `SCAN_LIMIT`, `RESULT_LIMIT`, `MEMORY_LIMIT`, for a read | The query or `RANGE` needs more than a [limit](OPERATIONS.md#configuration-file) allows. With `MEMORY_LIMIT`, the message can also say that answers which other clients don't read, or queries and administrative commands that wait for others, leave no room; try again later then |
| `COUNT_OVERFLOW` | The query counts more points than fit into 64 bits |
| `DEADLINE_EXCEEDED` | The query ran, or waited for others, for too long |
| `HTTP_NOT_SUPPORTED` | An HTTP request arrived. The connection is closed. [`http_listen`](HTTP.md) adds an address for HTTP |
| `TLS_NEEDED` | The connection isn't encrypted, but [has to be](OPERATIONS.md#encryption) on this address. It is closed |
| `TLS_NOT_SUPPORTED` | An encrypted connection arrived at an address for others. It is closed. [`tls_listen`](OPERATIONS.md#encryption) adds an address for it |
| `REQUEST_TOO_LARGE` | A request exceeded the configured byte limit. It wasn't carried out, and the connection is closed |
| `MEMORY_LIMIT`, with the connection closed | The rest of a long request didn't arrive for as long as [`client_idle_timeout_ms`](OPERATIONS.md#configuration-file), while others needed its memory. It was not carried out, and the connection is closed |
| `INVALID_TEXT` | The request isn't valid UTF-8. It wasn't carried out, and the connection is closed |
| `NOAUTH` | The command needs a login, or the client took too long to log in |
| `WRONGPASS` | The user or the password is wrong |
| `NOPERM` | The user doesn't have the [right](OPERATIONS.md#users) that the command needs |
| `NO_PASSWORD_SET` | `AUTH` was sent to a server without a password |
| `TOO_MANY_ATTEMPTS` | Too many passwords from the same address wait to be checked. The connection is closed |
| `USER_CONNECTION_LIMIT` | The user has as many connections as its [`max_connections`](OPERATIONS.md#users) allows. The login is refused, and the connection stays, as do the user's others. Over [HTTP](HTTP.md), 503 |
| `TOO_MANY_CONNECTIONS` | All [`max_connections`](OPERATIONS.md#configuration-file) are taken. nova-cli, Nova's Rust client and [HTTP](HTTP.md) show this code. The server itself sends `-ERR max number of clients reached` as the first line, whatever the protocol, and closes the connection. Nothing was carried out |
| `PROTOCOL_VERSION` | `HELLO` asked for a version of the protocol that the server doesn't speak. The connection keeps the one that it had |
| `FORBIDDEN_ORIGIN` | A web page sent a request over [HTTP](HTTP.md#web-pages), which isn't allowed |
| `SERIES_REFUSED` | Nova can't store some of the series that [Prometheus](PROMETHEUS.md#series-that-nova-refuses) sent. All others are stored |
| `TIMEOUT` | The client took too long to send its request over HTTP |
| `IDLE_TIMEOUT` | The client was idle for longer than the idle timeout, and another one needed its connection. It comes without a command, and the connection is closed |
| `CORRUPT` | A [segment](OPERATIONS.md#repairing-damaged-segments) or another file of the database is damaged and needs a repair. The answer to a read or a write names the file, and the server's log says where it is |
| `INCOMPLETE` | Points that the query needs can't be [read](OPERATIONS.md#repairing-damaged-segments), and the server is set to refuse such answers with `incomplete_answers` |
| `IO` | Reading or writing a file failed. The answer to a read or a write names the file, and the server's log says where it is |

## Command-line client

`nova-cli` sends one command given as arguments, or starts an interactive session, similar to `redis-cli`:

```text
$ nova-cli
nova> PING
PONG
nova> WRITE cpu.usage 1700000000000 42.5
OK
```

The examples below that start with `nova-cli` need the program itself. After the command above, it is at
`target/release/nova-cli`. In a shell, put single quotes around a series or selector with labels, as in
`nova-cli WRITE 'cpu{host="web-01"}' now 42.5`, because the shell would otherwise remove its double quotes.

The interactive CLI keeps one server connection open, supports line editing and command history,
and understands local commands such as `HELP`, `?`, `CLEAR`, `QUIT`, `EXIT`, and `Q`.

At a terminal, an answer can be followed by a note about what probably isn't meant that way: a time long ago, such as
seconds in the place of milliseconds, a new point that has expired already, or a metric that doesn't exist. Notes never
appear with `--raw`, `--json`, or `--csv`, or in output that goes elsewhere. To find them, the CLI can send one more
command that reads, but not after an answer with points.

The Tab key completes commands and the words of a query, such as `AVG`, `EVERY`, and `BY`, or lists them
if there are several. Gray text behind the cursor shows what is still missing. If it starts with the rest of
a word, the right arrow key accepts that. With `--no-color` there are no hints, because they would look like
something you typed.

The Tab key also knows the names in the database: metrics, and within braces the labels and their values, such as
`cpu{region="` and then Tab. It shows up to 50 at once, and `...` if there are more. The CLI asks the server for them with
`LIST` over a second connection, only when you press Tab. If there is no answer within 0.3 seconds, nothing happens, and
you can press Tab again. Labels that were given with `TS.CREATE` are among them, but `QUERY` and `DELETE MATCHING` don't know
those.

History is stored at `~/.nova-cli-history` by default; use `--history-file path/to/history` to choose a
different file or `--no-history` to disable it. A command is stored there before it runs.

In a terminal, control characters in an answer are shown as symbols, such as `␛`, so that they can't change the
terminal. Output that goes elsewhere has them unchanged. A command can't contain a line break, because the server
reads each line as a command of its own.

`nova-cli` connects to `127.0.0.1:7422` by default. Use a full address:

```bash
nova-cli --address 127.0.0.1:7422 INFO
```

or split host and port, matching common database-client conventions:

```bash
nova-cli -h 127.0.0.1 -p 7422 INFO
```

The CLI also supports `NOVA_ADDRESS`, `NOVA_HOST`, `NOVA_PORT`, `NOVA_CLI_HISTORY`, and `--no-color`. Piped
input is accepted and reuses one connection:

```bash
printf 'PING\nINFO\n' | nova-cli --raw
```

### Encryption

If the server has [an address for encrypted connections](OPERATIONS.md#encryption), give `nova-cli` that address and say
which certificates to trust:

```bash
nova-cli --address nova.example:7425 --tls
nova-cli --address nova.example:7425 --tls-ca cert.pem
```

- `--tls` trusts what your system trusts, so a certificate from a well-known issuer.
- `--tls-ca` only trusts what is in a file. That is the certificate of the server itself if you made it, and otherwise that
  of its issuer. `NOVA_TLS_CA` can name the file too.

The certificate has to be for the host in the address.

Before `nova-cli` sends a password to another machine without encryption, it warns you. There is no option to trust any
server.

### Passwords

If the server [has a password](OPERATIONS.md#passwords), `nova-cli` takes it from the first of these that is set:

1. The file that `--password-file` or `NOVA_PASSWORD_FILE` names.
2. The environment variable `NOVA_PASSWORD`.
3. A question, if a person is at the terminal. What you type isn't shown.

```bash
NOVA_PASSWORD_FILE=nova-password nova-cli INFO
```

If the server [has several users](OPERATIONS.md#users), name yours with `--user` or `NOVA_USER`. Otherwise, the password is
that of `default`.

- There is no option for the password itself, and `nova-cli AUTH ...` is refused, because others can see the command
  line and the shell saves it.
- In an interactive session, `AUTH` asks for the password again, for example after it was changed. Commands that start
  with `AUTH` or `HELLO` are never saved in the history.
- `nova-cli` logs in again whenever it opens a connection. If the server refuses the password, it doesn't try the same one
  again by itself.
- If the server wants a password before a command, nothing was carried out. After you typed it, the command is sent again,
  also if it writes.
- Commands from a pipe can't wait for a person, so they need the file, the variable, or `AUTH <password>` as the first
  line.

**The password isn't encrypted on its way to the server.**

### Relative times

Wherever a command takes a time, except for [`DELETE`](#deleting-points), the CLI also accepts one that is relative to now:

```text
nova> WRITE cpu.usage now 42.5
nova> RANGE cpu.usage -1h now
nova> QUERY cpu.usage -7d now AVG EVERY 1h
```

- `now` is the current time, `-1h` is an hour ago, and `+5m` is in five minutes. `now-1h` means the same as `-1h`.
- The units are `ms`, `s`, `m` for minutes, `h`, `d`, `w`, and `y` for 365 days. They can be combined, as in
  `-1h30m`.
- The period after `EVERY` can have these units too.
- A number without a unit is a timestamp in milliseconds, even if it is negative: `-1000` is one second before 1970.

The CLI turns these into milliseconds before it sends the command, with the clock of the computer it runs on.
The server itself only accepts milliseconds.

### Output for other programs

Answers are shown as tables by default. One of these options changes that:

| Option | Output |
| --- | --- |
| `--json` | One line of JSON for each command |
| `--csv` | CSV with a header |
| `--raw` | What the server sent, as described above |

With the points of the [quick start](../README.md#quick-start):

```text
$ nova-cli --json QUERY 'cpu{host="web-01"}' 0 now LAST 1
[{"metric":"cpu","labels":{"host":"web-01","region":"lagos"},"points":[{"timestamp":1700000000000,"value":42.5}]}]

$ nova-cli --csv RANGE 'cpu{host="web-01",region="lagos"}' 0 now
timestamp,value
1700000000000,42.5
```

- Numbers can be read back exactly. JSON has no numbers for infinity and for values that aren't a number, so these are
  the strings `"Infinity"`, `"-Infinity"`, and `"NaN"`.
- `RANGE` gives `timestamp` and `value`. `QUERY` adds the series, in CSV as the column `series`. `INFO`, `MEMORY`,
  and `EXPLAIN` give an object in JSON, and the columns `name` and `value` in CSV.
- `RETENTION` gives `{"default":"30d","rules":[{"limit":"1d","selector":"cpu"}]}` in JSON, and the columns `selector` and
  `limit` in CSV, where the first row has no selector and is for all other series.
- `LIST` gives `{"more":false,"names":["cpu","memory"]}` in JSON, and the column `name` in CSV, which doesn't say whether there
  are more. `TOP` gives `[{"name":"host","series":12,"values":3}]` and the columns `name`, `series`, and for labels `values`.
- `AUDIT` gives objects with `number`, `time`, `user`, `address`, `command`, `result`, and `count` in JSON, and columns
  with these names in CSV.
- A refused command is `{"error":{"code":"...","message":"..."}}` in JSON. In CSV it goes to the error output.
- `BACKUP START` and `BACKUP STATUS` give an object in JSON, and the columns `name` and `value` in CSV.
- The exit status is 1 if the server refused a command, in every format. It is 3 if a
  [backup](OPERATIONS.md#damage-in-a-backup) was made and something is damaged, which the error output describes.

Output that doesn't go to a terminal has no colors, and the CLI adds no control characters to it.

### Import and export

`IMPORT` and `EXPORT` move points between files and the server. They are commands of the CLI, and the server only sees
`BATCH` and `QUERY`.

```text
IMPORT <file> [INTO <series>] [PRECISION ns|us|ms|s] [AS csv|jsonl|influx]
EXPORT <file> <selector> [<start> <end>] [AS csv|jsonl]
```

```bash
nova-cli EXPORT cpu.csv 'cpu{region="lagos"}' -30d now
nova-cli IMPORT cpu.csv
gunzip --stdout cpu.jsonl.gz | nova-cli IMPORT - AS jsonl
```

The end of the file's name gives its format: `.csv`, `.jsonl` or `.ndjson`, and `.lp` or `.line`. Any other name
needs `AS`. The name `-` stands for the standard input or output, which only works outside of the interactive session. Inside
it, names of files can't contain spaces.

| Format | Content |
| --- | --- |
| `csv` | A first line that names the columns, and a line for each point |
| `jsonl` | JSON Lines, such as `{"metric":"cpu","labels":{"host":"web-01"},"timestamp":1700000000000,"value":42.5}` |
| `influx` | The line protocol of InfluxDB, for imports only |

**CSV** needs the columns `timestamp`, in milliseconds, and `value`, in any order. The series is given in one of three
ways:

- A column `series`, such as `cpu{host="web-01"}`. Exports have this form. Its quotes are doubled, as always in CSV.
- A column `metric`. Every other column is then a label, and empty fields mean that the series doesn't have it.
- `INTO <series>`, if all points belong to one. This reads what `--csv RANGE` prints.

**InfluxDB's format** has several fields in a line. Each becomes a series of its own:

```text
cpu,host=web-01 usage=42.5,idle=57.5 1700000000000000000
```

This gives `cpu.usage{host="web-01"}` and `cpu.idle{host="web-01"}`. A field called `value` gets the name of the
measurement alone. `true` and `false` become 1 and 0. Fields with text are left out and counted, because Nova stores only
numbers. Integers above 2<sup>53</sup> are rounded.

Timestamps are nanoseconds unless `PRECISION` says otherwise, and are rounded down to
milliseconds. If two points of a series fall into the same millisecond, the later line replaces the earlier one. Lines
without a timestamp get the time at which the import started.

How both behave:

- Numbers stay the same bit for bit, except that all kinds of "not a number" become one.
- The memory they need doesn't depend on the size of the file.
- An import stops at the first wrong line and reports its number. Everything before that line is stored. When you have corrected
  the file, import it again.
- An import that is interrupted, for example with Ctrl-C, has stored some of the points, and not always those of the first
  lines. Import the file again to complete it.
- Importing a file again is safe, because points that are stored already are replaced with themselves. Lines in InfluxDB's
  format without a timestamp are the exception: they get a new one each time, and are stored again.
- An import sends several batches at once, over up to 16 connections. A batch takes at most 16 KiB in the server's log,
  which is at most 96 KiB as text, so a server with default limits accepts it. When memory is short, the server takes
  requests of up to 64 KiB only (see [when memory gets short](OPERATIONS.md#when-memory-gets-short)), so a batch whose names have very
  many escapes can be refused with `REQUEST_TOO_LARGE` then. If a file has several lines for the same timestamp of a
  series, the last one counts, as if they had been written one after the other.
- If the connection is lost during an import, the CLI reports the lines whose points may or may not be stored.
- Points that are older than their [limit](#retention) are imported and counted like all others, but they have expired
  already: no query or export returns them, and they are deleted later.
- An export reads one part after the other. Writes that happen at the same time may be missing. It
  never replaces an existing file, and a file only gets its name when it is complete.
- An export covers one metric. [`LIST METRICS`](#lists) shows which ones there are.

### Charts and live views

```text
CHART <selector> <start> <end> [<operation>]
LIVE <selector> [<period>] [<operation>]
TOP
LATENCY [<period>]
```

```text
nova> CHART cpu.usage{host="web-01"} -1h now
cpu.usage{host="web-01"}  last 45, lowest 12, highest 87.86
        88 ┤              ⢰                                       ⡇
           │              ⣸⠴⠒⠋⠉⠉⠓⠲⢤⡀                             ⣀⡧⠖⠋⠉⠉⠙⠲⢤⣀
           │           ⢀⡴⠚⠁        ⠉⠳⣄ ⢠                       ⣠⠞⠁        ⠈⠳⣄  ⢀
           │         ⢀⡴⠋             ⠈⠳⣼                     ⣠⠞⠁            ⠈⠳⣄⢸
           │        ⣰⠋                 ⠈⠳⡄                 ⣠⠞⠁                ⠈⠻
           │      ⣠⠞⠁                    ⠙⢦⡀             ⣠⠞⠁
           │ ⢸ ⢀⡤⠞⠁                        ⠙⠲⣄       ⡇⢀⣠⠞⠁
        12 ┤⣠⠼⠖⠋                             ⠈⠓⠦⢤⣀⣀⣀⡤⠗⠋
           └────────────────────────────────────────────────────────────────────
            2026-12-14 01:33:21 UTC                      2026-12-14 02:33:21 UTC
```

- `CHART` draws a range of time, with a chart for each series. Without an operation, every column shows the lowest and the
  highest value of its time, so that no peak is missing.
- `LIVE` draws the last 5 minutes, or the last `<period>`, again and again. For example, `LIVE cpu.usage 1h AVG BY region`.
- `TOP`, without anything after it, shows what `INFO` reports, how many points are new in each second, and how much memory the server uses. Replaced and
  expired points can make the number of new ones lower than it is.
- `LATENCY` sends `PING` about 100 times per second for 10 seconds, or for `<period>`, and shows how long the answers took.
  The time on the network and in the CLI is part of that. It also works with `--json` and `--csv`, in microseconds.

Operations are those of [queries](#queries). Without `EVERY`, the period fits the width of the terminal. A line connects
two points even if there is a long time between them. Up to eight series are drawn, and fewer if the terminal has no
room for them. All times are in UTC.

Press Q or Ctrl-C to end a view. The terminal is then as it was before. That is also so if the CLI is ended with
`kill` or its terminal is closed, during a view, at the prompt or while it asks for a password. It then ends with
status 143 or 129, 128 and the number of the signal, as a shell expects. If the server stops in the meantime, the view
says so and goes on when it is back. A view ends if the server then has another password. `CHART` and `LATENCY` also work without a terminal, while `LIVE` and `TOP` need one.

### Lost connections

If the server was restarted, or closed the connection because nothing was sent for a while, the next command
connects again by itself. When there is no server, the prompt changes to `not connected>`, and each command
tries again.

The connection can also be lost after a command was sent, but before its answer arrived. Then:

- `PING`, `RANGE`, `QUERY`, `EXPLAIN`, `LIST`, `TOP`, `MEMORY`, `INFO`, `HELLO`, `BACKUP STATUS`, `AUDIT`, and
  `RETENTION` and `ROLLUP` alone are sent once more, since they don't change anything.
- A backup goes on without the connection, as long as the server runs. `BACKUP STATUS` shows how it ended.
- Any other command is **not** sent again, and the CLI says that it doesn't know whether the command was
  carried out. Read the data to find out, or send the same points again. That replaces them with
  themselves, unless another client wrote to the same timestamps since.

Commands from a pipe stop at the first one without an answer. The CLI then reports the number of its line, and
exits with status 1. Several lines that were pasted into the interactive session stop there as well, but the
session goes on.

Connecting fails after 10 seconds. There is no time limit for answers, since a query can take long. Ctrl-C stops
waiting: the interactive session goes on with a new connection, and any other use of the CLI ends. A write may
then have been carried out or not.

### Diagnostics

To check the connection, run:

```bash
nova-cli DOCTOR
```

It says whether the server answers, whether the password is right, and which versions `nova-cli` and the server have. The
exit status is 0 if the server answers. That includes a server that needs a password when none was given, so that a health
check works without one. It is 1 if the password is wrong, or if one of them is too old for the
[protocol](#asking-what-a-server-can-do) of the other.

If a server doesn't know a command because it is older than `nova-cli`, a note below the answer says what it lacks.
