# Segments can't be read

```text
problem: 1 segment can't be read, so answers lack its points. Nothing says which series it had; see docs/guides/problems/segments-missing.md
problem: the segment ./nova-data/segments/00000000000000000017.seg, tried for 30 hours: given up at about 2026-12-31 14:00:00 UTC unless it can be read by then, and its points then count as lost. To keep them, put the file back, or restore a backup; see docs/guides/problems/segments-missing.md
```

Points are in compressed files, the segments. Each has an index that says which series it has and where their points
are, and a copy of that index in a small file next to it. Nova can't read one of the segments: its file is missing, its
disk isn't there, or it is damaged. Nova works without it and tries again after 10 seconds, after a minute, and then
every hour.

The second line names the file, and says when Nova gives it up if it stays missing or damaged: see
[after a week](#after-a-week). The second sentence of the first line is only there if the copy of the index can't be
read either. Then Nova doesn't know which series the
segment had, and a series that only it has isn't found anywhere, such as in `LIST`. It usually still
knows when the points were, and only answers about that time lack something then.

## Is data at risk?

**The points in the segment are missing until it can be read.** If its file is only out of reach, they are back
afterwards. If it is damaged or gone, only a backup has them. All other points are safe, and writes go on.

Answers say what they lack: a query has [`INCOMPLETE`](../../COMMANDS.md#queries) at its end, PromQL has `warnings`, and
the log names the file. `RANGE` and the commands of Redis have no place to say so. To get errors instead of such
answers, set [`incomplete_answers = "refuse"`](../../OPERATIONS.md#configuration-file).

## What to do

1. Look in the log for `can't be read` to find the file and the reason.
2. If the disk isn't there or refuses access, correct that. Nova finds the file by itself within an hour, or at once
   after a restart.
3. If the file is damaged or gone, look for a file with the same name in the directory `segments` of your backups, the
   newest one first. Check that backup with `nova-server check-backup`, as [restoring a
   backup](../../OPERATIONS.md#restoring-a-backup) shows. Then stop the server, move the damaged file elsewhere, copy
   the file of the same number from the backup to its place, and start the server. Nothing else changes, so later
   writes stay. Take care with the number: Nova would read the file of another segment without an error, and write the
   copy of the index again from it, which may be the last record of the points that are missing.
4. If no backup has a file with this name, an older backup may still have the points in other files. Restore it to a new
   data directory, and get from there what is missing. Without any backup, the points are lost.
5. If nothing has the points anymore, [accept the loss](../../OPERATIONS.md#accepting-a-loss). Answers then no longer
   say that they lack something.

## After a week

If the file is missing, or both it and the copy of its index are damaged, Nova gives the segment up after 7 days of
failed tries, as [`repair --accept-loss`](../../OPERATIONS.md#accepting-a-loss) would, without a restart. The setting
`give_up_lost_files_days` changes the number of days, and 0 never gives up.

Until then, the way that brings the points back is to **put the file back at its place**: Nova tries every hour, reads
it again by itself, and the count ends. Restoring a backup to a new data directory is the other way.

- **Only the hours in which the server ran and tried count.** A try counts only once the server has run for an hour since
  the last one that did. The count is kept in the file `segments/WAITING`, also across restarts, and the file goes once
  no segment is waited for. A server that was off for a week, restarts often, or has a clock that was set doesn't get
  there sooner. One successful read ends the count.
- **The disk must be fine.** Tries don't count while the manifest can't be read, the directory is out of reach, or most
  other segments can't be read either. Nor do they while the system refuses access, too many files are open, or memory
  is short, since a person or a setting causes those. A disk error for this one file counts only if Nova could write the
  count, sync it, and read it back on the same disk in that try, since a damaged place on a disk stays damaged. Nova
  warns and keeps trying, and the line above says why the tries don't count instead of giving a time.
- **It says so early.** The log and this line name the file and the time from the first hour that counts, and the log
  again once a day with the days that are left. `/metrics` has `nova_segments_to_give_up` and
  `nova_give_up_hours_left` the whole time.
- **Nothing is deleted.** What is left of the file and the copy of its index is kept with `.lost-1` added to their
  names, and the log, `/status`, and the [record of administrative commands](../../OPERATIONS.md#who-did-what) name
  them.
- **Answers still say what they lack,** and `INFO` still counts it in `gaps` and `points_missing`, until the points would
  have expired or were deleted, or you [accept the loss](../../OPERATIONS.md#accepting-a-loss). Merges, rollups,
  expiry, and backups no longer wait for the segment.
- **A replica gives nothing up.** Its primary may still have the points, and a new copy from it brings them back. The
  replica asks for one by itself once a try has failed for an hour, and at most once a day, and keeps its own data and
  answers reads until the copy is complete; then it starts again with it. Meanwhile it still stands in elections and
  can be promoted, with its own data. If the copy's notes say that it lacks points which the replica still has, the
  replica drops the copy before its segments come, keeps its data, warns, and asks again after a week at the earliest.
  A copy that a replica needs, to follow at all, is kept: the points that it may lack and the replica has go to
  `replaced/copy-<time>.changes` first. `nova-cli REPLICA` names the file as `copy_lacked`, and `nova-server changes`
  prints its points as commands.
  The tries still count, but stay a day short of the limit, or at none for a limit of a day or less, and the line says
  so. A replica that is promoted therefore warns at its first try, and gives the segment up a day of tries later at
  the earliest, while the old primary may still have the points.
- **A primary with replicas** says that a replica may still have the points. `REPLICA PROMOTE` on that replica keeps
  them. Nova doesn't hand over by itself for this.

Once the segment is given up, putting the file back no longer brings its points back, so don't put the kept file back
into the directory `segments`. Keep it elsewhere, and get the points from a backup that has them: restore that backup to
a new data directory, and get from there what is missing.

If the disk was full before a restart, Nova may have deleted the file itself, because all of its points had expired.
Then nothing is missing, and the line goes once there is [space](disk-full.md) again.

## When it is over

The line goes as soon as Nova can read the segment. The points are in answers again from then on. It also goes once all
points of the segment would have expired, since nobody misses them then. Once the segment is given up, a line says so
until the next start, and the notes about its points stay, as for [blocks that are lost](damaged-blocks.md).
