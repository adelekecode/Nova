Language models are paid for by the token, and the bill comes at the end of the month. If you write down the tokens as they are used, you can see today which model or which part of your program costs the most.

## What to count

Two metrics are enough:

| Metric | Labels | What it is |
| --- | --- | --- |
| `llm.tokens_total` | `model`, `kind`, `feature` | All tokens so far. `kind` is `input` or `output` |
| `llm.cost_usd_total` | `model`, `feature` | What they cost so far |

`feature` is the part of your program, such as `search` or `summary`. Both are [counters](counters): they only grow, so a point that gets lost does no harm.

Write the cost yourself and don't compute it later. Prices change, and the old tokens were still paid at the old price.

> [!CAUTION]
> Don't use the ID of a request, a conversation, or a user as a label. Each would be a series of its own. And don't put any text of a conversation into one.

## The program

`record` adds up in memory, and every ten seconds the totals are sent. Almost every provider returns the number of tokens with each answer, often as `usage`:

```python tab="Python" name="usage.py"
import os
import socket
import threading
import time
from collections import Counter

import requests

# Dollars for a million tokens. Put the prices of your provider here.
PRICES = {"small": {"input": 0.5, "output": 2}, "large": {"input": 4, "output": 20}}

# Several programs must not write to the same series.
INSTANCE = f"{socket.gethostname()}-{os.getpid()}"
totals = Counter()
lock = threading.Lock()


def record(model, feature, input_tokens, output_tokens):
    """Call this after each answer of a model."""
    tokens = {"input": input_tokens, "output": output_tokens}
    with lock:
        for kind, number in tokens.items():
            totals["llm.tokens_total", model, feature, kind] += number
            totals["llm.cost_usd_total", model, feature, None] += number * PRICES[model][kind] / 1_000_000


def send():
    with lock:
        current = dict(totals)
    now = int(time.time() * 1000)
    points = []
    for (metric, model, feature, kind), value in current.items():
        labels = {"model": model, "feature": feature, "instance": INSTANCE}
        if kind:
            labels["kind"] = kind
        points.append({"metric": metric, "labels": labels, "value": value, "time": now})
    if points:
        answer = requests.post(
            "{{url}}/v1/write",
            headers={"Authorization": f"Bearer {os.environ['NOVA_KEY']}"},
            json={"points": points},
            timeout=10,
        )
        answer.raise_for_status()


def send_again_and_again():
    while True:
        time.sleep(10)
        try:
            send()
        except requests.RequestException as error:
            print("usage wasn't sent:", error)


threading.Thread(target=send_again_and_again, daemon=True).start()

if __name__ == "__main__":
    record("small", "search", input_tokens=1200, output_tokens=300)
    record("large", "summary", input_tokens=8000, output_tokens=900)
    send()
```
```javascript tab="JavaScript" name="usage.mjs"
import { hostname } from "node:os";
import { pathToFileURL } from "node:url";

// Dollars for a million tokens. Put the prices of your provider here.
const PRICES = { small: { input: 0.5, output: 2 }, large: { input: 4, output: 20 } };

// Several programs must not write to the same series.
const instance = `${hostname()}-${process.pid}`;
const totals = new Map();

function add(metric, labels, value) {
  const key = JSON.stringify([metric, labels]);
  const total = totals.get(key) ?? { metric, labels: { ...labels, instance }, value: 0 };
  total.value += value;
  totals.set(key, total);
}

/** Call this after each answer of a model. */
export function record(model, feature, tokens) {
  for (const kind of ["input", "output"]) {
    add("llm.tokens_total", { model, feature, kind }, tokens[kind]);
    add("llm.cost_usd_total", { model, feature }, (tokens[kind] * PRICES[model][kind]) / 1_000_000);
  }
}

export async function send() {
  const time = Date.now();
  const points = [...totals.values()].map((total) => ({ ...total, time }));
  if (!points.length) return;
  const answer = await fetch("{{url}}/v1/write", {
    method: "POST",
    headers: {
      Authorization: `Bearer ${process.env.NOVA_KEY}`,
      "Content-Type": "application/json",
    },
    body: JSON.stringify({ points }),
    signal: AbortSignal.timeout(10_000),
  });
  if (!answer.ok) throw new Error(await answer.text());
}

setInterval(() => send().catch((error) => console.error("usage wasn't sent:", error.message)), 10_000).unref();

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  record("small", "search", { input: 1200, output: 300 });
  record("large", "summary", { input: 8000, output: 900 });
  await send();
}
```

The label `instance` is new with each start of the program, so it makes new series each time. This is fine for a server that starts now and then. If yours starts hundreds of times a day, give each copy a fixed number, such as `worker-1`.

## Questions to ask

`rate` gives dollars per second. Multiply it by the time to get an amount: by 86,400 for a whole day.

**What does each model cost?**

```request query
{"metric": "llm.cost_usd_total", "from": "-24h", "show": "rate", "every": "1h", "by": ["model"]}
```

**Which part of the program uses the most tokens?**

```request query
{"metric": "llm.tokens_total", "from": "-24h", "show": "rate", "every": "1h", "by": ["feature"]}
```

**How many tokens does the large model write?**

```request query
{
  "metric": "llm.tokens_total",
  "where": [
    {"label": "model", "value": "large"},
    {"label": "kind", "value": "output"}
  ],
  "from": "-24h",
  "show": "rate",
  "every": "1h",
  "by": []
}
```

These are good for seeing what changes, and for noticing a mistake on the same day. Small amounts can be missing, such as what was used right before a program ended. The bill of your provider is the one that counts.
