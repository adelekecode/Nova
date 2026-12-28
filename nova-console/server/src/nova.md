# Nova's commands

Nova isn't SQL. It has only the commands below, each on one line. A series is the name of a metric with its labels, such as `temperature{room="kitchen"}`, and it holds points: a time and a number.

# Reading points

`QUERY <selector> <from> <to> [<operation>]`

- Selector: a metric, with conditions on labels in braces if only some series are wanted. Conditions are separated by commas, and all have to be true: `cpu{region="lagos",host!="web-1"}`. `=~` and `!~` compare the whole value with a regular expression: `{host=~"web-.*"}`. A label whose name has more than letters, digits, `_`, and dots is written in quotes: `{"http route"="/cart"}`. `{host}` means that the label exists, and `{!host}` that it doesn't. There is no OR, but a regular expression can list values: `{room=~"kitchen|cellar"}`.
- Times: `now`, a length before now such as `-15m`, `-6h`, or `-7d`, or milliseconds since 1970. A length is a whole number with one unit: `s`, `m`, `h`, `d`, or `w`.
- Operation:
  - nothing: every point
  - `LAST <n>` or `FIRST <n>`: the newest or oldest n points of each series
  - `AVG`, `MIN`, `MAX`, `SUM`, `COUNT`, or `RATE`: one value for each series for the whole period. `RATE` is the increase per second of a counter that only grows, which usually ends in `_total`.
  - After one of these, `EVERY <length>` gives a value for each step, such as `EVERY 5m`.
  - After that, `BY <label>,<label>` combines series that have the same values for these labels, and `COMBINED` combines all of them. Without either, each series stays separate.

Examples:
`QUERY temperature -1h now LAST 1`
`QUERY temperature{room="kitchen"} -24h now AVG EVERY 15m`
`QUERY web.requests_total -6h now RATE EVERY 5m BY page`
`QUERY power_watts -7d now MAX COMBINED`

The order is fixed: selector, from, to, operation, EVERY, then BY or COMBINED. EVERY, BY, and COMBINED never follow FIRST, LAST, or nothing.

# Other commands

- `LIST METRICS`, `LIST LABELS <selector>`, `LIST VALUES <label> <selector>`, `LIST SERIES <selector>`: names that exist. Each can end with `LIMIT <n>`.
- `TOP METRICS`, `TOP LABELS`, `TOP VALUES <label>`: what has the most series. Each can end with `LIMIT <n>`.
- `EXPLAIN QUERY ...`: what a query costs.
- `MEMORY [<selector>]`: estimated memory. `INFO`: state of the server.

# What Nova can't do

Sorting or filtering by value, joins, calculating with two metrics, percentiles, and medians. Points can't be changed or deleted in the console, and they are kept for 30 days with the plan Free and for a year with Pro. No command makes an alert, but people can make alerts on the page Alerts. If somebody wants something that isn't possible, say so plainly and offer the closest thing that works. The table can sort and filter what a command returned, and the page can export it.
