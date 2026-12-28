# Decide how to store your measurements

Names and labels are hard to change once there is data, so think about them for a few minutes. To try the examples,
start a server with a new directory:

```bash
nova-server --data-dir ./practice
```

## What is a series?

A metric with certain labels, such as `room_temperature_celsius{room="kitchen"}`. A series has at most one value for
each millisecond. Every other combination of labels is another series.

## The metric says what is measured, and labels say where

```text
$ nova-cli BATCH 'room_temperature_celsius{room="kitchen",floor="1"}' 1700000000000 21.5 'room_temperature_celsius{room="hall",floor="0"}' 1700000000000 18.5
OK
$ nova-cli QUERY room_temperature_celsius 0 now AVG BY floor
room_temperature_celsius{floor="0"}
timestamp  value
0          18.5

room_temperature_celsius{floor="1"}
timestamp  value
0          21.5

(2 series, 2 points)
```

One value for a whole range has the time at which the range starts, here 0. Labels come back in the order of the
alphabet, however they were written.

- **Values that can be added or averaged belong in one metric.** `kitchen_temperature` and `hall_temperature` would need
  two queries. But temperature and humidity are two metrics: an average of both means nothing.
- **Write the unit into the name**, and use the same one everywhere: `_celsius`, `_seconds`, `_bytes`. Nova doesn't know
  units.
- **For things that are counted**, write the total so far, such as `requests_total`, and not the number since the last
  time. `RATE` calculates how fast it grows, also if the program started again from 0 in between.

## Don't put into a label what is always new

**Each different value makes a new series, and series take memory:** about 600 bytes with three short labels, also when
nobody writes them anymore, until their points have expired. Numbers of requests, times, and addresses of visitors don't
belong in labels. By default, a metric can have 100,000 series, and a write that would create more is refused with
`METRIC_SERIES_LIMIT`.

Multiply how many values each label can have: 200 machines × 8 processors × 4 states are 6,400 series. This shows
which labels have the most:

```text
$ nova-cli TOP LABELS
name   series  values
floor       2       2
room        2       2
(2 names)
```

`TOP METRICS` does the same for metrics, and [plan memory](capacity.md#memory) says how much they need.

## One program for each series

A write for a time that has a value already replaces it. That makes it harmless to send the same points again after an
error. But if two programs write to one series, the later one wins. Give each its own label, such as `sensor="a"`.

## Times

Times are in **milliseconds** since 1970. `nova-cli` and [HTTP](../HTTP.md) also know `now` and `-1h`, but programs
that use a Redis client have to send numbers. A program that sends seconds gets no error, and its points are in January
1970. With a [limited time](expiry.md), they are gone at once. So look at your first point:

```text
$ nova-cli QUERY room_temperature_celsius 0 now LAST 1
room_temperature_celsius{floor="0",room="hall"}
timestamp      value
1700000000000  18.5

room_temperature_celsius{floor="1",room="kitchen"}
timestamp      value
1700000000000  21.5

(2 series, 2 points)
```

Points can come late and in any order. But one that is older than the limit isn't kept, although the answer is `OK`. If
your devices are sometimes offline for a week, keep points for longer than that.

## How long, and how exact

Decide it at the start: raw points for days or weeks, and averages for years. A [rollup](../COMMANDS.md#rollups)
calculates the averages, and keeps them after the points have expired. Measure as often as you will look, and no more:
every 10 seconds in place of every second takes a tenth of the disk.

## What Nova doesn't store

Only numbers. For text, such as messages of a log, use another program, and for facts about a device, such as its
owner, your own database with the same name for the device. For *on* and *off*, write 1 and 0.
