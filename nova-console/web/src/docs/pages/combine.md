A metric often has many series: a temperature for each room, or a load for each server. `by` decides which of them become one line.

## Three ways to look

Here are four rooms on two floors. Choose how to combine them:

@figure combine

| | In a question | In a command |
| --- | --- | --- |
| Each series by itself | Leave out `by` | Nothing |
| One line for each floor | `"by": ["floor"]` | `BY floor` |
| One line for everything | `"by": []` | `COMBINED` |

You can name several labels. `"by": ["floor", "room"]` gives a line for each pair that exists.

```request query
{
  "metric": "temperature",
  "from": "-6h",
  "show": "avg",
  "every": "5m",
  "by": ["floor"]
}
```

## What is in the answer

Each group has only the labels that you named. The rest is gone, because it isn't the same for all series in the group:

```json
{"key": "temperature{floor=\"ground\"}", "labels": [["floor", "ground"]], "points": [[1797238800000, 20.4]]}
```

Series that don't have the label form a group of their own, without any labels.

## All points count the same

An average over a group adds up all of its **points** and divides by their number. If one sensor reports every second and another every minute, the first has sixty times the influence. Let all of them report equally often if you want to combine them.

For the same reason, `sum` over a group isn't the total of several devices. To find the power of a whole house, ask for the average of each device, and add up the answers in your program:

```python tab="Python"
import requests

answer = requests.post(
    "{{url}}/v1/query",
    headers={"Authorization": "Bearer {{key}}"},
    json={"metric": "power_watts", "from": "-5m", "show": "avg", "by": ["device"]},
)
devices = answer.json()["series"]
print(sum(device["points"][0][1] for device in devices), "watts")
```
```javascript tab="JavaScript"
const answer = await fetch("{{url}}/v1/query", {
  method: "POST",
  headers: {
    Authorization: "Bearer {{key}}",
    "Content-Type": "application/json",
  },
  body: JSON.stringify({ metric: "power_watts", from: "-5m", show: "avg", by: ["device"] }),
});
const { series: devices } = await answer.json();
console.log(devices.reduce((sum, device) => sum + device.points[0][1], 0), "watts");
```

`rate` is different. The rate of a group **is** the sum of the rates of its series, so the requests of all servers together are one question:

```request query
{"metric": "http.requests_total", "from": "-1h", "show": "rate", "every": "1m", "by": []}
```
