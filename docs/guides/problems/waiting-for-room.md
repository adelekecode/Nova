# Cleaning up waits for space

```text
problem: the disk has too little space to merge segments or to clean them of expired or deleted points; segments without any points left are still deleted; see docs/guides/problems/waiting-for-room.md
```

Nova removes a file at once if none of its points is needed anymore. Otherwise it has to write the file again without
the others, and needs as much free space as the file has now. There isn't enough, so it waits. Merging files waits as
well.

## Is data at risk?

No. Expired and deleted points are hidden, but their bytes are still in the files.

## What to do

1. [Make room](../full-disk.md#make-room) by deleting something that doesn't belong to Nova, or with a larger disk.
2. You don't have to do anything else. Nova looks again every minute.

If points had to be deleted for a reason, such as someone's right to it, this matters: **they are only gone from the
disk once `deletions_waiting` in `/status` is 0.**

## When it is over

The line is gone, and `segment_file_bytes` in `/status` gets smaller.
