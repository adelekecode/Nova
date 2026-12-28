# RFC 0020: Backup and restore

- Status: accepted on 14 December 2026. Part 1 is implemented, with `--allow-damage` since 24 December 2026,
  and so is [part 3](#part-3-restoring-to-a-chosen-moment), restoring to a chosen moment. The [decisions](#decisions)
  were made by the owner
- Roadmap: Milestone 10 (issue N-26)

## Problem

There is no safe way to copy a running database. Files are replaced and deleted while they are copied, so a copy
made with `cp` or `tar` can miss points or not open at all. The only way is to stop the server. Nobody knows
whether a copy works until it is needed.

## Goals

- A running server writes a copy that holds everything that was confirmed before the command, and each batch
  completely or not at all.
- Writes and queries go on meanwhile. A backup never takes the last space or memory from the database.
- A backup that is damaged or incomplete is never restored by accident. It can be checked at any time.
- A restore doesn't bring back points that have expired, or that were deleted before the backup.
- Later: a database can be restored to a chosen moment.

## Non-goals

- Running backups on a schedule, deleting old ones, encrypting them, and sending them elsewhere. Tools such as
  `cron` and `restic` do this well, and a backup is an ordinary directory.
- Saving the server's settings, passwords, and certificates.
- Copying to another server over the network.

## Parts

1. **Back up, check, and restore.** This is useful on its own, and the smallest part that is.
2. **Faster backups** that only copy what is new.
3. **Restoring to a chosen moment,** by keeping the logs.

## Part 1: Back up, check, and restore

### Commands

The setting `backup_dir` names a directory for all backups. Without it, backups are refused with
`NO_BACKUP_DIRECTORY`.

| Command for a running server | Answer |
| --- | --- |
| `BACKUP START [<name>]` | `BACKUP <name> <points> <bytes> <damaged blocks> <unusable segments> <left-out segments>`, once it is complete. The fifth number counts files of the database with a [damaged index or length](#damage), which the backup has intact. The last counts segments that the backup lacks, because the server couldn't read them. Earlier servers leave it out, and clients read that as 0 |
| `BACKUP STATUS` | Whether one is running and how far it is, and how the last one ended |

| Command without a server | What it does |
| --- | --- |
| `nova-server check-backup <path>` | Reads every byte and says whether it is complete and intact. Shows its time, points, damaged blocks, and how many limits, rollups, deletions, and descriptions of series it has |
| `nova-server restore <path> --data-dir <directory>` | Checks it and creates a database from it |

A backup for every night is then one line for `cron`:

```bash
nova-cli BACKUP START
```

- **The name** is the time in UTC if it isn't given, such as `2026-12-14T021500Z`. It can have letters, digits,
  `-`, `_`, and `.`, but can't start with a dot or end with `.partial`. If there is one with that name, it is
  refused with `BACKUP_EXISTS`.
- **Clients can't choose the path,** only the name. Otherwise, whoever can connect could write files anywhere.
- **Only one backup runs at a time.** Another one is refused with `BACKUP_RUNNING`. A lock on a file in
  `backup_dir` makes sure of this, also if two servers were given the same directory by mistake. Each database
  should have its own.
- **A backup waits for a copy for a replica.** A primary makes such a [copy](0021-replication.md) with the same steps,
  one at a time. If a replica joins at the wrong moment, the backup of the night must not be missing, and `cron` doesn't
  try again. So `BACKUP START` is accepted then, and starts once the copy is made, before it is sent. `BACKUP STATUS`
  shows that it waits. What is certain to fail is refused before the wait: a name that is taken, or a lack of room that
  Nova can't end by removing copies and interrupted backups. Both are checked again afterwards. One can wait. Replicas
  that ask meanwhile come after it, or a primary with many of them would never get to it. They ask again by themselves.
  Redis does the same with `BGSAVE SCHEDULE` while its log is rewritten.
- **The answer can take hours.** `nova-cli` waits for it. Client libraries give up earlier, the one for Rust after
  60 seconds, so their documentation says to set a longer limit for this command or to ask for `BACKUP STATUS`. If
  the connection is lost, the backup goes on, and `nova-cli` says so.
- **Nova never deletes a backup.** The guide has a ready example that keeps those of the last 7 days, and never
  deletes the last one without damage.
- `backup_dir` must not be in the data directory. It should be on another disk, or be copied to one, because a
  backup on the same disk is lost with it.

`nova-cli` exits with 0 for a backup without damage, with 3 if [something is damaged](#damage) or the backup lacks
segments that couldn't be read, and with 1 if there is none. `check-backup` and `restore` do the same, and also exit
with 3 for any note in `GAPS` without a block, whether it is from this backup or one that the database brought along
from an earlier restore. It isn't 2, because that also stands for a mistake in the command
line, and nobody should take that for a backup.

### Free space

A backup that fails after two hours because the disk is full helps nobody. So Nova checks first:

1. **At the start,** before anything is changed: the size of all segments and logs must fit.
2. **Again after step 3 below,** when the exact size is known.
3. **Every second while copying,** since other programs use the disk too.

It must fit in such a way that the free space stays above `min_free_disk_bytes`, as for a merge ([RFC
0012](0012-full-and-slow-disks.md#two-limits)). With the default, that is 512 MiB, but at most 5% of the disk with
the backups. Otherwise, the command is refused with `BACKUP_DISK_FULL`:

> the backup needs 48 GiB, and /backups has only 31 GiB that it can use; nothing was written. Delete old backups,
> or make room

The code isn't `DISK_FULL`, which tells clients that a write was refused. If the system doesn't say how much is
free, there is no check, and the answer is the error of the failed write.

`nova-server restore` does the same with the disk of the new database.

### What is copied

A backup has no logs. They are the only large files that change, and the hardest to copy. Instead, the server first
moves everything in them to segments, which it does all the time anyway:

1. **Cut.** Make the active log durable, start the next one, and seal the points in memory. Everything that was
   confirmed so far is now before this log, which has number N. If the log has no points, this step changes
   nothing.
2. **Wait** until the background thread has moved the sealed points to disk, and the manifest covers all logs
   before N.
3. **Capture.** The background thread notes the manifest, the files of all segments with their lengths, the rules,
   the deletions, and how many descriptions of series there are. It holds the locks with which rules, deletions,
   and the list of segments change, so all of them belong together. Nothing is read from a disk here, since the
   server has all of it in memory.
4. **Copy.** Another thread copies the segments. They never change. If merges or expiry replace some of them
   meanwhile, their files stay until they are copied.
5. **Finish.** Write the small files and `BACKUP`, which lists every file. Then synchronize everything, and give
   the directory its final name.

```text
<backup_dir>/2026-12-14T021500Z/
├── BACKUP
├── RULES              if there are rules
├── DELETIONS          if there is one
├── DESCRIPTIONS       if there is one
└── segments/
    ├── MANIFEST
    └── 00000000000000000042.seg
```

If something else starts a new log during step 2, the backup holds these writes too. Its points are always those at
the start of some log, so it never has a part of a batch.

**The small files are written from memory, not copied.** So damage to them on the disk doesn't get into the backup.
The captured descriptions can be read in small parts without holding up writes, because descriptions are only ever
added. Some may belong to series whose first point came too late for this backup. That is nothing new: a crash
between a description and its point has the same result ([RFC 0009](0009-redis-clients.md#the-file-descriptions)).

Until step 5, the directory is called `<name>.partial`. If the server stops or a step fails, it is removed, or else
by the next backup. The lock shows that no other server is still writing it, and nothing is removed if it has files
that Nova didn't write. So a directory without `.partial` is complete. On Unix, only the user that runs the server
can read it.

`nova-server` refuses to use a backup as its data directory, because it would change it. A build that doesn't know
backups refuses as well, because the log that the manifest expects is missing.

### What belongs together

Without logs, one thing needs care: **nothing in the captured files may rely on something that is only in a log.**

**Values of rollups** ([RFC 0019](0019-rollups.md)) are written like any other points, so they are first in a log.
Once they are durable there, the manifest records that their segments are done. If this happened between steps 1
and 3, the backup would have the record but not the values. After a restore, they would never be calculated again,
and the points that they come from would expire. So between these steps, the server doesn't record that segments
are done, or that a deletion has nothing left to calculate again. This takes seconds, and the next round goes on as
usual. If the backup is given up, so is this.

**A deletion can be newer than the points.** Someone may delete points between steps 1 and 3. The deletion is then
in the backup, because segments may already have been written again without these points. But the writes right
before it are in a log, and may be missing. This is fine for the backup, since they came after the command. It
matters for the restore: a deletion holds for all logs and segments [before certain numbers](#restoring).

**Limits can be newer too,** by the same few seconds.

### Damage

While a segment is copied, the checksum of each block is compared. So damage is found when the backup is made, not
a year later.

**A damaged database can still be backed up.** Refusing would leave someone whose disk is failing without any
backup.

| What is damaged | What the backup has |
| --- | --- |
| A block | The block as it is. Nothing is repaired |
| A block that the disk can't read at all | Zeros in its place, so that all others keep theirs. Its checksum doesn't match, so every reader treats it as damaged |
| The index or the length of a segment | An intact one, written from memory. If the [copy of the index](../OPERATIONS.md#repairing-damaged-segments) next to the segment is damaged too, the points can't be read anymore **after a restart, and `repair` can't help.** The warning says so then, and that the server must not be stopped before this backup is complete |
| The same, but the segment was replaced meanwhile | Its index isn't in memory anymore. The backup starts again, once. The segment isn't needed then |
| `RULES`, `DELETIONS`, or `DESCRIPTIONS` | An intact one from memory |
| A segment that the server couldn't open at its start, or since | Not the segment, which can't be read. **`GAPS` says what it had**: one note for each of its series, with their times and how many points, if the copy of its index can still be read, or else one note for the whole segment, with [its times](#the-times-of-each-segment). If those aren't known either, the note is for all time. The backup also has the notes that the database has already, about blocks that can't be read. If they don't fit into `GAPS`, the notes of the segments with the most are joined into one for each segment, and then notes of neighboring segments into one, until notes without a block take at most half of the 10,000 notes and half of the 64 MiB that `GAPS` may have. A note of a block that doesn't fit into the other half loses its block and is joined in the same way. Joined notes say that more points may be missing than were, never fewer, and the restored database keeps half of the room for damage that it finds itself |

As for `nova-server repair`, blocks in which everything has expired don't count. Otherwise, there would be a
warning every night for something that nobody misses. The same goes for notes in `GAPS`: one whose points have all
expired isn't copied, and a segment that has only such points isn't counted as left out.

The answer, the log, `/status`, and `BACKUP` say how many blocks are damaged. `nova-cli` prints more:

> WARNING: 3 damaged blocks are in this backup as well. **Keep your older backups:** they may have these blocks
> intact. Don't let a script delete them before you have checked. `nova-server repair` shows what is affected.

**A backup that lacks segments says so in the same places.** The answer, `/status`, and `BACKUP` say how many
segments of the database this backup left out, because the server couldn't read them. Notes that the database only
brought along from an earlier restore aren't counted there: they can last [for years](#when-notes-end), so every backup
would count them, and a script would never delete a backup again. `nova-cli` warns and exits with 3:

> WARNING: this backup lacks the points of 2 segments of the database, which the server couldn't read. **Keep your
> older backups:** they may have them. Don't let a script delete them before you have checked.

| Damage | Restore |
| --- | --- |
| Was already there when the backup was made, and is listed in `BACKUP` | Goes ahead, with the same warning. The database is as good as the original was, and `nova-server repair` works on it |
| Happened since. The checksum of a file differs, or a file is missing or has another length | Refused. Nothing is written. The message names the files, and says to try another backup |

**`--allow-damage` restores the rest.** If it is the only backup, its owner wants what is left. It

- copies damaged segments as they are for `nova-server repair`, leaves out those that can't be opened, and says which
  series and times are affected,
- doesn't leave out expired points if `RULES` or `DESCRIPTIONS` is missing or damaged, and says so, since their limits
  aren't known. The missing file has to be named on purpose,
- still refuses if `DELETIONS` is missing or damaged, because deleted points would be visible again.

**Built:** `nova-server restore --allow-damage [--without RULES,DESCRIPTIONS]`. A segment that opens is copied byte for
byte, and the output names it and says to run `repair` before the server starts. A segment that doesn't open is left
out with a note in `GAPS` for every series, since a backup has no copy of its index. The note has the segment's times
if the backup has [the file with them](#the-times-of-each-segment), so queries of any series say that they may lack
points then, and otherwise that they may at any time. A named file that is missing or damaged becomes an empty one:
without `RULES`, its rollups are forgotten too, and their values stay as series. Then no point is left out because it
has expired. `GAPS` and the manifest are refused like `DELETIONS`, since without them missing points would go
unnoticed, or nothing could be read. A file that a newer version wrote is refused too, since it isn't damaged. The exit
code is 3, as for any restore with damage.

Checksums find accidents. They don't protect from someone who changes a backup on purpose.

### When notes end

A note without a block is about a segment that this database never got, so nothing can bring its points back. Until the
note ends, answers say [`INCOMPLETE`](../COMMANDS.md#queries), and with `incomplete_answers = "refuse"` they are
errors. If it says neither which series nor when, that is every answer about points.

**By itself: built.** A note ends once no read could see its points even if they were there:

| What the note says | It ends once |
| --- | --- |
| Series and time | The last of its points would have expired, or clients have deleted all of its time. `DELETE` is so a way to say that nobody misses them |
| Time, but not the series | They would have expired under the longest limit that any series can have. A deletion doesn't end it, since each is only for some series |
| Neither | Never. Nothing says when its points were, and a point can have any time, also one in the future |

- **The rules are those for removing points from disk:** the limits and the clock must have been the same for ten
  minutes, and a clock that is ahead doesn't count beyond the newest point. A replica goes by the clock of its primary.
  So a mistake with the clock or a limit doesn't end a note that is still needed.
- **A deletion is forgotten once its points are gone from every file,** and no file has those of a note. So notes learn
  of each deletion first. What it leaves at the beginning and the end is stored. A part in the middle stays in the
  note, which then says that more may be missing than is.
- **The log names each note that ended,** with its series, times, segment and the reason.
- A backup doesn't copy notes that have ended by these rules, and a replica ends its own.

**By a person.** With `forever` as a limit, or without a time, only a person can say that the
points are gone. Others do this in two ways. Redis doesn't start with a file that is damaged in the middle.
`redis-check-aof --fix` cuts it off there while the server is stopped, and its documentation doesn't mention any record
of what was lost. Ceph and Elasticsearch have a command for it that names what is lost and says so in its words:
`mark_unfound_lost`, and `allocate_empty_primary` with `accept_data_loss`.

`nova-server repair` already gives up a lost file on purpose, with `--without RULES`. `--accept-loss` is one more
option of that kind:

```bash
nova-server repair --data-dir ./nova-data --accept-loss 17
```

- **The number is that of the segment,** and the option can be repeated. `repair` without it lists what can be
  accepted: the number, the reason, the series and times if they are known, and when a note was made. There is no word
  for all of them, so that everyone looks at the list first.
- **It ends the notes of that segment.** If the segment is still in the manifest but can't be opened, it also takes it
  out, and keeps its file and the copy of its index with `.lost-1` added to their names. Nothing ever deletes these.
  That matters too: while such a segment is waited for, [some things stay](#while-a-segment-is-waited-for).
- **Only a segment that is lost can be given up.** Its file is missing, or both the file and the copy of its index are
  damaged. An error of the disk, missing rights, or a format of a newer version may pass, and are refused. That is
  stricter than the test for starting without a segment, which also counts an error of the disk.
- **Without `--apply`, it only says what would change:** also that earlier values can become visible again, where the
  lost points had replaced them, and that backups may still have them. On a replica, it first says that a new copy from
  the primary brings the points back.
- **There is always a record.** The output names each series with its times, and the [record of administrative
  commands](../OPERATIONS.md#who-did-what) gets an entry if it is kept in a file, as for every `repair --apply`.
- **It can be interrupted at any step.** First, the files durably get their second names. Then one change of the
  manifest takes out all named segments, and only after that, their usual files are deleted. The notes in `GAPS` end
  last. A segment that is still in the manifest is waited for, and a note that hasn't ended is still in answers. So
  whatever isn't done yet is still said to be missing, and the same command does the rest. The other order would also
  be safe, but would end notes for a loss that the manifest may still have.
- **On a replica, the same step is needed** for notes, since it brought them along with its copy. Copies and backups
  that are made after it don't have them. An earlier backup still does, and so does what is restored from it.
- **Many notes are joined into fewer.** Such a note has the highest number of the segments that it is about, and
  accepting that one accepts all of them. The list shows the time that it covers.
- **Why not a command for clients?** It would need a record in the log, which older replicas can't read, for something
  that happens once in years. A server whose answers are all refused loses nothing by a stop, and one that only marks
  them can wait for a quiet hour.

**By the server, after a week.** A segment whose file is missing, or whose file and copy of its index are both
damaged, can't come back unless someone puts a file back. Waiting for it forever keeps merges, rollups, and expiry
waiting too. So a running server does what `--accept-loss` does to the manifest and the files, by itself, once it has
tried for `give_up_lost_files_days`, 7 by default, and 0 for never. Redis does nothing like this: it reads its files
only at the start, and refuses to start with damage that isn't at the end of its log, until a person repairs it. A
server that keeps running with a hole in its data has to close that hole some time, and a week gives people time to
act.

- **Only hours of failed tries count.** A try counts once the server has run for an hour, by the clock that never
  jumps, since the last one that counted, so a server that restarts often doesn't count faster. The count per segment
  is kept in `segments/WAITING`, a small file with a checksum, which exists only while a segment is waited for. A server
  that was off, or a clock that was set, adds nothing, and a missing or damaged file only starts the count again. One
  successful read ends it.
- **The same test as for `--accept-loss`,** and more: the manifest must be readable again and still list the segment,
  and most other segments must still be readable. Otherwise the disk is more likely at fault than the segment, and the
  count stands still, with a warning. A disk error for this one file also counts, since a damaged place on a disk stays
  damaged and Nova would otherwise never get past it, but only if the count could be written, synced, and read back on
  the same disk in that try. Missing rights, too many open files, and too little memory never count: a person or a
  setting causes those. Nothing is deleted, so a mistake here costs no bytes.
- **The notes stay.** Unlike `--accept-loss`, it writes notes about the segment's points, as a restore does for a
  segment that a backup lacked, so answers and `INFO` still say what is missing. They end by the usual rules, or by
  `--accept-loss` under the same number.
- **Three steps, each durable before the next:** the notes, then the second names of the files, then the manifest. A
  stop in between leaves the segment in the manifest. The count still says that its time is up, so the first try
  after the start does all three again, and its notes replace the same notes from before.
- **It says so early and leaves a record.** `/status` and the log name the file and the time from the first hour that
  counts, the log again once a day with the days that are left, `/metrics` has the segments and the hours left the whole
  time, and the record of administrative commands gets an entry once it happens.
- **A replica gives nothing up.** It writes its own segments from the changes it gets, so its primary may still have the
  points, and a new copy from there brings them back: it asks for one once a try has failed for an hour, at most once
  a day, and drops one whose notes say that it lacks points which the replica still has (RFC 0021). Its tries count,
  but stay a day short of the limit, or at none
  for a limit of a day or less, so that a promotion always leaves a day, with a warning at its first try, before the
  segment is given up. `/status` says that it holds off. On a
  primary with replicas, the warnings say that a replica may still have the points, and that `REPLICA PROMOTE` on it
  keeps them. Nova doesn't hand over by itself for this.

### While a segment is waited for

A segment that can't be read may come back, such as from a disk that wasn't there, so it keeps its place in the
manifest. The order of segments says which value of a point is the newest. Everything that keeps this order goes on:

| | While a segment can't be read |
| --- | --- |
| Merging | Segments from before it are merged with each other, and so are those from after it, but never across it |
| Expired points | They go, except from later segments where the lost one may have an earlier value for the same time of the same series. That value would otherwise be back with a longer limit |
| Deleted points | They go. A deletion is kept as long as the lost segment may have points that it hides |
| The segment itself | It goes once everything in it has expired or was deleted, as every other |
| Rollups | They calculate all values, but the manifest can only say that they are done with all segments up to one. So the points of their sources in later segments don't expire until the segment is back or gone |

What the segment may have is in the copy of its index. Without that, it may have any series [in its
time](#the-times-of-each-segment), and it isn't given up while there are rollups, since one of them could need it.
Without either, it may have anything: all later segments keep what expired, and all deletions stay.

### The times of each segment

A note that doesn't say when its points were is the worst one: every answer may lack something, and the note never ends.
So Nova keeps the first and the last timestamp of each segment, and how many points it has, in a file of its own,
[`TIMES`](0001-segment-storage.md#times-of-the-segments). If a segment and the copy of its index are both lost, only
reads of that time say that they may lack something, and the note in a backup has the time, so it ends by itself.

**Redis** has something similar, for another purpose. The manifest of its append-only files can have the positions in
the replication stream at which a file starts and ends. No file of Redis says what time its data is from, since that
means nothing for keys without time.

**Why not in the manifest and in `BACKUP`?** Both would need a new version, and an earlier build would then refuse the
database or the backup, for something that nothing needs. A file that nobody has to know costs less.

**When it is written:** after each change of the manifest, and at a start if it isn't as it should be. It isn't
synchronized, so it adds no wait for the disk. After a loss of power, it can be missing, damaged, or from before the
last changes. The next start then writes it again from all segments that can be read. A failure to write it changes
nothing else. That is the same for `repair` and `migrate`, which write segments under new numbers and change the
manifest in the same way.

**Which segment an entry is about.** A segment never changes, so an entry can't be out of date. But a number could be
used twice: a start took the highest number of all files and went on from there, and if the newest segments had expired
by then, that was a number from before. So the file also has the next number, and no number is used again. An earlier
build doesn't know that, and doesn't change the file either. For that, the file has the generation of the manifest,
which each change increases. An entry only counts for a segment that can't be read if the generation is that of the
manifest.

**What remains:** the times of a segment aren't known, as before this file, if

- an earlier build changed the database after the segment was lost, or lost it itself,
- the power went away and took the last change of the file with it, and the segment can't be read at the next start,
- the file is lost together with the segment.

**In a backup,** the same file is next to its segments, synchronized like all others. `BACKUP` doesn't list it, so
earlier builds restore the backup, and one without the file is intact. `restore --allow-damage` takes the times of a
segment that it has to leave out from it.

### Files that are missing

A database without `RULES` looks the same whether it never had limits, or the file was lost. The second would show
points that have expired, or delete points too early. So [the manifest](0001-segment-storage.md#manifest) says which of
`RULES`, `DESCRIPTIONS`, and `DELETIONS` must exist.

| Case | Backup | Restore |
| --- | --- | --- |
| The database never had the file | `BACKUP` doesn't list it, and the manifest doesn't ask for it. Complete | Goes ahead without it |
| The file disappeared while the server runs | The server still has the contents in memory, so the backup has the file. The log warns that it is missing in the data directory | Goes ahead |
| The file disappeared while the server was stopped | The server doesn't start, so there is no backup | The last backup has it |
| The same, but the manifest is from before it named these files | **Nobody can notice this.** The server starts without limits, and so does the backup | Goes ahead. `check-backup` shows how many limits and descriptions there are, so that a zero can be noticed |
| The backup has lost the file since | Not affected | Refused, as for any file. The list and the manifest of the backup both name it, and have to agree |

**A restored database names all of its files in the manifest,** even if the original didn't.

### `BACKUP`

The conventions are those of [RFC 0001](0001-segment-storage.md#conventions).

| Part | Contents |
| --- | --- |
| Header, 12 bytes | `NVBK`, the version 1 or 2, and the checksum of both |
| 8 | When step 1 happened, in Unix milliseconds, `i64` |
| 8 | The default limit for expiry that was in effect, `u64`, where 0 means forever |
| `text` | Nova's version |
| 8 | Number of points, `u64` |
| 4 | Number of files, `u32` |
| For each file | Its path as `text`, its length as `u64`, the checksum of its contents, and the number of damaged blocks as a `u32` |
| 8, only in version 2 | Number of segments that the backup lacks, because they couldn't be read, `u64` |
| End, 4 bytes | Checksum of everything after the header |

**Version 2 is only for a backup with notes about lost points.** It lists `GAPS`, and its manifest requires that file,
so a server never opens the restored database without them. A backup with nothing missing stays version 1, byte for
byte, and earlier builds restore it as before. They refuse version 2 as newer, rather than restore a database that
lacks points without saying so. A version 1 that lists `GAPS`, or a version 2 that doesn't, counts as damaged.

Paths are relative, and only the names shown above are valid. Otherwise, a prepared backup could write outside of
the directory. The file is at most 64 MiB long, which is enough for as many segments as a manifest can have.

### Restoring

`nova-server restore` needs a directory that doesn't exist or is empty. It never changes the backup.

1. Check the list, the length and checksum of every file, whether this build knows the version of each, and the
   free space.
2. Create the directory with an empty file `RESTORING`. A server refuses to open a directory that has it, and says
   that the restore didn't finish.
3. Copy the segments, and [leave out what has expired](#points-that-have-expired).
4. Write `RULES`, `DELETIONS`, `DESCRIPTIONS`, `GAPS`, the marker that replaces log 0, an empty log with the number that
   the manifest expects, and the manifest last. Earlier builds don't know `RESTORING`, but refuse segments without
   a manifest.
5. Synchronize everything, and remove `RESTORING`.

If it is interrupted, it has to be repeated with an empty directory. The check in step 1 reads every file before
anything is written. This doubles the reading, but means that a damaged backup is noticed at once and not after an
hour.

**The new log and new segments need numbers that no deletion knows.** A deletion holds for every log and every
segment before the numbers that it names. If the first log of the restored database had a lower one, the deletion
would remove new points too, long after the restore and without a message. So the log gets the highest number that
the manifest or a deletion names. Segments that are written again continue after the highest number in use, as in
`nova-server repair`, and points that deletions concern are left out. Their place in the list stays the same,
because later segments win.

At the end, the command shows the time of the backup, the number of points, and how many were left out. It reminds
of what a backup doesn't have: settings, passwords, and certificates. And it warns of [what came
back](#what-comes-back).

### Points that have expired

A backup is a copy of files, and points that have expired stay in files for up to a day ([RFC
0008](0008-data-expiry.md)). More expire between the backup and the restore. They could come back in three ways:

| How | What prevents it |
| --- | --- |
| A limit is missing in the copy | `RULES` and `DESCRIPTIONS` are part of every backup. The second also has limits, those that Redis clients gave with `TS.CREATE`, and they come before all rules |
| The default limit isn't stored in the database, so a server that is started without it would show everything | The backup holds it, and the restore writes it to `RULES`. It applies if the setting `retention` isn't given. If it is given, that counts, as always |
| Someone raises the limit after the restore | The restore leaves out expired points. They aren't in the new database, so no setting can bring them back |

For the last one, a restore decides in the same way as a running server, with the same code: the limits from the
backup and the current time, but never later than the newest point in the backup. Segments in which everything has
expired aren't copied. Those in which some points have are written again without them. Since every block is read
anyway, this costs little.

With rollups, the same code also keeps what they need: whole periods only, and no points of segments that aren't
done. If a segment isn't copied, the number of done segments changes with the list, and the frozen time is raised.

Two kinds of expired points are still copied, as they also stay on a running server. Reads hide them, but a longer
limit would show them until they are removed. The restore says how many there are:

- Points in a segment with a damaged block, which can't be written again, and newer values of the same points. They
  go once everything in that segment has expired, or after a repair.
- Points that a rollup still needs. They go once it has them.

**A wrong clock** can't do harm, because the backup stays as it is. The restore shows how many points it left out,
and can be repeated.

**`--keep-expired` copies everything.** It is for someone who set a limit that was too short, or wants to look at
old data. The limits are copied too, though. So these points stay hidden, and **the server deletes them for good 10
minutes after its start,** or whatever `expiry_delay_ms` says. The restore therefore ends with the limits that
concern them, and what to do: set `retention` to a longer time before the server starts, and change rules with
`RETENTION SET` in the first minutes. For limits of single series, which can't be changed yet, it advises a higher
`expiry_delay_ms`, and to export what is needed.

### What comes back

Anything that was changed after the backup is as it was before. That includes points that were removed with
`DELETE` since then, and limits that were shortened. A backup can't know about them.

The documentation says this clearly, because someone may have deleted points for legal reasons. It advises to

- write down each deletion that must last, outside of the database,
- repeat these before clients can reach the restored server,
- keep backups for no longer than necessary, since the deleted points also stay in them.

A `DELETE` that was confirmed before the backup stays in effect. Until its points are removed from the files, which
takes up to a day, they are still in the backup, but never visible.

### On a full or slow disk

Backups are most needed when a disk is about to fail or is full. But they must not make it worse.

**The database goes first.** If the disk of the database falls below `min_free_disk_bytes`, writes are refused, and
only deleting files helps. Three rules follow:

- A backup on the same disk is given up at that moment, and its files are removed.
- Files of segments that were replaced or have expired are copied before all others, and are deleted as soon as
  they are. If the limit is reached while some of them still wait, a backup on another disk is given up too.
  Otherwise, it would keep a database from recovering, which RFC 0012 promises.
- A backup never uses the `RESERVE`. Only steps 1 and 2 may, as for every other log and segment.

**A backup can start while writes are refused.** Steps 1 and 2 only need little space, and RFC 0012 keeps it for
them. This is a good moment for a backup on another disk.

**If points can't be moved to disk,** step 2 can't finish. The backup waits for as long as this is only slow:
before a large merge is done, its file has to be synchronized, which can take minutes. If an attempt to move points
fails, and none succeeds within a minute, the backup fails with the reason. Nothing is left out silently. The
database is then only complete together with its logs, so the message and the guide name the other way: stop the
server, and [copy the whole directory](#other-ways-to-copy).

**Memory.** When memory is short, segments are [merged
earlier](0004-merging-segments.md#merging-earlier-when-memory-is-short), to free their indexes. A backup would
prevent this if it held on to the replaced segments as a query does, for hours and not for seconds. So it only
holds on to their files, and reads each index again when it copies the segment. This needs a small change first:
today, a segment's file and its index live equally long.

**Speed.** Copying has no limit at first. If the [measurements](#cost) show a large effect on writes or queries, it
gets one, as RFC 0012 plans it for merges.

### Other ways to copy

The documentation explains which of them are safe:

| | Safe? |
| --- | --- |
| Copying the directory while the server is stopped | Yes, if everything is copied |
| A snapshot of the whole file system, as ZFS, LVM, or cloud disks make it | Yes, if it covers the data directory at one moment. It is like losing power: with `fast`, the last writes can be missing |
| `cp`, `tar`, or `rsync` while the server is running | No |

## Part 2: Faster backups

Most of a large database is in segments that never change. If an earlier backup in `backup_dir` has the same
segment, the new one uses a second name for the same file (a hard link) instead of a copy. Each backup is still
complete, and each can be deleted without affecting others. If the file system can't do that, the file is copied.

- **The number of a segment isn't enough to recognize it,** because numbers can be used again after a restart. The
  length and the whole index have to be equal. The index holds the checksum of every block.
- The linked file is read and compared with its checksum first. Otherwise, damage in one backup would spread to all
  later ones unnoticed. Reading is faster than copying, and doesn't use up space.
- **An earlier backup can have a block intact that is damaged in the database.** Since the index is equal, it is
  certainly the same block. The new backup then uses the intact file, and says so.
- It has a disadvantage: damage to a shared file affects all backups that use it. So `BACKUP START … FULL` copies
  everything, and the documentation recommends doing that regularly, and copying backups to another disk.
- The check of the free space only counts what has to be copied.

## Part 3: Restoring to a chosen moment

**Decided on 24 December 2026,** with the questions of the outline answered: marks of time once a second, as Redis has
them, the archive only inside the data directory, and a limit in bytes only. Off by default, as Redis's
`aof-timestamp-enabled` is. Redis itself has no restore to a moment: `redis-check-aof --truncate-to-timestamp` cuts
the last file of an AOF at the first mark later than the moment, by hand, to the second.

### What is kept

With `log_archive_max_bytes` above 0, a log whose points are in segments isn't deleted, but moved into
`kept-logs/` in the data directory, where logs for replicas are kept already. It is the same move, a rename on the same
disk, so it costs nothing and can't fail halfway. The oldest kept logs are deleted until the rest take at most the
larger of `log_archive_max_bytes` and the bytes kept for replicas. Archived logs never change once they are there, so
any tool can copy them elsewhere. **An archive on the same disk doesn't help when the disk dies:** copy it away, as
backups.

1. **The limit in bytes wins** over every other wish, also over the logs that the oldest backup needs. Otherwise one
   forgotten backup fills the disk. When a log goes that the newest backup still needs, the server says so once in its
   log and in `/status` (`archive_reaches_backup=false`): from then on, no backup reaches the present, until the next
   one. **When space runs short, kept logs go first,** oldest first, and only as many as make room: once the disk is
   below the limit for warnings, the thread that looks at the disk deletes them until there is some distance above the
   limit for writes, halfway to the warning. So a write normally never waits for it. A write that would be refused
   with `DISK_FULL` tries it once more for each look at the disk, as the last step. Replicas that are behind need the
   newest logs, so the oldest going first spares them longest. A replica that was reading a log that goes gets a copy.
2. Backups don't contain the archive. `/status` and `nova-cli` show the oldest and the newest moment that it reaches.

### Time in the logs

**Logs have the time already.** Every salted log has marks: after each synchronization, in front of the next writes,
Nova writes how far the log is durable and the time, in milliseconds. With `durability = fast`, a log is synchronized
at least once in `max_unsynced_ms`, a second by default, and with the other modes after every commit. So there is a mark
about once a second while writes come, as Redis's `#TS` lines, and **no new kind of record is needed**. Logs keep their
format, `NEWEST_RECORD` of replication and `NEEDS` stay, and earlier builds read archived logs as any other. Marks
aren't changes, so they don't count in positions. A mark takes its time right before the write that follows it, so a
quiet period stays exact.

**A second is the usual distance, not a promise.** A mark only comes once the log is durable further. While a
synchronization takes longer, on a slow disk, or fails, marks are further apart, and so are the places where a restore
can stop. Every restore prints the distance between the two marks around the place where it stopped.

### Restoring

```bash
nova-server restore <backup> --logs <old data directory> [--until 2026-12-14T13:59:00Z | --until-position 42:81234]
```

The backup is restored as in part 1. Then the changes in the logs of the old data directory, archived and live, are
carried out in the new database, from the first log that the backup needs, as a replica carries out those of its
primary. Deletions, limits, rollups and created series are commands in the logs, so they come back in their order,
with the limits of that moment. Copying the logs for the first start to replay wouldn't do: a start only replays
writes, since the commands before the last one are in the files already.

Notes about points that the backup lacked end as they would have in the old database: a deletion in the logs that
covers all the time of a note's series ends it, before the restore finishes, so no query of the new database mentions
points that were deleted. A note that doesn't name its series stays, as everywhere. `TIMES` is written by the new
database for its own segments, also those that the changes made.

A restore with logs that stops at any step, also in the middle of the changes, leaves the marker `RESTORING`, and nothing
opens the directory. Deleting it and starting again gives the complete restore.

- **Without `--until`, it goes to the end:** the backup and every log there is, to the last intact write. This is the
  most common need after an accident, and the last second before it has no later mark.
- **With `--until`, it stops in front of the first mark that is later than the moment.** It never cuts a write or a
  batch. Writes between the last mark before the moment and the first one after it may be from after the moment: the
  precision is the distance of marks, usually a second while writes come. The restore prints the place in front of the
  last mark before the moment, for `--until-position`, which has nothing from after the moment. The first change in
  a new log has no mark in front of it yet, so its side of a moment is known only from the next mark; a mark at the
  beginning of each log will close this.
- **A moment after the last mark is the end of the logs,** if the live log of the old data directory is there and its
  end is intact: nothing was written between the last write and the moment. A server that got its last write at
  10:00 and is restored to 13:00 is restored to the end, and the restore says "the last write is from about 10:00".
- **Clocks go back and jump.** Marks are taken as they are, in the order of the log, so the rule stays the same: the
  first mark later than the moment ends the restore. If the clock was a day ahead for a minute, every moment of that
  day stops at the start of that minute, and the writes from then on aren't restored. That is never more than was
  asked for. The restore says when marks went back or jumped by more than a minute after the place where it stopped,
  with the moments around it. `--until-position <log>:<byte>` stops in front of an exact place instead, which the
  output of every restore names.
- **It always prints where it really stopped:** the time of the last mark before it, the distance to the next one, the
  log and the byte, and how many changes it carried out.
- **The old data directory is only read.** The restore takes the lock that the server takes, so it refuses while the
  server runs there, and while it reads, that server can't start.

### A history of its own

A restored database goes on with a history of its own, and its logs must never be taken for those of the old one.
Positions of replication fit this: every archived log begins with the ID of its stream, the term, and its position.

- **The archive needs positions.** With `log_archive_max_bytes`, a server without replication gets a stream ID as a
  primary does (in `REPLICATION`, with the role `off`), and writes positions into its logs. Nothing else of replication
  starts. If replication starts later, the stream goes on.
- **Data from before isn't in the logs.** A server that turns the archive on with data counts that data as the first
  change, which no log has, as a new primary with data does: its first position is 1, not 0. So the logs never seem to
  reach back to the beginning. Only a backup made after that fits the archive, and a restore from an older one says
  so. A new replica of such a server gets a copy, and never follows from a position whose earlier data it lacks.
- **Turning the archive off ends its stream.** Logs written without it have no positions, so the file `REPLICATION`
  with the role `off` is deleted, and the archive begins with a new stream, at position 1, when it is turned on again.
  The archived logs stay, since a setting can be lost by accident. They carry the ID of their stream, so they are never
  taken for a later one, and `restore --logs` can still use them with a backup of their time. They go when space runs
  short, or when a new archive reaches its limit. The start and `/status` (`kept_log_file_bytes`) say how much they
  take.
- **A backup notes where its logs begin:** an unlisted file `POSITION`, like `NEEDS`, with the stream, the term and the
  position of its first log, and a checksum of its own. Earlier builds ignore it. A damaged one counts as missing: the
  backup alone can still be restored, and with `--logs` it is refused. A restore with `--logs` also refuses logs of
  another stream, and a gap in the positions.
- **A restored database gets a new stream ID.** The restore copies neither `REPLICATION` nor `POSITION`, and its own logs
  have the changes that it carried out, without positions of the old stream. With the archive on, its first start makes
  a new stream, and counts the data from before as change 1, as for any database with data. So only backups made after
  the restore fit its archive. The old data directory and its archive stay as they are. Its replicas need a copy, as
  after any restore.
- **A replica can keep an archive of its own.** Its logs have the positions of its primary's stream, so its archive
  fits the primary's backups, and serves when the primary's disk is gone.

### When the moment can't be reached

The restore refuses and writes nothing. Every refusal names the nearest moment that can be reached:

| Case | The message says |
| --- | --- |
| The moment is before the backup | The backup is from X. Choose an older one |
| The moment is in the future | It is now X |
| The moment is after the last mark, and the live log is missing or its end damaged | The logs reach until Y, and writes after it may be missing |
| The backup is older than the archive, or has no intact `POSITION` | The archive begins at X. Choose a backup made after it |
| A log is missing in between, or of another stream | Which one, and the last moment before it |
| A log is damaged | Where, and the last moment before the damage |

There is no option to go past a gap.

### Tests

- Kill tests at each step of moving a log into the archive, of deleting the oldest, and of a restore.
- A random test with a model: random writes, deletions, limits, and steps of the clock, also back and forward; every
  second that the archive reaches is restored and compared with the model at that mark.
- A restore of a restored database never takes the logs of the first history.
- A new replica of a server whose archive began over data, or was off for a while, gets a copy and every point (built).

## Failure modes

| What happens | Result |
| --- | --- |
| `backup_dir` has too little space | Refused [before anything is written](#free-space) |
| It fills up while copying, or can't be written | The command fails with `BACKUP_DISK_FULL` or `IO`. The partial directory is removed. The database isn't affected |
| The disk of the database is full | [See above](#on-a-full-or-slow-disk) |
| The server is stopped | The backup ends, and its partial directory is removed |
| The server crashes or power fails | `<name>.partial` is left and never counts as a backup. The next one removes it |
| A segment is damaged | [See above](#damage) |
| Power fails during a restore | `RESTORING` is left, and the server refuses the directory |
| The backup was made by a newer Nova | If it has a file of a version that this build doesn't know, the check and the restore refuse it. They name the file, and the version of Nova that made the backup |

## Compatibility

- A backup can be restored by the same version of Nova and by later ones. The formats of its files are those of the
  database, so larger names, new versions of segments, and new versions of the small files need nothing here: all
  of them are read and written by the same code as in the database.
- A segment that is written again without expired points gets the version that merges write at that time, so a
  build before that can't open the restored database. The backup itself stays as it is.
- Nothing changes for databases without `backup_dir`. Their files stay the same.
- A backup with notes about lost points has version 2 of `BACKUP`, which earlier builds refuse as newer. Every other
  backup keeps version 1. The restored database has the notes in `GAPS`, and its queries say which points they lack,
  as those of the original did. New segments there get numbers above those of the notes, so that a note never applies
  to another segment. A replica gets its copy the same way, so it says the same.
- The restored `RULES` holds the default limit as entry of kind 3, after the kinds 1 and 2 of [RFC
  0019](0019-rollups.md#rules-next-version). This needs the same next version of that file. If backups are built
  first, they add that version. An earlier build refuses it. If the default limit was `forever`, nothing is stored,
  and the file stays as it was.

## Observability

- `nova_backup_last_success_timestamp_seconds`. **This is the one to alert on,** because backups that stop working
  are rarely noticed.
- `nova_backup_damaged_blocks` and `nova_backup_left_out_segments`, of the newest backup.
- `nova_backup_duration_seconds`, `nova_backup_bytes_total`, and `nova_backup_failures_total`.
- `/status` shows the last backup, and warns if it failed, held damage, or lacks segments.

After a restart, the time of the last success is read from the newest complete backup in `backup_dir`. This happens in
the background, so that a disk that is slow or away doesn't hold up the start. For the same reason, the server starts
with a warning if `backup_dir` doesn't exist. It isn't created, because the backups would then be on the wrong disk.

## Security

`BACKUP` needs the right `admin` of [RFC 0010](0010-passwords-and-encryption.md), once there are rights. A backup
holds all data, so it needs the same protection as the database. It has no passwords, and the documentation says that
the file with the users has to be saved separately. Deleted and expired points stay in old backups until those are
deleted.

A restore doesn't trust what it reads: lengths are checked before memory is reserved, names of files before
anything is written, and the contents by the same code that opens a database.

## Cost

To be measured before part 1 is merged, on one disk and on two:

- Writes per second and the slowest writes, and the time of queries, with and without a running backup.
- The pause for writes in step 1. It is the one that happens whenever memory is full, and should be as short.
- The memory of the server during a backup with 1,000,000 series, while segments are merged to free it.
- The time for a backup, a check, and a restore of 1, 10, and 50 GiB.

Each backup makes one more small segment, which is merged as usual.

## Testing

- **Under load:** clients write numbered points while backups are made. Each restored database must hold every
  write that was confirmed before the command, and the writes after that up to one point and no further. No batch
  may be cut.
- Merges, expiry, deletions, descriptions, rounds of rollups, and changes of rules happen in the middle of each
  step. After the restore, each value of a rollup must be what a query over the original points returns.
- **After a restore with deletions in every state,** new points are written for the same series and times. All of
  them must stay, also after a day and a restart.
- **Expired points:** random limits, rules, descriptions, and times for backup and restore are compared with a
  model. No point that had expired at the time of the restore may be visible, also with a longer limit afterwards
  or without any setting, except for the two kinds above. No other point may be missing.
- The server is killed at each step of a backup, and the restore at each of its own. Nothing incomplete may be
  accepted.
- **Disks that are really full,** as RFC 0012 tests them: the one with the backups before and while it is copied,
  and the one of the database. It must recover during a backup as it does without one.
- Every file of a backup is damaged, shortened, extended, removed, and exchanged with one from another backup.
  Every byte of `BACKUP` is changed, and it gets a fuzz target. Prepared paths such as `../x` are refused.
- A database with a damaged block, with a block that can't be read, and with a damaged index is backed up,
  restored, and repaired. Each of the small files is removed while the server runs.
- CI makes a backup of a real server, restores it, and compares every query, in each run.
- Things are broken on purpose, to see whether a test notices: capturing the rules at another time, skipping step
  2, recording rollups as done between the steps, too low a number for the first log, not holding on to files, and
  the name without `.partial` before the files are synchronized.

## Rollout of part 1

1. `crates/storage`: writing and checking a backup, and restoring one. This can be tested with directories alone.
2. `crates/engine`: separating the files of segments from their indexes, then cutting, waiting, and capturing.
3. `crates/protocol`, `crates/server`, and `crates/cli`: the commands, the setting, metrics, the test in CI, and a
   guide with examples for `cron`, for Docker, and for keeping the last 7 days.

Deleting points should be merged before step 1, because the restore depends on its numbers. Rollups can come before
or after. Whichever is second adds the rule that [nothing is recorded between the steps](#what-belongs-together).

## Alternatives

**Copying the logs as well.** The copy could begin at once, without waiting for memory to be written, and would
also work if points can't be moved to disk. But the last log grows while it is copied, it has to be cut at the
right place, and a restore would have to replay it. The wait is a few seconds.

**Hard links to the live segments** instead of copies. A backup would take no time and no space. But it would be
the same data on the same disk, so it protects from mistakes and not from a broken disk, and looks like a real
backup. Part 2 only links between backups.

**Sending the backup over the connection to `nova-cli`.** Convenient, and needs no space on the server. But a lost
connection would end it, and it needs its own format for the transfer. Replication has to solve this anyway.

**Leaving it to snapshots of the file system.** They work, but not everyone has them, and they can't be checked.

**Exporting points as text.** `nova-cli` can do this. It is slow for large databases, and has no rules or
deletions. It is good for moving a part of the data.

**Filtering expired points when the backup is made.** It would be smaller. But every segment would have to be
rewritten, and points that expire later have to be handled during the restore anyway.

**Leaving out damaged blocks.** The backup would look intact. But nobody would know later what was lost, and a file
that can still be read in part would be gone.

## Decisions

The owner decided these on 14 December 2026:

1. **Backups are only written to one directory that the settings name.** Clients that can name any path could write
   anywhere on the server.
2. **A restore leaves out points that have expired by the rules,** and says how many. `--keep-expired` brings back
   everything. The backup isn't changed, so nothing is lost.
3. **A damaged database is backed up anyway,** with a clear warning, the number of damaged blocks, and an exit code
   of its own. The warning also says to keep older backups, since they may have the damaged part intact.
4. **Nova never deletes a backup,** only the user does. The guide has a ready example, such as keeping the last 7
   days. Nova checks the free space before it starts, and refuses clearly.
5. **A restore brings back what was deleted after the backup,** with a clear warning. The guide explains it for
   people who must delete data by law.
6. **Restoring to a chosen moment (part 3) is built after part 1 is in use.** It is the largest part, and
   replication has to solve some of it. On 24 December 2026, this was lifted, with the design in part 3.
7. **The rest of a backup that was damaged later can be restored,** with an option that has to be given on purpose.
   Without it, the backup is refused. It isn't part of the first version.

## Open questions

- Whether `nova-server repair` should take damaged blocks from a backup, if it has the same segment.
- Whether `nova-server` should also make a backup of a stopped database. Copying the directory does the same.
