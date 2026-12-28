# PromQL in Nova

PromQL is the query language of Prometheus, which Grafana and many dashboards use. Nova understands a part of it, and
follows the rules of Prometheus 3.17.0.

The server answers it [over HTTP](HTTP.md), in the same way as Prometheus. Nova's own language is [`QUERY`](COMMANDS.md#queries),
which has other rules. For example, its `RATE` doesn't estimate what happened at the edges of a window.

Everything that isn't supported is an error, which names it and its place in the query. Nova never answers only a part
of a query, or a similar one:

```text
at 1:1: the function histogram_quantile isn't supported by Nova. See https://github.com/adelekecode/Nova/blob/main/docs/PROMQL.md
```

A name that Prometheus doesn't know either is an `unknown function`, so it is probably misspelled.

- [Using it](#using-it)
- [What is supported](#what-is-supported)
- [How to write it](#how-to-write-it)
- [What isn't supported](#what-isnt-supported)
- [Limits](#limits)

## Using it

Start the server with an [address for HTTP](HTTP.md). In Grafana, add a data source of the type *Prometheus* with the address
`http://127.0.0.1:7424/prometheus`. If the server has a password, enter it under *Basic auth* with the user `default`.
*Scrape interval* should say how often your programs write, because Grafana computes `$__rate_interval` from it.
[deploy/grafana](../deploy/grafana/README.md) has two ready dashboards, and a setup with Docker that shows them with
data.

Other programs can send what they would send to Prometheus:

```bash
curl --get http://127.0.0.1:7424/prometheus/api/v1/query --data-urlencode 'query=avg by (host) (cpu_usage)'
```

```json
{"status": "success", "data": {"resultType": "vector", "result": [{"metric": {"host": "web-01"}, "value": [1700000000, "42.5"]}]}}
```

| Path after `/prometheus/api/v1/` | Methods | Parameters |
| --- | --- | --- |
| `query` | `GET`, `POST` | `query`, and `time`, `timeout`, `limit`, `lookback_delta` |
| `query_range` | `GET`, `POST` | `query`, `start`, `end`, `step`, and `timeout`, `limit`, `lookback_delta` |
| `labels` | `GET`, `POST` | `match[]`, `limit` |
| `label/<name>/values` | `GET` | `match[]`, `limit` |
| `series` | `GET`, `POST` | `match[]`, which is needed, and `limit` |
| `status/buildinfo` | `GET` | |
| `metadata`, `rules` | `GET` | They are always empty, because Nova has neither |

[Prometheus describes them](https://prometheus.io/docs/prometheus/latest/querying/api/). `lookback_delta` is how far
back a point may be to still count as the value at a time, 5 minutes unless you say otherwise. In a few things, Nova
differs:

- **`start` and `end` have no effect on lists.** They show everything that is stored, also what has no points in this time.
- **Labels that only [`TS.CREATE`](REDIS.md) stored** can't be used in PromQL, and aren't in lists.
- **The name of a [rollup](COMMANDS.md#rollups), such as `cpu:1m`, only works in `QUERY`.** In PromQL, nothing is found for
  it, as for any name that doesn't exist, and `warnings` says which names do. Use the series of its functions, such as
  `cpu:1m:max`, whose newest period is missing for a few minutes.
- The answer has no notes such as that a name doesn't look like a counter.
- An [error](#errors) never comes with a part of the result.
- **Points that can't be read are left out, and `warnings` names them**, as Grafana shows: the series, and the time in
  seconds from the first to the last of them. Values that need them, such as a sum, are then missing or wrong. The first
  ten times are named, and a count stands for the others. A metric without labels can stand for series that Nova doesn't
  know, because it can't read the segment that had them. The setting `incomplete_answers = "refuse"` turns such an
  answer into an error with the code `INCOMPLETE`. [Why points can't be read](OPERATIONS.md#repairing-damaged-segments)

### Errors

```json
{"status": "error", "errorType": "execution", "error": "SCAN_LIMIT query scans more than the maximum of 50000000 points"}
```

The text starts with the [code](COMMANDS.md) that other clients get, if there is one.

| Status | `errorType` | Meaning |
| --- | --- | --- |
| 400 | `bad_data` | The query or another parameter is wrong, or something in it isn't supported |
| 401, 403, 405, 408, 413, 429 | `bad_data` | As [for all requests](HTTP.md#errors) |
| 404 | `not_found` | Nova doesn't answer this |
| 422 | `execution` | A [limit](#limits) doesn't allow it, or it isn't clear which series belong together |
| 500 | `internal` | The server has a problem, such as a damaged file |
| 503 | `timeout`, `unavailable` | The time was over, or the server is busy |

The metric `nova_promql_unsupported_total` counts what was asked for and is missing, by name.

## What is supported

| Name | What it is |
| --- | --- |
| `rate`, `increase`, `irate` | How fast a counter grows |
| `delta` | The difference between the start and the end of a window |
| `avg_over_time`, `min_over_time`, `max_over_time`, `sum_over_time`, `count_over_time` | One value for each window |
| `last_over_time`, `present_over_time` | The newest value, or 1 if there is any |
| `stddev_over_time`, `stdvar_over_time`, `quantile_over_time` | How values are spread in a window |
| `time` | The time of each step, in seconds |
| `sum`, `avg`, `min`, `max`, `count` | Combine series |
| `by`, `without` | Which labels remain when series are combined |
| `+`, `-`, `*`, `/`, `%`, `^` | Arithmetic with numbers and between series |
| `==`, `!=`, `>`, `<`, `>=`, `<=` | Comparisons |
| `bool` | Makes a comparison return 0 or 1 |
| `on`, `ignoring` | Which labels decide that two series belong together |
| `offset` | Reads older values |

## How to write it

| | Examples |
| --- | --- |
| A metric | `cpu_usage`, or `{"cpu-usage"}` if the name has other characters |
| Labels | `cpu_usage{host="web-01", core!="0"}` |
| Patterns | `cpu_usage{host=~"web-.*", region!~"eu\|us"}` |
| Without a name | `{job="api"}`, `{__name__=~"node_.*"}` |
| A window | `rate(requests[5m])`, `[1h30m]`, or `[300]` for 300 seconds |
| Older values | `cpu_usage offset 1h` |
| Numbers | `1.5`, `1e9`, `0x1F`, `Inf`, `NaN`, and `5m` for 300 |
| Comments | `# until the end of the line` |

A few rules are easy to miss. They are the same in Prometheus:

- A missing label is the same as an empty one. A selector needs a name, or a condition that isn't true for a missing
  label, so `{host=~".*"}` is refused.
- A pattern has to match the whole value. `\d`, `\w`, `\s`, and `\b` only know ASCII.
- Functions, arithmetic, and aggregations drop the name of the metric, and the labels `__type__` and `__unit__` with it.
  Series that then have the same labels become one. If two of them have a value at the same time, the query fails.
- A comparison between two numbers needs `bool`, as in `1 < bool 2`.
- `^` binds most tightly, so `-2 ^ 2` is −4.
- A number that starts with `0` is octal if it can be: `010` is 8.
- Names can have dots and letters of any alphabet: `requests{service.name="shop"}` and `sum by (service.name) (…)`. All other
  names need quotes: `{"http route"="/"}` and `sum by ("http route") (…)`. Versions of Prometheus that don't accept dots need them
  for `"service.name"` too.

## What isn't supported

| Name | What it is |
| --- | --- |
| `group_left`, `group_right` | Joins of many series with one |
| `and`, `or`, `unless` | Operators on sets of series |
| `topk`, `bottomk`, `limitk`, `limit_ratio` | Choose some of the series |
| `quantile`, `stddev`, `stdvar`, `group`, `count_values` | Other ways to combine series |
| `histogram_quantile`, `histogram_quantiles`, `histogram_fraction`, `histogram_avg`, `histogram_count`, `histogram_sum`, `histogram_stddev`, `histogram_stdvar` | Histograms |
| `label_replace`, `label_join`, `info` | Change labels |
| `sort`, `sort_desc`, `sort_by_label`, `sort_by_label_desc` | Change the order |
| `scalar`, `vector` | Turn series into numbers and back |
| `absent`, `absent_over_time` | Find what is missing |
| `changes`, `resets`, `deriv`, `predict_linear`, `idelta`, `integral`, `mad_over_time`, `double_exponential_smoothing` | Other functions over windows |
| `first_over_time`, `ts_of_first_over_time`, `ts_of_last_over_time`, `ts_of_max_over_time`, `ts_of_min_over_time` | Single points of a window |
| `abs`, `ceil`, `floor`, `round`, `sgn`, `clamp`, `clamp_max`, `clamp_min`, `exp`, `sqrt`, `ln`, `log2`, `log10`, `pi`, `max_of`, `min_of` | Mathematics |
| `sin`, `cos`, `tan`, `asin`, `acos`, `atan`, `sinh`, `cosh`, `tanh`, `asinh`, `acosh`, `atanh`, `deg`, `rad`, `atan2` | Angles |
| `bitand`, `bitor`, `bitxor`, `</`, `>/` | Other operators |
| `timestamp`, `start_timestamp`, `hour`, `minute`, `month`, `year`, `day_of_week`, `day_of_month`, `day_of_year`, `days_in_month` | Times and dates |
| `@`, `start`, `end`, `step`, `range` | Fixed times, and the times of the query itself |
| `anchored`, `smoothed`, `fill`, `fill_left`, `fill_right` | Experimental modifiers |
| Subqueries | Such as `max_over_time(rate(x[1m])[1h:])` |
| Calculated durations | Such as `x[5m * 2]` |
| Strings as values | Such as `"abc"` alone |
| Patterns with \Q | `\Q…\E` around plain text. Write `\\.` for a dot instead |
| Patterns with \p | Classes of Unicode, such as `\p{Greek}` |

The result of a query can't be a window, such as `x[5m]` alone. Use a function such as `last_over_time(x[5m])`.

Texts in quotes have to be UTF-8. Prometheus also accepts `"\xff"`, which is a single byte.

## Limits

| What | Limit |
| --- | --- |
| Text of a query | 256 KiB, or about 16 KiB in an address |
| Nesting of brackets, functions, signs, and `^` | 64 levels |
| Functions, operators, selectors, conditions, and labels in a query | 1,000 |
| Patterns in a query | 100 |
| Length of a pattern | 4,096 bytes |
| Shortest window | 1 millisecond |
| Steps between `start` and `end` | 11,000 |
| Patterns in all `match[]` of a request | 100 |
| Names or series in a list | `max_query_series`, which is 10,000 |

The limits for [other queries](OPERATIONS.md#configuration-file) also apply. `max_query_series` counts the series of all
selectors, and `max_query_result_points` the values in the answer.

A pattern that only lists values, such as `a|b|c`, doesn't count towards the limits for patterns. This is what Grafana
writes when several values of a variable are chosen.
