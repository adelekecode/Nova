A filter picks the series that a question is about, by their labels.

## Only one room

```request query
{
  "metric": "temperature",
  "where": [{"label": "room", "value": "kitchen"}],
  "from": "-1h"
}
```

`where` is a list. With several conditions, a series has to fit **all of them**.

## Conditions

Add `is` to compare in another way:

| `is` | Finds | Example |
| --- | --- | --- |
| `=` | This value. The default | `{"label": "room", "value": "kitchen"}` |
| `!=` | Any other value | `{"label": "room", "is": "!=", "value": "cellar"}` |
| `=~` | Values that fit a pattern | `{"label": "host", "is": "=~", "value": "web-.*"}` |
| `!~` | Values that don't fit it | `{"label": "host", "is": "!~", "value": "test-.*"}` |

`!=` and `!~` also find series that don't have the label at all.

In a command, the conditions are in braces after the metric. There are two more, for whether a label exists:

```nova
QUERY temperature{room="kitchen"} -1h now
QUERY cpu.usage{region="lagos",host!="web-01"} -1h now MAX
QUERY cpu.usage{host=~"web-.*"} -1h now AVG EVERY 1m
QUERY cpu.usage{host,!region} -1h now LAST 1
```

The last one finds series that have a `host` and no `region`.

## Names with other characters

The name of a label can be any text. In a command, put it in quotes if it has more than letters, digits, `_`, and dots, or begins with a digit:

```nova
QUERY requests{"http route"="/cart"} -1h now
```

A question in JSON needs nothing special: `{"label": "http route", "value": "/cart"}`.

## Patterns

A pattern is a regular expression, and has to fit the **whole** value: `web` finds only `web`, and `web.*` also finds `web-01`.

| Pattern | Finds |
| --- | --- |
| `kitchen\|cellar` | One of these two. This is how to say *or* |
| `web-.*` | Everything that begins with `web-` |
| `web-0[1-3]` | `web-01`, `web-02`, and `web-03` |
| `(?i)lagos` | `lagos`, `Lagos`, and `LAGOS` |
| `192\.168\..*` | Addresses in this network. A dot alone stands for any character |

In JSON, each backslash is written twice: `"192\\.168\\..*"`. A question can have 16 patterns. They are the [regular expressions of Rust](https://docs.rs/regex/latest/regex/#syntax), which have no lookaheads.

## See what there is

To find out which labels and values a metric has, choose **+ filter** in **Explore**, or [send a command](run-commands):

```nova
LIST LABELS temperature
LIST VALUES room temperature
LIST SERIES temperature{floor="ground"}
```
