# The newest backup has damaged blocks

```text
problem: 2 damaged blocks are in the newest backup, as they are in the database. Keep older backups, which may have them intact; see docs/guides/problems/backup-damaged.md
```

Blocks of points were damaged in the database when the newest backup copied them. They are in the backup as they are,
so that a failing disk never leaves you without any backup. Reads of their points fail with `CORRUPT`.

## Is data at risk?

**Yes,** the points in these blocks. Older backups may still have them intact.

## What to do

1. **Keep your older backups.** Stop scripts that delete old ones until this is solved.
2. Find out why the disk damaged the blocks, before it goes on.
3. Either restore an older backup, or stop the server and [repair](../../OPERATIONS.md#repairing-damaged-segments) the
   database, which shows what is lost. [Damage in a backup](../../OPERATIONS.md#damage-in-a-backup) has more.

## When it is over

The line is gone once a newer backup has no damaged blocks.
