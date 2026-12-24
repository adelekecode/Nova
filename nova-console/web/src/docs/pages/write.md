Send points to `/v1/write`. A request can have one point or thousands, and a new name starts a new series.

## One point

```request write
{
  "metric": "temperature",
  "labels": {"room": "kitchen"},
  "value": 21.5
}
```

The answer has the status 200 and the number of points:

```json name="Answer"
{"written":1}
```

**When this answer arrives, the point is stored.** A crash of Nova right after it loses nothing. Only if the whole machine fails, such as when its power goes, the points of about the last second can be lost. A [Nova of your own](run#durability) can wait for the disk before it answers.

## Many points at once

Put them in `points`. This is much faster than a request for each, and counts as one:

```request write
{
  "points": [
    {"metric": "temperature", "labels": {"room": "kitchen"}, "time": "-2m", "value": 21.4},
    {"metric": "temperature", "labels": {"room": "kitchen"}, "time": "-1m", "value": 21.5},
    {"metric": "visitors", "value": 12}
  ]
}
```

A request can have up to {{limits.points_per_request}} points and {{limits.request_bytes}} of text. If one point has a mistake, none of them is stored. If a [limit](limits) is reached in the middle, some can be stored, and it is safe to [send all of them again](#send-again-after-a-problem).

## What a point has

| Field | What it is |
| --- | --- |
| `metric` | **Required.** What is measured, in letters, digits, and `_` `-` `.` `:` |
| `value` | **Required.** A number, not text: `21.5`, not `"21.5"` |
| `labels` | Names with text, such as `{"room": "kitchen"}`. Without any, the metric alone is the name of the series |
| `time` | When it was measured. Without it, the time at which the request arrives |

The name of a label and its value can be any text, but not an empty one. A name with only letters, digits, `_`, and `.` that doesn't start with a digit is the easiest to use, because any other needs quotes in a query. `__name__` is reserved, so no label can be called that.

The metric and all labels of a series can have 12,288 bytes together, where each label counts two more. That is about 12,000 letters of English. A series can have 256 labels.

Any other field is refused, so a spelling mistake such as `"lables"` can't go unnoticed.

## Times

A time is a whole number of **milliseconds since 1970**, or text:

| Time | Meaning |
| --- | --- |
| `1797238800000` | 14 December 2026, 09:00 UTC. In Python, `int(time.time() * 1000)` gives the present time, and in JavaScript `Date.now()` |
| `"now"` | The moment the request arrives, like leaving it out |
| `"-5m"` | Five minutes before that. The units are `ms`, `s`, `m`, `h`, `d`, and `w` |

Points can arrive late and in any order. A time can't be more than {{limits.retention_ms}} ago, because the point would expire at once, and not more than a day ahead. If you see `TIME_TOO_OLD` for a new point, its time is probably in seconds and not in milliseconds.

> [!IMPORTANT]
> All points of a request without a `time` get the same one. If several of them belong to one series, only the last stays. Give each its own time.

## One value for each moment

A series has one value for each millisecond. A second point with the same series and the same time **replaces** the first. This has three consequences:

- **You can correct a value** by writing its time again.
- **You can repeat a request** without storing anything twice, as long as the points have a `time`.
- **You can't store one point for each event**, such as each page view. Two in the same millisecond would become one. Count them in your program, and write the number. [Counters and rates](counters) shows how.

## Send again after a problem

If no answer arrives, nobody knows whether the points were stored. Send them again. With a `time`, they replace themselves.

Wait a little before each attempt, and a little longer each time. [Errors](errors#try-again-or-not) says which answers are worth another attempt, and the guide for [a sensor or a script](sensor) has a program that does all of this.
