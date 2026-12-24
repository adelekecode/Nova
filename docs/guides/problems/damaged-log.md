# Writes can be missing from a damaged log

```text
problem: writes can be missing from nova-00000000000000000003.wal, because a part that was synchronized is damaged. Its 1520 intact writes with 98000 points are in the database, and its files are kept with 4407296 bytes; see docs/guides/problems/damaged-log.md
problem: the writes in nova-00000000000000000002.wal are lost, because it is missing; see docs/guides/problems/damaged-log.md
```

At the start, Nova found a log that was damaged in a part that was already on the disk, a log whose start is damaged so
that its format is unclear or nothing in it can be read, a log that a later one had replaced but that isn't complete, or
a log that is missing while later ones are there. Nova read every intact write,
also those after the damage, kept the damaged log as it is, and went on with a new one. `nova_damaged_logs` counts these
logs.

Damage after the last synchronization isn't this problem. A loss of power leaves that, and Nova cuts it off by itself;
`nova_log_cut_bytes_total` counts the bytes. With the default `durability = "fast"`, those can be confirmed writes of
the last moments, as with Redis. With `group` and `always`, none of them were confirmed.

## Is data at risk?

**Some writes may already be lost**: those in the damaged part, or all of a missing log. Everything else is in the
database. If a lost write had replaced an earlier value, the earlier value is visible again. Nothing more is lost from
now on.

## What to do

1. Look at the log of Nova from the start for the line about this log. It says how many bytes are damaged.
2. With the server stopped, [`nova-server repair`](../../OPERATIONS.md#looking-at-a-log) shows what is damaged in the
   logs that aren't in segments yet. It changes nothing without `--apply`. Nova moves the points of the damaged log into
   segments by itself, usually within minutes. After that the log is renamed to end in `.damaged-1`, and `repair` no
   longer shows it. The line from step 1 has the numbers anyway.
3. If the disk returned errors, check it. A damaged log often comes from a disk that is failing.
4. If you have the lost points elsewhere, for example in a backup or at their source, write them again.

## When it is over

Once nobody needs the damaged log anymore, delete the note next to it, whose name ends in `.damage`, and the kept files
whose names have `.damaged-` in them. The server can keep running: the line is gone within a second, and
`nova_damaged_logs` is 0 again.

If the disk gets so full that writes are refused, Nova deletes the kept files that it found first, and their note, by
itself. It warns about each one in its log. Files whose points aren't in segments yet are never deleted.
