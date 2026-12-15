# The last write failed

```text
problem: the last write failed: No space left on device (os error 28); see docs/guides/problems/write-failed.md
```

The disk refused to store a write. What follows the colon comes from the system. Clients got `IO`, or `DISK_FULL` if
there was no space.

## Is data at risk?

No. Only the writes that got an error are missing, and everything that was confirmed is still there. If the reason is a
broken disk, **make a copy of the data soon.**

## What to do

1. Look up the reason from the line in the table below, and repair it.
2. Let the clients send again what got an error. Nova doesn't have to be restarted.

| Reason | What to do |
| --- | --- |
| `No space left on device` | [Make room](disk-full.md) |
| `Read-only file system` | Systems often do this after an error of the disk. Look at the system's log, such as `dmesg` |
| `Permission denied` | Someone changed the owner or the permissions of the data directory. Nova's user has to be able to write there |
| `Input/output error` | The disk or its connection is probably broken. Copy the data to another disk |

## When it is over

The line is gone after the next write that works. Without writes it stays, so send one:
`nova-cli WRITE check.write now 1`.
