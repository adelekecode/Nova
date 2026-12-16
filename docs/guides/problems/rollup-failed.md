# Rollups can't be calculated

```text
problem: the values of rollups cannot be calculated or stored, so the points that they need don't expire: No space left on device (os error 28); see docs/guides/problems/rollup-failed.md
```

Nova calculates the values of [rollups](../../COMMANDS.md#rollups) in the background, and stores them as ordinary
series. This failed. Points wait for every rollup that selects them before they expire, so they stay on disk, and the
values of new periods stay hidden.

## Is data at risk?

No. The points stay until their values are stored.

## What to do

1. Read the reason in the line. It is mostly the disk, and the table for [failed writes](write-failed.md#what-to-do)
   also applies here. If there is no space, [make room](disk-full.md).
2. **A limit on series** leaves no room for the values: raise the limit, let values expire with `KEEP`, or remove the
   rollup with `ROLLUP REMOVE`, which keeps the values that are there.
3. Nova tries again by itself. You don't have to restart it.

## When it is over

The line is gone after the next round that works. `ROLLUP` shows how many segments each rollup still has to do.
