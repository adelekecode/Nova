# RFC 0005: Serving queries

- Status: implemented in `crates/engine`, `crates/protocol`, and `crates/server`
- Roadmap: Milestones 6 and 7

## Problem

`RANGE` reads one series whose labels are all known. The label index and the query engine
([RFC 0002](0002-query-semantics.md)) could find and aggregate many, but nothing connected them to stored
data or to clients. Doing that raises three questions: what a query sees while points are written,
moved, and merged; how a client writes one; and how to keep one from slowing down everything else.

## Goals

- A query sees all data as it was at one moment, and each batch completely or not at all.
- Writes continue while queries run, however expensive those are.
- The total memory and processor time for queries is limited.
- Queries can be written by hand and in any language that can write to a socket.

## Non-goals

- Compatibility with PromQL or SQL.
- Running one query on several threads, or sending a result in parts.

## Commands

```text
QUERY <selector> <start-ms> <end-ms> [<operation>]
EXPLAIN QUERY <selector> <start-ms> <end-ms> [<operation>]
```

Keywords can be in any case. Both ends of the range are included.

### Selectors

A selector is a metric name, optionally followed by conditions in braces. All of them have to hold.

| Condition | Matches series |
| --- | --- |
| `name="value"` | with this value |
| `name!="value"` | with another value, or without the label |
| `name=~"regex"` | whose whole value matches |
| `name!~"regex"` | whose value doesn't match, or without the label |
| `name` | with the label, whatever its value |
| `!name` | without the label |

`cpu` selects every series of the metric. This differs from `RANGE cpu`, which reads the one series without
labels. Values are written as in a series, so a backslash in a regular expression is written twice.

### Operations

| Operation | Result for each series |
| --- | --- |
| none | Every point |
| `LAST <count>` | The most recent points |
| `MIN`, `MAX`, `SUM`, `COUNT`, `AVG`, `RATE` | One value |

A function can be followed by `EVERY <ms>`, for one value per period, and then by one of these:

- `BY <label>,...` combines the series that have the same values for these labels.
- `COMBINED` combines all series into one.

RFC 0002 defines every result exactly.

### Responses

```text
SERIES <series> (<key> <points> (<timestamp> <value>)*)* [INCOMPLETE <times> (<key> <start> <end> <points>)*]
```

```text
SERIES 2 cpu{host="a"} 2 1000 1.5 2000 1.75 cpu{host="b"} 1 1000 3
```

The words are separated by single spaces, and the counts say how many follow. A key can contain spaces
between its braces, as in commands. Very large and very small values have an exponent, such as `1e300`, so
that no value is long. `EXPLAIN` runs the query, and responds with what it cost as `name=value` pairs.

The part from `INCOMPLETE` on is only there if points that the answer needs can't be read. It lists at most 100 series with
the first and the last time in which points are missing, and how many at most, or `-` if that isn't known. Clients that
were written before it refuse such an answer as malformed.

If neither a segment nor the copy of its index can be read, nobody knows which series it had. A query by metric then lists
the metric without labels, for all series that it may lack, and a query of a series that doesn't exist lists that series.
Redis doesn't start with a damaged file, so it never has such answers. Nova starts, so that a damaged file doesn't stop
writes and the reads of everything else, and therefore has to say what an answer may lack.

## Reading at one moment

A query takes a view of the data while it holds the lock on memory, and then reads the view without any
lock:

- Segments on disk and sealed segments in memory never change, so the view shares them.
- The active segment does change, so the points that the query needs are copied. At most that is the size
  of one segment, 64 MiB by default. `LAST 1` copies one point per series.

Commits make all their points visible under the same lock, so a view has all of them or none. Segments in
a view are kept until the query ends: their memory isn't released, and their files aren't deleted, even if
a merge replaces them.

Regular expressions can take long, and checking them while holding the lock would stop writes. A query
therefore lists the series that satisfy its other conditions, matches the expressions without the lock, and
then takes the view. Only series that were created in between have to be matched under the lock.

Blocks on disk are skipped by time. Their stored minimum, maximum, and count are used instead of their
points where RFC 0002 allows it.

## Limits

| Setting | Default | Applies to |
| --- | ---: | --- |
| `max_concurrent_queries` | 4 | All queries; more wait |
| `max_query_series` | 10,000 | Selected series |
| `max_query_scanned_points` | 50,000,000 | Points in the blocks that are read |
| `max_query_result_points` | 1,000,000 | Points in the response |
| `max_query_memory_bytes` | 256 MiB | Estimated memory, including the copy of recent points |
| `query_timeout_ms` | 30,000 | Waiting to start, and then running |

A query that exceeds one is refused, and never returns part of its result. A selector can have at most 16
regular expressions.

Queries run on threads of their own, so they don't hold up other connections. One whose connection is
closed by the server, as at the end of the grace period of a shutdown, is stopped.

## Failure modes

- A damaged block fails the queries that have to read it with `CORRUPT`. Others still work, including those
  that only need the block's statistics.
- A client that disconnects isn't noticed until the response is sent. Its query runs to the end or to the
  time limit.
- `RANGE` is not subject to these limits.

## Compatibility

The commands are new, and nothing changes in files or in other commands. `SERIES_LIMIT` and `MEMORY_LIMIT`
already exist as errors for writes. For a query they mean that the query needs too much.

## Observability

`EXPLAIN` shows the series and points a query needed, how many blocks were read or answered from
statistics, the peak of its estimated memory, and its duration without the time it waited.

## Security

Selectors, including regular expressions, come from clients. Expressions are limited in number, length, and
compiled size, run in linear time, and stop at the time limit. Requests that only wait use no threads.

## Testing

- Random queries over random writes are compared with a reference that holds every point in one ordered map,
  while points move to disk and files are merged, and again afterwards.
- A view is kept open while its segments are replaced, and must still give the same result.
- Queries run next to batches that keep a sum at zero and create series, and must never see another sum.
- Series are created between the two steps of matching a regular expression.
- Each limit, waiting, and stopping are tested by themselves, as are damaged files.
- Commands and responses are parsed from random and from valid text.

## Measurements

Apple M4 laptop, 8,000,000 points of 2,000 series, of which 7,000,000 are on disk. Medians, measured by a
client.

| Query | Points read | Time |
| --- | ---: | ---: |
| Last value of 1 series | 1 | 0.06 ms |
| Last value of 2,000 series | 2,000 | 4.7 ms |
| Average of the last 10 minutes by region, 2,000 series | 120,000 | 7 ms |
| Hourly average of 200 series | 800,000 | 22 ms |
| Maximum by region, 2,000 series | 997,249 | 16 ms |
| Hourly average by region, 2,000 series | 8,000,000 | 244 ms |

32 clients wrote 10 points at a time for 8 seconds, twice in each case. They wrote 33,000 to 34,000 points
per second without queries, and 35,000 to 42,000 while 4 to 16 other clients kept running the last of these
queries. The differences are noise from the disk, so queries had no measurable cost here. The longest
write took 27 ms without queries and 71 ms with them.

A deliberately slow regular expression over 99,000 series takes 23 seconds. With a time limit of 2 seconds, 4
clients that kept sending it didn't measurably slow writes either.

## Alternatives

- **Holding the lock while a query runs.** This needs no copy, but a slow query would stop all writes.
- **Copying a series when it is written during a query**, instead of before. Queries would start faster, but
  writes would pay for it. With 300,000 points in the active segment, a query over all of them took 9 to
  13 ms in total, including the copy.
- **Placing limits on `RANGE` too.** This could break clients that read long ranges of one series.
- **PromQL.** It is large, and its semantics differ, such as rates that are extrapolated. Milestone 9
  considers a subset on top of this.
- **`BY` without labels instead of `COMBINED`.** This would look like a mistake, and a client that builds a
  list of labels could send it as one.

## Unresolved questions

- Storing sums in blocks, so that `SUM` and `AVG` don't have to read all of them. Segments of
  [version 2](0014-segment-format-2.md) have them.
- The default limits are starting values.
