# The disk is filling up

```text
problem: the disk is filling up: 4000000000 bytes are left, and the warning starts at 5368709120 (warn_free_disk_bytes); see docs/guides/problems/disk-filling-up.md
```

Less space is left than the setting `warn_free_disk_bytes`. Everything still works. Once it is less than
`min_free_disk_bytes`, writes are [refused](disk-full.md).

## Is data at risk?

No.

## What to do

1. Find out how fast it fills up: compare `disk_free_bytes` in `/status` now and in an hour.
2. Look whether Nova takes the space, with `segment_file_bytes` and `log_file_bytes` in `/status`, or something else,
   with `du -sh *`.
3. [Make room](../full-disk.md#make-room) before it is urgent. A [limit for how long points are kept](../expiry.md) is
   the only thing that helps for good, because without one, Nova keeps everything.

## When it is over

The line is gone once there is a quarter more space than the limit. The metric `nova_disk_low{limit="warning"}` is then
0.
