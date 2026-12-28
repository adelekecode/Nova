# Prometheus

[Prometheus](https://prometheus.io) keeps its data on one machine, and for 15 days unless told otherwise. It can send a
copy of everything to Nova, which keeps it for as long as you like. Prometheus itself goes on working as before.

Other programs that can send this format, *remote write 1.0*, work in the same way. Only Prometheus was considered so far.

## Setting it up

Start Nova with an address for [HTTP](HTTP.md):

```bash
cargo run --release -p nova-server -- --http-listen 127.0.0.1:7424
```

Add this to `prometheus.yml`, and restart Prometheus:

```yaml
remote_write:
  - url: http://127.0.0.1:7424/prometheus/api/v1/write
```

After a few seconds, the data is there:

```bash
curl http://127.0.0.1:7424/v1/query --data-binary 'up -5m now'
```

The name of a metric and its labels stay as they are, and so does every value. Classic histograms and summaries are
ordinary series, such as `http_request_duration_seconds_bucket{le="0.5"}`.

### With a password

```yaml
remote_write:
  - url: http://127.0.0.1:7424/prometheus/api/v1/write
    basic_auth:
      username: default
      password_file: /etc/prometheus/nova-password
```

Better is a [user of its own](OPERATIONS.md#users) for Prometheus, who needs only the right `write`.

**Requests aren't encrypted unless you turn that on,** as in all of Nova's [HTTP](HTTP.md#passwords).

**If Nova has another password than Prometheus, Prometheus drops what it can't send.** So change it like this:

- A user in `users_file` can have [two passwords](OPERATIONS.md#users). Add the new one, change it in Prometheus, and then
  remove the old one. Nova goes on meanwhile.
- With only one password for everyone, stop Nova first. Then change it in both places, and start Nova again. While Nova
  is stopped, Prometheus keeps its data and tries again.

## What happens if something fails

| What | Result |
| --- | --- |
| Nova is stopped, crashes, or can't be reached | Prometheus tries again until it works |
| Nova's disk is [almost full](OPERATIONS.md#disk-space) | The same. Queries still work |
| Prometheus is restarted | What it had sent is in Nova. The rest depends on Prometheus |
| The same data arrives twice | It is there once |
| The password is wrong | **Prometheus drops the data**, and its log says why |

**Prometheus keeps what it couldn't send for about two hours.** If Nova is away for longer, the oldest of it is missing.
Nova can't change that.

## Series that Nova refuses

Nova has a few [limits](COMMANDS.md#formats-and-limits) that Prometheus doesn't have. A series beyond them is left out,
and **all others are stored**. Prometheus then has a line like this in its log:

```text
SERIES_REFUSED: Nova stored 1997 of 2000 samples. Refused: 3 samples in 3 series, such as kube_pod_labels (more than
256 labels). See https://…
```

| Reason | What helps |
| --- | --- |
| `labels`, `too_long` | Leave out labels that you don't need. See below |
| `metric_name` | `metric_name_escaping_scheme: underscores` in `global`. Prometheus then replaces all characters but letters, digits, and `_`, also dots |
| `label_name` | The name of a label is empty. Any other text, also with dots or line breaks, is stored. A label with an empty value counts as missing, as in Prometheus, so `label_value` stays 0 |
| `malformed` | Two labels of a series have the same name. Prometheus doesn't send that |
| `series_limit` | Raise `max_series`, or the [other limits](OPERATIONS.md#configuration-file) on series. Often, one label has far too many values |
| `histogram` | Nova can't store native histograms. Remove `send_native_histograms` |
| `exemplar` | Nova can't store exemplars. Remove `send_exemplars` |
| `not_allowed` | The user in `basic_auth` may only use some metrics, with [`metrics`](OPERATIONS.md#users) in `users_file`. Send the others with another user, or leave them out with `write_relabel_configs` |

Nothing is ever shortened, because two series could become one that way.

**While the machine is short of memory, samples of new series are lost.** Nova then creates no series, refuses their
samples with `series_limit`, and Prometheus drops them. Series that exist already go on, which is why Nova doesn't refuse
the whole request. You see it when `nova_memory_level` is 2 or more, and in the line `memory_level` of `/status`. [When
memory gets short](OPERATIONS.md#when-memory-gets-short) says what to do. Afterwards the new series appear by themselves,
since Prometheus sends each one again with its next scrape. What it sent before that stays missing.

This leaves out one metric, and one label of all others, before Prometheus sends them:

```yaml
remote_write:
  - url: http://127.0.0.1:7424/prometheus/api/v1/write
    write_relabel_configs:
      - source_labels: [__name__]
        regex: kube_pod_labels
        action: drop
      - regex: pod_template_hash
        action: labeldrop
```

Only remove a label if series are still different without it.

## Is everything arriving?

Prometheus has metrics about what it sends. These alerts are for its own rules:

```yaml
groups:
  - name: nova
    rules:
      - alert: SamplesDropped
        expr: rate(prometheus_remote_storage_samples_failed_total[5m]) > 0
        annotations:
          summary: Nova refuses some samples. The log of Prometheus says why.
      - alert: SendingIsLate
        expr: >
          prometheus_remote_storage_queue_highest_timestamp_seconds
          - prometheus_remote_storage_queue_highest_sent_timestamp_seconds > 300
        for: 5m
        annotations:
          summary: Nova is more than five minutes behind. After about two hours, data is lost.
```

Nova counts on its own side, on the [status address](OPERATIONS.md#monitoring):

- `nova_prometheus_samples_total` has what was stored and what was refused.
- `nova_prometheus_refused_total` has the reason, as in the table above.
- `/status` says when the last request came.

## Good to know

- **Series that ended.** When a target disappears, Prometheus writes down that its series ended. Nova keeps this note, and
  leaves it out of all [queries](rfcs/0002-query-semantics.md#series-that-ended).
- **-0 arrives as 0.** Prometheus leaves out a value that equals 0 when it sends, and `-0` equals 0, so Nova can't know
  its sign. Every other value arrives exactly, also NaN and infinity.
- **Old data.** Nova takes samples of any age. Those that are older than the [retention](OPERATIONS.md#data-expiry) are
  never visible.
- **Two Prometheus servers** that collect the same need a label that differs, with `external_labels`. Otherwise every
  series has the points of both, and `RATE` is wrong.
- **Version 2.0 of remote write** isn't supported. If `protobuf_message` is set in `remote_write`, remove it.
- **Large requests.** Nova takes up to 4 MiB, after expanding. Prometheus drops what is refused with `413`, so lower
  `max_samples_per_send` in `queue_config`, or raise `http_max_body_bytes`.

| Status | Meaning | Prometheus |
| --- | --- | --- |
| 204 | Everything is stored | Goes on |
| 400 | The request is malformed, or some series were refused | Drops what isn't stored |
| 401, 403 | The password is wrong, or a web page sent the request | Drops it |
| 413, 415 | It is too large, or not remote write 1.0 | Drops it |
| 500, 503 | It can't be stored now | Tries again |

**With [replicas](COMMANDS.md#replication), Prometheus has to write to the primary.** A replica answers with 503 and
`READ_ONLY`, so Prometheus tries again and again, keeps the samples for about two hours, and then drops them. After a
takeover, that happens with the old primary's address. So let Prometheus write to a load balancer that asks for
`/ready?role=primary`.

[RFC 0017](rfcs/0017-receive-data-from-prometheus.md) explains why it works like this.
