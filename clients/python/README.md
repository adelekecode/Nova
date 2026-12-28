# Nova from Python

Use [redis-py](https://github.com/redis/redis-py), the usual Redis client:

```bash
pip install redis
```

This program needs a Nova server on port 7422 ([how to start one](../../README.md#quick-start)). Its metrics begin
with `nova_example_`, so it changes no data of yours.

```python
import time

import redis

nova = redis.Redis(host="localhost", port=7422, decode_responses=True)
series = nova.ts()

# A series is a name with labels. Times are in milliseconds since 1970.
kitchen = 'nova_example_temperature{room="kitchen"}'
cellar = 'nova_example_temperature{room="cellar"}'
minute = 60_000
day = int(time.time()) // 86_400 * 86_400_000  # Midnight today, in UTC.
end = day + 60 * minute - 1  # The end of the first hour.

# Write a point. The series doesn't have to exist.
series.add(kitchen, day, 20)

# Write several points in one command. A point that wasn't stored has an error in its place, which isn't raised.
several = [(kitchen, day + minute, 21), (kitchen, day + 2 * minute, 25), (cellar, day, 12)]
for stored in series.madd(several):
    if isinstance(stored, redis.ResponseError):
        raise stored

# Write thousands of points. The pipeline has to be one without a transaction.
pipeline = series.pipeline(transaction=False)
for second in range(3600):
    pipeline.add("nova_example_clicks", day + second * 1000, 2)
pipeline.execute()

# Read a range, averages per hour, and sums per half an hour.
print("kitchen", [value for _, value in series.range(kitchen, day, end)])
averages = series.range(kitchen, day, end, aggregation_type="avg", bucket_size_msec=60 * minute)
print("average", [value for _, value in averages])
sums = series.range("nova_example_clicks", day, end, aggregation_type="sum", bucket_size_msec=30 * minute)
print("clicks", [value for _, value in sums])

# Find series by label.
for row in series.mget(["room=(kitchen,cellar)"]):
    for name, (labels, timestamp, value) in row.items():
        print("newest", name, value)

# Use Nova's own commands. This one combines all rooms: SERIES 1 <metric> 1 <time> <value>, or SERIES 0.
answer = nova.execute_command("QUERY", "nova_example_temperature", day, end, "MAX", "COMBINED").split()
print("warmest", answer[5] if answer[1] == "1" else "unknown")
if "INCOMPLETE" in answer:
    print("The server can't read some of the points.")

# Keep temperatures for 30 days.
nova.execute_command("RETENTION", "SET", "nova_example_temperature", "30d")

# An error of the server is a ResponseError.
try:
    series.get('nova_example_temperature{room="attic"}')
except redis.ResponseError as error:
    print("error", error)
```

It prints:

```text
kitchen [20.0, 21.0, 25.0]
average [22.0]
clicks [3600.0, 3600.0]
newest nova_example_temperature{room="cellar"} 12.0
newest nova_example_temperature{room="kitchen"} 25.0
warmest 25
error TSDB: the key does not exist
```

To write many points that arrive one by one, or to read the answers to `QUERY` as lists, there is also a
[small package of our own](package/README.md). It uses the same connections.

## Good to know

- **Always use `pipeline(transaction=False)`**, both for `nova` and for `series`. Nova has no transactions, and
  redis-py asks for one unless you say so. You then get an error, although the points were written.
- **With a password**, use `redis.Redis(..., password="...")`, and `username="..."` for a
  [user](../../docs/OPERATIONS.md#users) of its own. [Encrypted connections](../../docs/OPERATIONS.md#encryption) have a
  port of their own: `redis.Redis(host="nova.example", port=7425, ssl=True, ...)`. For a certificate that you
  [made yourself](../../docs/guides/network.md#2-make-a-certificate), add `ssl_ca_certs="cert.pem"`.
- **`madd` raises nothing if single points are refused**, such as for a wrong name. The others are stored. A pipeline
  raises the first error after it has carried out the rest.
- **`QUERY` answers with one line of text**, here `SERIES 1 nova_example_temperature 1 <time> <value>`: how many series,
  and for each one its key, how many points, and their times and values. Without data it is `SERIES 0`. Points that the
  server can't read because of a damaged disk are named after `INCOMPLETE` at the end, so what comes before lacks them.
  Splitting at spaces only works while no label's value has one, so for queries `BY` a label, use our package.
  [Queries](../../docs/COMMANDS.md#queries) has all of it.
- **Rights.** A [user](../../docs/OPERATIONS.md#users) needs `write` to write, `read` to read, and `admin` for
  `RETENTION SET` as above. `NOPERM` says that one is missing.
- **With [replicas](../README.md#replicas),** give the client an address that always leads to the primary. A replica
  answers writes with the error `READONLY`.
- **A point can be written again.** The same time and value change nothing, and another value replaces the old one, so
  let one program write each series. redis-py relies on this: when the connection is lost, it connects again and repeats
  the command, up to 10 times. Afterwards you get a `redis.ConnectionError`, and can repeat it yourself.
- **Give long queries more time** with `redis.Redis(..., socket_timeout=70)`. redis-py 8.2 otherwise gives up on an answer
  after 5 seconds and sends the query again, up to 10 times.
- **Send the time with every point** if you want that. With `"*"`, the server takes its present time, so writing
  again can add a second point.
- `series.add` and `series.create` take `labels` and `retention_msecs`, as with Redis.

[REDIS.md](../../docs/REDIS.md) lists all commands, and what is different from Redis.
