# Points can't be read anymore after a stop

```text
problem: the points in 1 segment of the database can't be read anymore once this server stops, because the disk damaged their indexes. The last backup has them, so restore it; see docs/guides/problems/segments-unusable.md
```

Points are in compressed files, the segments. Each has an index that says where its points are, and a copy of that index
in a small file next to it. A backup found that both are damaged on the disk. The server still works, because it has the
index in memory, and the backup has it from there.

If only one of the two is damaged, this line doesn't appear, because Nova uses the other.

## Is data at risk?

**Yes, once the server stops.** As long as it runs, nothing is lost. Nova starts again after a stop, but without the points
in these segments, and answers don't always say so.

## What to do

1. **Don't stop the server.**
2. Check the newest backup with `nova-server check-backup`, as [restoring a
   backup](../../OPERATIONS.md#restoring-a-backup) shows. If it doesn't have the files intact, make another with
   `BACKUP START` and check that one.
3. Find out why the disk damaged the file.
4. Stop the server, [restore](../../OPERATIONS.md#restoring-a-backup) the backup to a new data directory, and start the
   server with that one. Writes between the backup and the stop are missing.

## When it is over

The line stays until the server stops or a later backup finds the files intact. A server started from the restored backup
doesn't have it.
