Limits make sure that one database can't take the room of others. Free is enough to try Nova and for small projects. Pro has more databases, keeps points for a year, and has room for more of everything else: compare both on [Plan and billing](/app/billing). This page shows the limits of your own plan.

## What you can have

| | |
| --- | --- |
| Databases | {{limits.databases}} for each account |
| Keys | {{limits.keys}} for each database |
| Series | {{limits.series}} in each database |
| Dashboards | {{limits.dashboards}} for each database, with {{limits.charts}} charts each |
| Saved queries | {{limits.saved_queries}} for each database |
| Time | Points are kept for {{limits.retention_ms}}, counted from their own time |

Old points disappear by themselves. Nobody has to clean up.

## Space

| | |
| --- | --- |
| Disk | {{limits.disk_bytes}} for each database |
| Memory | {{limits.memory_bytes}} for each database |

Points that follow each other are alike, so they take little space: [between 3 and 7 bytes each](https://github.com/adelekecode/Nova#storing) in Nova's own measurements. Will yours fit?

@figure space

New points need more space at first, because they are compressed in larger pieces. If the disk is full, new points are refused with `DATABASE_FULL`, and everything that is stored can still be read.

Every series needs memory, even while nothing is written to it. The number of series is usually what fills a database, and not the number of points. [Choose metrics and labels](naming) shows how to keep it small.

## Requests

| | |
| --- | --- |
| Writing | {{limits.writes_per_second}} requests per second for each database |
| Asking | {{limits.reads_per_second}} requests per second for each database |
| Points in a request | {{limits.points_per_request}} |
| Size of a request | {{limits.request_bytes}} |

After a pause, twice as many requests can come at once. Beyond that, the answer is [`TOO_MANY_REQUESTS`](errors), and says how long to wait. Programs that share a database also share this limit, so put more points into each request and send fewer of them.

## Questions

| | |
| --- | --- |
| Series | A question can be about {{limits.query_series}} |
| Reading | It can look at {{limits.query_points_read}} points |
| Answer | It can have {{limits.query_points_returned}} points |
| Time | It can take {{limits.query_ms}} |
| The assistant | {{limits.assistant_questions}} questions a day for each account |

A question that needs more is refused. It is never answered in part without telling you. To make one smaller, ask for a shorter time, use [a filter](filters), or take [longer steps](time#choose-a-step).
