If your program has a Redis client already, it can talk to Nova. This is about a Nova that [you run yourself](run). The console can only be reached [over HTTP](write).

## Keep an average for every hour

A rule fills a second series from the first one, with the same commands as in Redis:

```text
TS.CREATE temperature
TS.CREATE temperature:hourly
TS.CREATERULE temperature temperature:hourly AGGREGATION avg 3600000
```

From then on, `temperature:hourly` has one average for each hour, as soon as a point of a later hour has arrived. For the hour that isn't over yet, add `LATEST`:

```text
$ redis-cli -p 7422
127.0.0.1:7422> TS.ADD temperature * 20
(integer) 1798127611325
127.0.0.1:7422> TS.ADD temperature * 22
(integer) 1798127611341
127.0.0.1:7422> TS.GET temperature:hourly
(empty array)
127.0.0.1:7422> TS.GET temperature:hourly LATEST
1) (integer) 1798124400000
2) 21
```

`TS.RANGE` and `TS.MGET` know `LATEST` too. Only Nova writes the second series while it has a rule. `TS.INFO` shows the rules of a series, and `TS.DELETERULE temperature temperature:hourly` ends this one. [What is different](#what-is-different) says where Nova's rules aren't quite those of Redis. Nova's own [rollups](rollups) do the same for many series at once.

@include docs/REDIS.md
