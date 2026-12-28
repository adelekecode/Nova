# Nova for Python: batches, retries, and queries

A small package on top of [redis-py](https://github.com/redis/redis-py), for what a Redis client doesn't do by itself:

- It collects points, writes them in batches, and goes on trying while the server is away.
- It reads the answers to Nova's own commands, such as `QUERY`.

Everything else works [with redis-py alone](../README.md), in the same program and with the same connections.

The package isn't published yet, so install it from the repository. It needs Python 3.11, as redis-py does:

```bash
pip install "nova-timeseries @ git+https://github.com/adelekecode/Nova#subdirectory=clients/python/package"
```

This program needs a Nova server on port 7422 ([how to start one](../../../README.md#quick-start)):

```python
import time

import redis

from nova_timeseries import NotStored, Nova, series_name

nova = Nova(redis.Redis(host="localhost", port=7422))

# A series is a name with labels. Times are in milliseconds since 1970.
kitchen = series_name("temperature", room="kitchen")
cellar = series_name("temperature", room="cellar")
minute = 60_000
day = int(time.time()) // 86_400 * 86_400_000  # Midnight today, in UTC.
end = day + 60 * minute - 1  # The end of the first hour.

# Write thousands of points. At the end of the block, all of them are stored.
with nova.writer() as writer:
    for second in range(3600):
        writer.write("clicks", day + second * 1000, 2)
    for number, value in enumerate([20, 21, 25]):
        writer.write(kitchen, day + number * minute, value)
    writer.write(cellar, day, 12)

# Read a range of one series.
for point in nova.range(kitchen, day, end):
    print("kitchen", (point.timestamp - day) // minute, point.value)

# Query every series of a metric. The operation has the same words as in COMMANDS.md.
for series in nova.query("temperature", day, end, "MAX"):
    print("warmest", series.labels["room"], series.points[0].value)
for start, value in nova.query("clicks", day, end, "SUM", "EVERY", 30 * minute)[0].points:
    print("clicks from minute", (start - day) // minute, value)

# If points can't be read on the server, an answer comes without them and says which.
answer = nova.query("temperature", day, end, "AVG")
for missing in answer.incomplete:
    print("lacks", missing.name, "from", missing.start, "to", missing.end)

# See what is there, and how long it is kept.
print("rooms", nova.values("room"))
print("kept", nova.retention().default)

# If the server is away for too long, the error has the points, so you can keep them.
away = Nova(redis.Redis(host="localhost", port=1))
try:
    with away.writer(timeout=1) as writer:
        writer.write(kitchen, day, 20)
except NotStored as error:
    print("not stored", len(error.points))
```

It prints:

```text
kitchen 0 20.0
kitchen 1 21.0
kitchen 2 25.0
warmest cellar 12.0
warmest kitchen 25.0
clicks from minute 0 3600.0
clicks from minute 30 3600.0
rooms ['cellar', 'kitchen']
kept forever
not stored 1
```

## When a point is stored

**A point is stored once `flush()` or `close()` has returned.** Nova has then confirmed every point that was written
before. The end of a `with` block calls `close()`. A confirmed point stays if Nova crashes. If the machine loses power, the
points of the last second can be lost, as with Redis. With [`durability = "group"`](../../../docs/OPERATIONS.md#durability)
on the server, they aren't: a point is then confirmed once it is on the disk.

After `write()` alone, a point is only in the memory of your program:

| What happens | What becomes of points without a confirmation |
| --- | --- |
| The server is away, restarts, or its memory or disk is full | They wait, and are written again until it works. The pauses grow to 5 seconds |
| The server answers that it isn't the primary (`READ_ONLY` or `REPLACED`), or can't confirm that it still is (`NO_MAJORITY`) | The same, and idle connections are closed first. See [Replicas](#replicas) |
| `flush()` takes longer than `timeout`, 30 seconds by default | It raises `NotStored`. The points still wait, and the writer goes on trying |
| `close()` takes longer than that | It raises `NotStored`, and the writer ends. The points are only in `error.points` |
| The server refuses them, for example because there are too many series | `flush()` or `close()` raises `NotStored` with them, and until then `write()` raises it too. The server stored nothing of their batch, and all other batches |
| Memory is short on the machine of the server, and they would create a series (`MEMORY_SHORT`) | The same, so that points of other series don't wait for them. Write `error.points` again later |
| The server wants another password | `flush()` and `close()` raise `NotStored` as soon as redis-py gives up, which takes about 15 seconds. The writer then tries again once a minute |
| 100,000 points wait already (`max_waiting`) | `write()` waits for room. If the server is away, it raises `NotStored` at once, and doesn't take the point |
| The program ends without `close()`, or crashes | **They are lost** |

`NotStored` means that there is no confirmation. If the connection was lost at the wrong moment, points can be stored anyway.
After `NO_MAJORITY` they may have been stored too: the message then says so, and `error.may_be_stored` is true.

**Writing a point again is safe.** A point with the same series and time replaces the one before, so nothing is
there twice. This is why the writer repeats batches, and you can write `error.points` again too. There is one exception:
if another program writes a different value for the same series and time meanwhile, or deletes it, then repeating
brings back yours, and replaces the newer value. This can't happen if every series has one source, as with most
measurements.

## Replicas

Nova's replication and automatic failover are still being worked on. Don't rely on them yet. This is what the writer does
already:

- A server that isn't the primary refuses writes with `READ_ONLY`, which redis-py raises as `redis.ReadOnlyError`, or with
  `REPLACED` if another server took over from it. A primary that can't reach a majority of the voters refuses them with
  `NO_MAJORITY`, and may have stored them anyway.
- After these answers, the writer keeps the points and writes them again, like after a lost connection. Each time, it first
  closes the connections of the `redis.Redis` that nobody uses. Give it an address that always leads to the primary, such
  as a name or a load balancer that asks the servers' [`/ready?role=primary`](../../../docs/OPERATIONS.md#monitoring), and
  the points reach the new primary once it has taken over.
- Other commands aren't changed: the error comes from redis-py, which doesn't send them again.
- A `redis.Redis` has one address. Several are planned.

## Rollups and backups

These need the right `admin`. [COMMANDS.md](../../../docs/COMMANDS.md#rollups) describes them.

```py
# Keep the largest value and the number of points of each minute for a year.
nova.set_rollup("temperature", "1m", functions=["MAX", "COUNT"], keep="1y")
print(nova.rollups())
nova.remove_rollup("temperature:1m")

# Returns once the backup is complete, which can take hours.
slow = Nova(redis.Redis(host="localhost", port=7422, socket_timeout=None))
print(slow.backup("2026-12-15"))
print(nova.backup_status()["newest"])
```

The server needs a directory for backups, as [OPERATIONS.md](../../../docs/OPERATIONS.md#backups) describes. If the
connection is lost, the backup goes on, and `backup_status()` tells how it ended.

## Good to know

- **Passwords** and other settings of the connection are those of redis-py, such as `redis.Redis(..., password=...)`. A server
  that you started with Docker has one, in the file `.env`.
- **Queries that take long** need `redis.Redis(..., socket_timeout=70)`. Otherwise, redis-py gives up after 5 seconds, and
  sends the query again, up to 10 times. Nova's own limits end a query after 60 seconds by default.
- A batch has up to 1,000 points (`max_points`), and fewer if they need more than Nova takes at once. A point waits
  up to 0.1 seconds for others (`max_delay`). If the server has a smaller `max_request_bytes` than the usual 256 KiB, give
  the writer the same.
- `write()` refuses a wrong name or number with a `ValueError` or `TypeError`, before anything is sent. So one wrong
  point doesn't spoil a batch.
- Names and values of labels can have any text, as in `series_name("requests", **{"http route": "/cart"})`, which
  writes the name in quotes. A series has at most 256 labels, and its name and labels at most 12,288 bytes together,
  where each label counts two more.
- The order counts: if you write two values for the same series and time, the second one stays.
- A batch is stored completely or not at all. Several batches aren't.
- The writer has a thread of its own, and threads can share it. After `os.fork()`, create a new one.
- **An older server** may not know every command. `MissingFeature`, which is a `redis.ResponseError`, says what it lacks.
  To know before, look for one of the [features](../../../docs/COMMANDS.md#asking-what-a-server-can-do) in
  `nova.hello().features`. A server from before `HELLO` had them gives `None` for `nova.hello()`.
- An error of the server while reading is a `redis.ResponseError`, whose text starts with a code, such as `INVALID_OPERATION
  expected FIRST <count>, …`. A lost connection is a `redis.ConnectionError`. A missing or wrong password is a
  `redis.AuthenticationError`, which redis-py counts as a `ConnectionError` too, so catch it first.
- **`range()` can't say that points are missing.** If the server can't read some, the list comes without them. `query()` says it,
  with `incomplete`.
- There is no version for `asyncio` yet.

[COMMANDS.md](../../../docs/COMMANDS.md) describes the operations of `QUERY`, and the source of the
[writer](nova_timeseries/_writer.py) all of its settings.
