You can change a question at any time. But points keep the name they were written with, so it pays to think about names for five minutes before you start.

## Name the metric after what is measured

Say what it is, and add the unit. Somebody who sees it in a year should understand it without asking.

| Good | Not so good | Why |
| --- | --- | --- |
| `temperature_celsius` | `temp` | Temperature, temporary, or template? In which unit? |
| `http.requests_total` | `requests` | `_total` shows that it is a [counter](counters) |
| `power_watts` | `power_kitchen` | The kitchen belongs in a label |
| `response_ms` | `response` | Milliseconds or seconds? |

Don't change the unit of a metric later, and don't mix two in one. Nova can't know that some values are in seconds and others in milliseconds, and would average them.

## Use labels for what you want to compare

A label is good if you want to see a line for each of its values, or only one of them. `room`, `host`, `region`, `model`, and `status` are typical.

Anything that belongs to a single point isn't a label, such as a message, or the exact time of something.

## Never use something that is different each time

Every combination of labels is a series of its own, and every series needs memory for as long as it has points. So the number of series is what you have to watch. It is all values multiplied:

@figure series

The ID of a request, the address of a visitor, or a time as a label makes a new series with each point. This fills a database faster than anything else, and the answers are useless, because each line has a single dot.

| As a label | Fine? |
| --- | --- |
| A room, a server, or a country | Yes, there are few |
| The path of a page, such as `/product/4711` | No. Use the route, such as `/product/:id` |
| The status of an answer | Yes. `2xx`, `4xx`, and `5xx` are often enough |
| A customer | Only if there will never be more than a few hundred |
| The ID of a request, order, or session | Never |
| The version of a program | Yes, but each release starts new series |

## Labels that belong together cost nothing

If each room is on exactly one floor, then adding the label `floor` doesn't add any series. Labels only multiply if their values can be combined freely. So give a series every label that you may want to group by later, as long as it follows from the others.

## How long names can be

The path of a file or a whole web address fits into a label. The metric and all labels of a series can have 12,288 bytes together, where each label counts two more. That is about 12,000 letters of English, or 4,000 of Chinese. There can be 256 labels. A longer series is refused with `INVALID_LABELS`, and the message says how long it is.

But every name is kept in memory, and many long ones fill it as quickly as many series do. Shorter names are also easier to read in a chart.

## If you have too many series

These commands show where most of them come from. You can run them on the **Query** page:

```nova
TOP METRICS
TOP LABELS
TOP VALUES host
```

A label with almost as many values as series is usually the mistake. Stop writing it. Its old series disappear once their points have expired.

## If a name was wrong

Nova can't rename a series. Write to the new name from now on, and let the old one expire. If you need the history under the new name, ask for the old points with a program, and write them again with their times.
