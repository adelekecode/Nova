# Blocks of segments are damaged

```text
problem: a block of a segment is damaged, so answers lack up to 4096 points; see docs/guides/problems/damaged-blocks.md
```

A read or a merge found a block of a segment whose bytes don't match their checksum, or that the disk can't read. Nova
read it again after one and after ten seconds, and then wrote a note about it into the file `GAPS`. Reads go on
without its points, and queries [say what is missing](../../COMMANDS.md#queries) where their answer has room for it.
Nova never changes a damaged segment by itself.

## Is data at risk?

**Yes, the points of the block**, unless you have them elsewhere. The other blocks of the segment are intact. A damaged
block often comes from a disk that is failing, so other files can follow.

## What to do

1. If you have a backup from after the points were written, that is the easiest: [restore
   it](../../OPERATIONS.md#restoring-a-backup), and stop here.
2. Stop Nova, and make a copy of the data directory.
3. Look at what is damaged. This changes nothing. As a service, write [`sudo -u nova`](../../OPERATIONS.md#as-a-service)
   in front of this command and the next one:

   ```bash
   nova-server repair --data-dir /var/lib/nova
   ```

   It names each damaged block, with its series, its first and last time, and how many points it had.
   [Repairing damaged segments](../../OPERATIONS.md#repairing-damaged-segments) explains the answer.
4. Take the damaged blocks out:

   ```bash
   nova-server repair --data-dir /var/lib/nova --apply
   ```

   The intact points go into a new segment. The damaged one is kept with `.damaged-` in its name. Before the new
   segment takes its place, the repair writes into `GAPS` which series lack points, from when to when, and how many
   at most.
5. Start Nova again.
6. Check the disk. If you have the lost points elsewhere, for example at their source, write them again.

## When it is over

The line is gone once Nova runs again after the repair, since there is nothing left to repair. The points are still
missing, though, so answers go on saying so, and `/status` goes on counting them in `gaps` and `points_missing`, also
after a restart, a merge, or a backup and its restore. The note goes once all of its points would have expired or clients
deleted them. If you have the points nowhere else, you can also give them up: `repair` lists them under the number of
the damaged segment, and [accepting the loss](../../OPERATIONS.md#accepting-a-loss) ends the note. Once you no longer
need the kept file with `.damaged-` in its name, you can delete it.
