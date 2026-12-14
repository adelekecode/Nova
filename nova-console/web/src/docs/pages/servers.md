This is a small program that runs on each of your servers, and reports how busy it is. It takes a minute to set up, and shows you which machine is in trouble.

## The program

Run it on every server. It reads the name of the machine by itself, and uses it as the label `host`:

```python tab="Python" name="report.py"
# pip install requests psutil
import os
import socket
import time

import psutil
import requests

HEADERS = {"Authorization": f"Bearer {os.environ['NOVA_KEY']}"}
LABELS = {"host": socket.gethostname()}

while True:
    cpu = psutil.cpu_percent(interval=10)  # Measures for ten seconds.
    network = psutil.net_io_counters()
    values = {
        "cpu.usage_percent": cpu,
        "memory.used_percent": psutil.virtual_memory().percent,
        "disk.used_percent": psutil.disk_usage("/").percent,
        "network.received_bytes_total": network.bytes_recv,
        "network.sent_bytes_total": network.bytes_sent,
    }
    now = int(time.time() * 1000)
    points = [{"metric": name, "labels": LABELS, "value": value, "time": now} for name, value in values.items()]
    try:
        answer = requests.post("{{url}}/v1/write", headers=HEADERS, json={"points": points}, timeout=10)
        if not answer.ok:
            print(answer.text)
    except requests.RequestException as error:
        print(error)
```
```javascript tab="JavaScript" name="report.mjs"
import { cpus, freemem, hostname, totalmem } from "node:os";

const labels = { host: hostname() };
const times = () => cpus().reduce(([idle, all], { times }) => [
  idle + times.idle,
  all + Object.values(times).reduce((sum, time) => sum + time, 0),
], [0, 0]);

let before = times();
setInterval(async () => {
  const after = times();
  const usage = 100 * (1 - (after[0] - before[0]) / (after[1] - before[1]));
  before = after;
  const time = Date.now();
  const points = [
    { metric: "cpu.usage_percent", labels, value: usage, time },
    { metric: "memory.used_percent", labels, value: 100 * (1 - freemem() / totalmem()), time },
  ];
  try {
    const answer = await fetch("{{url}}/v1/write", {
      method: "POST",
      headers: {
        Authorization: `Bearer ${process.env.NOVA_KEY}`,
        "Content-Type": "application/json",
      },
      body: JSON.stringify({ points }),
      signal: AbortSignal.timeout(10_000),
    });
    if (!answer.ok) console.error(await answer.text());
  } catch (error) {
    console.error(error.message);
  }
}, 10_000);
```
```bash tab="curl" name="report.sh"
# For Linux. Run it once a minute with cron.
load=$(cut -d ' ' -f 1 /proc/loadavg)
memory=$(awk '/MemTotal/ {all = $2} /MemAvailable/ {print 100 - 100 * $2 / all}' /proc/meminfo)
host=$(hostname)
curl -s --max-time 10 {{url}}/v1/write \
  -H "Authorization: Bearer $NOVA_KEY" \
  -H "Content-Type: application/json" \
  -d '{"points": [
    {"metric": "cpu.load", "labels": {"host": "'"$host"'"}, "value": '"$load"'},
    {"metric": "memory.used_percent", "labels": {"host": "'"$host"'"}, "value": '"$memory"'}
  ]}'
```

If you run the same program in many short-lived containers, use the name of the service and a number as labels, and not the name of the container. Names that are new with each start [make a new series each time](naming#never-use-something-that-is-different-each-time).

## Questions to ask

**Which server was the busiest in the last hour?** The largest value is the answer:

```request query
{"metric": "cpu.usage_percent", "from": "-1h", "show": "avg", "by": ["host"]}
```

**When was one of them close to its limit today?** The highest value finds short peaks that the average would hide:

```request query
{"metric": "cpu.usage_percent", "from": "-24h", "show": "max", "every": "10m", "by": ["host"]}
```

**How much do all servers send per second?** This is a [counter](counters), so ask for the rate:

```request query
{"metric": "network.sent_bytes_total", "from": "-1h", "show": "rate", "every": "1m", "by": []}
```

**Will a disk be full soon?** Compare the highest value of each day in the last two weeks:

```request query
{"metric": "disk.used_percent", "from": "-14d", "show": "max", "every": "1d", "by": ["host"]}
```

## The requests of your own program

The load of a machine says little about the people who use it. Two numbers from your program say more: how many requests it answered, and how long they took.

- **Requests** are a counter with labels for the route and the status, such as `http.requests_total{route="/product/:id",status="2xx"}`. [Counters and rates](counters) has a program for this.
- **Time** is a metric such as `http.duration_ms`. With few requests, write each. With many, write the average and the longest of every ten seconds as two metrics, because Nova can't work out what 95 of 100 visitors waited at most.
