Nova has a short language of its own. The console shows the command behind every chart, its [**Query** page](query-data) runs any that you type or describe in your own words, and programs can send one too.

## Send a command

Put it in `command`, alone, and send it to `/v1/query`:

```request query
{"command": "QUERY temperature -24h now AVG EVERY 1h BY room"}
```

It is the same question as this one, and has the same answer:

```json
{"metric": "temperature", "from": "-24h", "show": "avg", "every": "1h", "by": ["room"]}
```

In JSON, a quote inside of text needs a backslash: `"QUERY temperature{room=\"kitchen\"} -1h now"`. If a part of your question comes from other people, such as the name of a room, use [a question in parts](ask). Then their text can't change what is asked.

## What you can send

| Command | What it answers | `kind` |
| --- | --- | --- |
| `QUERY temperature{room="kitchen"} -1h now` | Points, or what you ask about them | `series` |
| `RANGE temperature{room="kitchen"} -1h now` | The points of exactly one series | `series` |
| `LIST METRICS` | The names of all metrics | `names` |
| `LIST LABELS temperature` | The labels of a metric | `names` |
| `LIST VALUES room temperature` | The values of a label | `names` |
| `LIST SERIES temperature` | Every series of a metric | `names` |
| `TOP METRICS` | The metrics with the most series | `counts` |
| `TOP LABELS` | The labels with the most series, and how many values each has | `counts` |
| `MEMORY temperature` | How much memory these series use | `facts` |
| `EXPLAIN QUERY temperature -1h now AVG` | What a question costs, in place of its answer | `facts` |
| `INFO` | The state of the database | `facts` |
| `PING` | `PONG`, if the database runs | `text` |

[All commands](commands) has every detail. Over HTTP, commands can only read. To write, use [`/v1/write`](write). On the **Query** page of the console, `WRITE` and `BATCH` work too. How long points are kept can't be changed in the console yet. `EXPLAIN` in front of any other command than `QUERY`, `AUDIT`, and `HELLO` need [a Nova of your own](run).

## Times

Where a command has a time, you can write `now`, a time before now such as `-15m`, or milliseconds since 1970. The length after `EVERY` needs a unit, as in `5m`, or is a number of milliseconds. The units are `ms`, `s`, `m`, `h`, `d`, and `w`.

This is something that the console adds. A [Nova that you run yourself](run) wants milliseconds, unless you use `nova-cli`.

## Kinds of answers

Every answer has the `command` as it was run, `took_us`, and `kind`. The rest depends on the kind:

```json name="series"
{"series": [{"key": "visitors", "metric": "visitors", "labels": [], "points": [[1797238800000, 12.0]]}]}
```
```json name="names"
{"names": ["temperature", "visitors"], "has_more": false}
```
```json name="counts"
{"columns": ["Name", "Series", "Values"], "rows": [["room", [3, 3]]]}
```
```json name="facts"
{"facts": [["metrics", "2"], ["series", "4"]]}
```
```json name="text"
{"text": "PONG"}
```

If `has_more` is true, the list goes on. Ask for the next part with the last name, as in `LIST METRICS AFTER visitors`.
