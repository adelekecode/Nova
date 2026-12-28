# RFC 0023: Upgrades and older files

- Status: accepted on 24 December 2026, with the owner's [answers](#questions-for-the-owner) at the end. Built: see
  [What was built](#what-was-built)
- Roadmap: Milestones 10 and 13 (issue N-38). Once the questions are answered, a policy has the promises, and a guide
  has the steps for operators

## Problem

New versions of Nova change files. They read old ones, but nobody has promised for how long. If somebody goes back to
the version before, it finds files that it doesn't know. Then it says "unsupported format version 2", which doesn't tell
which Nova is needed.

## Goals

- Every later version opens the databases of every release that the policy covers. CI proves it with real files.
- A version that is too old says which one is needed, and changes nothing.
- All files can be brought to the newest format at once, so that old code can be removed some day.
- Going back by one version is possible, or the release says before the upgrade that it isn't.

## Non-goals

- Changing files while the server is running. This happens by itself already, as segments are merged.
- Going back by several versions, or after new features were used.

## What happens today

| File | Versions that are read | An old one becomes new |
| --- | --- | --- |
| Segment | 1, and 2, whose index has long names and labels | When it is merged or written again |
| Manifest | 1; 2 if files must exist; 3 with the progress of rollups | With the next change |
| `RULES` | 1; 2 with kinds of rules, such as rollups | With the next change |
| `DELETIONS` | 1; 2 with deleted values of rollups | With the next change |
| `DESCRIPTIONS`, `GAPS` | 1 each | With the next change |
| `BACKUP`, the list of a backup | 1; 2 with notes about lost points | Never: a backup isn't changed |
| Log | Plain logs of earlier builds, which are only read, and salted ones. Kinds of records, the latest the long batch for long names | It is replaced 10 seconds after its first point by default, or after a million points |

Every file has its version in the first 12 bytes with a checksum of its own, so "too new" and "damaged" are different
from each other. The server doesn't start in both cases, and names the file.

## Which version is needed

A build can't know which later version can read a file. So the one that writes it leaves a note, the file `NEEDS` in the
data directory:

```text
nova 0.3.0
```

1. Before a build writes the first file that earlier ones can't read, it writes the lowest version that can read it into
   `NEEDS`, and synchronizes it.
2. Each build looks at it before it opens the database. If the version is higher than its own, it stops:

```text
Error: this database needs Nova 0.3.0 or later, and this is 0.2.1. Nothing was changed. Install 0.3.0, or restore a
backup from before the upgrade
```

The error's code is `NEEDS_NEWER_VERSION`, as for any error of the engine, but none of the programs that open a
database prints codes as they stop, so the message has to say everything.

- **It is only a note.** If it is missing or unreadable, the build goes on and looks at the files, which protect
  themselves as they do today.
- It is text, so that people and scripts can read it without knowing a format.
- It is in the first line, and everything after it is ignored. Later versions can add lines.
- A backup has it as well, so `check-backup` can say the same.

**Reading it has to be in the first release.** Otherwise that release, the one that most people would go back to, is the
one that can't explain itself. This is about 60 lines.

## `nova-server migrate`

```bash
nova-server migrate --data-dir ./nova-data
```

```text
File          Version   Files   Size       To do
segments      1         42      18.2 GiB   write again as version 2
segments      2         7       3.1 GiB    nothing
MANIFEST      2         1       4 KiB      nothing
RULES         1         1       310 B      write again as version 2
logs          -         2       80 MiB     move to segments

Needs 4.1 GiB of free space at most, and 12 GiB are free. Nothing was changed. Add --apply to start.
Afterwards, Nova 0.3.0 or later is needed.
```

It works on a database that no server has open, like `repair`, and only shows what it would do unless `--apply` is
given.

| Step with `--apply` | If it is interrupted |
| --- | --- |
| 1. Check all files. If one is damaged, stop and name `repair` | Nothing was changed |
| 2. Write `NEEDS` | Earlier versions refuse the database from here on |
| 3. Move the points in the logs to segments | The same as at any start |
| 4. Write each old segment again, one after the other. One change of the manifest replaces it | Each is either old or new. The next run goes on with the rest |
| 5. Write the small files again | The same |

- **It uses the code that merges use** to write segments, and the code of `repair` to replace them. Nothing about it is
  new except the choice of files.
- **Points don't change.** Expired and deleted ones are left out, as always when a segment is written again. After each
  segment, the number of points is compared, with those left out subtracted.
- **Space:** one segment at a time, so as much as the largest, at most about 4 GiB. Below `min_free_disk_bytes`, it
  stops.
- **Nobody has to use it for an upgrade.** It is for the last version before support for an old format ends, and for
  those who want the advantages of a new format at once.

## Formats are read first and written later

From version 1.0 on, a new format takes two releases:

| Release | Reads | Writes |
| --- | --- | --- |
| 1.4 | Old and new | Old. New if the setting `file_formats = "newest"` is given |
| 1.5 | Old and new | New |

So from 1.5, everybody can go back to 1.4 with all data. Without this, going back means restoring a backup, and what was
written since the upgrade is lost.

The price is that improvements arrive one release later, and that each format needs a setting for a while. Before 1.0,
this isn't worth it, because formats still change often.

A feature that needs a new format anyway, such as the first rollup, is different: nobody is surprised if they can't go
back after using it. The documentation of the feature says so, as that of `DELETE` does today.

## Testing

- **A database for each release.** When a release is made, its own program creates a small database in
  `tests/databases/<version>`: two segments, logs, limits, a deletion, described series, and names with all kinds of
  characters. Next to it is `expected.json` with everything that queries return. These files never change again.
- **CI opens a copy of each** with the new build, compares all answers, writes to it, restarts, and compares again. Then
  it does the same after `migrate --apply`.
- **Going back:** CI lets the new build write to the database of the last release, and opens it with the program of that
  release. It either works and has all points, or stops with the message above. The changelog must say which.
- `migrate` is stopped at every step and started again. Losing power is simulated as for merges.
- `NEEDS` with a higher, the same, and a lower version, empty, damaged, and with more lines.

Next to them, `crates/storage/tests/golden` has a store with one segment for each version of segments. It stays, because
it also proves the layout byte by byte.

## Failure modes

| What happens | Result |
| --- | --- |
| The new version doesn't start after an upgrade | Install the old one again. That works if the old one reads every format that the new one writes, which the changelog says. Otherwise the new one wrote `NEEDS` when it opened the database, and the old one names the version that is needed |
| Going back to a version without the archive of logs, with `log_archive_max_bytes` set | It refuses the unknown setting. Without it, it reads the role `off` in `REPLICATION` as replication that is off, and starts. Delete `REPLICATION` (with replication off) to end the archive's history: restores with older backups reach up to that start, `kept-logs/` stays unused, and the next upgrade begins a new history |
| The disk is full during `migrate` | It stops after the current file. The database can be opened |
| `NEEDS` can't be written | The change that needs it fails, like any other change of a file |
| Someone edits `NEEDS` to get around it | The files themselves refuse |

## Alternatives

- **The version in every file header.** It would have to be in files that exist already, and only helps once the right
  one is read.
- **`migrate` as part of the start.** With 100 GB, the server would be away for an hour without anyone having asked for
  it.
- **Converting back.** Each format would need a writer for the old one forever. Reading first and writing later gives
  the same for one version, without extra code.

## What was built

- **`NEEDS`** (`crates/storage/src/needs.rs`). A missing note means the first release, which reads every database
  that exists today. Each build has the lowest version that reads everything it writes, `WRITTEN`, and the builds of
  today have the first release there, so they write no note: a database of today is never refused by the first
  release. When a build starts to write a format that the first release can't read, `WRITTEN` becomes the first version
  that reads it, and the build writes and synchronizes the note when it opens a database, before it writes any file.
  This is coarser than "before the first such file", and simpler: a version that writes a new format notes it at once.
  With the answers below, that costs nothing. Before 1.0, going back means the backup anyway, and from 1.0 on, the
  version before reads what a release writes, so `WRITTEN` names that version.
- **The check** comes before the lock of the data directory and again with it, so every way of opening a database stops
  with that message and changes nothing: the server, `repair`, `segments`, and `migrate`. A missing, empty or
  damaged note never stops anything. A damaged one is written again with the version of the build that has just read
  the files.
- **Backups** have the note next to their files, without it being in the list of `BACKUP`, so that a backup without it,
  or with a damaged one, can still be restored. `check-backup` and `restore` check it first, and a restored database
  gets it. A copy for a replica is a backup, so a replica gets the primary's note with it. Its own writes add its own
  version's needs, and after a failover the new primary is a database like any other.
- **`nova-server migrate`** shows what it would do and changes nothing without `--apply`. It checks every segment first,
  and names `repair` if one is damaged. With `--apply`, it writes the note, moves the points of the logs to segments as
  a backup does, and writes each segment of an earlier format again with the code of repairs, one at a time. Each
  segment is replaced in one change of the manifest; the points of the new one plus the deleted ones that were left out
  must equal those of the old one, or nothing is changed. Before each step, it stops if the disk would have less free
  space than `min_free_disk_bytes` allows. Expired points stay: `migrate` changes formats, not data. The small files
  need nothing yet: every version of them that is read is still written. A database that replicates, or did, keeps
  its logs: the files of replication, a position in a log, or logs kept for replicas say so. Moving their points
  would start a log without a position and give up the kept logs, so that replicas would need a new copy.
- **A list of every format that this build writes,** with its newest version, is `WRITTEN_FORMATS` in the crates of
  storage, logs and replication, and a test compares it with a copy. Whoever changes a format has to change the copy,
  and its comment says to decide about `WRITTEN` and `docs/COMPATIBILITY.md` then.
- **Test databases** in `tests/databases/<version>`, made by the ignored test `make_a_test_database` in
  `crates/server/tests/databases.rs`, and the test `every_earlier_database_opens_with_the_same_answers`, which opens a
  copy of each, compares every answer, writes, restarts, runs `migrate --apply`, and compares again. There is no
  release yet, so the first is made by a development build and its directory says so.
- **The guide** is [docs/guides/upgrades.md](../guides/upgrades.md).

## Questions for the owner

The owner answered all three on 24 December 2026, with yes to each recommendation.

**1. After an update, should people be able to go back without losing anything?**

Someone updates on Monday. On Wednesday they find a problem and want the old version back. Meanwhile, sensors have
written for two days.

- **A:** They can go back, and everything is still there. For this, each improvement of the files arrives one version
  later.
- **B:** They restore the backup from Monday, and the two days are lost.

I recommend B until version 1.0, because the files still change often, with a clear note in each release. From 1.0 on, I
recommend A.

**Answer:** B before 1.0, and A from 1.0 on.

**2. How old may a database be?**

Someone finds a disk with Nova data from three years ago. Should today's Nova open it?

I recommend: yes, every version opens the files of every release before it, without an end date. Reading old files is
little code. If that ever changes, the last version that can do it has a command that converts everything, and the
release says so a year ahead.

**Answer:** yes, without an end date.

**3. Should the note with the needed version be in the first release?**

I recommend yes. Only the versions that know the note can explain themselves later, and the first one will be the one
most people go back to.

**Answer:** yes, it is in the first release.
