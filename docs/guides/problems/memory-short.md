# Points have too little memory

```text
problem: writes are refused or may be soon, because points have too little memory: of 2147483648 bytes, series take 1400000000, the indexes of segments 500000000, and points 100000000. Raise max_memory_bytes, or shorten the retention; see docs/guides/problems/memory-short.md
```

Nova keeps the names of all series in memory, and for each file where the points of each series are. Both together leave
so little that new points don't have enough room. Merging files didn't help. Writes get `MEMORY_LIMIT` when nothing is
left.

## Is data at risk?

No. Refused writes are missing until they are sent again, and everything else is there.

## What to do

1. If the machine has memory to spare, set a higher `max_memory_bytes` in the [settings](../settings.md), and restart.
   The process can take [twice as much](../capacity.md#memory).
2. Find out where the series come from:

   ```bash
   nova-cli TOP METRICS
   nova-cli TOP LABELS
   ```

   A label with almost as many values as series, such as one for the ID of a request, is usually a mistake. Stop writing
   it, and [delete](../deleting.md) these series.
3. If old points aren't needed, [keep them for a shorter time](../expiry.md). Series without points then disappear too.

## When it is over

The line is gone, and the metric `nova_memory_short` is 0.
