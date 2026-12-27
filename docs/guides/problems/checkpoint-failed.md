# Points can't be moved from memory to disk

```text
problem: points cannot be moved from memory to disk: No space left on device (os error 28); see docs/guides/problems/checkpoint-failed.md
```

Nova collects new points in memory and in the log, and then writes them to a compressed file, a segment. This file
couldn't be written. Nova tries again by itself, at least once a minute. Until then the log grows, and once the memory
is full, writes are refused with `MEMORY_LIMIT`. Deletions are refused with `CHECKPOINT_FAILED` after a few, because each
needs a segment of its own.

## Is data at risk?

No. The points are in the log on disk, and Nova reads them from there after a restart.

## What to do

1. Read the reason in the line. It is mostly the disk, and the table for [failed writes](write-failed.md#what-to-do)
   also applies here. If there is no space, [make room](disk-full.md).
2. You don't have to restart Nova. With a long log, a start takes longer than usual.

## When it is over

The line is gone after the next attempt that works, and `segments_waiting` in `/status` is back at 0 or 1.
