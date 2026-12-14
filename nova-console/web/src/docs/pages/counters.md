Some numbers only grow: all requests since a server started, or all energy that a meter has counted. Such a number is a **counter**. What matters isn't its value but how fast it grows.

## From a total to a speed

`rate` tells you how much a counter grew per second. Compare both:

@figure counter

```request query
{
  "metric": "http.requests_total",
  "from": "-1h",
  "show": "rate",
  "every": "2m"
}
```

## Why not write the speed itself?

You could count the requests of each second and write that. But then every point that gets lost is a hole in your numbers. With a counter, the next point makes up for it, because it has everything that happened before. That is why most programs that measure themselves have counters.

It also solves the problem that [a series has one value for each millisecond](write#one-value-for-each-moment). Your program adds up in its memory, and writes the total every ten seconds:

```python tab="Python"
import os
import threading
import time

import requests

total = 0
lock = threading.Lock()


def count_request():
    """Call this for each request that your program answers."""
    global total
    with lock:
        total += 1


def report():
    while True:
        time.sleep(10)
        try:
            requests.post(
                "{{url}}/v1/write",
                headers={"Authorization": f"Bearer {os.environ['NOVA_KEY']}"},
                json={"metric": "http.requests_total", "labels": {"instance": "web-1"}, "value": total},
                timeout=10,
            )
        except requests.RequestException:
            pass  # The next total includes this one.


threading.Thread(target=report, daemon=True).start()
```
```javascript tab="JavaScript"
let total = 0;

/** Call this for each request that your program answers. */
export const countRequest = () => { total += 1; };

setInterval(() => {
  fetch("{{url}}/v1/write", {
    method: "POST",
    headers: {
      Authorization: `Bearer ${process.env.NOVA_KEY}`,
      "Content-Type": "application/json",
    },
    body: JSON.stringify({ metric: "http.requests_total", labels: { instance: "web-1" }, value: total }),
  }).catch(() => {
    // The next total includes this one.
  });
}, 10_000).unref();
```

End the name with `_total`. In the console, **Explore** then shows the rate without being asked.

## When a program starts again

Its counter begins at zero. `rate` notices that the value fell, and counts on from there. What was counted between the last point and the restart is lost.

**Each program needs a series of its own.** If two of them write to the same series, the value jumps between both totals, and every jump looks like a restart. Give each a label such as `instance`, and [combine](combine) them when you ask.

## Choose a step that is long enough

Each step is computed by itself, from the first to the last point in it. It needs at least two points, and the growth between two steps is in neither. So make a step **at least four times as long** as the time between two points. With a point every ten seconds, `1m` is a good choice, and `10s` would give no answer at all.

## How many in total?

Multiply the rate by the time. A rate of 12.5 per second over one hour is 12.5 × 3,600 = 45,000 requests:

```request query
{"metric": "http.requests_total", "from": "-1h", "show": "rate", "by": []}
```

If you would rather have whole numbers, and can live with holes, write how many there were in each minute as a metric of its own, such as `sales.count`, and ask for the `sum`.
