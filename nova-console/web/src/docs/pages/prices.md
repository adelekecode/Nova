A price is the simplest series there is: one number that changes. This guide follows some prices, finds their highs and lows, and shows what Nova can't work out for you.

## Follow a price

This program writes a price every five seconds. To have something that runs anywhere, the prices are made up. Put your own source into `read_prices`:

```python tab="Python" name="prices.py"
import os
import random
import time

import requests

HEADERS = {"Authorization": f"Bearer {os.environ['NOVA_KEY']}"}
prices = {"AAA": 100.0, "BBB": 24.5}


def read_prices():
    for symbol in prices:
        prices[symbol] *= 1 + random.gauss(0, 0.0005)
    return prices


while True:
    now = int(time.time() * 1000)
    points = [
        {"metric": "price", "labels": {"symbol": symbol, "currency": "USD"}, "value": price, "time": now}
        for symbol, price in read_prices().items()
    ]
    try:
        answer = requests.post("{{url}}/v1/write", headers=HEADERS, json={"points": points}, timeout=10)
        if not answer.ok:
            print(answer.text)
    except requests.RequestException as error:
        print(error)
    time.sleep(5)
```
```javascript tab="JavaScript" name="prices.mjs"
const prices = { AAA: 100, BBB: 24.5 };

function readPrices() {
  for (const symbol in prices) prices[symbol] *= 1 + (Math.random() - 0.5) * 0.002;
  return prices;
}

setInterval(async () => {
  const time = Date.now();
  const points = Object.entries(readPrices()).map(([symbol, value]) => (
    { metric: "price", labels: { symbol, currency: "USD" }, value, time }
  ));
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
}, 5000);
```

If your source tells you when a price was made, use that as the `time`, and not the moment at which you got it.

## Questions to ask

**What is the price now?**

```request query
{"metric": "price", "show": "last"}
```

**What were the highest and lowest price of each hour today?** These are two questions, one with `max` and one with `min`:

```request query
{"metric": "price", "from": "-24h", "show": "max", "every": "1h"}
```

**How did one price move during the last hour?** The average of each half minute is calm enough to read:

```request query
{
  "metric": "price",
  "where": [{"label": "symbol", "value": "AAA"}],
  "from": "-1h",
  "show": "avg",
  "every": "30s"
}
```

**How far has it moved since yesterday?** Ask for the first price of the period and for the last one, and compare them in your program:

```request query
{"metric": "price", "from": "-24h", "show": "first"}
```

## Good to know

- **The first and last price of every hour** aren't possible in one question. `first` and `last` answer for the whole range. Ask for each hour by itself, or for all points.
- **When nothing is traded, write nothing.** Nova shows a gap instead of inventing a price.
- **How much was traded** is a metric of its own, such as `trade.volume`. If each point is the amount since the point before, `sum` adds them up for each step.
- **Several trades in the same millisecond** would replace one another. Write the last price and the added amount of each, or use one point per second.
- **Numbers are stored exactly as you send them**, as floating-point numbers with about 15 digits. This is right for prices in a chart. An account should be kept in another database, in whole cents.
- **Don't let Nova be the only place** for prices that you paid for. You [can't make a backup](not-yet#keep-another-copy) in the console.
