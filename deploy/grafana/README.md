# Nova in Grafana

Two dashboards for Grafana that read Nova with PromQL, through Grafana's own data source for Prometheus. No plugin is
needed.

| Dashboard | What it shows |
| --- | --- |
| [Nova: one metric](dashboards/nova-metrics.json) | Any metric in Nova, chosen at the top: each series, how fast it grows, the average, lowest and highest, and the newest value of each series |
| [Nova: the server](dashboards/nova-server.json) | Nova's own metrics: whether it is ready, series and points, writes per second, memory, connections, disk, the oldest write not yet on disk, how far rollups are behind, what is refused because of new series, and how often limits hold clients up |

## Try it

You need Docker with Compose. From this directory, make three passwords, then start it:

```bash
echo "NOVA_PASSWORD=$(openssl rand -hex 32)" > .env
echo "NOVA_GRAFANA_PASSWORD=$(openssl rand -hex 32)" >> .env
echo "GRAFANA_ADMIN_PASSWORD=$(openssl rand -hex 16)" >> .env
docker compose up --detach
```

The first start builds Nova from this copy of the repository, which takes a few minutes. Grafana starts once Nova is
ready. Then open <http://127.0.0.1:3000>, and sign in as `admin` with the password `GRAFANA_ADMIN_PASSWORD` from
`.env`. The dashboards are in the folder *Nova*.

| Password | For |
| --- | --- |
| `NOVA_PASSWORD` | Nova's user `default`, who may do everything. Prometheus uses it to read Nova's metrics and to write them |
| `NOVA_GRAFANA_PASSWORD` | Nova's user `grafana`, who [may only read](../../docs/OPERATIONS.md#users). Grafana uses it |
| `GRAFANA_ADMIN_PASSWORD` | Grafana's user `admin` |

[`compose.yaml`](compose.yaml) starts three programs, after a short step that writes Nova's users file with the hash of
`NOVA_GRAFANA_PASSWORD`:

- **Nova**, with [HTTP](../../docs/HTTP.md) on port 7424 for PromQL and the data from Prometheus, and its
  [status address](../../docs/OPERATIONS.md#monitoring) inside Docker only.
- **Prometheus**, which reads Nova's own metrics every 10 seconds, checks the [alerts](#alerts), and
  [sends the metrics to Nova](../../docs/PROMETHEUS.md).
  So the second dashboard has data from the start, and the first has Nova's and Prometheus's own metrics to choose from.
- **Grafana**, with Nova as its data source and both dashboards. Nobody sees anything without signing in.

The data of Nova and Grafana is in volumes, so it is still there after `docker compose down`. Adding `--volumes`
**deletes it**.

> [!CAUTION]
> Nova's ports 7422 and 7424 and Grafana's port 3000 are open on `127.0.0.1` only, where just this computer can connect.
> None of these connections is encrypted, so others on the network could read the passwords and the data on their way.
> Before others may reach Grafana, put a proxy with TLS in front of it, and open only the proxy's port. Don't remove the
> address `127.0.0.1`: Docker opens ports past firewalls such as `ufw`. For Nova, see
> [encrypting connections](../../docs/OPERATIONS.md#on-a-network-that-you-dont-control).

## In a Grafana of your own

1. Start Nova with an [address for HTTP](../../docs/HTTP.md).
2. In Grafana, add a data source of the type *Prometheus* with the address `http://<nova>:7424/prometheus`. If Nova has
   a password, enter it under *Basic auth* with a [user](../../docs/OPERATIONS.md#users) that may only read, such as
   `grafana`. `default` may also write and delete. Set *Scrape interval* to how often your programs write, because
   Grafana computes `$__rate_interval` from it.
3. Import the files in [`dashboards`](dashboards), and choose that data source at the top of each.

The second dashboard needs Nova's own metrics in Nova, as Prometheus brings them here. It reads them by the label
`instance` that Prometheus adds. Three of its panels can be empty: *Memory of the allocator* on systems other than
Linux, *How far rollups are behind* without a [rollup](../../docs/COMMANDS.md#rollups), and *Memory for requests over
HTTP* for a server without `http_listen`.

## Alerts

[`alerts.yml`](alerts.yml) has rules for Prometheus:

| Alert | When |
| --- | --- |
| `NovaNotReady` | Nova hasn't accepted commands for 5 minutes |
| `NovaTaskFails` | Nova can't write its log, move points to disk, merge, calculate rollups, or do another of its tasks |
| `NovaDiskLow` | The disk has less free space than [one of the two limits](../../docs/OPERATIONS.md#disk-space) |
| `NovaSeriesNearlyFull` | There are 80% of the series that Nova may have. Nothing is refused yet |
| `NovaRefusesNewSeries`, `NovaRefusesNewSeriesOfPrometheus` | Writes, or samples from Prometheus, were refused in the last 10 minutes because they would create series |
| `NovaMemoryShort` | Series and the indexes of segments leave too little memory for points |
| `NovaMachineShortOfMemory` | [Memory is short on the machine](../../docs/OPERATIONS.md#when-memory-gets-short), so that new series and large queries are refused |
| `NovaConnectionsNearlyFull` | There are 80% of the connections that Nova may have. Nothing is refused yet |
| `NovaRollupBehind` | A rollup is more than two days behind. One with a value per day is up to a day behind without any problem |
| `NovaLogDamaged` | A log was damaged, so confirmed writes [can be missing](../../docs/guides/problems/damaged-log.md) |
| `NovaBlocksDamaged` | [Blocks of points can't be read](../../docs/guides/problems/damaged-blocks.md). It goes on until they are restored, have expired, or their loss was accepted |
| `NovaSegmentsUnreadable` | [Segments can't be read](../../docs/guides/problems/segments-missing.md) for 5 minutes |
| `NovaBackupOld` | The newest complete [backup](../../docs/OPERATIONS.md#every-night) is more than 36 hours old, or there is none. Only for a server with `backup_dir` |
| `NovaBackupFailed` | A backup failed in the last hour |
| `NovaBackupDamaged` | The newest backup lacks points that were damaged in the database |
| `NovaCertificateExpires` | The [certificate](../../docs/guides/problems/certificate.md) expires in less than 14 days |

These are for [two servers that take over from each other](../../docs/guides/pairs.md#on-three-machines). They never
fire for a server without replication, which doesn't have their metrics:

| Alert | When |
| --- | --- |
| `NovaPrimaryWithoutReplica` | No replica has been connected to a primary for a minute, so there is no copy of new writes |
| `NovaReplicaBehind` | A replica has been more than 10 seconds behind for a minute. It would not take over by itself. Change it if you change `max_failover_lag_ms` |
| `NovaVoterUnreachable` | A server has reached fewer than all three voters for a minute: one more failure, and nobody takes over |
| `NovaTookOver` | A server took over in the last 10 minutes, and the old primary may have set writes aside. It fires after `REPLICA PROMOTE` too |
| `NovaTwoPrimaries` | [Two servers accept writes](../../docs/guides/problems/two-primaries.md) for a minute. It counts by `job`, so give each group of servers a job of its own in Prometheus |

In this setup, Prometheus checks them, and sends what fires to Nova as the metric `ALERTS`, which the first dashboard
can show. Nobody is told yet: for that, add an
[Alertmanager](https://prometheus.io/docs/alerting/latest/alertmanager/) to [`prometheus.yml`](prometheus.yml). For a
Prometheus of your own, copy the file and name it under `rule_files`.

These rules only know what Nova says about itself. If Prometheus can't reach Nova at all, none of them fires. Its own
metric `up` is 0 then, so alert on that as well.

## Checked

The workflow [Grafana](../../.github/workflows/grafana.yml) starts this setup and runs
[`scripts/grafana_check.py`](../../scripts/grafana_check.py). That asks Grafana for every query of every panel, and
fails if Grafana didn't load a dashboard, if Prometheus didn't load every alert, or if a query returns an error or no
values. Two queries may have no values, since nothing is refused there and there is no rollup.
[PromQL.md](../../docs/PROMQL.md) says which functions Nova supports. A panel that needs another one fails there.
