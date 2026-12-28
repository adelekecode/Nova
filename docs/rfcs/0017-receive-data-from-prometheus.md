# RFC 0017: Receive data from Prometheus

- Status: accepted on 14 December 2026, and implemented. [How to use it](../PROMETHEUS.md). The [decisions](#decisions) were made by the owner
- Roadmap: Milestone 9 (issue N-28)

## Problem

Prometheus keeps its data for 15 days by default, on one machine. For anything longer, it sends a copy of all samples
to another database. This is called *remote write*. If Nova accepts it, people can keep their Prometheus as it is and
get long-term storage with two lines of configuration.

Most other collectors for metrics can send the same format, among them the OpenTelemetry Collector, Telegraf, Vector,
and Grafana's agent.

The format is simple. What is hard is the conversation around it: Prometheus decides by the status of an answer
whether it repeats a request or throws the data away. A wrong status either loses data or blocks everything that comes
after it.

## Goals

- A real Prometheus sends its data to Nova, and every value, time, and label is the same.
- If Nova is restarted, crashes, or has a full disk, nothing is lost, as long as it is back before Prometheus gives up.
- A series that Nova can't store is refused with a reason. It doesn't stop or lose any other series.
- What a request can use of memory is known and reserved before anything is expanded.
- Markers for series that ended are kept for PromQL ([RFC 0018](0018-promql.md)), and don't spoil Nova's own functions.
- Nova isn't tied to Prometheus. This is a part of its own that the rest of Nova doesn't know.

## Non-goals

- Version 2.0 of remote write, for now. See [Which version](#which-version).
- Storing histograms of the new kind (*native histograms*), exemplars, and descriptions of metrics.
- *Remote read*, where Prometheus asks Nova for old data. It could be an issue of its own.
- Merging the data of two Prometheus servers that watch the same things. See
  [Two Prometheus servers](#two-prometheus-servers).
- Collecting metrics directly from programs, as Prometheus does.

## Using it

Nova needs an address for HTTP ([RFC 0015](0015-http.md)). Then this goes into `prometheus.yml`:

```yaml
remote_write:
  - url: http://nova:7424/prometheus/api/v1/write
    basic_auth:
      username: default
      password_file: /etc/prometheus/nova-password
```

Series look the same in both databases. `up{job="node",instance="web-01:9100"}` has this name in `QUERY` too.

## A part of its own

Everything below `/prometheus/` follows the rules of Prometheus, and `/v1/` those of Nova. The code is separate in the
same way, as [RFC 0015](0015-http.md#areas-for-other-systems) asks of every other system:

- `crates/prometheus` has all that this RFC describes, except the route. It knows neither HTTP nor the engine: it takes
  bytes, and hands over one series after the other as Nova's own types.
- `nova-types`, `nova-engine`, `nova-query`, and the rest of the server never use it. The only place that does is the list
  of routes, and Nova works without it.
- Another system, such as OpenTelemetry, gets an area and a crate of its own, and doesn't have to go through this one.

The core learns one thing that isn't about Prometheus: [a note that a series ended](#series-that-ended). Any client could
send it.

## Which version

| | 1.0 | 2.0 |
| --- | --- | --- |
| Status | Published in April 2023 | **Experimental.** Release candidate 7, from October 2026 |
| Sent by Prometheus 3.17 | By default | Only if `protobuf_message` is set |
| Names of labels | In full for each series | Once for each request, in a table |
| Compression | Snappy | Snappy. A receiver should also support gzip and Zstandard |
| Also carries | | Types, descriptions, and the times at which counters started |

**Nova supports 1.0 only at first.** Everything that sends remote write can send 1.0. The specification of 2.0 still
reserves the right to break compatibility, and what it adds is mostly data that Nova doesn't store. Its benefit would
be smaller requests.

A sender that uses 2.0 gets `415`, with the header `Accept` naming what Nova understands, as the specification asks.
**Prometheus doesn't fall back to 1.0 by itself.** It counts the samples as failed and drops them. So the text of the
error names the setting, and the documentation has the same sentence:

```text
Nova doesn't support remote write 2.0 yet. Remove protobuf_message from remote_write in prometheus.yml.
```

Once 2.0 is final, it is a second decoder in front of the same code, with a fuzz target of its own. Nothing in this
RFC has to change for it.

## One request

By default, Prometheus puts up to 2,000 samples into one request, usually one for each series. It has up to 50
connections, and waits for the answer before it sends the next request on the same one.

| Step | What happens | If it isn't right |
| --- | --- | --- |
| 1. Login | As for every route, with the right `write` | `401`, `403` |
| 2. Headers | `Content-Type` is `application/x-protobuf`, without a message type or with `proto=prometheus.WriteRequest`. `Content-Encoding` is `snappy` | `415` |
| 3. Size | The first bytes of the body announce how large it is after expanding. Three checks follow, [see below](#checking-the-size-first) | `413` or `400` |
| 4. Memory | Room for the compressed and the expanded body is reserved at once | Waits, then `503` |
| 5. Expanding | Into memory of exactly the announced size. The compressed body is then freed | `400` |
| 6. Checking | The whole message is read once, without storing anything | `400`, and **nothing is stored** |
| 7. Storing | It is read a second time. Each series is checked and put into a part, and full parts go into the queue | [See below](#series-that-nova-refuses) |
| 8. Answer | Once every part is stored, as durable as `--durability` says | |

The header with the version of the protocol isn't checked. `Content-Type` decides, as the specification says.

### Checking the size first

Snappy is a simple compression. Its block format, which remote write requires, starts with the size of the expanded
data, in at most five bytes. That allows three checks before any memory is used:

1. **The announced size is at most `http_max_body_bytes`** (4 MiB), the same limit that text has. Otherwise `413`.
2. **The compressed body isn't longer than Snappy can make it:** the announced size, plus a sixth of it, plus 32 bytes.
   So a small announced size can't come with a large body, also if the client didn't say how long the body is.
3. **The announced size is possible at all.** The densest element of Snappy turns three bytes into 64. A body that
   announces more than 22 times its own length is wrong, and refused with `400`. This is checked once the body is
   complete, or before if `Content-Length` is given.

While expanding, the decoder stops at the announced size, and the result has to have exactly this size.

The [limit of a body](0015-http.md#limits) in RFC 0015 reserves memory by `Content-Length`. For this route, the server
first waits for five bytes of the body. It then reserves both sizes in **one** step. If it reserved the second while
holding the first, many clients could hold all the memory together and wait for each other.

### Memory

Nothing is collected in lists. The expanded body stays as it is, and names and values are read directly from it. What
a request needs at most:

| | With 4 MiB expanded | With a usual request, if each series has 300 bytes of labels |
| --- | ---: | ---: |
| Compressed body, until step 5 | 4.7 MiB | below 0.7 MiB |
| Expanded body | 4 MiB | 0.7 MiB |
| Parts that wait in the queue | 1 MiB | 0.7 MiB |

**A request has at most 64 parts of 16 KiB in the queue.** It waits for some of them before it adds more. Without this, a
large request would be in memory twice. RFC 0015 describes one function that divides a body into parts. It should get this
limit for both routes.

The messages of 1.0 repeat the name and all labels for each series, so points in Nova's log can't be much larger
than the request. That is different in 2.0, where a short reference can stand for a long text. A decoder for 2.0 has to
limit the size of the texts that a request refers to, and not only its own size.

### Reading the message

The message has few fields:

```text
WriteRequest   1: time series (repeated)    3: descriptions of metrics
TimeSeries     1: labels (repeated)         2: samples (repeated)    3: exemplars    4: histograms
Label          1: name                      2: value
Sample         1: value (64-bit float)      2: timestamp in milliseconds
```

- The label `__name__` becomes the name of the metric. All others stay labels.
- Fields can come in any order, and labels don't have to be sorted. The specification asks senders to sort them, but
  Nova sorts them anyway.
- Unknown fields are skipped, so later versions of 1.x can be read. Groups, an old part of Protocol Buffers, are
  refused.
- Text that isn't UTF-8, lengths beyond the end, and numbers that are too long make the whole request malformed.
- The bits of every value are kept, including those of a NaN.
- A label with an empty value is left out. For Prometheus, that means the same as no label, and Nova has no empty values.
- The size of a series and the number of its labels are known before anything of it is copied.

## What is stored

| Prometheus sends | Nova |
| --- | --- |
| A sample | Stores it |
| The marker of a series that ended | Stores it. See [Series that ended](#series-that-ended) |
| A sample older than its retention | Accepts it, and never shows it. See [Old samples](#old-samples) |
| Classic histograms and summaries | Stores them. They are ordinary series, such as `…_bucket{le="0.5"}` |
| Native histograms | Refuses them, and stores the rest of the request |
| Exemplars | Refuses them, and stores the rest of the request |
| Descriptions and types of metrics | Ignores them, and answers with success |

**Descriptions** arrive once a minute by default, in requests of their own without samples. The specification for 1.0
leaves them out on purpose. If Nova answered with an error, every Prometheus would log one each minute.

**Native histograms and exemplars** have to be refused, and not ignored. The rule in the specification of 2.0 is clear:
no success if something that the receiver knows wasn't stored. Prometheus sends neither, unless
`send_native_histograms` or `send_exemplars` is set. The error names the setting to turn off.

For native histograms with fixed limits, Prometheus 3.17 has an experimental setting that sends them as classic ones.
The documentation can point to it once it is stable.

### Series that Nova refuses

Prometheus allows more than Nova does. With the larger limits of RFC 0016, little is left of that:

| | Prometheus | Nova | Where it happens |
| --- | --- | --- | --- |
| All names and values of a series | Any length, unless limited | 12,288 bytes together, with 2 more for each label | Hardly ever |
| Labels | Any number, unless limited | 256 | Hardly ever |
| Characters in a value | Any | Any | |
| Name of a label | UTF-8 since version 3 | Any, with [RFC 0016](0016-longer-names-and-labels.md#other-characters-in-names-of-labels) | |
| Name of a metric | UTF-8 since version 3 | Letters, digits, `_`, `.`, `-`, and `:` | Other characters, rarely |
| Without a name | Allowed | Not allowed | Rarely |
| New series | No limit by default | `max_series`, and the other limits on new series | One label with too many values |

**RFC 0016 comes first.** Without it, the limits are 32 labels and 255 bytes for a value. Labels of Kubernetes objects and
long paths exceed those, so a user would meet refused series on the first day. As 12,288 bytes always fit into one record
of the log, no sample is too large for it.

**A refused series is left out, and everything else in the request is stored.** The answer is then `400`:

```text
SERIES_REFUSED: Nova stored 1996 of 2000 samples. Refused: 2 samples in 1 series, such as kube_pod_labels (more than
256 labels); 2 samples in 1 series, such as "http requests" (a metric without a name, or with one that has other
characters than letters, digits, and _ . - :). See https://…
```

- Why `400`, if most was stored? The specification requires it, and it is the only way for Prometheus to notice. It
  doesn't repeat the request, and continues with the next.
- **Why not an error that is repeated?** A limit doesn't go away by itself. Prometheus would send the same request
  until someone changes something. Until then, all series that share its queue would stop, and be lost after about two
  hours.
- **Values are never shortened,** and labels never left out. Two series could become one, and nobody would notice.
- The answer has the header `X-Prometheus-Remote-Write-Samples-Written`. It belongs to 2.0, but Prometheus also reads it
  for 1.0. So its counter `prometheus_remote_storage_samples_failed_total` grows by 4 in the example, and not by 2,000.
- Prometheus logs only the first 1,024 bytes of an answer. So the text starts with the numbers, and names one example
  for each reason, without its labels. The name is escaped and cut after 100 characters, so it can't add a line.

The documentation shows how to leave out such series in Prometheus with `write_relabel_configs`, which stops the error
at its source. For names of metrics with such characters, `metric_name_escaping_scheme: underscores` lets Prometheus
replace them when it collects the data. That also replaces dots in all names.

### Series that ended

When a series disappears, Prometheus sends a last sample, the *stale marker*. It is a NaN with the exact bits
`0x7ff0000000000002`. Nova stores these bits, so PromQL can tell that the series ended.

Nova's own functions need a rule as well. Without one, a single marker would make `SUM`, `AVG`, and `RATE` of its bucket
NaN. **All of them leave markers out:**

| | Samples with exactly these bits |
| --- | --- |
| `SUM`, `AVG`, `RATE` | Left out |
| `MIN`, `MAX` | Left out, as any NaN is today. If there is nothing else in the bucket, it has no result |
| `COUNT` | Left out |
| `LAST` and `FIRST` | Left out, so `LAST 1` is the last real value |
| Points without a function | Left out, and also in exports |

A marker is a note about a series, and not a measurement. If `COUNT` included it, `SUM` divided by `COUNT` wouldn't be
`AVG`. `TS.RANGE`, `TS.GET`, and the other commands for Redis clients follow the same rule.

**Version 2 of the segments is ready for this** (RFC 0014). Its stored sums
leave out markers, and each block says how many it has. So a query can still use them, and only reads a block for the
last value if that is a marker.

Blocks of version 1 don't say whether they have markers, so `COUNT` reads them, as `SUM` and `AVG` always did. That ends for
each of them once it is merged, because merges write version 2. `MIN` and `MAX` don't have to read them.

This replaces an earlier sentence of this RFC, by which such a block counted as having no markers. `COUNT` could then have
given another answer for the same points in an old file than in a new one. That matters more than the speed of old files,
which only databases from before the first release have.

All other NaN values stay what they are today.

### Old samples

Nova accepts points of any age ([RFC 0008](0008-data-expiry.md)). One that is older than the retention of its series is
stored, never visible, and later removed. It counts as written here too. So a Prometheus that was cut off for long can
send what it has without a single error.

Samples can also arrive in any order. Prometheus itself, as a receiver, refuses those that are too old, and several
other databases do too. Nova has no such rule.

People who don't want to send very old data can set `sample_age_limit` in Prometheus.

## Repeating a request

**Sending a request again is always safe.** A sample with the same time and the same series replaces itself. This is why
a request may be stored in several parts: if some of them were stored before a crash, they are only stored again.

| Situation | Why it stays right |
| --- | --- |
| The answer is lost | The same samples arrive again, and replace themselves |
| Nova is killed after half of the parts | There was no answer, so Prometheus sends all of it again |
| The repeated request arrives after newer samples | Every sample has its own time, so the order doesn't matter |
| A series has two values for the same time in one request | The last one counts, as in `BATCH` |
| Points are deleted between a request and its repetition | They come back. This only happens if the answer was lost, because Prometheus never repeats what was confirmed |

### Which status means what

Prometheus has only two reactions. It repeats a request after a `5xx`, or if the connection fails, with at most five
seconds between attempts. After anything else that isn't a success, **it drops the data for good.** `429` also counts
as that, unless an experimental setting is on.

So each status is chosen by one question: *can the same request succeed later, without anyone changing it?*

| Status | When | Prometheus |
| --- | --- | --- |
| 204 | Everything was stored, or there was nothing to store | Goes on |
| 400 | The request is malformed, or at least one series was refused | Drops what wasn't stored |
| 401, 403 | The password is wrong, or the user may not write | Drops it |
| 413 | It is larger than `http_max_body_bytes` | Drops it |
| 415 | Version 2.0, or another compression | Drops it |
| 503 | The disk is almost full (`DISK_FULL`) or fails (`IO`), there is no memory or place at the moment, or the server is stopping | Repeats it |

**`DISK_FULL` has to be `503`.** Nova refuses writes before the disk is full, and accepts them again by itself once
there is space ([RFC 0012](0012-full-and-slow-disks.md)). So the same request succeeds later without anyone changing it,
and with any status below 500, Prometheus would drop everything until then.

If a request has both a refused series and a part that couldn't be stored now, the answer is `503`. The next attempt
then says what was refused.

`503` has `Retry-After`, which Prometheus follows: one second, or five if the disk is full or fails.

### Where this differs from Nova's own routes

RFC 0015 chooses a status for each code in one place. Prometheus needs four others. The same function should get the
kind of route as a parameter, so that nobody can forget one:

| | Other routes | Here | Why |
| --- | --- | --- | --- |
| `SERIES_LIMIT` and the other limits on new series | 422 | 400 | The specification asks for it. Prometheus treats both the same |
| `TOO_MANY_ATTEMPTS` | 429 | 503 | The password wasn't even checked. With `429`, someone else who guesses from the same address could make Prometheus drop its data |
| A body that arrives too slowly | 408 | 503 | A slow network isn't a reason to lose data |
| Success | 200 with the number of points | 204 without a body | What the specification asks for |

### Changing the password

This is the one case where the right status still loses data: if Nova has a new password and Prometheus the old one,
every request gets `401` and is dropped.

An order that loses nothing works already: stop Nova, change the password in both places, and start Nova. While it is
stopped, connections fail, and Prometheus repeats. It reads `password_file` again for each request, so it doesn't need
a restart. With part 2 of [RFC 0010](0010-passwords-and-encryption.md), a user can have two passwords for a while, and
Nova doesn't have to stop. The documentation shows both.

### How long Nova can be away

Prometheus keeps what it couldn't send in its own log, for about two hours by default. If Nova is away for longer, the
oldest samples are lost. This is a property of Prometheus, and Nova can't change it. The guide says so, next to the
metrics that show how far behind Prometheus is.

## Two Prometheus servers

Often, two servers collect the same data, in case one fails. If both send to Nova with the same labels, every series
has twice as many points, at slightly different times. `RATE` would see a counter that jumps back and forth.

Other databases keep the data of only one of them at a time. Nova doesn't do this at first. The guide shows the two ways
that work without it: each server gets a label of its own with `external_labels`, or only one of them sends.

## Limits

| What | Limit | Setting |
| --- | --- | --- |
| Expanded body | 4 MiB | `http_max_body_bytes` |
| Memory for the bodies of all clients, compressed and expanded | 64 MiB | |
| Parts of one request in the queue | 64, which is 1 MiB | |
| Names and labels | As for all clients: 12,288 bytes and 256 labels for each series | |
| Series | As for all clients | `max_series`, `max_series_per_metric`, and the limit for values |
| Time for a body, connections, login | As in RFC 0015 | |

There is no new setting. 4 MiB is enough for 2,000 samples with 2 KB of labels each. For larger ones, the error says to
lower `max_samples_per_send`, or to raise `http_max_body_bytes`. Series of 12 KB are possible, but with 2,000 of them, a
request would be too large. Since Prometheus drops a request after `413`, the guide mentions this next to the limits.

Prometheus opens up to 50 connections if Nova is slow. They count towards `max_connections`, which is 1,024.

## Dependencies

| What | Proposal | License | Brings along |
| --- | --- | --- | --- |
| Snappy | `snap` 1.1.2 | BSD-3-Clause, which `deny.toml` has to allow | Nothing |
| Protocol Buffers | Our own reader | | Nothing |

- **`snap`** is the common implementation in Rust. It reads the announced size without expanding anything, and expands
  into memory that the caller provides, which is exactly what is needed here. It contains `unsafe` code. The license
  asks for its text to be included with released programs. The library for encryption needs the same license.
- **Our own reader** for seven fields has about 200 lines. The common library, `prost` (Apache-2.0), would copy every
  name and value into a string of its own. That is most of the work for such requests, and memory that is hard to
  predict.

Everything is in the new crate `crates/prometheus`, so it can be tested and fuzzed alone. It belongs to the feature `http`
and is left out with it.

## Failure modes

| What happens | Result |
| --- | --- |
| Nova is stopped, or crashes | Prometheus repeats until it is back. Nothing is lost for about two hours |
| Nova's disk is almost full | `503` with `DISK_FULL`. Reads go on. Prometheus repeats, and catches up when there is space |
| Prometheus crashes | What it had sent is stored. The rest depends on Prometheus |
| A series is refused | The rest is stored. Both sides count it, and Prometheus logs the reason |
| `max_series` is reached | Series that exist go on. New ones are refused until the limit is raised. Samples from before that are lost |
| Damaged or made-up bodies | `400` or `413`. Nothing is stored, and no more memory is used than was reserved |
| The connection ends during the body | Nothing is stored, and Prometheus repeats |
| A clock that is wrong | Samples are stored with the time they have |
| Prometheus sends version 2.0 | `415`. The text says which setting to change |

## Compatibility

Nothing changes for other clients. The path exists if HTTP is on, and was kept free until now. Files on disk don't
change, because version 2 of the segments is ready for markers, and RFC 0016 changes what is needed for longer names.

**`QUERY` changes for one bit pattern.** A client that stored exactly `0x7ff0000000000002` doesn't see these points
anymore. It can't be written as text, so this is very unlikely. The change belongs into
[RFC 0002](0002-query-semantics.md).

**Going back:** an earlier build that knows the larger limits reads everything that was stored. Markers are then
ordinary NaN values, so sums over them are NaN.

## Observability

- One more value of `command` in the existing metrics: `prometheus_write`.
- **New:** `nova_prometheus_samples_total`, with `result` as `stored` or `refused`, and `nova_prometheus_refused_total`,
  with `reason` as one of `labels`, `too_long`, `label_name`, `label_value`, `metric_name`, `series_limit`, `histogram`,
  `exemplar`, and `malformed`. The list is fixed, and names of series are never labels.
- `/status` shows the time of the last request from Prometheus, and how many samples were refused.
- The guide names the metrics on the other side: `prometheus_remote_storage_samples_failed_total` for what was dropped,
  `…_samples_pending`, and the difference between `…_queue_highest_timestamp_seconds` and
  `…_queue_highest_sent_timestamp_seconds` for the delay. It has an alert for each that can be copied.

## Testing

### A real Prometheus in CI

The download has a fixed version, 3.17.0, and a fixed checksum. It has 117 MB, so it is kept between runs. It runs for
pull requests that change this crate or the HTTP code, and every night.

1. A small program in the test offers metrics: counters that restart, gauges, NaN and both infinities, classic
   histograms, values with every possible character, series with exactly 256 labels and 12,288 bytes, and one more of
   each.
2. Prometheus collects them every second and sends them to Nova.
3. During that, Nova is stopped, killed, and started again, and its disk is full for a while.
4. Some of the metrics disappear, so that Prometheus sends markers.
5. At the end, the test waits until Prometheus has sent everything. It reads the raw samples of every series from both,
   and compares names, labels, times, and bits. In Prometheus, this is a query such as `up[10m]`.
6. What Nova refused must be exactly the series that it can't store. Both must have counted the same number.

Raw samples from Prometheus don't include markers. So the test also has a small receiver of its own between the two,
which writes down every request. It compares the markers, and its requests become the test data for the decoder.

This setup can be shared with RFC 0018 and N-30.

### Others

- **Every status:** for each row of the [table](#which-status-means-what), the request that causes it. For each `503`, the
  same request succeeds once the reason is gone.
- **The expanded size:** announced sizes of zero, one more than the limit, the largest number, and five bytes that aren't
  a number. Memory is measured, not only the answer.
- **200 clients** send the largest request at the same time, some of them slowly. Memory stays below the limit, and none
  waits forever.
- **Crashes:** the existing test that kills servers also sends such requests. Every sample that was confirmed is there.
- **Markers:** random points with markers are compared with a slow calculation that leaves them out, for data in memory,
  on disk, and after merges.
- **Fuzz targets:** one for the message, and one for a whole body with a correct announced size. Both check that two
  readings of the same bytes agree, that no sample disappears without being counted as refused, and that memory stays
  within what was reserved.
- **Other senders:** the OpenTelemetry Collector and Telegraf, by hand before the release.
- **The official test** for receivers only covers 2.0, so it comes with that version.

### Measurements

Before it is accepted as done, this needs numbers for:

- Samples per second with 2,000 in a request, for 1 and 50 connections, next to lines over HTTP.
- Memory for the largest request, next to the estimate [above](#memory).
- Bytes in the log for each sample. The log has the full name of each series, so it could be larger than the requests.
- How long Nova needs to catch up after an hour away, with 10,000 samples per second.

## Rollout

1. `crates/prometheus`: the reader for the message, the checks of the size, and the fuzz targets. It only adds files, so
   it can start before HTTP.
2. Markers in `crates/query`, with the change to RFC 0002. This needs segment format 2.
3. The route, the statuses, and the metrics, after HTTP and the larger limits of RFC 0016.
4. The real Prometheus in CI, and the guide.

## Alternatives

**Version 2.0 now.** Requests would be smaller. But it isn't finished, nobody sends it by default, and 1.0 would be
needed anyway.

**Storing nothing if one series is refused.** This is simpler to explain. But Prometheus wouldn't send the other 1,999
samples again, and one bad label would lose everything that happens to be in the same request.

**Answering with success and only counting what was refused.** Prometheus would show no error, and people would find out
months later that data is missing. The specification forbids it.

**Cutting long values and leaving out labels that Nova refuses.** Some databases do this. Two series can become one this
way, and their points would replace each other.

**Answering before the samples are stored.** Requests would be faster. But after a crash, samples would be missing that
Prometheus thinks are safe.

**Reading the files of Prometheus directly.** It would suit a single import of old data, which `nova-cli` could offer
later. It isn't a way to receive new data.

## What wasn't checked

- **How often Nova's limits are exceeded in practice.** There are no numbers from real installations. The new metric will
  show it.
- **What other senders do.** All facts about repeating come from the source of Prometheus 3.17.0. Those of the
  OpenTelemetry Collector, Telegraf, and Vector weren't read. They should follow the same specification.
- **What Prometheus sends again after its own restart.** Only the part that sends requests was read.
- **All numbers about memory** are calculated, and not measured.
- **Nothing was tried with a running Prometheus** when this was written. Since then, CI does
  [that](#a-real-prometheus-in-ci) every night.

Sources, read on 14 December 2026: the [specification of 1.0](https://prometheus.io/docs/specs/prw/remote_write_spec/)
and of [2.0](https://prometheus.io/docs/specs/prw/remote_write_spec_2_0/), the
[source of Prometheus 3.17.0](https://github.com/prometheus/prometheus/tree/v3.17.0/storage/remote), its
[advice for remote write](https://prometheus.io/docs/practices/remote_write/), the
[description of Snappy](https://github.com/google/snappy/blob/main/format_description.txt), the
[official tests](https://github.com/prometheus/compliance/tree/main/remotewrite), and crates.io for versions and licenses.

## Decisions

The owner decided these on 14 December 2026:

1. **Only version 1.0 of remote write at first.** 2.0 follows once it is final, or once Prometheus changes its default.
2. **A series that Nova can't store is refused with a reason, and the rest of the request is stored.** This differs from
   writing text over HTTP, where one mistake refuses everything, because Prometheus doesn't send the rest again.
3. **All of Nova's functions leave out the markers of series that ended,** also `COUNT` and plain points.
4. **Segment format 2 has what is needed for markers from the start.**
5. **The limits of names and labels are raised before the first release,** instead of keeping 32 labels and 255 bytes.
   RFC 0016 has the numbers.
6. **Nova isn't tied to Prometheus.** It gets an area of its own, like every other system, and the core never depends on
   it.
7. **The license BSD-3-Clause is allowed,** so that Nova can use `snap`. Its text comes along with every release.

## Open questions

- Whether Nova should keep the data of only one of two Prometheus servers.
- Whether descriptions and types of metrics are worth storing, which Grafana shows next to a name.
- Whether 64 parts in the queue for each request are the right number.