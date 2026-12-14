Send a question to `/v1/query`. It says which metric, from when to when, and what you want to know.

## A question

This asks for the average of each room during the last hour, in steps of five minutes:

```request query
{
  "metric": "temperature",
  "from": "-1h",
  "show": "avg",
  "every": "5m",
  "by": ["room"]
}
```

Only `metric` is required. With nothing else, you get every point of the last hour.

## The parts of a question

| Field | Without it | What it is |
| --- | --- | --- |
| `metric` | | **Required.** The name of one metric |
| `from` | `"-1h"` | Where the time starts. Milliseconds since 1970, `"now"`, or a time before now such as `"-7d"` |
| `to` | `"now"` | Where it ends. Both ends are included |
| `show` | `"points"` | What you want to know, see below |
| `every` | the whole time | One value for each step, such as `"30s"` or `"1h"`. Or `"auto"`, for a length that fits the period. [Ranges and steps](time) |
| `by` | each series | Labels to combine series by, such as `["room"]`. An empty list `[]` combines all. [Combine series](combine) |
| `where` | all series | Conditions on labels. [Filters](filters) |
| `count` | `1` | With `first` and `last`, how many points of each series |
| `format` | `"series"` | How the answer looks. `"table"` is [a list of rows](#the-answer-as-a-table) |

The units of time are `ms`, `s`, `m`, `h`, `d`, and `w`.

## What to show

| `show` | Answer |
| --- | --- |
| `points` | Every point |
| `first`, `last` | The oldest or newest points of each series |
| `avg` | The average |
| `min`, `max` | The lowest or highest value |
| `sum` | All values added up |
| `count` | How many points there are |
| `rate` | How much a counter grew per second. [Counters and rates](counters) |

`every` and `by` belong to the last five rows of this table. With `points`, `first`, and `last`, the answer is an error.

## The answer

```json name="Answer"
{
  "command": "QUERY temperature 1797238500000 1797242100000 AVG EVERY 300000 BY room",
  "took_us": 412,
  "kind": "series",
  "series": [
    {
      "key": "temperature{room=\"cellar\"}",
      "metric": "temperature",
      "labels": [["room", "cellar"]],
      "points": [[1797238500000, 12.6], [1797238800000, 12.4]]
    },
    {
      "key": "temperature{room=\"kitchen\"}",
      "metric": "temperature",
      "labels": [["room", "kitchen"]],
      "points": [[1797238500000, 21.0], [1797238800000, 21.5]]
    }
  ]
}
```

| Field | What it is |
| --- | --- |
| `series` | One entry for each series or group that has an answer, sorted by name |
| `key` | Its whole name as text |
| `labels` | Pairs of a name and a value |
| `points` | Pairs of a time in milliseconds and a value, the oldest first |
| `command` | The question as [Nova's own command](run-commands), with all times as numbers |
| `took_us` | How long Nova needed, in microseconds |
| `kind` | Always `series` for a question. [Commands](run-commands) have other kinds |

- **No data isn't an error.** `series` is then an empty list, also for a metric that doesn't exist.
- **Steps without points are missing.** Nova doesn't fill them with zeros, because nobody measured a zero.
- A value is `null` in the rare case that it isn't a finite number, such as a sum that is too large.

## The answer as a table

Some programs, such as [Grafana](grafana) and spreadsheets, want a plain list. With `"format": "table"`, the answer is one, and it has a row for each point:

```json name="Answer"
[
  {"time": 1797238500000, "series": "cellar", "value": 12.6, "room": "cellar"},
  {"time": 1797238500000, "series": "kitchen", "value": 21.0, "room": "kitchen"}
]
```

`series` is a short name: the values of the labels, or the whole name if two series would have the same one. The labels are there as well, each in a field of its own. The oldest points come first. This also works with [commands](run-commands).

## Use the answer in a program

This prints the newest temperature of each room:

```python tab="Python"
import requests

answer = requests.post(
    "{{url}}/v1/query",
    headers={"Authorization": "Bearer {{key}}"},
    json={"metric": "temperature", "from": "-1h", "show": "last"},
)
answer.raise_for_status()
for series in answer.json()["series"]:
    labels = dict(series["labels"])
    time, value = series["points"][0]
    print(labels.get("room"), value)
```
```javascript tab="JavaScript"
const answer = await fetch("{{url}}/v1/query", {
  method: "POST",
  headers: {
    Authorization: "Bearer {{key}}",
    "Content-Type": "application/json",
  },
  body: JSON.stringify({ metric: "temperature", from: "-1h", show: "last" }),
});
if (!answer.ok) throw new Error((await answer.json()).error.message);
for (const series of (await answer.json()).series) {
  const labels = Object.fromEntries(series.labels);
  const [time, value] = series.points[0];
  console.log(labels.room, value);
}
```
```bash tab="curl"
# jq reads JSON in a terminal: https://jqlang.org
curl -s {{url}}/v1/query \
  -H "Authorization: Bearer {{key}}" \
  -H "Content-Type: application/json" \
  -d '{"metric": "temperature", "from": "-1h", "show": "last"}' \
  | jq -r '.series[] | "\(.key) \(.points[0][1])"'
```

## More questions

**The highest value of each day in the last week:**

```request query
{"metric": "temperature", "from": "-7d", "show": "max", "every": "1d"}
```

**The last ten points of one room:**

```request query
{
  "metric": "temperature",
  "where": [{"label": "room", "value": "kitchen"}],
  "show": "last",
  "count": 10
}
```

**How many points arrived in the last day, from all rooms together:**

```request query
{"metric": "temperature", "from": "-24h", "show": "count", "by": []}
```
