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

## When it is over

Nova accepts writes again by itself, once there is as much space as the line says. The metric
`nova_disk_low{limit="minimum"}` is then 0.
