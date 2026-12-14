# The free space of the disk is unknown

```text
problem: the space left on the disk is unknown: No such file or directory (os error 2); see docs/guides/problems/disk-unknown.md
```

Nova asks the system every second how much space is left, and got an error. It goes on with the last number that it
knows, so it may not notice in time that the disk fills up.

## Is data at risk?

Not because of this line. But the reason can also affect the data: if the directory is gone, the disk may not be
connected anymore.

## What to do

1. Check that the data directory is there, with `ls`, and that its disk is mounted, with `df -h`.
2. If the disk was away for a moment, stop Nova, connect the disk again, and start Nova.
3. If Nova's user may not read the directory anymore, correct the permissions.

## When it is over

The line is gone after the next look at the disk, within a second.
