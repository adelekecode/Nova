# There are nearly too many series

```text
problem: there are 850000 series, and writes can't create more than 1000000. Raise max_series, or use labels with fewer values; see docs/guides/problems/many-series.md
```

Each combination of a name and labels is a series, and needs memory even if nothing is written to it. This warning comes
at 80% of what is allowed. It can also be about the memory that series take, and then names `max_memory_bytes`. At the
limit, writes to existing series go on, and those that would create one get `SERIES_LIMIT` or `SERIES_MEMORY_LIMIT`.

## Is data at risk?

No. But points of new series will be missing once the limit is reached.

## What to do

1. Find out where the series come from:

   ```bash
   nova-cli TOP METRICS
   nova-cli TOP LABELS
   ```

2. A label with almost as many values as series, such as one for the ID of a request, is usually a mistake. Stop writing
   it, and [delete](../deleting.md) these series.
3. If you need all of them, raise the setting that the line names, in the [settings](../settings.md), and restart.
   `nova-cli MEMORY` shows how much the series take now, so check that the machine has enough for more.

## When it is over

The line is gone, and the metric `nova_series_nearly_full` is 0. After a deletion, this takes until the points are gone
from all files.
