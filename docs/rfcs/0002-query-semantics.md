# RFC 0002: Query semantics

- Status: implemented in `crates/query`. [RFC 0005](0005-serving-queries.md) connects it to the engine and
  to clients.
- Roadmap: Milestone 7

## Problem

Nova can only return the raw points of one metric in a time range. Aggregations need answers to
questions that have no obvious default: where a time bucket starts, what NaN does to a minimum, or
what the rate of a single point is. The answers must also stay the same when a background task moves
points from memory to disk, and a query must not be able to exhaust the machine.

## Goals

- Every query has one documented result, wherever its points are stored.
- A result is complete, or the query fails with a stable error code.
- Precomputed statistics save work without changing what a query means.
- An operator can see what a query cost.

## Non-goals

- A query language or wire format. Those translate into the representation described here.
- Interpolation, filling of empty buckets, and arithmetic between series.
- Parallel or SIMD execution. No benchmark has shown a need for it yet.

## Queries

A query has three parts:

- A **selector**: a metric name and conditions on labels.
- A **range** of timestamps in milliseconds that includes both ends. Its start must not be after its
  end.
- An **operation**: all points, the last N points of each series, or an aggregation.

An aggregation has a function, an optional bucket width of at least 1 ms, and an optional list of
labels to group by. The list must not repeat a label. Queries are validated when they are built.

### Points

A series has at most one point per timestamp. When the same timestamp was written more than once, the
last write counts and the others do not exist for any operation. Points outside the range are ignored
entirely.

The last N points are the N points in the range with the greatest timestamps, or all of them if there
are fewer. They are returned in ascending order like any others.

### Order of results

Series and groups are ordered by key: first by metric, then by their sorted label names and values,
compared as bytes. Points are in ascending timestamp order. Series and groups without any result
points are left out.

### Buckets

A bucket of width `w` covers `k * w` to `(k + 1) * w - 1` for an integer `k`. It is aligned to
timestamp zero, not to the start of the range, and `k` is rounded down for negative timestamps: with a
width of 10, timestamp −1 is in the bucket that starts at −10.

The timestamp of a result is the start of its bucket. This can be before the start of the range,
because only points in the range count towards a bucket but its timestamp does not change. Without a
width, the whole range is a single bucket that starts where the range does.

Timestamps are 64-bit integers, so the first and last bucket of the timeline can be cut short. A
bucket that would start before the smallest timestamp starts at the smallest timestamp instead. No
other bucket can have that start, so results remain distinct.

**Empty buckets do not appear.** A narrow bucket over a wide range therefore costs nothing where there
is no data.

### Groups

Without a list of labels, each series is aggregated separately. With a list, all series that have the
same values for these labels form one group. An empty list puts every series in one group.

The key of a group is the metric and the listed labels. A label that the series lack is left out of
the key, so they form a group of their own.

A group is aggregated over the points of all its series. Two series may have points at the same
timestamp, and both count. An average weighs each point equally, so a series with more points has more
influence.

## Functions

| Function | Result | NaN values |
| --- | --- | --- |
| `min` | Smallest value | Ignored, unless all are NaN |
| `max` | Largest value | Ignored, unless all are NaN |
| `sum` | Sum of values | Result is NaN |
| `count` | Number of points | Counted |
| `avg` | Sum divided by count | Result is NaN |
| `rate` | Increase per second | Result is NaN |

`min` and `max` consider −0 to be less than +0. Infinities are ordinary values: the sum of both is NaN,
as in IEEE 754. An aggregation that results in NaN returns the same NaN on every platform. Raw points
keep the exact bits that were written.

### Series that ended

A client can store that a series ended: as a value with exactly the bits `0x7ff0000000000002`, which isn't a number. It is a
note about the series, and not a measurement. **All functions leave such points out**, also `count`, and so do raw
points and the first or last ones. If there is nothing else in a bucket, it has no result. Otherwise, one note would make the
sum of its bucket NaN, and a sum divided by a count wouldn't be the average.

A note can replace another value at the same time, and be replaced, like any point. All other NaN values follow the table
above. [RFC 0017](0017-receive-data-from-prometheus.md#series-that-ended) explains where these notes come from. Whoever
needs them, such as PromQL, reads through the same merge of chunks, which keeps them.

### Count

Counts are kept as 64-bit integers, and one that does not fit is an error (`COUNT_OVERFLOW`). A result
value is an `f64`, so counts above 2^53 are rounded to the nearest one.

### Sum and average

Sums use Neumaier's compensated summation: the rounding error of each addition is tracked and added at
the end. The values 1, 10^100, 1, and −10^100 add up to 2. The order of additions is:

1. Within a series and bucket, in ascending time. A chunk answered from statistics adds its sum as a
   single value.
2. Within a group, the sums of its series in ascending order of their keys.

The same data in the same chunks always gives the same bits. Storing the data in other chunks can
change the last bits, because the sum in a chunk's statistics has been rounded once. As long as totals
are finite, the error is about as large as rounding each of these sums once. The owner accepted this on
14 December 2026, within the bound in [RFC 0014](0014-segment-format-2.md#sum-and-last-value).

If the total exceeds the largest `f64` at any step, it becomes infinite and stays so, even if later
values would bring it back. That can also depend on the chunks. An average is then infinite as well.

### Rate

`rate` is for counters, which only grow and start again from zero when a process restarts. Within one
series and bucket:

- Each point adds its increase over the point before it. If the value decreased, the counter
  restarted, and the new value is the increase.
- The rate is the total increase divided by the time from the first to the last point, in seconds.
- Fewer than two points have no rate, so there is no result.

**Buckets are independent.** The increase between the last point of one bucket and the first point of
the next is in neither. A bucket has the same rate whatever the range of the query, as long as the
range covers it, and points before the range are never needed. Buckets should be several times wider
than the interval between points. A bucket as narrow as that interval holds one point and has no
result.

The rate of a group is the sum of the rates of its series. Restarts are detected for each series, before
series are combined. Series without a rate in a bucket do not contribute to it. Counters are expected to
be neither negative nor NaN. If they are, the same arithmetic applies.

## Reading data

The query engine reads through the `Source` trait, which finds the series for a selector, lists the
chunks of a series, and reads a chunk. A chunk is a run of points with strictly ascending timestamps,
such as a block on disk or a segment in memory. Its description has the first and last timestamp, the
exact number of points, and optionally statistics.

A source guarantees that:

- It is a fixed view. All calls see the same data, whatever is written or compacted in the meantime.
- Every series that matches is listed once, and every chunk with points in the range is listed.
- Chunks are listed from oldest to newest. They may overlap, and the last one wins for a timestamp that
  several of them have.
- Failures and damage are errors. Nothing is ever left out.

Conditions on labels, including regular expressions, are the source's responsibility.

### Planning

Chunks outside the range are pruned without being read. The others are visited in time order and
merged. Only chunks that overlap each other are in memory together. For the last N points, chunks are
visited from the newest, and reading stops after N points.

### Statistics

Statistics hold the minimum and maximum, and optionally the sum and the first and last value. They
follow the rules above, so the minimum of a chunk ignores NaN. They replace reading a chunk if all of
these are true:

- The whole chunk is in the range and in a single bucket.
- No other chunk in the range overlaps its time span. Otherwise one of its points may have been
  overwritten, or be an overwrite, and would be counted twice.
- They contain what the query needs: the sum for `sum` and `avg`, or the last value for the last point.
- They say how many points are [notes that the series ended](#series-that-ended). `min` and `max` don't need this if there
  is any number in the chunk.

A rate always reads the points, because statistics do not show whether a counter restarted within the
chunk. Storing the increase of each chunk would change that.

Blocks on disk have all of these except the first value ([RFC 0014](0014-segment-format-2.md)). Those in segments of
version 1 have no sum and no last value, and don't say how many notes there are. So `sum`, `avg`, `count`, and the last
point read them.

### Runs

A block whose timestamps are stored as regular intervals and whose values as runs of one value can be read as those
runs. An aggregation reads a chunk this way if no other chunk in the range overlaps it and none of its points is
hidden by a deletion. It adds each stretch of points that share a value and an interval to its buckets at once. The
result has the same bits as adding the points one after the other: a sum of a repeated value is computed directly only
where none of the partial sums rounds, and one addition after the other otherwise.

## Limits

Each query has limits on the number of series, points scanned, result points, estimated memory, and
time.

- Points scanned are the points of all chunks that are read, including those outside the range or
  overwritten. Statistics are free.
- Memory is an estimate of what the query holds: series keys, chunk descriptions, chunks being merged,
  and results. It excludes buffers inside the source and what allocators add.
- A chunk is checked against the limits before it is read.
- Time and cancellation are checked before each chunk and every 4,096 points. Reading a chunk is not
  interrupted, so a query can overrun by the time this takes. A query that completes is returned even if
  it did so slightly late.

A query that exceeds a limit fails. It never returns the part it has computed.

## Failure modes

| Code | Meaning |
| --- | --- |
| `INVALID_RANGE`, `INVALID_LAST`, `INVALID_BUCKET` | A number in the query is not allowed |
| `INVALID_MATCHER`, `INVALID_GROUPING` | A label name is invalid, or repeated in a grouping |
| `SERIES_LIMIT`, `SCAN_LIMIT`, `RESULT_LIMIT`, `MEMORY_LIMIT` | The query needs more than is allowed |
| `DEADLINE_EXCEEDED`, `CANCELLED` | The query was stopped |
| `COUNT_OVERFLOW` | A count does not fit in 64 bits |
| `CORRUPT` | Chunks contradict their descriptions, or a series is listed twice |
| Any other | The source failed, and the code is its own |

The contents of a chunk that is read are compared with its description. Statistics can only be checked
for contradictions, so a source must verify them before offering them.

## Compatibility

`RANGE` keeps its meaning and is the same as querying all points. Changes to these rules need a new RFC, as
they change results without an error.

## Observability

Each result says how many series were considered, how many chunks were read, pruned, or answered from
statistics, how many points were scanned and returned, and the peak of the estimated memory. Every
listed chunk is counted exactly once. These numbers are also what the limits apply to, so they show how
far a query is from failing. A query that fails names the limit but has no such summary.

## Security

Queries come from clients and chunks from files, and neither is trusted. The work and memory for a query
are limited before they are used, and empty buckets are never created, so no bucket width can make a
query more expensive than its data. The number of points in a chunk's description is checked against
its time span and the limits before anything is read.

## Testing

- The rules above are tested with values worked out by hand, at both ends of the timeline as well.
- Random queries over random series, with chunks that may overlap and may have statistics, are compared
  with a reference executor that is as simple as possible.
- Any query given exactly the limits it needs returns the same result, and fails with any limit lowered
  by one.
- Statistics with deliberately wrong values show when they are used.
- Damaged chunks and impossible descriptions are refused.

## Rollout

All of these are done:

1. The query engine as a library.
2. A source in the storage engine that covers memory and disk, with fixed views.
3. Commands in the protocol and client, with limits in the server's configuration.

## Alternatives considered

**Buckets aligned to the start of the range.** A dashboard that moves its range every few seconds would
get different buckets, and different values, each time.

**Returning empty buckets.** A zero is wrong for an average, and a range of one year with a bucket of one
second would return 31 million of them. A client knows the width and can fill the gaps as it needs.

**Rates that include the increase from the previous bucket.** No increase would be lost, and a single
point in a bucket could have a rate. But the first bucket would depend on where the range starts, and a
bucket after a long gap would include an increase from any time in that gap.

**Extrapolating rates to the edges of a bucket**, as Prometheus does. It estimates the total increase
better, but produces fractions for counters that only hold integers, and is harder to explain.

**`min` and `max` that return NaN if any value is NaN.** One bad sample would hide the extremes of a whole
bucket. `sum` and `avg` have no meaningful answer in that case, and say so.

**Exact summation.** The result would not depend on chunks at all, but statistics would need a much
larger exact sum for each chunk, and every addition would cost several times more.

**Returning partial results with a flag.** Flags get lost between a database and a dashboard, and a
partial sum looks like a real one.

## Unresolved questions

- The default limits are starting values that have not been measured.
- Explaining a query without running it, which would help with one that exceeds its limits.
