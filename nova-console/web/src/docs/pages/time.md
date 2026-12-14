A question looks at a range of time, and can divide it into steps. Both decide what a chart can show you.

## The range

`from` and `to` say where the time starts and ends. Without them, it is the last hour.

```json
{"metric": "temperature", "from": "-7d", "to": "-6d"}
```

A time can be relative, such as `"-7d"`, or fixed, in milliseconds since 1970. Relative times suit a screen that always shows the last hour. Fixed times suit a report about the 14th of December.

## One value for each step

A week with a reading every ten seconds has 60,000 points. No screen can show that many, and nobody can read them. With `every`, Nova divides the range into steps and gives you one value for each:

```request query
{"metric": "temperature", "from": "-24h", "show": "avg", "every": "1h"}
```

Try it. The dots are the readings of one sensor, and the lines are what Nova answers:

@figure steps

A large step shows the course of the day. A small one shows every time the door was opened. The highest value keeps a short peak that the average hides.

## What each function does

| `show` | One value for each step | Good for |
| --- | --- | --- |
| `avg` | The sum of all points, divided by their number | How it usually was |
| `min`, `max` | The lowest or highest point | Peaks, and limits that must not be crossed |
| `sum` | All points added up | Amounts, such as sales in each minute |
| `count` | The number of points | Whether a sensor still reports |
| `rate` | The growth per second | [Counters](counters) |

`sum` adds up **points**, not series. If a device reports its power every ten seconds, the sum of a minute is six readings added together, which isn't a useful number. For power, use `avg`.

## Where steps begin

Steps begin at round times, and not where your range begins: steps of `5m` at 9:00, 9:05, and 9:10, and steps of `1h` at the full hour. So the same step always has the same value, however you look at it. It also means:

- **The first and last step can be incomplete**, because your range starts or ends in the middle of them. The time of the first one can be a little before `from`.
- **Days are those of UTC.** Steps of `1d` begin at midnight UTC, which can be the afternoon where you are.
- **Weeks begin on Thursday**, because the first day of 1970 was one. If you want your own weeks, ask for days and add them up.

## Steps without points

A step in which nothing was measured isn't in the answer. If a sensor was off for an hour, that hour is missing. Nova doesn't write a zero there, because a zero would be a measurement that nobody made.

## Choose a step

For a chart, 100 to 300 steps are enough:

| Range | Step |
| --- | --- |
| An hour | `30s` |
| A day | `10m` |
| A week | `1h` |
| A month | `4h` |

A step should be longer than the time between two points, or many steps will have nothing in them. For `rate`, it should be [several times longer](counters#choose-a-step-that-is-long-enough).
