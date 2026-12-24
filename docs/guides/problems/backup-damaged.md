# The newest backup has damaged blocks or lacks segments

```text
problem: 2 damaged blocks are in the newest backup, as they are in the database. Keep older backups, which may have them intact; see docs/guides/problems/backup-damaged.md
problem: the newest backup lacks the points of 2 segments of the database, which couldn't be read. Keep older backups, which may have them; see docs/guides/problems/backup-damaged.md
```

Blocks of points were damaged in the database when the newest backup copied them. They are in the backup as they are,
so that a failing disk never leaves you without any backup. Reads go on without their points, and queries [say what is
missing](../../COMMANDS.md#queries).

Or segments of the database couldn't be read at all when the backup was made. The backup lacks their points, and has
notes instead that say which series and times they held. Queries of a database restored from it say which points they
miss.

## Is data at risk?

**Yes,** the points in these blocks or segments. Older backups may still have them intact.

## What to do

1. **Keep your older backups.** Stop scripts that delete old ones until this is solved.
2. Find out why the disk damaged the files, before it goes on.
3. Either restore an older backup, or stop the server and [repair](../../OPERATIONS.md#repairing-damaged-segments) the
   database, which shows what is lost. [Damage in a backup](../../OPERATIONS.md#damage-in-a-backup) has more.

## When it is over

The line is gone once a newer backup has no damaged blocks and lacks no segments.
