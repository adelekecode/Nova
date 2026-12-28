# When the disk is full

Nova stops accepting writes before the disk is really full. **Nothing that was confirmed is lost, and reading goes on.**
This guide shows how to notice it early, what to do, and how to practice it once.

## Notice it early

Nova has two limits. Both are [settings](settings.md), and their defaults fit most disks:

| Free space is below | What happens |
| --- | --- |
| 5 GiB, or 15% of a small disk | A warning in the log and in `/status` |
| 512 MiB, or 5% of a small disk | Writes are refused with `DISK_FULL` |

Give Nova an address for questions about itself. It is off by default, and also a [setting](settings.md),
`status_listen`:

```bash
nova-server --status-listen 127.0.0.1:7423
```

Let your monitoring read `http://127.0.0.1:7423/metrics` and alert on `nova_disk_low`, which is 1 below a limit. Without
monitoring, look from time to time:

```bash
curl -s http://127.0.0.1:7423/status
```

[With Docker, or from another machine](../OPERATIONS.md#monitoring), it needs a little more.

Lines that start with `problem:` say what is wrong, and name [the page](problems/README.md) that helps.

## Make room

You don't have to stop Nova for this. Go through the list until writes work again:

1. **Delete what doesn't belong to Nova,** such as old logs, downloads, or copies of databases. `df -h` shows how full
   each disk is, and `du -sh *` what takes the space in a directory. **Never delete files from Nova's data directory
   yourself.**
2. **Keep points for a shorter time.** [Set a limit](expiry.md), for example `nova-cli RETENTION SET cpu 30d`. With
   `EXPLAIN` in front, it only says how many points that would remove. Nova waits 10 minutes before it deletes anything,
   in case it was a mistake, and looks for expired points once a minute.
3. **[Delete](deleting.md) what nobody needs,** such as series from a test.
4. **Make the disk larger,** or move to a larger one as below.

Steps 2 and 3 also work if the disk is completely full, and hide the points at once. Files in which no point is needed
anymore are then removed, which takes no space. Files with points that are still needed have to be written again without
the others, and that needs as much free space as the file has now. If there isn't enough, `/status` says so, and Nova
goes on by itself once you have made room in another way:

```text
problem: the disk has too little space to merge segments or to clean them of expired or deleted points; segments without any points left are still deleted; see docs/guides/problems/waiting-for-room.md
```

So a shorter time usually helps, because old points are together in files. Deleting one series of many often doesn't,
because its points are spread over all files.

Nova accepts writes again by itself, once there is a quarter more space than the limit. Clients that got `DISK_FULL`
should send the same points again later. Nothing of a refused write was stored.

## Move to a larger disk

Stop the server, copy the data directory, and start with the new path:

```bash
cp -a nova-data /mnt/larger/nova-data
nova-server --data-dir /mnt/larger/nova-data
```

**As a service,** Nova may only write in `/var/lib/nova`. Copy as root with `cp -a`, which keeps the owner, and allow
the new directory with `sudo systemctl edit nova-server`:

```ini
[Service]
ReadWritePaths=/mnt/larger/nova-data
```

Check with `nova-cli INFO` that the number of points is the same as before. Change `data_dir` in your settings, and only
then delete the old directory.

## Practice it once

You can see all this without a full disk, by setting the limit higher than the space that you have. Use an empty
directory, and not your real data:

```bash
nova-server --data-dir ./practice --min-free-disk-bytes 100000GiB --status-listen 127.0.0.1:7423
```

```text
$ nova-cli WRITE cpu now 42.5
ERR DISK_FULL the disk is almost full, with only 18233688064 bytes left; nothing was written
$ curl -s http://127.0.0.1:7423/status | grep problem
problem: writes are refused because the disk is almost full: 18233688064 bytes are left, and it takes 134217728000000 (min_free_disk_bytes and a quarter); see docs/guides/problems/disk-full.md
$ curl -s http://127.0.0.1:7423/metrics | grep nova_disk_low
...
nova_disk_low{limit="minimum"} 1
$ nova-cli PING
PONG
```

Start it again without `--min-free-disk-bytes`, and the same write works:

```bash
nova-server --data-dir ./practice --status-listen 127.0.0.1:7423
```

```text
$ nova-cli WRITE cpu now 42.5
OK
```

## How much space do you need?

A point takes 2 to 7 bytes on disk for typical data: its time and value 1.4 to 2, or about 6 if values have all their
digits, and the rest is for the names of series, which count more with fewer points in each. With 1,000 points per
second, that is 5 to 18 GB for 30 days. [Plan memory, disk, and processors](capacity.md#disk) calculates it for your
data. Keep 10 GB free on top of that: Nova merges small files into larger ones, and needs room for a new file of up to 4
GiB meanwhile.

[Disk space](../OPERATIONS.md#disk-space) in the reference has the details.
