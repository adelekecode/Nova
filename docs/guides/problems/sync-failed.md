# Confirmed writes aren't durable

```text
problem: acknowledged writes are not durable, and new ones are refused: Input/output error (os error 5); see docs/guides/problems/sync-failed.md
```

The disk couldn't store what Nova had already confirmed. This mostly happens with `durability = "unsafe"`, where writes
are confirmed first. Nova refuses new writes with `IO`, and tries again.

## Is data at risk?

**Yes, until it is over.** The points are still in memory, and reads show them. They are lost if the machine loses
power, and can be lost if Nova stops.

## What to do

1. **Don't restart Nova or the machine.** Nova still has the points, and stores them again as soon as the disk works.
2. Save what you can't lose, for example with `nova-cli EXPORT`, to another disk.
3. Find the reason in the line and in the system's log, and repair it. If the disk is full, [make room](disk-full.md).

## When it is over

The line is gone, and writes get `OK`. Nova has then stored the points once more in another file, because some systems
only claim to have saved them. [`durability`](../../OPERATIONS.md#durability) says what each mode promises.
