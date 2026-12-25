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
| `TOP VALUES room` | The values of a label with the most series | `counts` |
| `MEMORY temperature` | How much memory these series use | `facts` |
| `EXPLAIN QUERY temperature -1h now AVG` | What a question costs, in place of its answer | `facts` |
| `INFO` | The state of the database | `facts` |
| `RETENTION` | How long points are kept | `text` |
| `PING` | `PONG`, if the database runs | `text` |

[All commands](commands) has every detail. Over HTTP, commands can only read. To write, use [`/v1/write`](write). On the **Query** page of the console, `WRITE` and `BATCH` work too.

## What needs a Nova of your own

Databases in the console refuse these commands. A [Nova that you run yourself](run) has them:

| Command | What it does there |
| --- | --- |
| `DELETE`, `EXPLAIN DELETE` | [Delete points](deleting), and show before what would go |
| `RETENTION SET`, `RETENTION REMOVE` | Change [how long points are kept](retention) |
| `ROLLUP` | Keep [a value per minute or hour](rollups) for longer than the points |
| `AUDIT` | Show [who deleted something](operate#see-who-deleted-something), or changed a rule |
| `HELLO` | Show [what the server can do](commands#asking-what-a-server-can-do) |
| `TS.ADD`, `TS.CREATERULE`, and others of Redis | Work with a [Redis client](redis) |

Users with rights and limits of their own are for such a server too. In the console, each program has [a key](keys).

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
