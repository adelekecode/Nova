# Nova for users of Redis

Nova speaks the protocol of Redis (RESP, versions 2 and 3) and knows the most common of its time-series commands.
Your Redis client, its helpers for time series, and `redis-cli` work with it. **Nova isn't a Redis server,
though:** it only stores time series, and has no `SET`, `GET`, or other data types.

- [Connect](#connect)
- [Commands](#commands)
- [What is different](#what-is-different)
- [Moving from Redis](#moving-from-redis)

## Connect

Use your client as always, with port 7422:

```text
$ redis-cli -p 7422
127.0.0.1:7422> TS.ADD cpu 1700000000000 42.5
(integer) 1700000000000
127.0.0.1:7422> TS.RANGE cpu - +
1) 1) (integer) 1700000000000
   2) 42.5
```

There are guides for [Python](../clients/python/README.md), [TypeScript](../clients/typescript/README.md),
[Go](../clients/go/README.md), and [Java](../clients/java/README.md), whose clients [are tested](../clients/README.md).
Other clients should work too if they support version 2 or 3 of the protocol. Please report one that doesn't.

If the server [has a password](OPERATIONS.md#passwords), set it in your client as you would for Redis. The user is
`default`, or left out, unless the server has [others](OPERATIONS.md#users). Connections to `tls_listen` are
[encrypted](OPERATIONS.md#encryption), for which the usual clients have a setting. On other addresses, they aren't.

## Commands

| Command | Options that are supported |
| --- | --- |
| `TS.CREATE key` | `RETENTION`, `LABELS`, `DUPLICATE_POLICY LAST`, `ENCODING`, `CHUNK_SIZE` |
| `TS.ADD key timestamp value` | The same, and `ON_DUPLICATE LAST`. The timestamp can be `*` |
| `TS.MADD key timestamp value ...` | |
| `TS.GET key` | `LATEST` |
| `TS.MGET FILTER condition ...` | `LATEST`, `WITHLABELS`, `SELECTED_LABELS` |
| `TS.RANGE key from to` | `LATEST`, `COUNT`, `FILTER_BY_VALUE`, `AGGREGATION`, `BUCKETTIMESTAMP`, `ALIGN 0` |
| `TS.MRANGE from to FILTER condition ...` | The same, and `WITHLABELS`, `SELECTED_LABELS` |
| `TS.CREATERULE source destination AGGREGATION aggregator width` | `avg`, `sum`, `min`, `max`, `count`, and an `alignTimestamp` of 0 |
| `TS.DELETERULE source destination` | |
| `TS.INFO key` | Without `DEBUG` |
| `PING`, `ECHO`, `HELLO`, `QUIT`, `RESET` | `AUTH` and `SETNAME` of `HELLO` |
| `AUTH` | With or without the name of a user. Without one, it is `default` |
| `SELECT 0` | |
| `CLIENT` | `ID`, `GETNAME`, `SETNAME`, `SETINFO` |
| `INFO` | Any section, which makes no difference |
| `COMMAND` | Answers with an empty list |

`AGGREGATION` takes `avg`, `sum`, `min`, `max`, or `count`, and the width of a bucket in milliseconds. `FILTER` takes
all conditions of Redis: `label=value`, `label!=value`, `label=(a,b)`, `label!=(a,b)`, `label=`, and `label!=`.

[Nova's own commands](COMMANDS.md) work in the same connection, with their words as arguments, such as
`client.execute_command("QUERY", "cpu", start, end, "AVG", "BY", "host")` in Python. They answer with `OK`
or with a text. With them you can combine series, set a retention for many series, and much more.

Each argument of these commands is one word, or a part of one if you split what is between braces or quotes, and an
argument with more words is refused with `INVALID_ARGUMENT`, so text from your users can't add words to a command.

## What is different

Nova refuses what it doesn't support with an error. **It never ignores an option that would change the answer.**

| | Redis | Nova |
| --- | --- | --- |
| **Keys** | Any bytes | The name of a series: a metric of letters, digits, `_`, `-`, `.`, and `:`, which can have labels with any text, as in `cpu{host="a"}`. Together at most 12,288 bytes, and 256 labels ([limits](COMMANDS.md#formats-and-limits)) |
| **Order of labels in a key** | | Makes no difference. Answers show them sorted by name |
| **Labels** | From `LABELS` | Those from `LABELS`, and those in the key. `FILTER` finds both, and `WITHLABELS` shows both. A name can only be used once for a series, values can't be empty, and the name `__name__` is [reserved](COMMANDS.md#commands) |
| **Another value for the same time** | Refused, unless `DUPLICATE_POLICY` says otherwise | Always replaces the value, as with `LAST`. Any other policy is refused |
| **`RETENTION`** | Counts back from the newest point of the series | Counts back from the present time. Older points are hidden at once and deleted later. 0 means forever |
| **Default retention** | Forever, with the usual settings | The [setting or rule](COMMANDS.md#retention) that applies to the series. `RETENTION` of the series comes before both |
| **Points that are too old** | Refused | Accepted, and hidden |
| **`TS.MADD` to a key that doesn't exist** | An error in the place of that point | Creates the series, as `TS.ADD` does |
| **`TS.MADD` with an error in some points** | | The answer has an error in their place. The others are stored |
| **Negative timestamps** | Refused | Allowed, for times before 1970 |
| **`ENCODING`, `CHUNK_SIZE`** | Change how points are stored | Accepted, but change nothing. Nova always compresses |
| **`TS.INFO`** | Also says how the series is stored | `totalSamples`, `firstTimestamp`, `lastTimestamp`, `retentionTime`, `duplicatePolicy` (always `last`), `labels`, `sourceKey`, and `rules`. The fields about chunks and memory are left out, since Nova stores points in other ways, and [`MEMORY`](COMMANDS.md#what-uses-memory) shows what a metric uses. `totalSamples` counts the points, so it takes as long as reading them can |
| **Labels in Nova's own commands** | | `LIST`, `TOP`, and `MEMORY` know those from `LABELS` too. `QUERY`, `RETENTION SET`, and `DELETE MATCHING` only know the labels in the key. So [check with `QUERY`](COMMANDS.md#deleting-points) what `DELETE MATCHING` would delete, not with `LIST` |
| **`MEMORY`** | `MEMORY STATS`, `DOCTOR`, `USAGE`, ... | Nova's own [command](COMMANDS.md#what-uses-memory). What follows it is the name of a metric, so `MEMORY STATS` isn't an error |
| **Aggregation** | Many functions | `avg`, `sum`, `min`, `max`, `count` |
| **`COUNT` with `AGGREGATION`** | Returns the first buckets | The same, but all buckets in the range count towards the [limits on queries](COMMANDS.md#formats-and-limits) |
| **`FILTER_BY_VALUE` with `AGGREGATION`** | Filters before it aggregates | Refused |
| **Points that can't be read** | | Left out. With `AGGREGATION`, so is each bucket that lacks some of them, since its sum or maximum could be wrong. If the newest points of a series can't be read, `TS.GET` and `TS.MGET` answer the newest one that can, without saying so. With [`incomplete_answers = "refuse"`](OPERATIONS.md#configuration-file), all of these answer the error `INCOMPLETE` instead. [`QUERY`](COMMANDS.md#queries), also with `LAST`, says which points are missing |
| **`ALIGN`** | Any time | Only 0, the default. Buckets start at multiples of their width |
| **`EMPTY`, `FILTER_BY_TS`, `GROUPBY`, `IGNORE`** | Supported | Refused. [`QUERY ... BY`](COMMANDS.md#queries) can replace `GROUPBY` |
| **Compaction rules** | A value is calculated as points arrive, and a bucket ends when a point of a later one arrives | A [rollup](COMMANDS.md#rollups) from one series into another. As in Redis, each period has its value once the source has a later point, and with `LATEST` the period so far has one too; points that arrive late change it. That holds for the `TS.` commands: Nova's own [`RANGE` and `QUERY`](COMMANDS.md#rollups), and PromQL, show a value once the rollup has stored it, usually within a minute after the end of its period. The first value is that of the first period after the newest point that the source has when the rule is made, or of any period if it has none. A point that is written later into a period from before the rule doesn't give it a value, where Redis calculates that period from all its points, also the earlier ones. Both series have to exist, the destination must be part of no other rule, and it may only have points that are older than the first value: otherwise the rule is refused with the first timestamp in the way, where Redis mixes them with the values. From then on only Nova writes the destination, so `TS.ADD` and `DELETE` of it are refused with `ROLLUP_OUTPUT` instead of making it disagree with its source. Redis deletes the rule when the destination is deleted. Its values are kept as long as its retention when the rule was made. `ROLLUP` lists the rule under the name of the destination, and `ROLLUP REMOVE` of that name is the same as `TS.DELETERULE`, which keeps the values. Deleting points of the source deletes the values of the periods that lie entirely in the range and calculates the others again, as in Redis. If points of such a period have expired, `DELETE` is refused with `ROLLUP_FROZEN` and a range that works, where Redis answers `TS.DEL` with `When a series has compactions, deleting samples or compaction buckets beyond the series retention period is not possible`. A rule is one of at most 100 rollups |
| **NaN in a rule** | Left out, also by `count` | Counted as for [queries](rfcs/0002-query-semantics.md#functions) |
| **Other `TS.` commands** | `TS.REVRANGE`, `TS.DEL`, `TS.ALTER`, `TS.INCRBY`, `TS.QUERYINDEX`, ... | Unknown commands. [`DELETE`](COMMANDS.md#deleting-points) can replace `TS.DEL`. |
| **Creating a deleted series again** | At once | After `DELETE ... ALL`, the series counts as existing until its points are removed from disk, for up to a day. Until then, `TS.CREATE` is refused, and `TS.ADD` ignores `LABELS` and `RETENTION`, as for any key that exists |
| **Transactions** | `MULTI` and `EXEC` | Refused. Use a pipeline without a transaction, such as `pipeline(transaction=False)` in Python |
| **Databases** | 16 | Only database 0 |
| **Users** | Many, with rights for commands and keys. `ACL` changes them | Many, in a [file](OPERATIONS.md#users). Their rights are to read, to write, to administer, and to replicate. Those to read and to write can be limited to some metrics. There is no `ACL` |
| **Wrong passwords** | Answered at once | Answered after a second. The third ends the connection |
| **Errors** | `ERR` or another code, and a text | The same. Nova's own commands also have [more codes](COMMANDS.md#formats-and-limits), such as `INVALID_NUMBER` |
| **Too many connections** | `-ERR max number of clients reached`, and the connection is closed | The same words |
| **Replicas** | `INFO replication`, `ROLE`, `WAIT`, `REPLICAOF` | `INFO` has a section `# Replication` with `role` (`master` or `slave`), and on a replica `master_host`, `master_port`, `master_link_status`, and `master_last_io_seconds_ago`, so a client can find the primary from a replica. It can't find the replicas from the primary: Nova's `INFO` has no lines `slaveN`, since a primary doesn't know at which address its replicas take clients. A server that another one replaced shows `role:slave` without `master_host`, since it doesn't say which server took over, so a client like Lettuce can't start from it until `REPLICA OF` makes it follow the new primary. A witness has no such section, and `HELLO` shows the role as `master` or `replica`, or none on a witness. `ROLE`, `WAIT`, and `REPLICAOF` aren't supported: Nova's own [`REPLICA`](COMMANDS.md#replication) shows and changes the role, and [what a client sees on a replica](COMMANDS.md#what-a-client-sees-on-a-replica) says how to read a write of your own. A replica refuses writes with `READONLY` |
| **When a write is confirmed** | Before it is on the disk, with the usual settings | The same by default. When it is on the disk with `durability = "group"` |
| **Size of a request** | 512 MB for each argument | 256 KiB for all arguments, set with [`max_request_bytes`](OPERATIONS.md#configuration-file). A pipeline can be larger, because this counts for each command |

### What Nova can do

The answer to `HELLO` has two entries more than that of Redis. `nova_protocol` is the version of Nova's own commands,
which is 1, and `nova_features` is a [list of what the server can do](COMMANDS.md#asking-what-a-server-can-do), such as
`backup,batch,delete`. Clients that don't know them ignore them. The number after `HELLO` is the version of Redis's
protocol, 2 or 3, as always.

### Pipelines and transactions

A pipeline sends many commands without waiting for each answer, and is **the fastest way to write**. Nova carries out
its commands in order, but not as a whole: others can read and write in between, and an error in one of them doesn't
stop the rest.

Most libraries only read the answers after they have sent the whole pipeline. Nova keeps up to 16 MiB of answers for
them. **Keep the answers to one pipeline below that**, or the client and Nova wait for each other until Nova closes the
connection after 60 seconds. Answers to writes are so short that this takes more than a million of them.

Some clients add `MULTI` and `EXEC` to every pipeline unless you tell them not to. Nova refuses both, so that you get an
error for one of them. **The commands in between are carried out anyway**, one by one.

### Errors

Nova's own errors start with the same [codes](COMMANDS.md#errors) as everywhere. A few are those of Redis, because
clients look for them: `ERR unknown command` for a command that Nova doesn't have, `NOPROTO` for a version of the
protocol other than 2 and 3, and `EXECABORT` for `EXEC`.

### Writing again

Writing a point again doesn't change the result, as long as you send its time. So if a connection is lost before the
answer arrives, write the same points again. Most clients do this by themselves. Only if somebody else wrote another
value for the same time meanwhile, or deleted the point, does the repeated write replace that. So let one program write
each series.

With `*` as the timestamp, the server takes the present time. Writing again can then add a second point.

## Moving from Redis

1. Look through the [differences](#what-is-different). The most common ones are keys with characters that Nova doesn't
   allow, pipelines with a transaction, and the retention that counts from the present time.
2. Create the series with their labels and retention, with the same `TS.CREATE` commands as before. Or put the
   labels in the key, as in `cpu{host="a"}`, so that [`QUERY`](COMMANDS.md#queries) can use them too.
3. Copy the points with `TS.RANGE key - +` from Redis and `TS.MADD` to Nova. This can be repeated if it is interrupted.
   Points older than the retention are hidden at once.
