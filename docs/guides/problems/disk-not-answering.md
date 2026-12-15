# The disk doesn't answer

```text
problem: the disk doesn't answer: its free space is from 45 seconds ago; see docs/guides/problems/disk-not-answering.md
```

Nova asks for the free space every second, and has had no answer for more than 30 seconds. Writes usually hang then too,
and clients wait. Typical reasons are a network disk that lost its connection, or a disk that is failing.

## Is data at risk?

Not yet. Writes that wait aren't confirmed. With `durability = "unsafe"`, confirmed writes of the last second may not be
on disk, and are lost if the machine is switched off now.

## What to do

1. Check whether other programs can use the disk, for example with `ls` in the data directory. If that hangs too, it
   isn't Nova.
2. Look at the system's log, such as `dmesg`, and at the connection of a network disk.
3. Wait if you can. Nova goes on by itself when the disk does. A restart doesn't help before that, and can hang as well.

## When it is over

The line is gone as soon as the disk answers. If this happens again and again, replace the disk, and copy the data
before.
