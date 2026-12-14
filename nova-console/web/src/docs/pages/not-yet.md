Nova is young. Much of it works well and is tested hard, and some things that you may expect don't exist yet. This page lists them, so that you find out now and not later.

## Keep another copy

**Nova has no backups.** When Nova says that a point is stored, it is on disk, and it survives a crash of the server. But if that disk is lost, your data is too. If you delete a database, nobody can bring it back.

So use Nova for numbers that you could do without, or that you have somewhere else as well. The formats of its files will still change before the first release.

## Not in the console yet

| Missing | What it means for you |
| --- | --- |
| Backups | To keep a copy of every point, ask for them with your own program and store them. **Export** on the [Data page](query-data#export) saves the rows that are loaded, which is enough for a small metric. |
| Deleting single points | You can replace a wrong value by [writing the same time again](write#one-value-for-each-moment). Everything else expires by itself, or goes with the whole database. |
| Choosing how long points are kept | Every database keeps them for {{limits.retention_ms}}. |
| Alerts | Nova doesn't send you a message. The [overview](charts#when-is-a-series-silent) shows which series stopped, but only while you look. |
| Teams | A database belongs to one account. Others can only use it through a [key](keys), and nobody else sees your [dashboards](dashboards). |
| Requests from web pages | Only programs on a server or computer can use the API. [Why that is](keys#keep-a-key-out-of-web-pages) |

## Not in Nova itself yet

This matters if you [run Nova yourself](run):

| Missing | What to do until then |
| --- | --- |
| Encrypted connections | Keep Nova on a network that you trust, or use a tunnel such as SSH or WireGuard. |
| Users with different rights | There is [one password](passwords). Whoever has it can read and change everything. |
| Requests over HTTP | This exists only in the console. Programs use [Nova's own commands](commands) or a [Redis client](redis). |
| Online backups | Stop the server and copy its data directory. |
| More than one server | There is no replication, and no switch to a second server if one fails. |
| Summaries made by itself | A program can write averages of each hour to a series of their own. |
| Queries from Prometheus | Planned. Until then, the console works with [Grafana in another way](grafana). |

Nova has no release yet, so you build it from its source. [The security policy](https://github.com/adelekecode/Nova/blob/main/SECURITY.md) lists what Nova doesn't protect against, and how to report a problem. [The roadmap](https://github.com/adelekecode/Nova/blob/main/ROADMAP.md) has everything that is planned.
