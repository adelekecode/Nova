In a few minutes, you have a database, a program that writes to it, and a chart that moves. You need an account at GitHub to sign in, and nothing else.

## Create a database

[Sign in](/signin), choose **New database**, and give it a name. You can start **with sample data**, a simulated café with rooms, devices, and visitors. New readings arrive every two seconds, so there is something to look at right away.

Then the console shows a **key**. Programs need it to use this database. Copy it to a safe place, because it is shown only once. If you lose it, [make a new one](keys#if-a-key-is-lost).

## Look around

The **Overview** shows all metrics at once, and whether everything still reports. To ask about one of them, open **Explore**. The question above the chart is a sentence, and you can change every underlined word of it: the metric, the period, or what to show. Try *temperature* for each *room*.

Below the chart is the command that Nova was asked. You can ignore it, or copy it into a program later.

## Send a number of your own

This sends one temperature. Put your key in the place of `{{key}}`:

```request write
{
  "metric": "temperature",
  "labels": {"room": "desk"},
  "value": 21.5
}
```

The answer says how many points were stored:

```json name="Answer"
{"written":1}
```

The example for Python needs the package `requests`, which `pip install requests` installs. The one for JavaScript needs Node.js 18 or newer. Save it in a file whose name ends with `.mjs`, such as `write.mjs`. On Windows, use one of these two, because the usual terminal there reads the quotes of `curl` in another way.

In **Explore**, choose `temperature` again. Your desk is now one of the rooms, with a single dot.

If you have numbers in a spreadsheet already, you can also [import the file](import).

## Make it a line

A line needs more points. This program sends one every two seconds, until you stop it with Ctrl-C:

```bash tab="curl"
while true; do
  curl -s {{url}}/v1/write \
    -H "Authorization: Bearer {{key}}" \
    -H "Content-Type: application/json" \
    -d '{"metric": "temperature", "labels": {"room": "desk"}, "value": '$((RANDOM % 5 + 20))'}'
  sleep 2
done
```
```python tab="Python"
import random
import time

import requests

while True:
    answer = requests.post(
        "{{url}}/v1/write",
        headers={"Authorization": "Bearer {{key}}"},
        json={
            "metric": "temperature",
            "labels": {"room": "desk"},
            "value": 20 + random.random() * 5,
        },
    )
    print(answer.json())
    time.sleep(2)
```
```javascript tab="JavaScript"
while (true) {
  const answer = await fetch("{{url}}/v1/write", {
    method: "POST",
    headers: {
      Authorization: "Bearer {{key}}",
      "Content-Type": "application/json",
    },
    body: JSON.stringify({
      metric: "temperature",
      labels: { room: "desk" },
      value: 20 + Math.random() * 5,
    }),
  });
  console.log(await answer.json());
  await new Promise((resolve) => setTimeout(resolve, 2000));
}
```

Watch it in **Explore**, with the last 5 minutes as the period.

## Ask from a program

What you see in a chart, a program can ask for too. This is the average of each room in steps of a minute:

```request query
{
  "metric": "temperature",
  "from": "-10m",
  "show": "avg",
  "every": "1m",
  "by": ["room"]
}
```

[Ask questions](ask) explains each part, and what the answer looks like.

## Where to go from here

- **To measure something real**, start with the guide for [a sensor or a script](sensor), [servers](servers), [AI tokens](ai-tokens), or [prices](prices).
- **To find your way around the charts**, see [Read your charts](charts).
- **Before you choose names**, read [Choose metrics and labels](naming). It is the one decision that is hard to change later.
- **To get more out of your numbers**, see [Ranges and steps](time).
