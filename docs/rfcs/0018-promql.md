# RFC 0018: Answer PromQL queries

- Status: accepted on 14 December 2026. The first three [steps](#rollout) and the routes are implemented. CI compares
  the answers with those of a real Prometheus, and checks the panels of two dashboards in Grafana. The
  [decisions](#decisions) were made by the owner
- Roadmap: Milestone 9 (issue N-29)

## Problem

Grafana and most dashboards for servers ask for their data in PromQL, the language of Prometheus. If Nova answers it,
people can use these dashboards as they are, and Grafana needs no plugin (N-30).

PromQL looks similar to Nova's `QUERY`, but means something else in many places. It estimates rates up to the edges of
a window, looks back for five minutes, and has windows that overlap. A chart that is slightly wrong is worse than an
error, because nobody notices it.

## Goals

- A part of PromQL that is written down, and covers common dashboards.
- For everything in this part, Nova and a real Prometheus give the same answers to the same data. A test shows it.
- Everything else is refused, and the error names what isn't supported.
- Grafana's own data source for Prometheus works: the test of the connection, charts, variables, and completion of
  names.
- The limits on queries apply, also while a query computes.
- Nova isn't tied to Prometheus. PromQL is a part of its own that the rest of Nova doesn't know.

## Non-goals

- All of PromQL. See [what is left out](#what-is-left-out).
- Native histograms. Nova stores numbers only.
- Recording and alerting rules. Grafana can alert by itself, with the same queries.
- Changing what `QUERY` and the Redis commands answer.
- Receiving data from Prometheus, which is [RFC 0017](0017-receive-data-from-prometheus.md).

## What is supported

"Decision 7" is the one in the [plan](../SECOND_HALF_PLAN.md#4-decisions-for-the-owner) about PromQL.

This follows Prometheus 3.17.0, from December 2026. A newer version is only taken over on purpose, with the tests.

### Which part

To see what dashboards need, 14 popular public ones were taken, for Linux servers, containers, Kubernetes, MySQL,
PostgreSQL, Redis, RabbitMQ, Java, and Prometheus itself. Together they have 863 different queries. This is how many
of them work with each step:

| | Queries that work | Dashboards that work completely |
| --- | ---: | ---: |
| 1. The list of decision 7 | 591 (68%) | 0 of 14 |
| 2. Also the [small additions](#the-small-additions) | 742 (86%) | 8 of 14 |
| 3. Also `group_left` and `group_right` | 798 (92%) | 9 of 14 |
| 4. Also `and`, `or`, and `unless` | 845 (98%) | 9 of 14 |
| 5. Also `scalar`, `topk`, `clamp_min`, `clamp_max`, `changes`, and `resets` | 863 (100%) | 14 of 14 |

**The first version has the first two lines.** With decision 7 alone, no dashboard works completely. What it lacks most
is cheap: `irate`, comparisons, and arithmetic between two series with the same labels, such as `used / total`.

The numbers have two weaknesses. They were counted with a small script that replaces Grafana's variables by plain
values. And these dashboards mostly show servers and databases, so none of them uses `histogram_quantile`, while
dashboards for web services often do. It should be among the first things that are added later.

### Selecting

| | Supported |
| --- | --- |
| By name | `cpu_usage`, `cpu_usage{host="a"}`, and `{"cpu-usage", host="a"}` for names with other characters |
| By label | `=`, `!=`, `=~`, `!~`, also for `__name__` |
| Windows | `[5m]`, `[1h30m]`, and `[300]`, which are seconds |
| Moved in time | `offset 1h`, and `offset -1h` |

### Functions and operators

| | From decision 7 | Small additions |
| --- | --- | --- |
| Counters | `rate`, `increase` | `irate` |
| Other values | | `delta` |
| Over time | `avg_`, `min_`, `max_`, `sum_`, `count_`, `last_`, `present_`, `stddev_`, `stdvar_`, and `quantile_over_time` | |
| Over series | `sum`, `avg`, `min`, `max`, `count`, with `by` and `without` | |
| Arithmetic | `+ - * / % ^` with numbers, and a minus in front | The same between series, also with `on` and `ignoring` |
| Comparison | | `== != > < >= <=`, with and without `bool` |
| Without series | Numbers, also as `0x1F`, `Inf`, `NaN`, and `5m` | `time()` |

#### The small additions

They need nothing that the list of decision 7 doesn't need anyway. `irate` and `delta` read the same windows.
Comparisons are arithmetic with another operator. Between series, each one on the left finds exactly one or none on
the right, so the answer never has more series than either side.

Decision 7 says to leave out joins. `group_left` and `group_right`, where many series on one side belong to one on the
other, aren't in the first version. They are what makes joins hard to limit and to understand.

#### What comes next

Each is a small pull request with its own tests. The metric `nova_promql_unsupported` can change the order.

1. `group_left` and `group_right`
2. `histogram_quantile`
3. `and`, `or`, and `unless`
4. `scalar`, `topk`, `clamp_min`, `clamp_max`, `changes`, and `resets`

After that, everything that the dashboards [above](#which-part) use is supported.

### What is left out

| Left out | Examples |
| --- | --- |
| Joins of many series with one | `group_left`, `group_right` |
| Operators on sets | `and`, `or`, `unless` |
| Subqueries | `max_over_time(rate(x[1m])[1h:])` |
| Other aggregations | `topk`, `bottomk`, `quantile`, `stddev`, `stdvar`, `group`, `count_values` |
| Histograms | `histogram_quantile` and all others of this name |
| Functions for labels, time, and mathematics | `label_replace`, `label_join`, `hour`, `abs`, `clamp_max`, `sort`, `vector`, `scalar` |
| Other functions over windows | `changes`, `resets`, `deriv`, `predict_linear`, `idelta`, `first_over_time` |
| Finding what is missing | `absent`, `absent_over_time` |
| Fixed times | `@`, `start()`, `end()` |
| What is experimental in Prometheus | Calculated windows such as `[5m*2]`, `anchored`, `smoothed`, `limitk`, and more |
| Text as a result | `"abc"` |

The whole query is checked before it reads any data. The answer has the status `400`:

```json
{
  "status": "error",
  "errorType": "bad_data",
  "error": "at 1:1: the function histogram_quantile isn't supported by Nova. See https://…/PROMQL.md"
}
```

Grafana shows this text in the panel. The position helps to find the place in a long query.

- **Anything that isn't supported is always an error,** also if most of a dashboard would work without it.
- Every name that Prometheus 3.17 knows is in a list in Nova, as either supported or not. So the error can tell `isn't
  supported by Nova` from `unknown function`, which is a spelling mistake.
- `docs/PROMQL.md` is the list for people. A test compares it with the code in both directions.
- Nova never answers a part of a query, or a similar one.

## Where answers must match

These are the rules that decide whether a chart is right. All are taken from the source of Prometheus 3.17.0, and each
gets tests for the exact edge.

### Steps

- A query for a range is computed at `start`, `start + step`, `start + 2 × step`, and so on, up to and including
  `end`. **Nothing is aligned.** Grafana does that itself before it asks.
- Each step is computed as if it were a query of its own. Only the time differs.
- At most 11,000 steps are allowed between `start` and `end`, as in Prometheus. A `step` below one millisecond is
  refused.
- The answer has the time of the step, never the time of a point.

### Looking back

A selector without a window, such as `cpu_usage`, has at each step `t` the newest point in `(t − 5 minutes, t]`. A
point that is exactly five minutes old doesn't count.

With `offset`, this whole range moves. The five minutes can be changed for one query with the parameter
`lookback_delta`.

Nova's `LAST 1` can't be used for this, because it finds a point of any age.

### Series that ended

When a series disappears, Prometheus writes a special value, the *stale marker*. It is a NaN with the exact bits
`0x7ff0000000000002`. Nova stores the bits of a NaN exactly, so it can keep it, and RFC 0017 brings it.

- If the newest point in the five minutes is a stale marker, the series has no value at this step. Older points aren't
  used.
- In windows such as `[5m]`, stale markers are left out, as if they didn't exist.
- Any other NaN is an ordinary value.

Nova's own functions leave markers out, so `LAST 1` is the last real value. That is why PromQL can't use them: it has to
see a marker to know that a series ended.

Data that wasn't sent by Prometheus has no stale markers. A series that ends then stays visible for five more minutes.
Prometheus does the same with such data.

### Windows

`[5m]` at step `t` has the points in `(t − 5 minutes, t]`. The start is excluded and the end included. If the step is
shorter than the window, windows overlap, and a point is in several of them.

### `rate`, `increase`, and `delta`

Each needs at least two points in the window. Otherwise the series has no value. With `first` and `last` as these
points:

1. **Increase:** `last − first`. For `rate` and `increase`, the counter restarted wherever a point is lower than the
   one before it. Then the value before the restart is added.
2. **Distances:** `sampled` is the time from the first to the last point, and `average` is `sampled` divided by the
   number of points minus one. `to_start` is the time from the start of the window to the first point, and `to_end`
   from the last point to its end.
3. **Far from an edge:** if `to_start` is at least `1.1 × average`, it becomes `average / 2`. The same applies to
   `to_end`. The series probably started or ended within the window.
4. **Never below zero:** for `rate` and `increase`, if the increase is above zero and the first value isn't negative,
   `to_start` is at most `sampled × first value / increase`. That is when the counter would have been zero.
5. **Result:** the increase times `(sampled + to_start + to_end) / sampled`. `rate` also divides it by the length of
   the window in seconds.

Examples, for a window of one minute that ends at 60 seconds:

| Points, as seconds and value | `increase` | `rate` | Nova's `RATE` | Why |
| --- | ---: | ---: | ---: | --- |
| 10: 100, 25: 115, 40: 130, 55: 145 | 60 | 1 | 1 | Extended by 10 seconds to the start and 5 to the end |
| 40: 130, 55: 145 | 27.5 | 0.458 | 1 | The start is too far away, so only 7.5 seconds are added there |
| 40: 2, 55: 17 | 22 | 0.367 | 1 | The counter was zero two seconds before the first point |
| 10: 100, 25: 115, 40: 5, 55: 20 | 46.67 | 0.778 | 0.778 | It restarted, so 115 is added to −80 |

`increase` therefore often isn't a whole number, even if the counter is. This surprises people in Prometheus too, and
the documentation has to say it.

**`irate`** uses only the last two points in the window. If the value fell, the new value is the increase. The result
is the increase divided by the seconds between the two.

### Other functions over windows

- `min_over_time` and `max_over_time` ignore NaN, unless all values are NaN.
- `sum_over_time` and `avg_over_time` add up with a correction for rounding (Kahan and Neumaier). If the sum becomes
  too large for a number, `avg_over_time` goes on with the average so far. Nova's `AVG` becomes infinite instead.
- `last_over_time` keeps the name of the metric. All others drop it.

### Labels and names

- **A missing label is the same as an empty one.** `{env=""}` finds series without `env`, and so does `{env=~".*"}`.
  `{env!~".*"}` finds none.
- A selector needs a name or at least one condition that an empty value doesn't fulfil. `{env=~".*"}` alone is
  refused.
- Patterns have to match the whole value.
- Functions, arithmetic, `bool`, and aggregations drop the name of the metric. Comparisons without `bool` keep it.
  The labels `__type__` and `__unit__` belong to the name and are dropped with it.
- Series that then have the same labels become one series. If two of them have a value at the same step, the query
  fails. So `rate({__name__=~"a|b"}[5m])` works if `b` is the new name of `a`, and fails if both exist at once.

### Arithmetic and aggregation

- Series on both sides belong together if all labels are equal, without the name, `__type__`, and `__unit__`. With `on(…)`, only these labels
  count, and with `ignoring(…)`, all others. Series without a partner have no result. The result has the labels that
  were compared, and with neither of the two, all of them.
- If two series on one side have the same labels for this purpose at the same step, the query fails. On the right, this
  is so even if neither has a partner, unless there is nothing on the left at all. On the left, it is only so if they
  have a partner.
- A comparison without `bool` leaves out what isn't true, and otherwise returns the value on the left. If a number is
  on the left, it returns the value of the series. Between two numbers, `bool` is required.
- `^` binds most tightly and from the right, so `2 ^ 3 ^ 2` is 2⁹, and `-1 ^ 2` is −1.
- An aggregation sees one value per series and step. Nova's `AVG … BY` counts every point, so that a series with more
  points has more weight.
- `min` and `max` ignore NaN unless all values are NaN. `sum` and `avg` don't ignore it, and `count` counts it.
- No series means no result. `sum(nothing)` is empty and not zero.
- The result of a whole query can't be a window, as in `requests[5m]`. Prometheus allows it at a single time, where it
  shows the stored points.

### Patterns are a trap

Nova and Prometheus use two libraries for patterns that look the same. In Nova's, `\d`, `\w`, `\s`, and `\b` include
digits and letters of all scripts. In that of Prometheus, they only mean ASCII. So `host=~"\\w+"` with a host named
`é` would silently differ.

Others differ without an error too: `\<` is the character `<` for Prometheus and the start of a word for Nova, `[a&&b]`
has three characters or is the part that two sets share, and `.` matches the end of a line only in Prometheus.

So a PromQL pattern is read by the rules of Prometheus, and written again in a way that has only one meaning. What
isn't known is refused. That includes `\Q…\E` and classes of Unicode such as `\p{Greek}`, whose content depends on the
version of Unicode. `QUERY` keeps its own rules.

### Known differences

They are in the documentation, and nothing else may differ:

- The last digits of a value. They can differ by a relative 10⁻¹², because `pow` differs between systems, and
  Prometheus itself rounds differently on different processors.
- Prometheus adds notes to some answers, such as that a name doesn't look like a counter. Nova doesn't.
- The order of series for a single time. Prometheus promises none, and Nova sorts them.
- Nova's [limits](#limits), and the text of errors.
- Data that Nova can't store, which [RFC 0017](0017-receive-data-from-prometheus.md#series-that-nova-refuses) lists.

## What Nova has already

| Part of Nova | For PromQL |
| --- | --- |
| A view of the data that doesn't change while a query runs | **As it is,** but one view has to serve all selectors of a query. Before this, each selector would have got its own, and `used / total` could have seen a write in one and not in the other |
| Merging segments and memory, where the last write wins | **As it is.** It was private before this, and gets a public function that hands over the points of one series one after the other |
| Deletions (N-19) and expiry | **As they are.** They apply below this |
| Limits, cancellation, and the queue for queries | **As they are,** with more to count |
| Finding series by conditions | **Extended.** A condition can also be "missing or empty", and the name can be missing or a pattern |
| Names, labels, and values from `LIST` (N-20) | **Mostly as they are,** see [lists](#lists) |
| `LAST 1` | **Can't be used.** It has no limit on the age |
| `MIN`, `MAX`, `SUM`, `AVG`, `COUNT` with `EVERY` | **Can't be used.** Nova's buckets include their start and exclude their end, are aligned to zero, and never overlap |
| `RATE` | **Can't be used.** It doesn't estimate up to the edges |
| `BY` | **Can't be used.** It combines points, and not one value per series and step |
| Statistics of blocks | **Not at first.** A block has up to 4,096 points, and rarely lies in a single window |

The plan said that PromQL is translated to `crates/query`, and that this crate gets arithmetic between series. It is
different now: `crates/query` hands over points, and everything that follows the rules of Prometheus is in the new
`crates/promql`. Then the two sets of rules can't be mixed up, and `QUERY` can't change by accident.

### The core doesn't know PromQL

[RFC 0015](0015-http.md#areas-for-other-systems) asks this of every other system:

- `crates/promql` has the language, and what it computes. It knows neither HTTP nor the engine. The points come
  from a trait of its own, which the server connects to the engine.
- `nova-engine`, `nova-query`, and the rest of the server never use it. The only place that does is the list of routes.
- What the engine gets is useful without Prometheus: one view for several selectors, the points of one series after the
  other, and selecting without a name. None of it has a word of PromQL in it.

### A query without the name of a metric

`QUERY` always names one metric. PromQL doesn't have to, as in `{job="api"}` or `{__name__=~"node_.*"}`. Grafana
itself asks for `{__name__!=""}`. So the engine needs a new way to select:

1. If the name is given exactly, everything is as today.
2. Otherwise, of the conditions that name values exactly, the one with the fewest series is used, and the others are
   checked for each of these series. `TS.MRANGE` works like this.
3. If there is none, the names of all metrics are compared with the pattern, and then each that fits is searched.
4. If all that is left is a condition such as `{__name__!=""}`, all series are read.

The search stops at `max_query_series`, and the query is refused, so even the last case has a limit. Locks are held
for a part of the series at a time, as today.

## Computing with little memory

`QUERY` for points collects all of them before it answers. For PromQL, that could be 50 million points for a
chart with 1,000.

Instead, each series is computed on its way through:

1. The whole query is parsed and checked. All its selectors find their series in one view.
2. For each series, points are read in order. Only those in the current window are kept, and each step gives one value
   or none.
3. An aggregation adds these values to its groups at once. It holds one value and one correction for each group and
   step, whatever the number of series.
4. For arithmetic between series, one side is computed and kept, and the other is compared with it one series after
   the other.

```text
sum by (host) (rate(requests[5m])) / on (host) cores
   │              │                              │
   │              └ one window at a time         └ one value per series and step
   └ groups × steps
```

All of this counts towards `max_query_memory_bytes`. The size of every kept table is known before it is filled: series
or groups × steps. Queries that need too much are therefore refused before they read data.

Windows that overlap are work without being memory. With `[1d]`, a step of a minute, and a point every 15 seconds,
each point is used 1,440 times. The first version computes every window anew, because then the rounding is the same as
in Prometheus. The clock and the cancellation are checked every 4,096 values, not every 4,096 points that were read.

### Limits

| What | Limit | Setting | Error |
| --- | --- | --- | --- |
| Text of the query | 256 KiB | `max_request_bytes` | 400 |
| Nesting | 64 levels | | 400 |
| Functions, operators, selectors, conditions, and labels in a query | 1,000 | | 400 |
| Patterns in a query that have to be compiled | 100 | | 400 |
| Steps | 11,000 | | 400 |
| Series, over all selectors | 10,000 | `max_query_series` | 422 |
| Points read | 50,000,000 | `max_query_scanned_points` | 422 |
| Values in the answer | 1,000,000 | `max_query_result_points` | 422 |
| Memory | 256 MiB | `max_query_memory_bytes` | 422 |
| Time | 30 seconds, or less with the parameter `timeout` | `query_timeout_ms` | 503 |
| Queries at once | 4, together with all others | `max_concurrent_queries` | Waits |

**Long lists in patterns.** If a user selects many hosts in a Grafana dashboard, the query has a pattern such as
`host=~"a|b|c|…"`. Nova allows 4,096 bytes for a pattern, which is about 200 hosts. A pattern that only lists plain
values isn't compiled at all. It becomes a list of values, as in Prometheus, for which only the length of the query
counts.

## What Grafana needs

This comes from the source of Grafana's data source for Prometheus, which has a repository of its own. As its address, the
user enters `http://<nova>:7424/prometheus`. A password is entered under *Basic auth*, and needs the right `read`.

| Path after `/prometheus` | Used for | Answer of Nova |
| --- | --- | --- |
| `/api/v1/query` | Tables, single numbers, and the test of the connection | The query at the parameter `time`, or now |
| `/api/v1/query_range` | Charts | The query for `start`, `end`, and `step` |
| `/api/v1/labels` | Completion | Names of labels, with `__name__` |
| `/api/v1/label/<name>/values` | Variables and completion. With `__name__`, the names of metrics | Values |
| `/api/v1/series` | Variables and completion | The labels of each series |
| `/api/v1/status/buildinfo` | Finding out which server this is | `version` is `3.17.0`, the Prometheus whose rules Nova follows, because programs decide by it what they may send. `revision` says that it is Nova, and its version |
| `/api/v1/metadata` | Types and descriptions of metrics | An empty object, because Nova doesn't store them |
| `/api/v1/rules` | Recording rules | An empty list |
| `/api/v1/query_exemplars` | Links to traces | `404`. Grafana asks once, and then doesn't offer them |

Everything else is answered with `404`, in the same form.

- **The test of the connection** is the query `1+1` at four seconds after 1970. It needs no data, so it has to work on
  an empty database.
- **`buildinfo` must not have the field `features`.** If it does, Grafana takes the server for Mimir, and looks for
  functions that Nova doesn't have.
- **`GET` and `POST`** work for queries, labels, and series, and `GET` for the rest. Parameters come in the address or
  as a form. `limit` also works for queries. Unknown parameters are ignored, as in Prometheus, because Grafana and
  others add some.
- **Times** are seconds with decimals, or RFC 3339. `step` and `timeout` are seconds or a duration such as `1m`.
- **Variables** such as `$__rate_interval` never arrive, because Grafana replaces them. It computes this one as at
  least four times the *scrape interval* in the settings of the data source. If points arrive once a minute and the
  setting says 15 seconds, charts with short steps have an empty `rate`. This has to be in the guide of N-30.

### Answers

```json
{
  "status": "success",
  "data": {
    "resultType": "matrix",
    "result": [
      {"metric": {"host": "web-01"}, "values": [[1700000000, "0.25"], [1700000060, "0.5"]]}
    ]
  }
}
```

Times are seconds, with up to three decimals. Values are text, also if they are finite, and the special ones are
`"NaN"`, `"+Inf"`, and `"-Inf"`. A query for one time has `vector` with `value`, or `scalar` without labels. With `start`
and `end`, a number is a series without labels.

### Errors

Grafana only reads the text of an error if the status is 400, 422, or 503. For others, it shows the raw start of the
answer. So queries use only these, except for data that can't be read.

| Status | `errorType` | When |
| --- | --- | --- |
| 400 | `bad_data` | The query is wrong or not supported, or a parameter is |
| 422 | `execution` | A limit, two series with the same labels, or no unique partner |
| 503 | `timeout` | The time is over |
| 500 | `internal` | Data is damaged or can't be read |

The text starts with Nova's own code where there is one, such as `SCAN_LIMIT`. A text that is too long also gets 400.
If there is no room for the request or its answer, it gets 503 with `unavailable`. `401`, `403`, and `429` are answered
before a route is reached, as the RFC for HTTP says, and also have this form below `/prometheus`.

### Lists

`/labels`, `/label/<name>/values`, and `/series` use the functions of `LIST`. There are four differences:

- **`match[]`** can be there several times, and can leave out the name of the metric. The answer has everything that
  fits at least one.
- **`start` and `end` are checked, and then ignored.** Prometheus calls them approximate itself, and may list more. A
  variable in Grafana can therefore show a host that has no data in the chosen time.
- **`limit`** is 40,000 in Grafana, unless the user changes it, and `0` means none. Nova never returns more than
  `max_query_series`. If something is missing, the answer has the same warning as Prometheus, `results truncated due
  to limit`.
- **Labels that only `TS.CREATE` stored** aren't listed, because a query can't find them either. See the [open
  questions](#open-questions).

## Compatibility

Nothing changes for other clients, and no file changes. The paths exist if HTTP is on. Until now, they were kept free.

**Labels named `__name__`.** In PromQL, this is the name of the metric, so an answer would have it twice. Nova refuses to
write such a label, but a database can have some from before. A query that finds one is refused, and names the series.

**A newer Prometheus** can change the rules. Nova keeps those of 3.17 until a pull request changes the number, the
list of names, and the tests together. `docs/PROMQL.md` names the version.

## Failure modes

| What happens | Result |
| --- | --- |
| One panel uses something that isn't supported | This panel shows the error. The others work |
| A dashboard sends 30 queries at once | Four run at a time, together with those of other clients |
| Two selectors, and a write in between | Both see the same moment |
| Points are written late, or written again | The next query sees them. Nothing is cached |
| A block is damaged | `500`. A series is never left out silently |
| Grafana gives up on a query | It closes the connection, and the query stops |
| Very deep brackets, or very long chains of operators | Refused before they can use up the stack |
| A step that is shorter than the distance between points | Values repeat for up to five minutes, as in Prometheus |

## Observability

- Two more values of `command` in the existing metrics: `promql_query` and `promql_list`.
- **New:** `nova_promql_unsupported`, with the name of what was missing. Names come from the list in the code, so
  their number has a limit. This shows what users need next.
- The text of queries isn't logged.

## Testing

"The same answers" is the goal that everything else depends on. So there are three comparisons, from fast to slow.

### 1. The test files of Prometheus

Prometheus has its own tests as text files: data, a query, and the expected answer. They cover staleness, selectors,
operators, aggregations, ranges, and names. Nova gets a small reader for them, and they run with the other tests,
without a Prometheus.

- Every query in them either has the expected answer, or is refused for a feature that is on the list. Data that Nova
  can't store, such as native histograms, is left out by name. A wrong answer is never accepted.
- The same is true for the examples of its parser: each is read as Prometheus reads it, or refused for a feature on the
  list.
- The files are copied unchanged, into a folder of their own with the exact commit. They are under the Apache License
  2.0, so its text and the file `NOTICE` come with them. Only tests use them, and no released program has them.
- If they are updated, a test shows what is new.

### 2. Random queries against a real Prometheus

This runs in CI, with a fixed version of Prometheus and a checksum of the download:

1. A program makes random data: counters with restarts, gauges, gaps, NaN, infinity, single points, and series that
   start and end.
2. Points also lie exactly on the edges: five minutes old, at the start of a window, and at 1.1 times the average
   distance.
3. Both databases get the same data. Prometheus reads it from a file with `promtool tsdb create-blocks-from
   openmetrics`, with exact times. Nova gets it as lines over HTTP.
4. The program makes random queries from everything on the list, nested, with random times, steps, and offsets.
5. Both answers must have the same series, labels, and times exactly. Values may differ by a relative 10⁻¹². Both must
   fail, or neither, as long as no limit of Nova is reached.
6. A difference is reduced to the smallest query and data that still show it, and printed with its random number.

The file format has no stale markers. With `--markers`, the program therefore sends the same data to both by remote
write. Series then end, come back, or have a marker in the middle, and fixed queries ask at the exact edges.

### 3. The official test for compatibility

The Prometheus project has a [test for other databases](https://github.com/prometheus/compliance/tree/main/promql),
with several hundred queries. It needs data by remote write or scraping, so it comes after RFC 0017. It also has queries
for things that are left out, so Nova keeps a list of those that have to fail. The test fails if one of them works, or
if another doesn't.

It allows a relative difference of 10⁻⁵, which hides small mistakes. That is why it doesn't replace the second
comparison.

### Others

- **Planted mistakes:** each rule [above](#where-answers-must-match) is changed on purpose, such as `>` instead of
  `≥`. The tests must find every one.
- **Patterns** with letters and digits of other scripts, in both databases.
- **A slow way to the same answer:** a few lines that keep all points in memory and follow the rules one by one. Nova
  must agree with it for data in memory, on disk, and in both.
- **Limits:** for each one, a query just below and just above. A long window with short steps stops in time, and when
  it is cancelled.
- **Grafana in CI:** a real Grafana tests the connection, fills a variable, and runs the queries of one dashboard from
  its API. This can be shared with N-30.
- **Fuzz targets** for the parser, and for a whole query on a small database.

### Measurements

Before it is accepted as done, this needs numbers for:

- `rate(x[5m])` for 1, 100, and 10,000 series with 1,000 steps, next to Prometheus on the same machine and data.
- The most memory of these queries, next to the estimate.
- A dashboard with 30 panels, while 1,000,000 points per minute are written.
- The slowest selector, `{__name__=~".*x.*"}`, with 1,000,000 series.

## Rollout

1. `crates/promql`: the parser, the check, the list of names, and `docs/PROMQL.md`. With the parser's examples from
   Prometheus, and a fuzz target.
2. Computing, on data in memory, with the test files of Prometheus.
3. The engine: one view for several selectors, and selecting without a name. `crates/query`: points of one series
   after the other.
4. The routes, Grafana in CI, and the comparison with a real Prometheus.
5. After RFC 0017: stale markers in the comparison, and the official test.

**The first two only add files,** apart from the new crate in `Cargo.toml` and `Cargo.lock`. They need neither HTTP
nor the engine, so they can start before HTTP is built.

**Not built yet:** the [test files of Prometheus](#1-the-test-files-of-prometheus) with data and answers, of which only the
examples of its parser are here, and the [official test](#3-the-official-test-for-compatibility). Nova's own tests cover
the rules, also those for stale markers, and compare random queries with a slow calculation.

## Alternatives

**Using a finished parser.** `promql-parser` 0.11 is maintained, is under the Apache License 2.0, and follows
Prometheus 3.8. It would save perhaps 1,000 lines. But it brings a generator for parsers and a library for dates,
knows everything that Nova then has to refuse, and may not name what was wrong in the way that users need. Nova's part
is small, and a fuzz target can compare both parsers without the server depending on it.

**Running Prometheus next to Nova,** with Nova as its storage (remote read). All of PromQL would work at once, and
always be right. But users would have to run two programs, and all points would move between them for each chart. It
is still a good answer for someone who needs what Nova leaves out, and could be an issue of its own.

**Translating PromQL to `QUERY`.** This would be little work, and almost right: every chart would look good, and have
other numbers than Prometheus.

**Changing `QUERY` to the rules of PromQL.** Then there would be one set of rules. But those of Nova were chosen for
good reasons ([RFC 0002](0002-query-semantics.md)): a point counts exactly once, and a rate isn't an estimate.

**Ignoring what isn't supported,** or leaving out the notes about it. Dashboards would show more panels, and some
would be wrong.

**A Grafana plugin for `QUERY`.** It would show Nova's own functions, but none of the existing dashboards would work,
and a plugin has to be signed and maintained. PromQL comes first.

## Decisions

The owner decided these on 14 December 2026:

1. **The first version has the list of decision 7 and the [small additions](#the-small-additions).** They raise the
   share of working queries from 68% to 86%, and complete dashboards from none to 8 of 14.
2. **Then come `group_left` and `group_right`, `histogram_quantile`, `and`, `or`, and `unless`, and the rest** that the
   dashboards use, [in this order](#what-comes-next).
3. **Anything that isn't supported is always an error.** Only the affected panel of a dashboard shows it.
4. **Nova's own functions leave out stale markers,** also `COUNT` and plain points. RFC 0017 describes it.
5. **Nova names the version of Prometheus whose rules it follows,** 3.17.0, and `revision` says that it is Nova.
6. **Test files of Prometheus may be in the repository,** unchanged, in a folder of their own with their license, and
   only for tests.
7. **Nova isn't tied to Prometheus.** It gets an area of its own, like every other system, and the core never depends on
   it.

A label named `__name__` is refused when something is written, so it can't get in the way of the name of a metric.

## Open questions

- **Can PromQL find labels that a Redis client stored with `TS.CREATE`?** `TS.MRANGE` can, and `QUERY` can't. At first,
  PromQL can't either, so that both agree on what a series is. This should be decided soon and for both, because people
  who come from Redis would expect `{room="kitchen"}` to work in Grafana.
- Whether 64 levels of nesting are enough.
- Whether `lookback_delta` should also have a setting, for data that arrives less often than every five minutes.
- Whether `QUERY` should get arithmetic between series too, with its own rules.