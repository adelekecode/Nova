# Segments can't be merged or cleaned

```text
problem: segments cannot be merged, or expired or deleted points cannot be removed: No space left on device (os error 28); see docs/guides/problems/merge-failed.md
```

Nova merges small files into larger ones in the background, and writes files again without points that have expired or
were deleted. One of both failed. Writes and reads go on, but queries get slower and the files take more space with
time.

## Is data at risk?

It depends on the reason in the line. If it names a file and bytes in it, or says `checksum mismatch`, **a part of that
file is damaged**. Reads go on without its points, and queries [say what is missing](../../COMMANDS.md#queries). For every
other reason, no.

## What to do

1. **If a file is damaged:** stop Nova, and make a copy of the data directory. Then run `nova-server repair` with the
   same `--data-dir`, which only shows what is damaged. [Repairing damaged
   segments](../../OPERATIONS.md#repairing-damaged-segments) explains its answer, and what `--apply` removes. If you
   have a recent backup, restore that instead.
2. **If the disk is full:** [make room](disk-full.md).
3. **For other reasons,** the table for [failed writes](write-failed.md#what-to-do) applies here too. Nova tries again
   by itself, after an hour at most.

## When it is over

The line is gone after the next attempt that works. If a file was damaged, it stays until Nova has been repaired and
started again.
