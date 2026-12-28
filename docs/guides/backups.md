# Back up and restore

A server copies its database while clients go on writing and reading. This guide makes a backup, checks it, and
restores it, so that you know the steps before you need them. [Running a server](../OPERATIONS.md#backups) has every
detail, such as a backup every night.

## Before you start

A backup goes to a directory that the server is given for this. It has to exist. With real data, put it on **another
disk**, since a backup on the same disk is lost with it. To practice, start a server with new directories:

```bash
mkdir backups
nova-server --data-dir ./practice --backup-dir ./backups
```

In another terminal, write two points. The times are in milliseconds:

```text
$ nova-cli BATCH 'cpu{host="web-01"}' 1700000000000 42 'cpu{host="web-01"}' 1700000060000 43
OK
```

## Make a backup

```text
$ nova-cli BACKUP START first
name               first
points             2
bytes              273
damaged_blocks     0
unusable_segments  0
left_out_segments  0
```

The answer comes once the backup is complete: its name, how many points and bytes it has, and how much of the database
was damaged, which is 0 here. With a large database that can take hours, and writes and queries go on meanwhile. The
backup has everything that was confirmed before the command. Without a name, it is named after the time in UTC.

`nova-cli` waits for as long as it takes. If the connection is lost, the backup goes on, and `BACKUP STATUS` says how
it ended:

```text
$ nova-cli BACKUP STATUS
running                   none
last                      first
...
last_result               complete
...
newest_points             2
...
```

**A backup doesn't have your settings, passwords, and certificates.** Save these separately. It isn't encrypted either,
so protect it like the database.

Now write a point that comes after the backup:

```text
$ nova-cli WRITE 'cpu{host="web-01"}' 1700000120000 44
OK
```

## Check it

A backup is only good if it can be restored. This reads every byte, and never changes the backup:

```text
$ nova-server check-backup ./backups/first
Checking ./backups/first. This reads every byte of it.

...
Points          2
...
Every file is as it was when the backup was made, so it can be restored.
```

Check one from time to time, and above all after copying it elsewhere.

## Restore it

Stop the server, and restore the backup into a directory that is empty or doesn't exist yet. Keep the old one until you
know that everything is there:

```text
$ nova-server restore ./backups/first --data-dir ./restored
Restoring ./backups/first to ./restored. This reads every byte of it twice.

...
Restored        2 points
...
The database is complete. Before you start the server:
...
```

[As a service, with Docker, and with replicas](../OPERATIONS.md#restoring-a-backup), the steps are others. A service
can't open files that root restored.

Start the server with the restored directory, and look:

```bash
nova-server --data-dir ./restored
```

```text
$ nova-cli RANGE 'cpu{host="web-01"}' 0 now
timestamp      value
1700000000000  42
1700000060000  43
(2 points)
```

**What changed after the backup is as before.** The point that was written later is missing, points deleted later are
back, and limits that were shortened later have their old length. Points that had expired at the time of the backup
aren't restored.

## Make one every night

A service has to [be allowed to write](../OPERATIONS.md#backups) into the directory for backups first.

[Running a server](../OPERATIONS.md#every-night) has a script for `cron` that makes a backup every night and deletes
those older than 7 days, but never the last good one. Backups that stop working are rarely noticed, so let your
monitoring alert on `nova_backup_last_success_timestamp_seconds`, for example if the newest complete backup is more
than 36 hours old.

If `nova-cli BACKUP START` exits with 3, the backup is complete but something in the database is damaged. **Keep your
older backups**, and read [what to do](../OPERATIONS.md#damage-in-a-backup).
