# Nova examples

Small, complete programs to run and change:

| Example | Shows | Language |
| --- | --- | --- |
| [Sensors](#sensors) | Readings that arrive late, averages per hour, and readings that expire while the averages stay | Python |
| [Requests](#requests) | Many writers at once, and rates that stay right when a server restarts | Rust |

For the first steps in a language, see the guides for [Python, TypeScript, Go, and Java](../clients/README.md), and
[`temperatures.rs`](../crates/client/examples/temperatures.rs) for Rust.

## Before you start

[Start Nova](../README.md#quick-start), and run the examples from the root of the repository. They connect to
`127.0.0.1:7422`. For another server, add its address to the end of the command, such as `192.168.1.5:7422`, or
`-- 192.168.1.5:7422` if the command is `cargo`.

If the server has a password, as with Docker, put it in `NOVA_PASSWORD` first:

```bash
export "$(grep NOVA_PASSWORD .env)"
```

If the server isn't running, or the password is wrong, they end with an error that says why. The names of all metrics start with
`example.`, so your own data stays as it is. You can run each example as often as
you like.

## Sensors

Two rooms have a sensor that writes the temperature every minute. One of them had no network for five hours, and sends
these readings at the end. The program then stores the average of each hour, and keeps the readings for a day
and the averages for five years.

It uses redis-py, and the [package for Python](../clients/python/package/README.md) to write in batches. You need
Python 3.11 or later:

```bash
python3 -m venv .venv
.venv/bin/pip install ./clients/python/package
.venv/bin/python examples/sensors.py
```

[`sensors.py`](sensors.py) prints:

```text
cellar: newest 14.0 °C, each day 12.0 13.0 14.0
kitchen: newest 22.0 °C, each day 20.0 21.0 22.0
days with readings: 1
days with averages: 3
```

To see the three days as a chart, use `nova-cli`:

```text
nova> CHART example.temperature.hourly{room="kitchen"} -3d now
```

Here the program calculates the averages. Nova can also do that by itself, with a [rollup](../docs/COMMANDS.md#rollups). It keeps
the sum and the number of the readings of each hour, from which a query calculates the average:

```text
ROLLUP SET example.temperature EVERY 1h OF SUM,COUNT KEEP 5y
QUERY example.temperature:1h -3d now AVG EVERY 1d
```

## Requests

Two servers of a shop count the requests to each page, and write the totals every ten seconds. One of them gets
a new version meanwhile, and starts to count from zero. Nova notices that, so the rates are right anyway. The totals
are kept for 30 days.

```bash
cargo run --release -p nova-client --example requests
```

[`requests.rs`](../crates/client/examples/requests.rs) prints the requests per second in each of the last ten minutes,
first for each page, and then for each server. In the last three there is a sale:

```text
Requests per second in each minute:
/cart     10  10  10  10  10  10  10  30  30  30
/search   80  80  80  80  80  80  80 240 240 240
shop-01   45  45  45  45  45  45  45 135 135 135
shop-02   45  45  45  45  45  45  45 135 135 135
```

Counting in your program and writing the total is better than a point for each request. Two requests in the same
millisecond would have the same time, and the second point would replace the first.

## Planned

- Averages that Nova keeps up to date by itself. Until then, see [Rollups](../docs/COMMANDS.md#rollups)
- Data from Prometheus. Until then, see [PROMETHEUS.md](../docs/PROMETHEUS.md)
- Backup and restore. Until then, see the [guide](../docs/guides/backups.md)
- Nova as a library inside a program, without a server. Nova can't do that yet

## How this is tested

[`run_all.py`](run_all.py) starts a server, runs each example, and compares what it prints with this page. This happens in CI
for every change.

```bash
cargo build -p nova-server
cargo build -p nova-client --examples
.venv/bin/python examples/run_all.py
```
