# RFC 0012: Full and slow disks

- Status: accepted. [Free space](#free-space), [both limits](#two-limits), and what happens [on a full
  disk](#on-a-full-disk) are implemented in `crates/engine` and `crates/storage`. So is syncing [large files in
  parts](#one-thread-or-two), and [a new log without waiting](#a-new-log-without-waiting) for the old one to be
  synchronized. The [limit on merging](#limiting-merges) isn't built, because [the measurements](#measuring-a-slow-disk)
  don't show a need for it
- Roadmap: Milestones 3 and 8

## Problem

1. Nothing warns before the disk is full.
2. On a full disk, writes fail one by one with `IO`, after trying the disk each time.
3. Nova can't help itself then. Even deleting a segment needs a new manifest, which needs space.
4. Merging has no limit on how much it writes. [RFC 0004](0004-merging-segments.md) found no effect on a fast disk,
   and left slow ones open.

## Goals

- Operators find out before the disk is full, and what to do about it.
- Once it is almost full, writes are refused with one clear error. Reads, checkpoints, and expiry go on.
- A disk with no space left recovers by itself once data expires or somebody makes room.
- Background work doesn't make writes wait for long, also on a slow disk.

## Non-goals

- Slowing down writes gradually before the limit. A write is stored or refused.
- Limits on the size of a database, or deleting data that hasn't expired to make room.
- Quotas for users or groups. The system doesn't report them with the free space, so they only show as failed writes.
- Moving a database to another disk while it runs.

## Free space

### Finding it

The standard library can't tell. [By the policy for dependencies](../policies/dependencies.md), the choices are:

| Choice | For | Against |
| --- | --- | --- |
| **`rustix`, feature `fs`** | `nova-cli` uses it already. Maintained, allowed license | New in the server itself. It has much `unsafe` code, which is its purpose |
| `fs4` | Also Windows | A new crate that uses `rustix` itself |
| `nix` | Also in `Cargo.lock` | Larger for the same call |
| Running `df` | No crate | Starts a process, and its output differs between systems |

Nova uses `rustix`, only on Unix and without its default features. Elsewhere the free space is unknown: there are no
metrics and no limits, and writes are only refused when they fail.

- On Linux, `statvfs` with `f_bavail * f_frsize`. `f_bavail` leaves out what is reserved for root.
- On macOS, `statfs` with `f_bavail * f_bsize`. `statvfs` counts blocks in 32 bits there, which is wrong from 16 TiB on.

Nova looks at the data directory and at `segments`, which can be on another disk, and uses the one with less space.

### Watching it

A thread `nova-disk` looks every second, and once before the database is opened. That takes microseconds, but it can
hang on a network disk. So writes, metrics, and the checkpoint thread never do it themselves, and nothing waits for
this thread, not even closing the database. If the last look is older than 30 seconds, `/status` says so.

For writes, Nova also subtracts what it added to logs since the last look started, so that a fast writer is noticed
without waiting for the next one. Segments don't count there. There is room for them below the second limit.

## Two limits

| Setting | Default | Below it |
| --- | --- | --- |
| `warn_free_disk_bytes` | 5 GiB, but at most 15% of the disk | A warning in the log, `/status`, and a metric |
| `min_free_disk_bytes` | 512 MiB, but at most 5% of the disk | Writes are refused |

Zero turns a limit off. A value that was set is used as it is, without the percentage. If only one of them is set, the
default of the other is adjusted, so that the warning never comes second. If both are set that way, the
server doesn't start.

- **5 GiB** is room for the largest merge, 4 GiB, above the second limit.
- **512 MiB** is room for the segments that wait in memory. Each usually needs far less than its log, and
  about three times as much in the worst case: one point per series, and short names. The log is deleted right after.

Each limit ends at 1.25 times its value, so that a checkpoint or a merge doesn't switch it on and off.

### Refused writes

The code is `DISK_FULL`: "the disk is almost full, with only N bytes left; nothing was written".

- A whole group of writes is refused before any series is created. Acknowledged writes still become durable.
- A write that fails because the disk is full gets the same code instead of `IO`. Clients then need one rule: the disk
  is full, nothing was written, try again later.
- While the free space can't be found out, nothing is refused. Nobody could tell then when there is space again.
- `/health` and `/ready` don't change, for the reasons in [RFC 0006](0006-health-and-metrics.md#what-counts-as-healthy).

## On a full disk

| | Between the limits | Below the second | No space at all |
| --- | --- | --- | --- |
| Reads and queries | yes | yes | yes |
| Writes | yes | `DISK_FULL` | `DISK_FULL` |
| Moving points from memory to disk | yes | yes | one at a time, from the reserve |
| `RETENTION SET` and `REMOVE` | yes | yes | yes, from the reserve |
| `DELETE`, after which the points are hidden | yes | yes | yes, from the reserve |
| Deleting segments without any points left | yes | yes | yes, from the reserve, or [file first](#without-the-reserve) |
| Rewriting segments without expired or deleted points | if there is room | if there is room | no |
| Merging | if there is room | no | no |
| Starting | yes | yes | yes, but see [below](#starting-on-a-full-disk) |

**Room for a merge** means that the free space minus the size of its inputs stays above the second limit. A rewrite frees
space in the end, so it may use half of what is below that limit. Otherwise nothing that was deleted in part could make
room for writes again. The other half is left for segments from memory. If one doesn't fit, a smaller one is tried, and
the rest waits. Both give up while they run if that room is gone, which frees the unfinished file.

[Rollups](0019-rollups.md) may write their values to the same half. Both share it: they look at the space that is left
at that moment, so together they never take more than half of it. The background thread does one after the other, and
rewriting goes first because it leaves more space than before. If the values of rollups have used up the half,
rewriting waits until whole segments have been deleted, which needs no space.

Waiting for room isn't a failure. `/status` mentions it, and Nova looks again every minute.

### Starting on a full disk

A start writes nothing that has to fit, with two exceptions. The first start with replication on stores the identity of
the server and of its stream in `REPLICATION`, with `VOTES` for failover, and begins a log whose changes have positions.
A replica that stopped while it put a copy from its primary in place finishes that at its next start, which notes the
copy in `COPIED` and begins a new log too. A server without a stored identity must never talk to another one, and
opening without it is more complicated than these rare cases deserve. So if one of these doesn't fit, the server first
uses the reserve, if there is one, but only while it holds the lock of the data directory, so that a second server
started on a directory in use by mistake never takes the space of the first. Otherwise it waits: it says once in the log
what failed and how much space is free, and again every five minutes. It answers no clients meanwhile. `/health` stays
healthy, since a restart wouldn't help, `/ready` answers "waiting for room on the disk", and `/status` names what
failed. A stop ends the wait at once.

A failed attempt may have read all the indexes and replayed the logs of a large database before the log with positions
didn't fit, which can take minutes, so the next attempt doesn't simply follow a second later. The server looks at the
free space every second, which costs nothing, and tries again as soon as more is free than when the attempt failed. So
the start goes on within a second of room being made. If nothing was freed, it tries again after as long as the failed
attempt took, at least a second and at most a minute, in case the free space was misread.

Under systemd, the unit that Nova comes with starts it as `Type=exec`: the start counts as done as soon as the program
runs, so `TimeoutStartSec` never ends a start that waits, however long. Redis, whose unit uses `Type=notify` and reports
ready only after loading its data, sets `TimeoutStartSec=infinity` for the same reason.

Every later start finds those files and writes nothing to them. It only synchronizes them, with their directory,
before it uses them: a start that was killed after one of them was put in place, before its directory was synchronized,
leaves it only in the memory of the system, and a loss of power afterwards would bring back the old one, with a term or
a vote that the server had already acted on gone. Synchronizing needs no room.

If deleting whole segments fails because the disk is full, Nova tries again after a second, and waits twice as long
after each further failure, up to an hour. While writes are refused, it tries again every second instead: writes wait
for it, and it writes no more than a manifest. Merges keep waiting longer after each failure, and so does moving points
from memory to disk. Once a deletion made room, both go on at once.

Expired points are looked for every minute as usual, and the delay after changes of the clock or the rules still
applies. A full disk is no reason to delete data by mistake. One rule needs help, though: points are only deleted if
they have also expired compared with the newest point, in case the clock is wrong. If every write is refused, that point
never gets newer, and the disk would stay full. So the timestamps of refused writes count too. If no client
tries to write, nothing more is deleted.

### The reserve

The second limit can't guarantee anything, because other programs use the disk too. So Nova keeps a file `RESERVE` in
the data directory. It takes 5% of the disk, but at most 64 MiB, and consists of random bytes, since some file systems
store zeros in no space.

1. A new log, a checkpoint's segment, the manifest, `RULES`, or [`DELETIONS`](0013-deleting-points.md#files) can't be
   written because the disk is full.
2. Nova deletes `RESERVE` and tries the same step once more.
3. It writes the file again once there is enough space, as below.

The file only exists once the disk fills up: when less is free than the first limit, or so little that the file just
fits above the second one. It is never written if writes would then be refused earlier. So a database on a disk with
much space has no such file, and neither has one without the second limit.

A failed write from a client never uses it. Neither do descriptions of series, because creating a series is a write as
well. 64 MiB is enough for thousands of manifests, and for most checkpoints: a million points took about 4 MiB in
RFC 0004. Another program can take the space between steps 1 and 2. The step then fails as before, and is tried again.
The reserve can also be gone while the server doesn't run. [Without the reserve](#without-the-reserve) says what Nova
does then.

**Why it depends on the disk.** APFS reports free space that can't be used. Once the disk is full, not even an empty
file fits until more than this is free again, so a smaller reserve would free space without any effect:

| Size of the disk | Free when nothing fits | The reserve |
| ---: | ---: | ---: |
| 67 MB | 1.9 MB | 3.4 MB |
| 268 MB | 5.9 MB | 13 MB |
| 1.1 GB | 22 MB | 54 MB |
| 8.6 GB | 34 MB | 67 MB |
| 69 GB | 21 MB | 67 MB |
| 429 GB | 38 MB | 67 MB |

These are single measurements on macOS 26. HFS+ doesn't do this, and other systems were not measured.

This doesn't help where deleting frees nothing at once, such as with snapshots.

### Without the reserve

When the reserve is gone, not even a new manifest may fit. But a segment can only be deleted once the manifest no longer
lists it, so the space it takes can't make room for that manifest, and the disk stays full. So in this case, and only in
this one, Nova deletes the file of a segment first:

1. Deleting whole segments failed because the manifest can't be written for lack of space, and there is no `RESERVE`.
2. Nova picks one segment in which every point has expired, and none was deleted. It decides this right before, with
   the same clock and limits as the deletion, while no rule can change. The delay after changes of the clock and the
   rules applies, and so does the newest point, as for every deletion.
3. The segment leaves what reads see. Its file goes once no read, backup or copy for a replica uses it anymore. The copy
   of its index stays.
4. Nova writes the manifest without the segments again. If that still fails, it goes on with the next segment.

Until the manifest no longer lists it, the segment counts as one that can't be read, also after a restart. The copy of
its index then says what it had. If that copy is intact and shows that every point has expired, the next deletion
removes the segment from the manifest, with the others, and deletes the copy. If the copy is damaged or missing, or it
shows points that haven't expired, nothing more is deleted, as for any segment that can't be read.

A merged segment can take the last space before the manifest that lists it is written. Then that manifest never fits,
and Nova tries it before anything else, so nothing would be deleted. In this case, and again only without `RESERVE`,
Nova gives up the merged segment and deletes its file, if no copy of a new manifest can be in place yet. The segments
it was merged from stay as they are. If a copy can be in place, the manifest has to be written again first, as before.
That attempt then only deletes, as above, and merging waits as after any failure, so that it doesn't fill the disk
again at once.

A replica decides on its own, as for every deletion: by its own files, and never later than the primary's clock allows.
Nothing about it goes to other servers. On a full disk of its own, it takes the same steps.

**The limit can grow in between.** Between steps 3 and 4 is usually a moment. It lasts longer if a read still uses the
file, the manifest still doesn't fit, or the server stops before step 4. If the limit for these points is made longer
in that time, the points are gone although the new limit would keep them. Nothing that had not expired by then is lost.
The segment counts as one that can't be read until the new limit lets its points expire too, and nothing else is deleted
until then. Setting the limit back ends that at once.

## Background work

### One thread or two

**One thread stays.** A checkpoint already goes first during a merge: the merge looks for one after every block. Writes
only wait for the thread if one step takes longer than memory needs to fill up. With the
[measured rates](../../benchmarks/results/2026-12-13-durability-modes/README.md) for batches of 37 points, and 32 bytes
for each point in memory, 1 GiB lasts about 2 minutes with `group` and 10 seconds with `fast`.

**Large files are synced in parts.** Each 4 MiB of a segment are synced once they are written, and the file once more at
its end. Redis does this for its snapshots and when it writes its log again, also every 4 MiB. Without it, a large part
of a merged segment was still only in the system's memory at the end. Syncing the log then took as long as writing all
of that, and with `fast`, [writes wait](0007-durability-modes.md#what-fast-promises) once the log is a second behind.
[The measurements](#measuring-a-slow-disk) show waits of 51 seconds without it.

**When to change this:** if `nova_memory_wait_seconds_total` grows on a slow disk while segments wait more than 10
seconds for their checkpoint (`nova_checkpoint_wait_seconds`). Then only writing merged files moves to a second
thread. The first one stays the only one that changes the manifest, the store, and the index.

### Limiting merges

This isn't built. Since large files are synced in parts, [the measurements](#measuring-a-slow-disk) don't show a need
for it.

`max_merge_bytes_per_second` counts bytes written by merges and by rewrites for expiry. Checkpoints are never limited.

**A fixed limit isn't safe.** Every point is merged two to three times until its segment is finished, so merges have to
write a multiple of what comes in. This is the largest number of unfinished segments in a simulation of the merge
policy, on a disk with 200 MiB/s and without expiry:

| New segments | No limit | Fixed 4 MiB/s | Fixed 16 MiB/s | 16, doubled for each waiting merge |
| --- | ---: | ---: | ---: | ---: |
| 4 MiB every 10 s | 22 | 66 | 22 | **22** |
| 4 MiB every 2 s | 22 | 67 | 75 | **33** |
| 4 MiB every 0.3 s, for 4 minutes | 46 | not run | 134, still rising | **66** |
| 16 MiB every 2 s | 15 | 851 | 48 | **26** |
| 16 MiB every 1 s | 15 | 1,178 | 217 | **33** |

So the limit is `16 MiB/s * 2^n`, where `n` is how many more merges the policy would return after the running one. From
4 waiting merges on, there is no limit. If the disk itself is too slow, segments pile up with or without a limit, and
`nova_merge_waiting_bytes` shows it.

### Measuring a slow disk

[`scripts/slow_disk.sh`](../../scripts/README.md#slow-disks) puts the same load on servers with different background
work: only checkpoints (B), and checkpoints and merges (C). On Linux it can limit the speed of the disk, for the log and
for background work together.

These are the waits of writes in milliseconds on 2026-12-24, with 500 requests of 20 points per second and `fast`, on
GitHub's machines. Each is the middle of three runs of 5 minutes:

| Disk | Large files synced | 99% without merges | 99% with merges | Longest without merges | Longest with merges |
| --- | --- | ---: | ---: | ---: | ---: |
| 20 MB/s, 200 operations/s | at the end | 0.47 | 47,609 | 21 | 51,409 |
| | in parts | 0.69 | **0.74** | 19 | **215** |
| 125 MB/s, 3,000 operations/s | at the end | 0.75 | 828 | 15 | 2,414 |
| | in parts | 0.86 | **4.4** | 223 | **378** |
| No limit | at the end | 0.82 | 0.74 | 15 | 91 |
| | in parts | 0.47 | **0.43** | 19 | **22** |

Every row is from another machine, so small differences mean nothing. The machine for 125 MB/s in parts was slower than
the others without merges too. The largest merged segment had about 1,160 MiB, but only 845 MiB for 20 MB/s in parts and
for no limit at the end.

Merges take longer in parts: 9% at 125 MB/s, for the same number of bytes, and about 11% for each byte at 20 MB/s.

A limit on merges would be worth it if it brought C clearly closer to B. With files synced in parts, 99% of writes wait
hardly longer with merges on the slowest disk. What is left is that a few writes wait for some tenths of a second.

### Giving way to the log

This was built and measured, and left out. After each part, a merge waited until the log's writes and syncs that were
under way had ended, unless merges fell behind or memory or the disk ran short. It counted the time in
`nova_merge_paused_seconds_total`.

With `fast`, merges almost never met log work at the end of a part: they waited at most 0.13 seconds in a run with
about 200 seconds of merging, at 20 MB/s and without a limit. The waits of writes were the same as without it, within
what differs between machines. The middle of three runs in milliseconds, from two pairs of runs on 2026-12-24:

| Disk | Pair | 99% without | 99% with | Longest without | Longest with | Merging without | Merging with |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 20 MB/s, 200 operations/s | 1 | 0.52 | 1.77 | 238 | 246 | 187 s | 199 s |
| | 2 | 0.88 | 14.98 | 198 | 263 | 185 s | 208 s |
| 125 MB/s, 3,000 operations/s | 1 and 2 | 0.63 | 0.48 | 20 | 19 | 92 s | 96 s |
| No limit | 1 | 18.04 | 0.76 | 244 | 159 | 128 s | 90 s |
| | 2 | 0.71 | 0.78 | 30 | 17 | 83 s | 90 s |

The machines were the cause where a column stands out. The one at 20 MB/s with the change in the second pair was slow
without merges too, with 2 to 3 ms for 99% of writes, and so was the one without a limit and without the change in the
first pair. At 125 MB/s, each pair had one machine whose disk was slower than the limit, so these two runs are from
different pairs.

It wasn't measured with `always` or `group`, where every write waits for a sync and could meet a merge's part more
often.

### Parts that follow the disk

At 20 MB/s, the longest waits of writes were 200 to 250 ms, about ten times in five minutes, and the 99th percentile
stayed below 2 ms. Each came when a full segment in memory was sealed and a new log started. That syncs three times
while writes wait: the end of the old log, and the new file with its directory. If a part of a merge is on its way to
the disk at that moment, these syncs wait for it: 4 MiB at 20 MB/s take 210 ms. Giving way can't help, since it acts
only between parts.

Redis syncs every 4 MiB, a fixed size, when it writes its log again or saves a snapshot (`REDIS_AUTOSYNC_BYTES`, and
`aof-rewrite-incremental-fsync` and `rdb-save-incremental-fsync`, both on by default). On Linux, it starts writing each
4 MiB with `sync_file_range` and then waits for the 4 MiB before, so up to 8 MiB can be on their way. Redis does this
for a few large files now and then, and starts a new log only for a rewrite. Nova merges much more often, and
starts a new log with every segment, so the time of one part counts for writes more often.

**Tried and left out:** parts whose size followed from how long the last one took on the same disk, aiming at 50 ms,
between 256 KiB and 4 MiB, halving at most after a slow part and growing back by an eighth after a fast one. It had to
make the longest waits at 20 MB/s clearly shorter, with merges at most about 10% longer, and change nothing on fast
disks. Measured on 2026-12-24 against the same script without it, the middle of three runs and one with `always`:

| Disk | | 99% of writes, without and with | Longest write, without and with | Seconds with a wait over 100 ms | Merging |
| --- | --- | ---: | ---: | ---: | ---: |
| 20 MB/s | `fast`, with merges | 0.38 and 7.05 ms | 233 and 248 ms | 12–19 and 7–18 | 267 and 167–184 s |
| | `always`, without merges | 0.81 and 938 ms | 16 and 1,378 ms | 0 and 179 | |
| 125 MB/s | `fast`, with merges | 0.17 and 0.15 ms | 18 and 27 ms | 0 and 0 | 121 and 140 s |
| | `always`, with merges | 1.43 and 13.17 ms | 18 and 54 ms | 0 and 0 | |

The longest wait at 20 MB/s didn't get shorter, and fast disks got slower. The runs with `always` show why: the time of a
sync includes the time it waits behind other syncs, such as those of the log for every write. So a busy log made the
parts small, small parts need more syncs for the same bytes, and a disk with a limit on operations per second, as most
disks in the cloud have, then had even less time for the log. The two machines differed too, so the numbers are not
exact, but none of them meets the condition. Parts stay at a fixed 4 MiB, as in Redis.

### A new log without waiting

This is built, except for one part: log N+1 isn't created ahead of time, but at the switch. So the syncs of the new file
and of its directory still happen while writes wait, and only that of the old log, which can have the most to write,
doesn't. For the same reason, the position is durable with the start of log N+1 for now.

Before, a new log started with three syncs while writes waited for the lock of the log: the old log with its end, the
new file with its start, and the directory with its name. Each can wait behind a part of a merge on its way to the disk.

**What Redis does.** Redis starts a new file of its log only when it rewrites the log. In `openNewIncrAofForAppend` it
opens the new file without syncing it, writes its list of files with a sync, a rename and a sync of the directory, and
hands the sync and close of the old file to its background thread. With `appendfsync everysec`, every sync of the log
runs in that thread. A write waits only when a sync is still running and is more than 2 seconds late, and then it is
written anyway and counted in `aof_delayed_fsync`. With `always`, it syncs before answering, while all clients wait.

**The change.**

- Not built: the background thread creates log N+1 ahead of time, with its start, the sync of the file and of the
  directory, as soon as log N takes writes. That's two of the three syncs out of the lock. A start already treats an
  empty log at the end as part of the open one.
- Under the lock, the switch writes the end of log N without a sync. Log N+1 begins with its position.
- The thread that syncs the log syncs log N through its end, then adds the mark below to log N+1. Writes with `fast`
  no longer wait for the switch, and they are the ones whose longest waits of 200 to 250 ms come from it. Writes with
  `always` and `group` wait for the mark as they wait for any sync.

**What a crash can leave.** The order of the syncs doesn't decide the order on the disk: once a write is in the
system's memory, the system may write it whenever it likes. So after a power loss, log N can end short or torn while log
N+1 has whole writes. A start has to tell that from damage, and never confuse the two.

**The mark.** As soon as log N is durable through its end, a frame is added to log N+1 that names log N, its salt and
its length. Writes before the mark may have come before log N was durable. Writes after it came later.

**The start of log N+1 says so too.** Log N+1 begins with another kind of mark that names log N the same way, durable
with the start of the file, before the file has its name. Only a log with that mark can have taken writes before log N
was durable. Earlier versions, and a switch that has to make log N durable at once after a failure, confirm writes in a
new log without any mark, after a log without an end. A start keeps such a log whatever log N looks like.

- A write in log N+1 counts as synced, for `always` and `group` and for replicas, only once log N+1 is synced through
  the mark. Until then, log N+1 has nothing that anybody was told is safe.
- A start that finds the mark expects log N whole through the length that it names. If log N is shorter or damaged
  there, it was damaged after it was durable, and the rules for [damaged logs](../OPERATIONS.md#a-damaged-log) apply as today.
- A start that finds no whole mark, but the mark at the start, treats log N as the last log is treated today: it ends at its last whole write. If
  that is its end, nothing is missing, and log N+1 is read too. Otherwise log N+1 is removed with all its writes. None
  of them was confirmed with `always` or `group`, and with `fast` they are within what may be lost: writes wait once
  the oldest unsynced one is `max_unsynced_ms` old, and the switch doesn't change that clock.

Four cases need care:

1. **Rot in log N, and no mark in log N+1.** Log N can hold confirmed writes from before its end while the mark isn't
   durable yet. They are protected by log N's own marks of what was synchronized, as in any log today: damage before
   the last of them stays damage, also without a mark in log N+1, and then log N+1 is not removed. Only what comes after
   that mark can be a torn end.
2. **A crash during the start that removes log N+1.** The order is: remove log N+1, synchronize the directory, and only
   then cut log N at its last whole write or add to it. The other way round, a second power loss could leave a shorter
   log N that looks whole beside a log N+1 that doesn't belong to it.
3. **Log N is whole, and log N+1 has no mark**, so log N+1 is read too. Before the start confirms anything or serves a
   replica, it synchronizes log N and writes the mark.
4. **Log N is gone, and the mark in log N+1 names it.** That's normal if the manifest begins after log N, since a
   checkpoint retired it, and a missing log otherwise. The same holds for logs that a backup keeps, and for `restore
   --logs`, which reads them one after the other. The mark says nothing about points.

**What a start removes has gone nowhere else.**

- Replicas: they are sent what is synced, and log N, which is no longer the log that takes writes, counts as synced only
  as far as it is. Today every log but the newest is sent whole, which would no longer hold. Log N+1 is sent only
  through the mark.
- Segments: the points of log N are sealed at the switch, and the background thread writes them to a segment only once
  log N is durable. Points of log N+1 are sealed only at the next switch, which waits for the mark.
- Rollups: they read points in memory too, but their values are written to the log after those points, and the
  manifest records a round only after `sync_log`. That now means synced through the mark, so a round's values never
  outlive the points that they came from.

**Positions.** The end of log N and the position at the front of log N+1 are both written unsynced, so a start can find
one without the other. Log N counts: its own position and its changes say where it ends. If log N+1 is kept, its
position has to be the same, or it is damage. If it is removed, its position goes with it, and nothing after it reached
a replica.

**Earlier versions.** The mark is a kind of mark that they don't know. They don't take it for damage: they stop with
"the log has records from a newer version of Nova", and change nothing. A start of the version before the mark would
also not know to remove log N+1 after a torn log N. Once a version with the mark is released, `NEEDS` names it before the
first mark, as [RFC 0023](0023-upgrades.md) requires, so that earlier versions refuse to open the database with a clear
message. No version has been released yet, so nothing needs that now. Replicas don't get the mark, which isn't a change.

**A failed sync of log N.** Some systems drop what they failed to write and report success the next time. So after one
failure, log N never gets the mark, and nothing in log N+1 is confirmed. Its points go to a segment as after any failed
sync, and once the manifest begins after log N, a start no longer looks at it, and writes are confirmed again. Until
then writes are refused with the error of the failure: `DISK_FULL` if the disk was full, so that a client frees space
and tries again, as on any full disk. A start without the mark could otherwise find log N torn and remove log N+1 with
writes that were confirmed.

**A full disk.** Log N+1 is created with the reserve, as every new log is, so a full disk never stops a
switch. There is at most one log ahead: the switch to log N+2 waits for the mark in log N+1. If log N takes minutes to
sync, log N+1 takes writes until then, beyond its usual size, and memory decides when writes wait, as today.

**The first test.** `power_loss.rs` loses any part of what isn't synchronized, in each file on its own: everything, half
of what was added, zeros, or a mix of pages, in every combination for up to three files. So log N short with log N+1
whole is among its states. It also loses power again during a start that removes log N+1. Before any speed is
measured, it has to find three mistakes made on purpose: a switch without the mark, writes confirmed before the mark is
synced, and log N cut before log N+1 is removed.

What the tests found, on branch `log-switch`:

- `power_loss.rs` waited for the background after every step, so the background always made log N durable before the
  next write. In about 8,700 states after a loss of power, no start removed log N+1. A step now starts a new log and
  writes at once, and the test checks that a start did remove log N+1.
- The runs with a full disk have to reach a switch that makes log N durable at once, after a failed write, and fail if
  none does, so that this case can't drop out unseen.
- **A switch without the mark** fails the test of lost pages: steps that were synchronized are gone.
- **Writes confirmed before the mark is synced** passed `power_loss.rs`, for the same reason. A unit test now blocks the
  background and checks that a write with `group` comes after the mark, and fails with this mistake.
- **Log N cut before log N+1 is removed** loses nothing, and no test can find it. A cut log has no mark at its end, so a
  start trusts it only as far as its last whole write, and removes a log N+1 that a second loss of power brought back.
  The order of case 2 is kept anyway, since it costs nothing.
- **A mark that isn't synced, a failed write, and confirmed writes after it**: a switch that has to synchronize log N at
  once, after a failure, used to leave log N+1 without a mark, and a start would have removed it with its confirmed
  writes. A unit test covers it, with the mark kept and with it lost.
- **Logs of earlier versions**, read in review: they confirm writes in log N+1 after a log N without an end, and have no
  mark at all. A start would have removed log N+1. Log N+1 now says from its start that it follows log N, and only such
  a log is removed. The same holds for a switch that synchronizes log N at once, which therefore names log N nowhere: a
  failure can have cost log N a part that a start cuts, while a mark would say that it is whole. A unit test builds the
  logs of an earlier version, and fails without the change.
- **A synchronization of log N that fails once and then reports success**, read in review: the next one wrote the mark,
  and writes were confirmed on top of the gap. Log N now never gets the mark after a failure. A unit test drops what
  the failed synchronization would have written, and fails without the change.

The plan was to measure it as above before using it: the longest wait at 20 MB/s has to get clearly shorter, and fast
disks must not get slower. It is in use, and this document has no numbers for it yet.

### Reads, and syncs for every write

Since 2026-12-24, `scripts/slow_disk.sh` also has a client that reads the latest points of one series after another
during every run, and runs each server once more with `always`, at 100 requests per second. The reader takes a core, so
merges took longer than in the runs above. In milliseconds, the middle of three runs, and one run for `always`:

| Disk | | 99% of writes | Longest write | 99% of reads | Longest read |
| --- | --- | ---: | ---: | ---: | ---: |
| 20 MB/s, 200 operations/s | `fast`, without merges | 0.17 | 16 | 0.25 | 16 |
| | `fast`, with merges | 0.38 | 233 | 0.19 | 21 |
| | `always`, without merges | 0.81 | 16 | 0.19 | 15 |
| | `always`, with merges | **54** | 264 | 0.15 | 15 |
| 125 MB/s, 3,000 operations/s | `fast`, without merges | 0.17 | 22 | 0.35 | 21 |
| | `fast`, with merges | 0.17 | 18 | 0.23 | 19 |
| | `always`, without merges | 1.36 | 19 | 0.24 | 15 |
| | `always`, with merges | 1.43 | 18 | 0.18 | 17 |

**Reads of recent points don't wait for merges.** They come from memory. One read in one run waited 121 ms.

**Reads of older points from the disk** are measured since a later change: another client reads about 100 points of a
random prepared series at a random time, in every run. Their numbers are in the next table.

**With `always`, merges cost writes on a slow disk.** Every write waits for a sync, and every sync can wait for a part
of a merge, so 99% of writes waited up to 54 ms at 20 MB/s, against 0.81 without merges. At 125 MB/s there was no
difference. Without a limit, the machine was too uneven to say anything: with `always` and without merges, 99% of
writes waited 296 ms.

### `group`, and reads of older points

Run 51584981734 at c3457e41 added a run with `group`, at 500 requests per second from 64 clients, and the client that
reads older points from the disk. In milliseconds, 99% and the longest, the middle of three runs for `fast` and one run
for the others:

| Disk | | Writes | Reads of recent points | Reads from the disk |
| --- | --- | ---: | ---: | ---: |
| 20 MB/s, 200 operations/s | `fast`, without merges | 0.31, 178 | 0.33, 114 | 0.34, 114 |
| | `fast`, with merges | 36, 266 | 0.32, 194 | 0.35, 194 |
| | `group`, without merges | 253, 459 | 0.32, 22 | 0.33, 22 |
| | `group`, with merges | 288, 751 | 0.31, 22 | 0.34, 192 |
| | `always`, without merges | 1,295, 1,759 | 0.22, 18 | 0.32, 18 |
| | `always`, with merges | 1,494, 2,065 | 0.26, 22 | 0.32, 22 |
| 125 MB/s, 3,000 operations/s | `fast`, without merges | 0.32, 20 | 0.42, 18 | 0.41, 18 |
| | `fast`, with merges | 0.37, 23 | 0.38, 23 | 0.43, 25 |
| | `group`, without merges | 3.9, 23 | 0.44, 18 | 0.43, 17 |
| | `group`, with merges | 3.8, 22 | 0.39, 20 | 0.45, 20 |
| | `always`, without merges | 2.8, 16 | 0.29, 16 | 0.39, 16 |
| | `always`, with merges | 2.8, 16 | 0.32, 15 | 0.41, 15 |

**At 20 MB/s, `always` no longer kept up.** 99% of its syncs took less than 100 ms, but at 100 requests per second
they queued, and 99% of writes waited 1.3 to 1.5 seconds, against 0.81 and 54 ms in the runs above. In the same way,
`fast` with merges waited 36 ms for 99% of writes, against 0.38. The only change in the load is the client that reads
older points from the disk, which competes for the disk's 200 operations per second. That is the likely cause, but it
is **not proven**: the next slow-disk run adds a round of `always` without that client.

**`group` waits for a sync of its own**, so at 20 MB/s 99% of writes waited about 250 to 290 ms. At 125 MB/s it was
4 ms, close to `always`.

**Reads don't wait for writes.** At 20 MB/s, 99% of reads from the disk took 0.35 ms or less, also with `always`.
Their longest waits, up to 194 ms, came with merges, as with reads of recent points.

Without a limit, the machine was again too uneven: `always` waited 3.8 ms for 99% of writes without merges and 7.3 ms
with them, `group` 3.3 and 12.5 ms.

## Failure modes

- **Free space can't be found out.** The last numbers stay, `/status` names the reason, and the log has one
  line about it. Nothing else changes.
- **The disk hangs.** The thread hangs with it. `/status` gives the age of the last numbers.
- **The disk has less space than a limit when the server starts.** The server starts, with a warning. Below the second
  limit, it refuses writes from the beginning.
- **`segments` is on another disk.** The reserve is in the data directory, so it doesn't help if only that disk is full.
  Deleting the files of expired segments first still does.

## Compatibility

No file format changes. Databases that were opened with this version can be opened with earlier ones, which ignore
`RESERVE`. New lines appear in `/status`, and new metrics.

**A server that is almost out of space after an upgrade refuses writes that the old version
accepted.** The release notes must say so, and that `min_free_disk_bytes = 0` turns it off.

## Observability and security

| Metric | Type | Meaning |
| --- | --- | --- |
| `nova_disk_free_bytes`, `nova_disk_size_bytes` | gauge | The disk with the database. Missing if unknown |
| `nova_disk_limit_bytes` | gauge | Both limits in use, by `limit`: `warning` or `minimum`. 0 if turned off |
| `nova_disk_low` | gauge | Whether a limit applies, by `limit`. Alert on this one |
| `nova_log_file_bytes` | gauge | Size of all logs |
| `nova_merge_waiting_bytes`, `nova_merges_waiting` | gauge | What the remaining merges would read if no new segments came, and how many there are |
| `nova_merge_limit_bytes` | gauge | Not built, like the limit: bytes per second that merges can write now |
| `nova_merge_paused_seconds_total` | counter | Not built, like the limit: time that merges waited for it |

None of this contains names or values from clients. The status address shows how large the disk is, and has no password.

## Testing

- Values around each limit, up and down, so that the state doesn't flap, and the defaults for disks of any size.
- A look that fails, and one that never returns. Closing the watch doesn't wait for it.
- A real server whose limits are above any disk's size has to report both, and refuse writes but answer reads.
- The random test of expiry also gets random free space, and steps that fail because the disk is full. Nothing
  acknowledged may be missing, and refused writes must leave nothing.
- Every step that can use the reserve fails once, and must succeed then.
- Without the reserve: the files of expired segments make room for the manifest. The process ends after a file went and
  after the manifest changed, and the next start removes the rest. A missing or damaged copy of the index, or a point
  that hasn't expired, stops this. A replica does it by its primary's clock, and a backup keeps the files it copies.
  While writes are refused, Nova tries again within a second, but moving points to disk keeps its own pace. The power
  is lost before and after the file goes, and before and after the manifest: every start removes the rest by itself.
- The power is lost after the disk was full, from each synchronization on that the engine does, with and without a
  reserve. What could not be synchronized counts as lost, even if a later attempt succeeds. Everything confirmed must
  still be there.
- A server on a really full disk: fill it, read, start the server again with a shorter limit, and wait until it accepts
  writes. This needs a small disk of its own, which `NOVA_TEST_DISK` names. CI creates one in memory. On macOS,
  the test creates an image of 64 MB with APFS. The disk fills up while the server writes, until a write is refused,
  and also while the server is stopped, with and without `RESERVE`.

## Decisions

Accepted on 14 December 2026: both limits are on by default with these values, the reserve takes up to 64 MiB, and writes
that fail because the disk is full get `DISK_FULL`. The cost of the second limit is that writes stop while there is still
some space.

## Open questions

- What is the default limit on merging? This needs the measurements.
