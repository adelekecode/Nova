# The database can't be opened again after a stop

```text
problem: 1 files of the database are so damaged that it can't be opened again once this server stops. The last backup has them intact, so restore it; see docs/guides/problems/segments-unusable.md
```

A backup found that the index of a file is damaged on the disk. The server still works, because it has the index in
memory, and the backup has an intact copy of it. But once the server stops, it can't open the database again.

## Is data at risk?

**Yes, once the server stops.** As long as it runs, nothing is lost.

## What to do

1. **Don't stop the server.**
2. Check the newest backup with `nova-server check-backup`, as [restoring a
   backup](../../OPERATIONS.md#restoring-a-backup) shows. If it doesn't have the files intact, make another with
   `BACKUP START` and check that one.
3. Find out why the disk damaged the file.
4. Stop the server, [restore](../../OPERATIONS.md#restoring-a-backup) the backup to a new data directory, and start the
   server with that one. Writes between the backup and the stop are missing.

## When it is over

The line stays until the server stops, since the files stay damaged. A server started from the restored backup
doesn't have it.
