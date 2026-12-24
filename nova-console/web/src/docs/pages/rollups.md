Points from last week are worth every detail. For last year, one value per hour is often enough. A rollup keeps such values, so that you can let the points expire and still see the past.

> [!NOTE]
> This is about a Nova that you [run yourself](run). Databases in the console can't have rollups yet.

## Keep less of what is old

This keeps every point for a week, a value per minute for a year, and a value per hour forever:

```nova
ROLLUP SET temperature EVERY 1m KEEP 1y
ROLLUP SET temperature EVERY 1h
RETENTION SET temperature 7d
```

Send the commands in this order. A new rollup also covers the points that you have already, and a point only expires once every rollup has it.

## Read it by its name

The rollups above are called `temperature:1m` and `temperature:1h`: the metric and the length of a period. Use that name in place of the metric. With `nova-cli`, which knows times such as `-30d`, this is the average of each room for every six hours of the last month:

```nova
QUERY temperature:1h -30d now AVG EVERY 6h BY room
```

The answer is what the same question about the points would return, if they were all still there. Only the ends of the time can differ, because an hour counts as a whole if it begins in it. The newest hour isn't in the rollup yet, so Nova calculates it from the points, and nothing is missing at the end of your chart.

| | |
| --- | --- |
| You can ask for | `AVG`, `MIN`, `MAX`, `SUM`, and `COUNT`, with `BY` and conditions on labels |
| `EVERY` | A multiple of the rollup's period: `1h`, `6h`, or `1d` for `temperature:1h`, but not `90m`. Otherwise, the error is `INVALID_BUCKET` |
| Without `EVERY` | One value for the whole time |
| You can't ask for | Points, `FIRST`, `LAST`, and `RATE`. A rollup doesn't have them, so the error is `NOT_IN_ROLLUP` |

If you keep only some values, as with `OF MAX`, only these can be asked for. `AVG` needs both `SUM` and `COUNT`.

## When it is worth it

A rollup with all four values makes four new series for each one that it reads, and every series needs memory. So it saves space if a period has at least about 30 points: a sensor that reports every second is a good reason for `EVERY 1m`, and one that reports every minute isn't.

## Every detail

@include docs/COMMANDS.md#rollups inner
