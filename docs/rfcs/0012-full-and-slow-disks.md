# RFC 0012: Full and slow disks

- Status: proposed. [Finding free space](#finding-it) and the warnings are implemented in `crates/engine` and
  `crates/storage`; `nova_checkpoint_wait_seconds` and the script for measuring a slow disk too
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

Once writes are refused, Nova will also subtract what it wrote itself to logs and segments since the last look, so that
a fast writer is noticed without waiting for the next one.

## Two limits

| Setting | Default | Below it |
| --- | --- | --- |
| `warn_free_disk_bytes` | 5 GiB, but at most 15% of the disk | A warning in the log, `/status`, and a metric |
| `min_free_disk_bytes` | 512 MiB, but at most 5% of the disk | **So far:** another warning. **Planned:** writes are refused |

Zero turns a limit off. A value that was set is used as it is, without the percentage. If only one of them is set, the
default of the other is adjusted, so that the warning never comes second. If both are set that way, the
server doesn't start.

- **5 GiB** is room for the largest merge, 4 GiB, above the second limit.
- **512 MiB** is room for the segments that wait in memory. Each usually needs far less than its log, and
  about three times as much in the worst case: one point per series, and short names. The log is deleted right after.

Each limit ends at 1.25 times its value, so that a checkpoint or a merge doesn't switch it on and off.

### Refused writes (planned)

The code is `DISK_FULL`: "the disk has only N bytes left; nothing was written".

- A whole group of writes is refused before any series is created. Acknowledged writes still become durable.
- A write that fails because the disk is full gets the same code instead of `IO`. Clients then need one rule: the disk is
  full, nothing was written, try again later.
- `/health` and `/ready` don't change, for the reasons in [RFC 0006](0006-health-and-metrics.md#what-counts-as-healthy).

## On a full disk (planned)

| | Between the limits | Below the second | No space at all |
| --- | --- | --- | --- |
| Reads and queries | yes | yes | yes |
| Writes | yes | `DISK_FULL` | `DISK_FULL` |
| Moving points from memory to disk | yes | yes | one at a time, from the reserve |
| Deleting whole expired segments | yes | yes, at once | yes, from the reserve |
| `RETENTION SET` and `REMOVE` | yes | yes | yes, from the reserve |
| Rewriting segments for expiry, and merging | if there is room | no | no |
| Starting | yes | yes | yes |

**Room for a rewrite or a merge** means that the free space minus the size of its inputs stays above the second limit.
Otherwise a smaller one is tried, and the rest waits. A merge that is running gives up when the second limit is
reached, which frees its unfinished file.

Expiry doesn't wait for the next regular look at expired points then. The delay after changes of the clock or the rules
still applies, because a full disk is no reason to delete data by mistake.

### The reserve

The second limit can't guarantee anything, because other programs use the disk too. So Nova keeps a file `RESERVE` of
64 MiB in the data directory, written with random bytes, since some file systems store zeros in no space.

1. The manifest, `RULES`, `DESCRIPTIONS`, a new log, or a checkpoint fails because the disk is full.
2. Nova deletes `RESERVE` and tries the same step once more.
3. It writes the file again once the free space is 64 MiB above the point where writes are accepted again.

A failed write from a client never uses it. 64 MiB is enough for thousands of manifests, and for most checkpoints: a
million points took about 4 MiB in RFC 0004. Another program can take the space between steps 1 and 2. The step
then fails as it does now, and is tried again.

This doesn't help where deleting frees nothing at once, such as with snapshots.

## Background work (planned)

### One thread or two

**One thread stays.** A checkpoint already goes first during a merge: the merge looks for one after every block. Writes
only wait for the thread if one step takes longer than memory needs to fill up. With the
[measured rates](../../benchmarks/results/2026-12-13-durability-modes/README.md) for batches of 37 points, and 32 bytes
for each point in memory, 1 GiB lasts about 2 minutes with `group` and 10 seconds with `unsafe`.

**The risk is the sync at the end of a large merge.** On Linux, a large part of a 4 GiB file can still be only in the
system's memory then. A disk with 20 MB/s needs more than a minute for 2 GiB, and nothing can interrupt that. So this
has to be measured. `nova_checkpoint_wait_seconds` shows it in operation.

**When to change this:** if `nova_memory_wait_seconds_total` grows on a slow disk while segments wait more than 10
seconds for their checkpoint, even if large files are synced in parts. Then only writing merged files moves to a second
thread. The first one stays the only one that changes the manifest, the store, and the index.

### Limiting merges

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
work: none (A), only checkpoints (B), and checkpoints and merges (C). On Linux it can limit the speed of the disk, for the
log and for background work together. Run D will add the limit on merges, with and without syncing large files in parts.

The limit is worth it if D is clearly closer to B than C is. If C is no worse than B on the slowest disk, the limit
should stay off by default.

## Failure modes

- **Free space can't be found out.** The last numbers stay, `/status` names the reason, and the log has one
  line about it. Nothing else changes.
- **The disk hangs.** The thread hangs with it. `/status` gives the age of the last numbers.
- **The disk has less space than a limit when the server starts.** The server starts, with a warning.

## Compatibility

No file format changes. Databases that were opened with this version can be opened with earlier ones, which ignore
`RESERVE`. New lines appear in `/status`, and new metrics.

Once writes are refused, **a server that is almost out of space after an upgrade refuses writes that the old version
accepted.** The release notes must say so, with the setting that turns it off.

## Observability and security

| Metric | Type | Meaning |
| --- | --- | --- |
| `nova_disk_free_bytes`, `nova_disk_size_bytes` | gauge | The disk with the database. Missing if unknown |
| `nova_disk_limit_bytes` | gauge | Both limits in use, by `limit`: `warning` or `minimum`. 0 if turned off |
| `nova_disk_low` | gauge | Whether a limit applies, by `limit`. Alert on this one |
| `nova_log_file_bytes` | gauge | Size of all logs |
| `nova_merge_waiting_bytes`, `nova_merges_waiting` | gauge | Planned: what has to be written until nothing is left to merge |
| `nova_merge_limit_bytes` | gauge | Planned: bytes per second that merges can write now |
| `nova_merge_paused_seconds_total` | counter | Planned: time that merges waited for the limit |

None of this contains names or values from clients. The status address shows how large the disk is, and has no password.

## Testing

- Values around each limit, up and down, so that the state doesn't flap, and the defaults for disks of any size.
- A look that fails, and one that never returns. Closing the watch doesn't wait for it.
- A real server whose limits are above any disk's size has to report both, and still store writes.

Planned, with refused writes:

- The random test of expiry also gets random free space, and steps that fail because the disk is full. Nothing
  acknowledged may be missing, and refused writes must leave nothing, not even a series.
- Every step that can use the reserve fails once, and must succeed then.
- A server on a really full disk: start it, read, set a shorter limit, and wait until writes are accepted again.

## Open questions

- Should both limits stay on by default, with these values? They are starting values and not measured. The cost of the
  second one will be that writes stop while there is still some space.
- Is a reserve of 64 MiB in every data directory acceptable? Without it, a disk with no space left needs help by hand,
  because not even expired data can be deleted.
- Should writes that fail now with `IO` because the disk is full get `DISK_FULL`?
- What is the default limit on merging? This needs the measurements.
