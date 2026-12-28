Nova is young. Much of it works well and is tested hard, and some things that you may expect don't exist yet. This page lists them, so that you find out now and not later.

## Keep another copy

**Don't let the console be the only place for numbers that you can't lose.** When Nova says that a point is stored, it survives a crash or a restart of the database. If the whole machine fails at once, the points of about the last second can be lost.

In case the server loses its disk, a console can back up every database once a night, encrypted, if whoever runs it has set that up. A database whose files are gone then comes back from its last backup by itself, and the console tells you the time of that backup. Points that were written after it are missing. Without a backup, the database starts empty.

These backups are for accidents of the server, and not for a mistake of your own: you can't make, download, or restore one. If you delete a database, nobody can bring it back, and its backups are deleted after about 8 days.

So use Nova for numbers that you could do without, or that you have somewhere else as well. The formats of its files will still change before the first release.

## Not in the console yet

| Missing | What it means for you |
| --- | --- |
| Backups of your own | To keep a copy of every point, ask for them with your own program and store them. **Export** on the [Data page](query-data#export) saves the rows that are loaded, which is enough for a small metric. |
| Deleting single points | You can replace a wrong value by [writing the same time again](write#one-value-for-each-moment). Everything else expires by itself, or goes with the whole database. [A Nova of your own](deleting) can delete points. |
| Choosing how long points are kept | Every database keeps them for {{limits.retention_ms}}. [A Nova of your own](retention) has limits for everything, or for some series. |
| Rollups | A value per hour that stays when the points expire is only possible in [a Nova of your own](rollups). |
| Redis clients | The console can only be reached over HTTP. [A Redis client](redis) needs a Nova of your own. |
| Teams | A database belongs to one account. Others can only use it through a [key](keys), and nobody else sees your [dashboards](dashboards). |
| Requests from web pages | Only programs on a server or computer can use the API. [Why that is](keys#keep-a-key-out-of-web-pages) |

## Not in Nova itself yet

This matters if you [run Nova yourself](run):

| Missing | What to do until then |
| --- | --- |
| Data divided among several servers | Every server holds all of its data. A [replica](https://github.com/adelekecode/Nova/blob/main/docs/COMMANDS.md#replication) can hold a second copy and answer queries. Replicas are new and off by default, and so is letting one take over by itself, so don't rely on them alone. |
| Restoring to a chosen moment | You can restore a [backup](https://github.com/adelekecode/Nova/blob/main/docs/OPERATIONS.md#backups) as it was when you made it. |
| Moving old data to cheaper storage | Set how long points are kept, and keep summaries for longer with [rollups](rollups). |

Nova has no release yet, so you build it from its source. [The security policy](https://github.com/adelekecode/Nova/blob/main/SECURITY.md) lists what Nova doesn't protect against, and how to report a problem. [The roadmap](https://github.com/adelekecode/Nova/blob/main/ROADMAP.md) has everything that is planned.
