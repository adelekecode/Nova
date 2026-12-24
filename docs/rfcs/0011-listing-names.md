# RFC 0011: Seeing what a database contains

- Status: implemented in `crates/index`, `crates/engine`, `crates/protocol`, `crates/server`, and `crates/cli`
- Roadmap: Milestones 3 and 6

## Problem

Nobody can ask a database what is in it. You have to know the name of a metric to query it, and its labels to choose
between its series. Dashboards, completion of names while typing, and PromQL (N-29) all need lists of names.

Somebody whose database reaches its limit on series or memory has another question: where do they come from? `INFO` only
has the totals.

## Goals

- A client can list metrics, the labels of a metric, the values of a label, and the series that match.
- Every answer has a limit and says whether it is complete. A client can read a longer list in parts.
- Labels that were given with `TS.CREATE` are found like those in the key of a series.
- A client can see which metrics, labels, and values have the most series, and how much memory a metric or series uses.
- Writes don't wait long for any of this, however many series there are.

## Non-goals

- Searching for part of a name. `AFTER` finds the names that start with some text, see below.
- Selecting series of several metrics at once. `QUERY` can't do this either.
- The memory of queries, connections, and the process. This is about stored data.

## Commands

```text
LIST METRICS                       [AFTER <name>] [LIMIT <count>]
LIST LABELS [<selector>]           [AFTER <name>] [LIMIT <count>]
LIST VALUES <label> [<selector>]   [AFTER <name>] [LIMIT <count>]
LIST SERIES <selector>             [AFTER <series>] [LIMIT <count>]
```

The words can be in any case. A selector is written as for `QUERY` ([RFC 0005](0005-serving-queries.md)), so
`LIST LABELS cpu` lists the labels of one metric, and `LIST VALUES host cpu{region="eu"}` the hosts in one region.
Without one, all series count. A metric with the name `after` or `limit` needs braces here, as in `limit{}`.

- The order is ascending by the bytes of the names. For a series, that is its text.
- `AFTER` starts behind a name, which doesn't have to exist. So `AFTER cpu. LIMIT 20` finds names that start with
  `cpu.`, if there are any.
- `LIMIT` is at least 1. It is 1,000 if it is left out, and never more than `max_query_series`.

### Answer

```text
LIST <count> MORE|END <name>*
```

```text
LIST 2 MORE cpu.usage disk.free
LIST 2 END "room 1" web-01
LIST 1 END cpu.usage{host="web 1"}
```

`MORE` says that there is at least one other name after the last one. Words are separated by single spaces. A name
that can't be the name of a metric is in quotes, with `\"` and `\\` as in the values of labels. That includes every name
over 255 bytes. ([RFC 0016](0016-longer-names-and-labels.md) raised that limit to 12,288 bytes, and added the escapes of
values.) One that is written like a series, such as `cpu{a="b"}`, needs none. Names in commands are written in the
same way. Series are never in quotes, because they only have spaces between braces. In RESP, the answer is the same text,
and a name with a space needs its quotes in the argument, too.

A new code, `INVALID_NAME`, says that a name starts with a quote but isn't written correctly. All commands now keep the
words between quotes together if an argument starts with one. No argument of an earlier command can, so only the code of
some errors changes.

### The largest

```text
TOP METRICS        [LIMIT <count>]
TOP LABELS         [LIMIT <count>]
TOP VALUES <label> [LIMIT <count>]
```

```text
TOP <count> (<name> <series> [<values>])*
```

```text
TOP 2 http.requests 98210 cpu.usage 1200
TOP 2 host 99410 1200 request 98210 98210
```

The names with the most series come first. Only labels have the second number, how many different values they have. Of
labels with equally many series, the one with the most values comes first, since that is the one that makes new series. Of
names that are equal in both, the order is that of a list. `LIMIT` is 10 if it is left out.

Series count if they have points, as they do for the limits. Labels from `TS.CREATE` count whether the series has points
or not. A value that is used in keys and in descriptions counts twice among the values of its label, because finding these
would mean comparing all of them.

### Memory

```text
MEMORY [<selector>]
```

```text
MEMORY series=700 total_bytes=1023400 index_bytes=672000 point_bytes=288400 segment_index_bytes=63000 description_bytes=0
```

All numbers are estimates in bytes, made in the same way as the limit on memory. More numbers can be added later.

- Without a selector, they are those of the whole database, and they add up to `memory_bytes` in `INFO`, which
  `max_memory_bytes` limits.
- With one, they are those of the series that match. Text and tables that series share are divided among them. So the
  metrics together use about as much as the database does, and a label that only one series has shows in that series.
- `series` only counts those with points, in both cases.

### What counts in a list

Labels from `TS.CREATE` and `TS.ADD ... LABELS` are listed and can be used in the selector, and series that were created
without points are listed. `QUERY` and `DELETE MATCHING` know neither, so **a selector can match other series here than
there**: more of them if it asks for a label from `TS.CREATE`, and fewer if it excludes one, as `!room` and `room!="hall"` do.
So a list doesn't show what a deletion would delete. `QUERY` does.

A series is listed until its last point is removed from disk. That is some minutes after it expired, and up to a day after it
was deleted ([RFC 0013](0013-deleting-points.md#removing-the-points)). One that was created with `TS.CREATE` stays.

## Reading without stopping writes

Writes wait while anything reads the index. A list therefore reads it in parts of 256 names or series, and gives the
lock back after each. Comparing, sorting, and writing the answer happen without it.

- The index keeps metrics, labels, and values in order now, in trees instead of hash tables. The next part starts where
  the last one ended, and a list without a selector only reads as many names as it returns.
- With a selector, every series of the shortest fitting list is looked at: those of the metric, or those with one of the
  required values. The names that are needed for the answer are kept, and others are dropped at once.

The price is that **a list isn't taken at one moment**. A name that exists the whole time is always in it. One that is
created or removed meanwhile can be missing or not.

`TOP METRICS`, `TOP LABELS`, and `TOP VALUES` go through all names in the same way, and keep the largest so far. They don't look
at series, because the index knows how many each name has. `MEMORY` with a selector goes through series as a list does.
Adding up the memory of series takes longer for each, so its parts have 64 series.
What it reads from finished segments needs no lock, as they never change.

All of these count as queries. They share `max_concurrent_queries`, stop after `query_timeout_ms`, and are refused with
`MEMORY_LIMIT` if a list needs more than `max_query_memory_bytes`.

## Failure modes

- A regular expression that takes long delays no write, because it runs without the lock.
- A list that reaches the time limit is refused. `AFTER` doesn't make the next part faster with a selector, since all
  series are looked at again.

## Compatibility

The commands are new, and nothing changes in files.

## Observability and security

`nova_command_duration_seconds` and the other metrics of commands have these commands under `list`, `top`, and `memory`.
Everyone who can connect can read all names, as they could read all points before if they knew the names.

## Testing

- Random series, with points, descriptions, or both, are listed with random selectors, limits, and `AFTER`, and compared
  with looking at each series.
- The parts of the index are compared with its model, also after series were removed.
- The numbers of `TOP` are compared with counting each series. The memory of all metrics is compared with the total.
- Commands and answers are read back from random names, including quotes, braces, and spaces.

## Measurements

Apple M4 laptop, 1,000,000 series with 3 labels each, one program that repeats a command without a pause, and one that
writes every 20 microseconds. The writes are refused because of the limit on series. They wait for the same locks as
others, but not for the disk, which would hide the difference. Each row is the worst of two runs of 5 seconds.

**In 10 metrics**, so `<metric>` has 100,000 series, and 100,000 values for `pod`:

| Command | Median time of the command | 99.9% of writes took less than |
| --- | ---: | ---: |
| Nothing | | 0.02 ms |
| `LIST METRICS` | 0.001 ms | 0.02 ms |
| `LIST LABELS <metric>` | 38 ms | 0.13 ms |
| `LIST VALUES pod LIMIT 10000` | 2.9 ms | 0.03 ms |
| `LIST VALUES pod <metric> LIMIT 10000` | 39 ms | 0.12 ms |
| `LIST SERIES <metric> LIMIT 10000` | 92 ms | 0.06 ms |
| `TOP METRICS` | 0.001 ms | 0.06 ms |
| `TOP LABELS` | 0.001 ms | 0.06 ms |
| `TOP VALUES pod` | 8.3 ms | 0.10 ms |
| `MEMORY` | 0.001 ms | 0.04 ms |
| `MEMORY <metric>` | 273 ms | 0.17 ms |

**With a metric for each series**, so there are 1,000,000 names to compare:

| Command | Median time of the command | 99.9% of writes took less than |
| --- | ---: | ---: |
| Nothing | | 0.02 ms |
| `LIST METRICS LIMIT 10000` | 2.2 ms | 0.04 ms |
| `TOP METRICS` | 86 ms | 0.09 ms |
| `TOP VALUES pod` | 15 ms | 0.33 ms |

So **these commands make 999 of 1,000 writes wait for less than 0.5 ms**, however many series there are. The longest single
wait was between 0.1 and 13 ms, but it was up to 36 ms while nothing else ran, because other programs used the computer too.

Reading everything in one part, for comparison, made the longest write wait 84 ms for `MEMORY <metric>`, 31 ms for `TOP METRICS`,
and 26 ms for `LIST SERIES <metric>`.

Keeping the names in order costs a little when series are created: 1,000,000 of them take 2.4 to 2.5 seconds in the index
alone, instead of 2.0 to 2.1. The index needs 7% less memory than before.

`cargo run --release -p nova-engine --example discovery` repeats the first table, and `-- 1000000 metrics` the second.

## Alternatives

- **Four commands, such as `METRICS`.** They would fill the list of commands with words that mean other things in
  `QUERY`, and `SERIES` already starts an answer.
- **Pages with a cursor, as Redis has.** The server would have to remember it, or the client would have to keep a number
  that means nothing to people. The last name does the same.
- **Refusing a list that is too long**, as `QUERY` does. Part of a sum is wrong, but the first 1,000 names are useful, as
  long as the answer says that there are more.
- **`TOP` with a selector**, for the labels of one metric. The index doesn't have these numbers, so every series would be
  counted. `TOP LABELS` usually shows the label anyway, because a metric only gets large with one that has many values.
- **Exact memory for each series**, counted while writing. Every write would pay for a number that is rarely read.
- **Copying all names at one moment.** The copy of a million values takes long enough to notice in other clients' writes.
