If your program has a Redis client already, it can talk to Nova. This is about a Nova that [you run yourself](run). The console can only be reached [over HTTP](write).

## Keep an average for every hour

A rule fills a second series from the first one, with the same commands as in Redis:

```text
TS.CREATE temperature
TS.CREATE temperature:hourly
TS.CREATERULE temperature temperature:hourly AGGREGATION avg 3600000
```

From then on, `temperature:hourly` has one average for each hour. `TS.INFO` shows the rules of a series, and `TS.DELETERULE temperature temperature:hourly` ends this one. [What is different](#what-is-different) says where Nova's rules aren't quite those of Redis. Nova's own [rollups](rollups) do the same for many series at once.

@include docs/REDIS.md
