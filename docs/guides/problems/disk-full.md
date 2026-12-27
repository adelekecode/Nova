# Writes are refused, because the disk is almost full

```text
problem: writes are refused because the disk is almost full: 400000000 bytes are left, and it takes 671088640 (min_free_disk_bytes and a quarter); see docs/guides/problems/disk-full.md
```

Less space is left than the setting `min_free_disk_bytes`. Nova stops before the disk is really full, and uses the rest
to clean up. Clients get `DISK_FULL`, and reads go on.

## Is data at risk?

No. Everything that was confirmed is there. Refused writes are missing until they are sent again.

## What to do

1. Delete what doesn't belong to Nova, such as old logs or downloads. **Never delete files from the data directory.**
2. If that isn't enough, follow [the guide](../full-disk.md#make-room): keep points for a shorter time, delete some, or
   move to a larger disk.

## If the log says that the file of a segment was deleted first

```text
WARN the disk is full and the space that was kept for this is used up, so the file of a segment whose points have all expired is deleted before the manifest no longer lists it
```

Nova keeps some space for cleaning up, in the file `RESERVE`. When that is used up, not even the list of its files fits
anymore, and that list has to change before a file can go. So Nova deletes the file of a segment whose points have all
expired first, and keeps the copy of its index. This is safe: nothing that hasn't expired goes.

A merged segment can also take the last space before the list that names it fits. Then this is logged:

```text
WARN the disk is full and the space that was kept for this is used up, so a merged segment that isn't listed yet is deleted and its inputs stay
```

Nothing is lost: the segments it was made from stay, and are merged again later.

Until the list is written, `segments_unusable` on `/status` counts the segment, also after a restart. It drops to 0
again by itself. If the limit for these points was made longer in the meantime, that only happens once the points have
expired under the new limit, and no other expired points are deleted until then. Setting the limit back ends this.

## If a server with replication waits at its first start

```text
WARN the disk is full, so the start waits until there is room, and tries again as soon as more is free free_bytes=0 needed=failed to write /var/lib/nova/REPLICATION: No space left on device (os error 28) retry_after_seconds=1
```

The first time that a server starts with replication on, it has to store who it is in the file `REPLICATION`, and
begin a new log. If the disk has no room for that, and the space that Nova keeps for a full disk is gone too, the
server doesn't start, and doesn't end either: it waits, answers no clients, and looks at the free space every second.
`/ready` says "waiting for room on the disk", and the line above comes again every five minutes. Make room as above,
and the start goes on by itself within a second. Stopping the server meanwhile is safe, and so is systemd: it counts
the start as done as soon as Nova runs, so it never ends one that waits.

A replica that was stopped while it put a copy from its primary in place waits the same way when it starts again: it
finishes putting the copy in place, which also needs a little room.

Other starts don't need this room: a server that has replicated before starts on a full disk, answers reads, and
refuses writes until there is space.

## When it is over

Nova accepts writes again by itself, once there is as much space as the line says. The metric
`nova_disk_low{limit="minimum"}` is then 0.
