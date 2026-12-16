# The last backup failed

```text
problem: the last backup failed: the backup needs 50.0 MiB, and /backups/nova has only 1.0 MiB that it can use; nothing was written. Delete old backups, or make room; see docs/guides/problems/backup-failed.md
```

`BACKUP START` was given up. Nothing is left of it, apart from a directory whose name ends with `.partial`, which the
next backup removes. Older backups are as they were, since Nova never deletes one.

## Is data at risk?

Not in the database. But until a backup works again, the newest one gets older, and more is lost with the disk.

## What to do

1. Read the reason in the line. `BACKUP STATUS` shows it too.
2. **Too little space** for the backup, or the database would need it: make room in the [directory for
   backups](../../OPERATIONS.md#backups), or move old backups elsewhere.
3. **Points can't be moved to disk:** the database is only complete together with its logs. See [other ways to copy a
   database](../../OPERATIONS.md#other-ways-to-copy-a-database), and the [problem with the disk](checkpoint-failed.md).
4. **The server was stopping:** start the backup again once it runs.
5. Then run `BACKUP START` again.

## When it is over

The line is gone once a backup is complete.
