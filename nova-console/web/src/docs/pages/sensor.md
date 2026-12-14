A program that measures something every few seconds is the simplest use of Nova. The only difficult part is the network, which fails now and then. This program doesn't lose a reading when it does.

## Before you start

Make a key that can [only write](keys#what-a-key-can-do), and put it into the variable `NOVA_KEY`:

```bash
export NOVA_KEY="{{key}}"
```

## The program

It notes each reading with its time. If it can't be sent, it waits in memory and goes with the next one:

```python tab="Python" name="sensor.py"
import os
import random
import time

import requests

HEADERS = {"Authorization": f"Bearer {os.environ['NOVA_KEY']}"}


def read_sensor():
    return round(21 + random.random(), 2)  # Put your own sensor here.


waiting = []
while True:
    waiting.append({
        "metric": "temperature",
        "labels": {"room": "kitchen"},
        "value": read_sensor(),
        "time": int(time.time() * 1000),
    })
    batch = waiting[:1000]
    try:
        answer = requests.post("{{url}}/v1/write", headers=HEADERS, json={"points": batch}, timeout=10)
        if answer.ok:
            del waiting[:1000]
        elif answer.status_code in (400, 401, 403):
            raise SystemExit(answer.text)  # Trying again wouldn't help.
    except requests.RequestException:
        print(len(waiting), "readings are waiting for the network")
    waiting = waiting[-100_000:]  # Days of readings, but never all of the memory.
    time.sleep(10)
```
```javascript tab="JavaScript" name="sensor.mjs"
const readSensor = () => Math.round((21 + Math.random()) * 100) / 100; // Put your own sensor here.

let waiting = [];
while (true) {
  waiting.push({
    metric: "temperature",
    labels: { room: "kitchen" },
    value: readSensor(),
    time: Date.now(),
  });
  try {
    const answer = await fetch("{{url}}/v1/write", {
      method: "POST",
      headers: {
        Authorization: `Bearer ${process.env.NOVA_KEY}`,
        "Content-Type": "application/json",
      },
      body: JSON.stringify({ points: waiting.slice(0, 1000) }),
      signal: AbortSignal.timeout(10_000),
    });
    if (answer.ok) waiting = waiting.slice(1000);
    else if ([400, 401, 403].includes(answer.status)) {
      console.error(await answer.text()); // Trying again wouldn't help.
      process.exit(1);
    }
  } catch {
    console.log(waiting.length, "readings are waiting for the network");
  }
  waiting = waiting.slice(-100_000); // Days of readings, but never all of the memory.
  await new Promise((resolve) => setTimeout(resolve, 10_000));
}
```
```bash tab="curl" name="sensor.sh"
# The temperature of a Raspberry Pi. Without a network, a reading is lost.
while true; do
  value=$(awk '{print $1 / 1000}' /sys/class/thermal/thermal_zone0/temp)
  curl -s --max-time 10 {{url}}/v1/write \
    -H "Authorization: Bearer $NOVA_KEY" \
    -H "Content-Type: application/json" \
    -d '{"metric": "temperature", "labels": {"room": "kitchen"}, "value": '"$value"'}'
  sleep 10
done
```

The important line is the one with the time. The reading keeps the moment at which it was made, even if it arrives an hour later, and sending it twice changes nothing.

## How often?

As often as you would notice a difference. The temperature of a room changes slowly, so once a minute is plenty. For a motor, it may be every second. Ten sensors that report every ten seconds write about 2.6 million points in 30 days, which is [far below the limits](limits#space).

If you measure several times per second, collect the points for some seconds and send them together.

## Questions to ask

**How warm is it now?**

```request query
{"metric": "temperature", "show": "last"}
```

**What were the coldest moments of last night?**

```request query
{"metric": "temperature", "from": "-12h", "show": "min", "every": "10m", "by": ["room"]}
```

**Does every sensor still report?** Count the points of the last five minutes. A room that isn't in the answer has sent nothing:

```request query
{"metric": "temperature", "from": "-5m", "show": "count", "by": ["room"]}
```
