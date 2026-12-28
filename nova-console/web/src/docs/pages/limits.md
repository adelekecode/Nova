Limits make sure that one database can't take the room of others. Free is enough to try Nova and for small projects. Pro has more databases, keeps points for a year, and has room for more of everything else: compare both on [Plan and billing](/app/billing). This page shows the limits of your own plan, or those of Free if you aren't signed in.

## What you can have

| | |
| --- | --- |
| Databases | {{limits.databases}} for each account |
| Keys | {{limits.keys}} for each database |
| Series | {{limits.series}} in each database |
| Dashboards | {{limits.dashboards}} for each database, with {{limits.charts}} charts each |
| Saved queries | {{limits.saved_queries}} for each database |
| Alerts | {{limits.alerts}} for each account, in all its databases together |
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
| Answer | It can have {{limits.query_points_returned}} points and {{limits.answer_bytes}} of text |
| Time | It can take {{limits.query_ms}} |
| The assistant | {{limits.assistant_questions}} questions a day for each account |

A question that needs more is refused. It is never answered in part without telling you. To make one smaller, ask for a shorter time, use [a filter](filters), or take [longer steps](time#choose-a-step). [As a table](ask#the-answer-as-a-table), an answer repeats the labels in each row, so it reaches the limit for text sooner.

Our server also has room for only so many large answers at the same time. If there is none, the answer is [`BUSY`](errors) after a few seconds. Read answers as they arrive: a connection that takes less than 64 KB in 30 seconds is closed, and so is one that isn't done after 5 minutes.

What counts as a question to the assistant is explained in [Queries](query-data#what-counts-as-a-question).

## Alerts

[An alert](alerts) watches a metric, and sends a message when it fires and when it is over. Its messages can go to Discord, to Slack, or to a webhook, which is an address of your own that gets them as JSON.

| | |
| --- | --- |
| Checked | About once a minute, while the database runs |
| Series | 1,000 for each alert. Others aren't looked at, so use [a filter](filters) if there are more |
| Channels | 10 for each account, and 5 for each alert |
| History | 30 days, and at most 16 MB for each database on Free, or 128 MB on Pro |
| Test messages | 10 a minute for each account, and one every 5 seconds for each channel |

The address of a webhook starts with `https://` and is on the public internet. One in a private network is refused, also if a public name leads there, and a redirect isn't followed. It has 10 seconds to answer with a status from 200 to 299. If it can't be reached, is busy, or has a problem of its own, the message is sent up to 5 times within about 10 minutes, and the page **Alerts** shows whether it arrived.

When the history is full, its oldest entries make room for new ones, and the page says since when it is complete. Alerts go on as before.
