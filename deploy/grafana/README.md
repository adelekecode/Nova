# Nova in Grafana

Two dashboards for Grafana that read Nova with PromQL, through Grafana's own data source for Prometheus. No plugin is
needed.

| Dashboard | What it shows |
| --- | --- |
| [Nova: one metric](dashboards/nova-metrics.json) | Any metric in Nova, chosen at the top: each series, how fast it grows, the average, lowest and highest, and the newest value of each series |
| [Nova: the server](dashboards/nova-server.json) | Nova's own metrics: whether it is ready, series and points, writes per second, memory, connections, disk, and the oldest write not yet on disk |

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
- **Prometheus**, which reads Nova's own metrics every 10 seconds and [sends them to Nova](../../docs/PROMETHEUS.md).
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
2. In Grafana, add a data source of the type *Prometheus* with the address `http://<nova>:7424/prometheus`. If Nova has a
   password, enter it under *Basic auth* with a [user](../../docs/OPERATIONS.md#users) that may only read, such as
   `grafana`. `default` may also write and delete. Set *Scrape interval* to how often your programs write, because Grafana computes `$__rate_interval`
   from it.
3. Import the files in [`dashboards`](dashboards), and choose that data source at the top of each.

The second dashboard needs Nova's own metrics in Nova, as Prometheus brings them here. It reads them by the label
`instance` that Prometheus adds.

## Checked

The workflow [Grafana](../../.github/workflows/grafana.yml) starts this setup and runs
[`scripts/grafana_check.py`](../../scripts/grafana_check.py). That asks Grafana for every query of every panel, and
fails if Grafana didn't load a dashboard, or if a query returns an error or no values. [PromQL.md](../../docs/PROMQL.md)
says which functions Nova supports. A panel that needs another one fails there.
