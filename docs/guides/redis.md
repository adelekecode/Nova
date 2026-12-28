# Use Nova from a Redis client

Nova understands the most common time-series commands of Redis. Your Redis client works with it, and so does
`redis-cli`, which this guide uses. **Nova isn't a Redis server,** though: there is no `SET` or `GET`, only time series.

## 1. Connect

Start Nova, here with a new directory to practice, and use port 7422:

```bash
nova-server --data-dir ./practice
```

```text
$ redis-cli -p 7422 PING
PONG
```

If the server has a password, set it in your client as you would for Redis. For `redis-cli`, put it in the variable
`REDISCLI_AUTH`.

## 2. Create a series

A series has a key, and labels to find it by. `RETENTION` is how long points are kept, in milliseconds. This is one day:

```text
$ redis-cli -p 7422 TS.CREATE room:kitchen RETENTION 86400000 LABELS kind temperature floor 1
OK
$ redis-cli -p 7422 TS.CREATE room:hall RETENTION 86400000 LABELS kind temperature floor 0
OK
```

You can leave this step out. `TS.ADD` creates a series that doesn't exist.

## 3. Write points

`*` stands for the present time:

```text
$ redis-cli -p 7422 TS.ADD room:kitchen '*' 21.5
(integer) 1797287372198
$ redis-cli -p 7422 TS.MADD room:kitchen '*' 22.5 room:hall '*' 18
1) (integer) 1797287372291
2) (integer) 1797287372291
```

In a program, send your own times instead of `*`. Then writing again after a lost connection changes nothing, because a
point with the same time is replaced.

## 4. Read them

The newest point, all points, and the average of each hour:

```text
$ redis-cli -p 7422 TS.GET room:kitchen
1) (integer) 1797287372291
2) 22.5
$ redis-cli -p 7422 TS.RANGE room:kitchen - +
1) 1) (integer) 1797287372198
   2) 21.5
2) 1) (integer) 1797287372291
   2) 22.5
$ redis-cli -p 7422 TS.RANGE room:kitchen - + AGGREGATION avg 3600000
1) 1) (integer) 1797285600000
   2) 22
```

The newest point of every series with a label:

```text
$ redis-cli -p 7422 TS.MGET FILTER kind=temperature
1) 1) "room:hall"
   2) (empty array)
   3) 1) (integer) 1797287372291
      2) 18
2) 1) "room:kitchen"
   2) (empty array)
   3) 1) (integer) 1797287372291
      2) 22.5
```

## 5. Use Nova's own commands

They work over the same connection, and can do more, such as combining series or deleting:

```text
$ redis-cli -p 7422 RETENTION
"RETENTION forever 0"
$ redis-cli -p 7422 LIST METRICS
"LIST 2 END room:hall room:kitchen"
```

**Put labels in the key if you want to use them there.** `QUERY`, `RETENTION SET`, and `DELETE MATCHING` only know the
labels in the key, and not those from `LABELS`:

```text
$ redis-cli -p 7422 TS.ADD 'temperature{room="kitchen",floor="1"}' 1700000000000 21.5
(integer) 1700000000000
$ redis-cli -p 7422 QUERY 'temperature{floor="1"}' 0 1800000000000 AVG
"SERIES 1 temperature{floor=\"1\",room=\"kitchen\"} 1 0 21.5"
```

The `TS.` commands find these labels too, so this is the better choice for new data.

## In a program

There are guides with complete code for [Python](../../clients/python/README.md),
[TypeScript](../../clients/typescript/README.md), [Go](../../clients/go/README.md), and
[Java](../../clients/java/README.md). Two things matter in all of them:

- **Write many points with a pipeline.** It is the fastest way, because the points wait for the disk together.
- **Turn off transactions for pipelines,** as with `pipeline(transaction=False)` in Python. Nova refuses `MULTI`.

## If something goes wrong

| You see | Reason, and what to do |
| --- | --- |
| `unknown command 'SET'` | Nova only stores time series. Keep Redis for everything else, on its own port |
| `unknown command 'TS.DEL'` | Use [`DELETE`](deleting.md). [The list](../REDIS.md#commands) has every `TS.` command that Nova knows |
| `invalid key` | Keys can have letters, digits, `_`, `-`, `.`, and `:`, and labels in braces |
| A point isn't in the answer | It is older than its `RETENTION`, which counts from now and not from the newest point as in Redis |
| Labels are missing in an answer | Add `WITHLABELS`, as in Redis |

[Every difference from Redis](../REDIS.md#what-is-different) is in the reference.
