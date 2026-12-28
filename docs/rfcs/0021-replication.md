# RFC 0021: Replication

- Status: built, except for what [the changes while building it](#changes-while-building-it) list as not built yet. It follows the recommendation of [decision 6](../SECOND_HALF_PLAN.md#4-decisions-for-the-owner),
  which the owner hasn't confirmed yet. The [questions](#questions-for-the-owner) are at the end
- Checked against the code on 2026-12-16. [What changed since the first version](#changes-on-2026-12-16) is listed
  before the alternatives. Switching over without a person is [RFC 0026](0026-automatic-failover.md)
- Roadmap: Milestone 11 (issues N-41 to N-44)

## Problem

A database lives on one machine. If that machine is lost, so is everything since the last backup, and nobody can write
or read until a new one is set up. Queries can't be spread over several machines either.

## Goals

- A second server, the **replica**, gets a full copy of the first, the **primary**, and then follows it.
- Writes on the primary never wait for a replica, however slow it is.
- After any interruption, both hold the same points again. A short one only transfers what was missed.
- Replicas answer queries, and everyone can see how current they are.
- An operator can make a replica the new primary. A primary that learns that it was replaced refuses writes for good.
- What the old primary had confirmed and the new one lacks is kept in a file and reported, never dropped silently.
- Databases without replication don't change in any way.

## Non-goals

- Switching over without a person. [RFC 0026](0026-automatic-failover.md) (N-45) designs that, and builds on the
  terms here.
- Several servers that accept writes for the same data, and dividing data among servers.
- Replicas of replicas. A replica refuses to be followed, and names its primary.
- Waiting for replicas before a write is confirmed. The protocol reports what each replica has, so a command for it can
  come later, like `WAIT` in Redis.

## In short

```text
 clients ──writes──▶ primary ──changes, in order──▶ replica ◀──queries── clients
                      own log                        own log
                      own segments                   own segments
```

1. Every confirmed change has a number: each write or batch, each deletion, each change of a rule, each series that is
   created.
2. The primary sends what its log has, in the same order, once it is on its own disk.
3. The replica puts it in a log of its own and carries it out as if a client had sent it. From there, it is an ordinary
   Nova: it fills its own segments, merges them, and can be backed up.
4. A new replica, or one that was away for too long, first gets a copy made like a [backup](0020-backup-and-restore.md).

**Files are never compared between servers.** Two servers have the same points and different files, because each merges
when it suits it. Only numbers of changes mean the same on both.

## Part 1: The stream (N-41)

### Positions

A **position** is the number of changes since the stream began. It is a `u64` that goes up by one for each:

| Change | Comes from |
| --- | --- |
| One write, or one batch as a whole | `WRITE`, `BATCH`, `TS.ADD`, `TS.MADD`, HTTP, Prometheus, rollups |
| A deletion | `DELETE` |
| A limit was set or removed | `RETENTION SET`, `RETENTION REMOVE` |
| A series was created, with its labels and limit | `TS.CREATE`, and `TS.ADD` for a new key |
| A rollup was set or removed, or its frozen time rose | `ROLLUP`, once [RFC 0019](0019-rollups.md) is built |

A batch is one change, so a replica has all of it or nothing.

The number of a log and the place in it wouldn't do as a position. Both differ between servers, so they would mean
nothing after a replica was promoted.

### Streams and terms

Two things make sure that nobody mixes up positions:

- **The stream** has a random ID of 16 bytes. It is made when replication is first turned on. Servers with different IDs
  never exchange changes.
- **A term** is the time during which one server was the primary. It has a number that rises by one with each promotion,
  a random ID of 16 bytes, and the position at which it began.

Every server keeps the list of all terms. It answers the most important question, whether one server has everything that
another has, without comparing any data:

| Term | Began at position | |
| ---: | ---: | --- |
| 1 | 0 | Server A |
| 2 | 48,210 | Server B was promoted |

If A comes back at position 48,200 of term 1, it simply lacks 10 changes. If it comes back at 48,215 of term 1, then it
has 5 changes that B never saw. Its position is past the beginning of the next term, so the two histories have split.

The random ID of a term matters if two replicas are promoted at about the same time. Both then have a term 2, but not
the same one.

### In the log

The log already has every write in the right order. Replication only uses salted logs, which every log has been since
2026-12-15 ([RFC 0003](0003-labels.md)). When `replication` is turned on and the current log is still plain, Nova starts
a new one first.

**The start of a log** already exists: 4 KiB at the beginning of each salted log, with the marker `FB FF`, the version
of the start, and the salt, in two copies. With replication turned on, the start gets **version 3**, and each copy
gets these fields after the salt:

| Size | Field |
| ---: | --- |
| 16 | ID of the stream |
| 8 | Number of the term, `u64` |
| 16 | ID of the term |
| 8 | Position before the first change of this log, `u64` |

Each copy then has 60 bytes instead of 12, and its checksum covers all of them. The start of version 3 has a payload of
8 KiB, and its copies begin at bytes 12 and 4,096, so that one damaged block of 4 KiB still never hits both. A log gets
its name only once its start is durable, so a log never has writes without a position. Logs without replication keep
version 2, so nothing changes for them.

So the position of every change follows from its place in the log, and ordinary writes don't get any longer. A log
belongs to exactly one term. When a term begins, so does a log.

A start needs the number of changes in the last log, its last command, and the records of [finished
rounds](0019-rollups.md#on-a-replica) in all logs that it replays. It notes them while it reads the points, so each log is
read once. Only one that was damaged, or that ends with an interrupted write, is read again for them, after the start has
dealt with that.

**Marks don't count as changes.** Since 2026-12-15, a salted log notes after each synchronization how far it was
synchronized, with the time (`FA FF`). Each server writes its own marks, and they are never sent. They give the primary
the [mark for what may be sent](#what-may-be-sent) after a restart, and the time in the log for the [open
question](#open-questions) about restoring to a chosen moment.

The log gets one new kind of record. It uses a marker of [RFC 0003](0003-labels.md) that is assigned when this is
built. `FF`, `FE`, `FD`, `FC`, `FB`, and `FA`, each followed by `FF`, are taken.

**A change that isn't a write:**

| Size | Field |
| ---: | --- |
| 2 | Marker |
| 1 | Kind: 1 deletion, 2 limit set, 3 limit removed, 4 series created |
| 1 | 1 if it goes on in the next record, otherwise 0 |
| | The fields of the kind, or a part of them |

| Kind | Fields |
| ---: | --- |
| 1 | When it was accepted, first and last timestamp (`i64` each), 0 for a series or 1 for a selector, and its text |
| 2 | The limit in milliseconds as a `u64`, where 0 means forever, and the selector |
| 3 | The selector |
| 4 | The series, whether it has a limit and which, the number of labels, and the name and value of each |

Every text has its length before it, as a `u32`. Integers are little-endian, as everywhere.

A command can have 256 KiB and a record of the log only 32 KiB. So one change can take several records, which are
written together. It counts once, with the last of them. If a crash leaves only some, all of them are cut off as one
unfinished write.

### Two places for one change

Deletions and limits are already stored in `DELETIONS` and `RULES`, and described series in `DESCRIPTIONS`. Now the log
has them too. A crash can come between the two, and then a replica could have a deletion that the primary lacks, or the
other way around. So there is a fixed order, in which **the log decides**:

| Step | Crash or failure after it |
| --- | --- |
| 1. The record is durable in the log | The next start finds it as the last record, and carries out the command |
| 2. The file is replaced | Both have it |
| 3. The client gets its answer | Done |

- **Deletions and limits** keep the log locked during steps 1 and 2, as deletions do today. So only the last record of
  the last log can ever lack its counterpart. Writes wait for that long, about 20 ms for each of these rare commands.
- **Deletions that are carried out together** have a record each, one after the other at the start of a log, and all of
  them take step 1 at once, and then step 2. `DELETIONS` has all of them or none, so if it lacks the last one, a start
  carries out all deletions at the end of that log. A replica joins deletions that follow each other directly in the
  stream, whether its primary did or not: both logs have the same records in the same order either way.
- **If step 2 fails,** the file is first put back as it was, then the record is removed from the log. Until both worked,
  writes are refused with `IO`. Otherwise a later write could come after a change of which nobody knows whether it
  counts.
- **Series that are created** don't lock the log, because thousands can arrive at once. This is safe, because
  descriptions are only ever added. At the start, all that the logs have and the file lacks are added.

A deletion also starts a new log ([RFC 0013](0013-deleting-points.md#accepting-a-deletion)). Its record comes right
after the start of that log, so on both servers it applies to exactly the writes before it.

### What may be sent

**Only changes that are confirmed and on the primary's disk.** After each group of writes, the engine publishes how far
the log is durable. Whoever reads the log for a replica never looks past that mark.

- A write that failed and was rolled back was never before the mark.
- With the durability `fast`, the mark moves with each synchronization, so at least every `max_unsynced_ms`. Without
  this rule, a primary that loses power could forget changes that a replica has, and then give their numbers to other
  ones.
- If a synchronization fails with `fast`, the log may lack writes that were confirmed ([RFC
  0007](0007-durability-modes.md#when-a-synchronization-fails)). Nova then saves them from memory to a segment, where
  they have no positions anymore. Replicas need a new copy after that. It only happens when a disk is failing.

Reading happens in a task of its own for each replica, from the file. It never locks the log, and the writer never waits
for it.

**Only payloads are sent, never the headers of frames.** The checksum of each header in a salted log begins from the
salt, which must never leave the server. So the primary checks each frame, sends its payload, and the replica writes it
into its own log with its own salt. The CRC-32 of a change in `JOIN` is that of its payload.

### Keeping logs

Today, a log is deleted as soon as its points are in segments. A replica that was away needs it for longer. So a log
that isn't needed anymore moves to the directory `kept-logs` and stays there until the logs in it are larger than
`replication_log_bytes`.

- **The default is 4 GiB, but at most 10% of the disk.** With 10,000 points per second in batches and about 50 bytes for
  each, that is more than two hours.
- **They are the first to go when space is short.** Below `warn_free_disk_bytes`, the oldest are deleted until there is
  enough again. Writes are never refused because of them.
- Replicas keep them too. After a promotion, the other replicas can go on with the new primary without a new copy.
- Moving is a rename, so it costs nothing. In the data directory itself, everything looks as if the log had been
  deleted.

While a [copy](#the-copy) is being made, the logs since its beginning are kept beyond this limit, down to
`warn_free_disk_bytes`. Otherwise, a primary that writes faster than it copies would begin again and again.

### The file `REPLICATION`

| Part | Contents |
| --- | --- |
| Header, 12 bytes | `NVRP`, the version 1, 2 or 3, and the checksum of both, as in [RFC 0001](0001-segment-storage.md#conventions) |
| 1 | Role: 0 off, 1 primary, 2 replica, 3 handing over, 4 replaced, 5 installing a copy |
| 1 | 1 if a replica was connected since the last start, otherwise 0 |
| 16 | ID of this server, random |
| 16 | ID of the stream |
| 4 and variable | Address of the primary, or of the successor, as text. Empty if there is none |
| 4 | Number of terms, `u32` |
| 8, 16, 8 | For each: number, ID, and the position at which it began |
| 1 | Only in version 3: 1 if the ID and the name of a replica follow, otherwise 0 |
| 16, 4 and variable | In version 2, and in version 3 after a 1: the ID and the name of the replica that asked to take over |
| 4 | CRC-32 of everything after the header |

Only a server whose terms rise by more than 1,000 at once writes version 3: after many elections of automatic failover
that nobody won, the voters' term may be far above the last term of every server ([RFC 0026](0026-automatic-failover.md)),
and builds before version 3 took such a list for damage. Otherwise, only a server that hands over to a replica writes
version 2, so that it knows after a restart which replica it waits for, and every other state is written as version 1.
An older build refuses a version that it doesn't know as the file of a newer version. A file whose version doesn't fit
its terms is damaged, since no build writes it.

It is replaced like the manifest. **The manifest says that it must exist,** as for `RULES`. Without it, a replica would
take itself for an ordinary server and accept writes.

### The protocol

A replica connects to the usual address of the primary, encrypted if that is set up, and logs in like any client. Then
it sends one line:

```text
REPLICATE <lowest version> <highest version>
```

| Answer | Meaning |
| --- | --- |
| `OK <version> <version of Nova>` | From now on, both sides send messages as below, in the highest version that both know |
| `ERR REPLICATION_VERSION …` | They have none in common, or the primary's terms rise by more than 1,000 at once and the replica speaks no version from 3 on. The text names the versions of both, and which server to upgrade |
| `ERR REPLICATION_OFF …` | The setting `replication` isn't on |
| `ERR NOT_PRIMARY …` | It is a replica itself or was replaced. The text names the address to use |
| `ERR TOO_MANY_REPLICAS …` | There are 8 already |

Each message has a length (`u32`, at most 1 MiB), a kind (1 byte), its contents, and the CRC-32 of all that.

| Kind | From | Contents |
| --- | --- | --- |
| 1 `JOIN` | Replica | Its ID and name, the ID of the stream or zeros, the term and position of its last change, the CRC-32 of that change, and the highest kind of record that it understands |
| 2 `CONFIRM` | Replica | The position up to which everything is on its disk. After each synchronization, at least every second |
| 3 `HAVE` | Replica | Which segments of an interrupted copy it has already |
| 4 `TAKE_OVER` | Replica | [It is about to be promoted](#part-4-promoting-a-replica-n-44) |
| 5 `REPLACED` | Replica | It was promoted, with its list of terms |
| 6 `SUCCESSOR` | New primary | From version 2, the first message to the primary that it followed before: the ID of the stream, its list of terms, and its name. The answer is `CONFIRM` with the old primary's last position, or `REFUSED`; a primary that never began to hand over refuses with `STILL_PRIMARY` and goes on. A list of terms that rises by more than 1,000 at once is sent only from version 3 on: an older build refuses the call, as one without `SUCCESSOR` does |
| 10 `CONTINUE` | Primary | The list of terms, and the position after which changes follow |
| 11 `COPY` | Primary | A copy follows instead: its position, and path, length, and checksum of every file |
| 12 `DATA` | Primary | Number of the file, position in it, and at most 64 KiB |
| 13 `COPIED` | Primary | All files were sent, and the position from which on [queries are allowed](#the-copy) |
| 14 `CHANGES` | Primary | The position before the first one, their number, and the payload of each record |
| 15 `STATE` | Primary | Every second: its clock, its position, the position of the last change of a limit, and its default limit |
| 16 `LAST` | Primary | It accepts no more writes, and its last position |
| 17 `REFUSED` | Primary | A code and a text for people |

After `JOIN`, the primary decides:

| The replica's last change | Answer |
| --- | --- |
| Is in the primary's history, and the logs after it are still there | `CONTINUE` |
| Is in the history, but the logs after it are gone | `COPY` |
| There is none, because the replica is new | `COPY` |
| Lies past the end of its term | `REFUSED` with `DIVERGED`. [What happens then](#an-old-primary-comes-back) |
| Has the right position, but another checksum | `REFUSED` with `DIVERGED`. This can only happen if someone copied a data directory or changed one by hand |
| Has the checksum 0 | As above, without comparing checksums |
| Belongs to another stream | `REFUSED` with `OTHER_STREAM` |

**Built:** a replica that is refused with `DIVERGED` goes on by itself, as a server that the voters replaced does: it
writes the changes after the history that both share to a file of their own in `replaced/`, which the copy keeps, asks
for a new copy with the file `COPY_WANTED`, and follows again once the copy is in place. It does so at most once a day
for the same primary, so that a primary whose history keeps changing doesn't cost a copy each time: the file
**`DIVERGED`**, which the copy keeps too, counts the times and says when the next may be, never later than a day from
now if the clock was ahead when it was set. The count is stored before anything is set aside: while it can't be, as on
a full disk, nothing is set aside, no copy is asked for, and the line says why, so that the limit holds also across the
copy and a restart. `REPLICA` and `/status` say that it happened, and name the file, while the
copy isn't in place or the primary refuses it again. If its logs lack some of those changes, it stays refused with
`CHANGES_LOST` and keeps its data as it is. A replica of another database is refused with `OTHER_STREAM`, and stays
refused with its data untouched. Redis answers a replica whose history doesn't fit with a full copy, which discards what
the replica had; Nova keeps it in a file first.

Before a server deletes logs that it kept for replicas, it notes the checksum of the last change in them in the file
`LAST_CHANGE`: the letters `NOVALAST`, the stream, the position, the checksum, and a CRC-32 of all that. A replica that
has exactly this change can go on from the logs that are left, and a quiet server can have no other. The file is
replaced by a new one, which is durable before the logs go. The note counts only for its stream and position, on a
replica that joins and on a primary that is asked. No copy or backup includes it, and a copy that is put in place
removes it. The same holds for logs that go early because the disk is short of space, and only one thread at a time
deletes logs, so that the note is always about the change right before the oldest log that is left. If the note can't be
written, as on a full disk, the logs go nevertheless, and it is written again in the room that they leave. If that fails
too, the server writes a warning at once. To find the change, only the end of a log is read, since logs can go while the
disk is busy. A server knows where it is for the logs that it closed since its last start, and reads an older one as a
whole.

A replica that has its last change neither in a log nor in a note, and not from a copy either, sends 0 as its checksum.
It still sends the term and position: without them, the primary would take it for a new replica, and its own changes
would go without being set aside.

**If one side doesn't know the checksum,** the replica goes on, since its stream, term and position fit. The primary
writes one warning for each time that it joins, with the name of the replica, the position, and which of the two lacks
the checksum. The replica writes one only if it lacks the checksum itself, since `CONTINUE` doesn't say whether the
primary compared it. That can be added once the protocol needs a version 2 for another reason. The warning says that the
contents of the last change weren't compared, that nothing is known to be wrong, and that nothing has to be done.
Whoever wants to be sure moves the data directory of the replica aside, keeps it, and starts the replica with an empty
one. This can happen after an upgrade from a version without the note, to a replica that is exactly at the end of the
logs that one of the two deleted. The first logs that a server deletes after the upgrade leave a note, so from then on
it only happens if a note couldn't be written or was damaged. Nova doesn't send a copy there by itself. A copy would
delete changes that only the replica has, if there are any, and nobody would see it, which `DIVERGED` is there to
prevent. It would also send the whole database to each replica after an upgrade, almost always for nothing. Redis goes
on there as well: it compares its replication ID and the offset, and never the contents. A primary whose data began with
a copy knows the checksum of the last change in it from the copy.

The primary sends nothing for 10 seconds, or the replica confirms nothing for 30: the connection is closed. The replica
tries again after one second, and after at most 10.

### Servers with different versions

**Upgrade the replicas first, then the primary.** A replica of version 0.5 can follow a primary of 0.4. The other way
around, the primary could send a kind of record that the replica doesn't know. So the replica says which ones it knows,
and the primary refuses it at once if it may use others, and not days later when the first one comes.

**Built:** the `JOIN` of a replica carries the newest kind of record that it can store. 1 is the batches that every
build knows, 2 adds those with [long names](0016-longer-names-and-labels.md#log), 3 the command for a rule from one
series into another of [`TS.CREATERULE`](0019-rollups.md#part-3-tscreaterule), and 4 the [record of a finished
round](0019-rollups.md#on-a-replica) of a rollup. A primary refuses a replica that knows fewer kinds than it may write,
before it decides anything else, also before a copy, with `REFUSED` and the code `REPLICA_TOO_OLD` (byte 4). The text
names the primary's version, and says that replicas are upgraded before their primary. The replica keeps its data,
answers reads, and tries again after a second and after at most 10, as after a lost connection, so it follows by itself
once it is upgraded. An older build reads the code as its own `REPLICATION_VERSION`, with the same text.

The promise, from the first release with replication on: a replica can follow a primary of the same or the previous
minor version. With that, an upgrade needs no more than the seconds of a [planned
promotion](#planned-the-primary-is-reachable).

## Part 2: Copying and following (N-42)

### Setting it up

On the primary:

```toml
replication = true
```

The primary can have data already. That data counts as the first change, which no log has, so a new replica gets it with
a [copy](#the-copy).

On the replica, with an empty data directory:

```toml
replica_of = "10.0.0.5:7422"
primary_password_file = "/etc/nova/primary-password"
```

| Setting | Meaning |
| --- | --- |
| `replication` | Give changes positions, keep logs, and let replicas connect. Off by default |
| `replication_log_bytes` | [How much to keep](#keeping-logs) for replicas that were away |
| `replica_of` | Address of the primary. **It only counts for an empty data directory** |
| `replica_name` | How the primary shows this replica. The name of the machine by default |
| `primary_password_file`, `primary_user`, `primary_tls`, `primary_tls_ca` | How to log in to the primary, as for `nova-cli` |
| `max_replica_lag_ms` | How far behind a replica can be and still count as [ready](#how-far-behind). No limit by default |
| `min_replicas` | With how few replicas the primary still [accepts writes](#what-cant-be-prevented). 0 by default |
| `primary_allow_unencrypted` | [Connect without encryption](#security) to another machine. Off by default |

**After the first start, the stored role counts, and not the setting.** Think of a replica that was promoted at night.
If its configuration still says `replica_of`, the next restart must not turn it back and throw away everything since.
The server logs a warning if the two differ.

| Command | What it does |
| --- | --- |
| `REPLICA` | Shows the role, the positions, and each replica with its distance |
| `REPLICA OF <address>` | Follow another primary of the same stream |
| `REPLICA COPY DISCARD` | Delete the own data and get a [new copy](#the-copy). Only for a replica that has no room for both |
| `REPLICA PROMOTE` | [Become the primary](#part-4-promoting-a-replica-n-44) |

`REPLICA OF` never replaces data of another stream. If the directory has any, the answer is `NOT_EMPTY`. In Redis, the
same command empties the server, which has cost people their data.

All of them need the right `admin`. `REPLICATE` needs a right of its own, `replicate`, because a replica reads
everything. It becomes the fourth right, next to `read`, `write`, and `admin`, which exist already. Like them, it
stands alone: a user with `read` can't follow a primary. With only one password, everyone who is logged in has all of
them.

### The copy

It uses the first four steps of a [backup](0020-backup-and-restore.md#what-is-copied): start a new log, wait until
everything before it is in segments, note all files at one moment, and copy them while writes go on. Only the last step
differs, as the files go to the replica and not to a disk. The rules for a full disk, for damaged blocks, and for memory
are the same.

- **The position of the copy** is the one at the start of the log that the copy ends before. The stream goes on from
  there.
- **`RULES`, `DELETIONS`, and `DESCRIPTIONS` can be a little newer than that.** The stream then brings the same changes
  again, which does no harm: setting a limit or deleting a range twice has the same result as once. Until it has all of
  them, the replica answers no queries, because it would show a mixture of two moments.
- **Numbers are adapted as in a restore.** A deletion holds for logs and segments before certain numbers, so the
  replica's first log and segments get [higher ones](0020-backup-and-restore.md#restoring).
- **A copy that was interrupted** goes on with the segments that are still missing. The replica says which it has. The
  primary compares their lengths and the checksums of their indexes.

The files first go to the directory `incoming`. Once all are there and durable, `REPLICATION` gets the role
"installing", the old files are replaced, and the role changes to "replica". After a crash, the next start does these
steps again.

**Points that a copy lacks are set aside first.** A copy has the primary's notes of points that it can't read
([RFC 0020](0020-backup-and-restore.md)), and the replica may have some of them. Once all files of a copy that it
needs are written, the replica compares the copy's notes with its own, by series and time, and reads the points that
the copy may lack and it doesn't: those series in those times, or every series in that time for a note about all
series. A note about all series covers a time, so the file can also hold points that the copy has in other segments:
more than it lacks, never less.
They go to `replaced/copy-<time>.changes`, as `WRITE` commands in the format of [changes that were set
aside](#an-old-primary-comes-back), written and synced before the copy is renamed, so before it can go in place. After a
crash between the two, the next copy uses the same file again if it has the same points. The disk needs room for the
file beside the copy and what `min_free_disk_bytes` keeps free; if it hasn't, the copy is dropped, the replica keeps its
data, and it asks again as for a copy without room, with `copy_waits_for_room` saying how much the copy and the file
need. Reading them twice, once to count their bytes and once to write them, comes after the last part of the copy, when
the replica no longer reads from the connection, so it takes as long as it needs. `REPLICA` and `/status` name the newest
such file as `copy_lacked`, with how many points over which time, and
`replaced_changes` counts it with the others. Nova sends none of them again by itself, since a replica has exactly its
primary's data; `nova-server changes <file>` prints them, so that a person can decide. Redis, on a full
resynchronization, flushes the replica's data and loads the master's: it has no record of what a master lacks. A copy
of Nova says what it lacks, so the replica can keep it. A copy that a replica asks for only because it can't read a
segment is dropped instead, since that replica can go on without it (see [below](#changes-while-building-it)).

**A replica keeps its old data until the new copy is complete.** So for a while it needs room for both. If there isn't
enough, it stops, says how much is missing, and keeps answering queries with what it has. `REPLICA COPY DISCARD` deletes
the old data first, if someone decides that. If the primary broke during the copy, nothing would be left otherwise.

### Following

The replica takes the changes that have arrived, writes them to its own log, synchronizes once, carries them out, and
confirms. This is the same code as for writes of clients, so a crash at any step leaves complete changes, and the start
of its log says which was the last.

**It never skips a change.** If it can't carry one out, it stops there, goes on answering queries, and tries again:

| Reason | What to do |
| --- | --- |
| Its disk is full | Make room. It catches up by itself |
| Its memory is full | It waits, as writes do |
| `max_series` or another limit is lower than on the primary | Raise it. The message names the setting |

The limits for how fast clients may create series don't apply to it.

### Expired points

Each server removes expired points by itself. One thing must not happen: **a replica deletes points that the primary
still has.** That would be possible if limits change while it is cut off:

> At 12:00, someone sets a limit of one day for `cpu` by mistake, and then the connection breaks. At 12:05, they set it
> back to forever. The primary has deleted nothing, because it waits 10 minutes after every change. The replica doesn't
> know that, and would delete everything at 12:10.

So a replica uses two clocks:

- **For hiding** expired points in answers, its own clock, as today. This can always be undone.
- **For deleting** them, the time that the primary sent last with `STATE`, and only if it has the last change of a limit
  by then. If the connection breaks, this time stands still, and nothing is deleted.

The wait of `expiry_delay_ms` after a change counts by that time too, and begins again after each connection. This also
works if the disk of the replica is full: `STATE` still arrives, so expiry can make room.

**What can differ:** after a limit was raised, points that had already expired may be visible on one server and gone
from the other. It is the same on a single server today, where it depends on what has been removed already. Points that
haven't expired are always the same.

The **default limit** is a setting, and isn't stored in the database. The primary sends it, and the replica uses it as
long as it is a replica.

**After a promotion,** planned or with `FORCE`, the new primary deletes by its own clock and its own default limit. Both
can be wrong without anyone having noticed, because neither counted until then. So:

- **The wait of `expiry_delay_ms` begins again at the promotion,** as after a change of a limit or of the clock. Nothing
  is deleted for 10 minutes by default. With 0, there is no such wait, as today.
- **After the wait, the clock still can't do everything.** For deleting, "now" is never later than the newest point
  ([RFC 0008](0008-data-expiry.md#when-points-are-deleted)). A clock that is a year ahead hides nearly everything, which
  is noticed at once. But it deletes only what is too old compared with the newest point. This protection ends once a
  point with a wrong time is written, for example by `TS.ADD` with `*`. So the clock has to be corrected within the
  wait.
- **The replica says it before.** It compares its clock with the one that the primary sent last, plus the time since
  then by a clock that can't be set. If they differ by more than a minute, or the default limits differ, then `/status`
  and `REPLICA` show it all the time, and so does the answer to `REPLICA PROMOTE`.
- If the replica was restarted and hasn't reached the primary since, it has nothing to compare with. The answer says
  that too.

### Rollups

Only the primary calculates them. Their values arrive as ordinary writes.

A replica may not delete points of which a later primary would still need values. After each round, the primary
[records in the log](0019-rollups.md#on-a-replica) which changes the values of a rollup have, and the replica only
deletes points that they have. When it is promoted, it calculates what came after the last record. It can't go wrong,
because a value is always calculated from the whole period and written over the old one.

## Part 3: Reading from replicas (N-43)

### What a client sees

| Statement | |
| --- | --- |
| A replica shows the primary as it was at one position: every change before it, and none after | Always |
| A batch is there completely or not at all | Always |
| Points that were confirmed are on the replica too | Not at once. Usually in less than a second |
| Someone who just wrote a point finds it on a replica | **Not guaranteed.** Ask the primary for that |
| Two queries one after the other, on different replicas | The second can show an earlier state |
| A deleted point is gone | Once the deletion has arrived there |
| Expired points are hidden | By the clock of the replica, also while it is cut off |

Writes, `DELETE`, `RETENTION SET`, and `TS.CREATE` are refused:

```text
ERR READ_ONLY this server is a replica; write to 10.0.0.5:7422
```

Redis clients get `READONLY` as the first word, which some of them know.

### How far behind

The distance in changes is simple. The distance in seconds isn't, because it has to be right while nothing is written.
So the primary sends its clock and its position every second, and the replica remembers when it reached which position:

> Seconds behind = the last clock of the primary, minus the newest one whose position the replica has reached, plus the
> time since the last message.

It is 0 or 1 if nothing is written, grows while the replica is slow, and also grows while the connection is broken. Only
the clock of the primary is compared with itself, so a wrong clock on the replica changes nothing.

| Metric | On | Meaning |
| --- | --- | --- |
| `nova_replication_role` | Both | 1 for the label `role` that applies: `primary`, `replica`, `replaced` |
| `nova_replication_state_unstored` | Both | 1 while `REPLICATION` holds another state than the server keeps, which it writes again every second. A restart reads the file |
| `nova_replication_position` | Both | The last change that is on the disk |
| `nova_replicas` | Primary | Replicas that are connected |
| `nova_replica_lag_changes`, `nova_replica_lag_seconds` | Both | The distance. On the primary, with the label `replica`, of which there are at most 8 |
| `nova_max_replica_lag_seconds` | Both | The distance up to which a replica is ready, from `max_replica_lag_ms`. Missing if nothing is set |
| `nova_replication_log_bytes` | Both | Logs that are only kept for replicas |
| `nova_replication_log_limit_bytes` | Both | How much of them is kept at most, also if Nova chose it. A replica that needs older ones gets a full copy |
| `nova_replication_copies_total` | Replica | Full copies. If it rises often, `replication_log_bytes` is too small |
| `nova_replication_failed_copies` | Replica | Copies in a row that failed their check, while the replica waits to ask for the next. 0 otherwise |
| `nova_failing{task="replication"}` | Replica | Not connected, or can't go on. `/status` says why |

`/ready` is 503 until the first copy is complete. With the setting `max_replica_lag_ms`, it is also 503 while the
replica is further behind than that, so a load balancer takes it out. Queries are still answered then, because a person
who asks directly may prefer old data to none.

## Part 4: Promoting a replica (N-44)

### Planned: the primary is reachable

For example before an upgrade. **Nothing is lost.** On the replica:

```text
REPLICA PROMOTE
```

| Step | Server | What happens |
| ---: | --- | --- |
| 1 | Replica | Sends `TAKE_OVER` |
| 2 | Primary | Refuses new writes, finishes those that wait, and stores the role "handing over" |
| 3 | Primary | Sends its last position |
| 4 | Replica | Carries out everything up to there |
| 5 | Replica | Stores the next term with itself as primary. **From here on, it has been promoted** |
| 6 | Replica | Starts a new log, accepts writes, and answers `OK` |
| 7 | Primary | Gets `REPLACED`, and stores the role "replaced" |

If step 4 takes longer than 30 seconds, the replica gives up and tells the primary, which accepts writes again.

**If the connection breaks after step 3,** the old primary can't know whether step 5 happened. It then stays closed for
writes, also after a restart, until it hears from the other or an operator decides. It hears from the other in either
way: the replica follows it again in the same term, so it goes on as the primary, or the replica calls it as the new
primary, so it is replaced; a person can make it follow with `REPLICA OF` or make it the primary with `REPLICA PROMOTE
FORCE`, and time alone never lets it accept writes. A server that refuses writes is
noticed at once. Two that accept them may not be noticed for days.

### Unplanned: the primary is gone

`REPLICA PROMOTE` is refused then, and says what is known:

```text
ERR PRIMARY_UNREACHABLE 10.0.0.5:7422 doesn't answer. This replica has everything up to 14:03:07, 4 seconds
before the last contact. Make sure that the old server is off, then use REPLICA PROMOTE FORCE
```

`REPLICA PROMOTE FORCE` does only steps 5 and 6. With several replicas, take the one with the highest position, which
`REPLICA` shows. A replica whose copy isn't complete can never be promoted.

### What can be lost

| Durability of the primary | A planned promotion | An unplanned one |
| --- | --- | --- |
| `always`, `group` | Nothing | What was confirmed and hadn't arrived: usually below one second, or as much as `nova_replica_lag_seconds` showed |
| `fast`, the default of the server since 2026-12-15 | Nothing | The same, and up to `max_unsynced_ms` more, 1 second by default |

If the disk of the old server still works, nothing of it is lost for good, see below.

### How the old primary finds out

The new primary remembers the address of the old one and calls it every second until it has answered. So an old server
that is turned on again learns of its successor within about a second. It stores that, and from then on, it refuses
writes with `REPLACED` and the new address, also after a restart.

**It doesn't accept writes in that second either.** A primary that had a replica before it stopped waits at its start
until a replica or a successor has called, for at most 5 seconds. Queries are answered meanwhile. If nobody calls, it
goes on, and doesn't wait the next time.

**A server that hears of any term with the same or a higher number that isn't its own refuses writes.** If two replicas
were promoted at the same time, both stop as soon as one hears of the other, until an operator promotes one of them
again.

**Only another server of the same stream can tell it that.** Otherwise anyone who can log in could stop a primary with a
made-up term. A server takes terms only from these connections:

| Connection | What has to be true first |
| --- | --- |
| Another server called, and sent `REPLICATE` | It logged in with the right `replicate`, and its `JOIN` or `REPLACED` has the ID of this stream |
| This server called another one | The address is the one in `replica_of`, in `REPLICA OF`, or of the primary that it followed. The answer has the ID of this stream |

- Everything else is refused and changes nothing: with `NOPERM` without the right, and with `OTHER_STREAM` for another
  stream. No other command has a term in it, and neither has an answer to a client that this server would read.
- The ID of the stream is random, and only those with the right `admin` or `replicate` can see it.
- The list of terms has to agree with its own up to the point where the two split. A number above 2^63, or more than
  2^32 above the one before, is refused as damaged, so that there is always a higher one for the next promotion: at ten
  elections a second, the terms would last billions of years, and a rise of 2^32 would take more than 13 years. Up to version 2 of the protocol, a number more than 1,000 above the one before was refused too;
  version 3 carries such lists, which elections that nobody won can make.
- The log names the address and the user that the term came from. `REPLICA PROMOTE FORCE` on the server that was stopped
  makes it the primary again.

**With only one password,** everyone who is logged in has the right `replicate`, as every other right. They could also
delete everything. To keep programs from that, give them [users of their own](0010-passwords-and-encryption.md#rights).

### What can't be prevented

> Server A can't reach B anymore, but clients can still reach A. An operator promotes B. Both accept writes now, and A
> can't know it.

With two servers, no program can tell "the other one is off" from "the cable is broken". Nothing goes missing, because A
keeps its changes for the operator, but for a while there are two truths. So the documentation says to turn A off first,
or to cut it off from clients.

The setting `min_replicas` helps those who prefer refused writes to that. With 1, a primary refuses writes if no replica
has confirmed anything for 10 seconds. So A stops by itself after 10 seconds. The price is that A also stops when only B
fails. It is off by default.

### An old primary comes back

`REPLICA OF <new address>` makes it a replica.

- **If it has nothing that the new one lacks,** it goes on where it was.
- **Otherwise,** the changes after the beginning of the new term are kept in the file `replaced/<term>-<time>.changes`
  of the data directory, and it gets a new copy. The answer, the log, and `/status` say how many there are, and over
  which time.

`nova-server changes <file>` prints them as commands, such as `WRITE` and `DELETE`, so a person can decide which to send
again. Nova never does this by itself, because somebody may have written a newer value meanwhile.

If some of these changes aren't in its logs anymore, they can't be listed. Then `REPLICA OF` is refused with
`CHANGES_LOST`, and nothing is replaced. The operator keeps the directory, and starts the replica with an empty one.

The same holds for a replica that had more than the one that was promoted.

**With automatic failover on,** ([RFC 0026](0026-automatic-failover.md)), the old primary does this by itself once the
voters name the new primary, also after a restart, and goes on with the primary that they name last. It needs no
person, except for `CHANGES_LOST`, which it shows as `rejoin_failing` in `REPLICA` and `/status`. After a crash or a cut
network with the fast durability, it almost always has changes of its own, so a full copy is usual:

- **Room.** The copy goes beside the old data, which is deleted only once the copy is in place. Before anything is
  written, the replica compares the bytes that the copy's header lists, and `min_free_disk_bytes`, with what the disk
  has free. Without the room it writes nothing, shows `DISK_FULL` with both numbers in `REPLICA` and `/status`, and asks
  again after a minute, doubling up to an hour, since each request makes the primary prepare a copy. It asks at once
  when the disk has the room. Setting its own changes aside asks nothing of the primary, so after a full disk there it
  tries again after a second, doubling up to a minute. Meanwhile `REPLICA OF` makes it follow another server at once.
- **Crashes.** A file of changes is written to `.changes.new`, synchronized, and renamed; at a start, what ends in
  `.new` is deleted. A set-aside that finds a complete file of the same term with the same changes uses it again, so a
  crash leaves one file. `COPY_WANTED` names the files whose changes are still in the data: a replaced server keeps it at a
  start, and deletes only what a copy left. Whenever a server goes on with its data, as the primary or as a replica
  whose history fits, the files are marked `.restored` and `COPY_WANTED` goes; when a copy is in place, it goes with the
  old data.
- **Files.** Only a person deletes a file in `replaced/`. `/status` counts them and their bytes, as `replaced_changes`
  and `replaced_restored`.
- **When it doesn't happen:** with `failover = "observe"`, after `REPLICA PROMOTE ALONE` (`FAILOVER_OFF`), and when a
  person sends `REPLICA OF`, `REPLICA PROMOTE` or `ALONE` meanwhile.

Redis does the same with Sentinel, which sends an old master that is back `REPLICAOF` the new one, but the full sync
then replaces its data, and what only it had is gone. Redis also writes the copy beside the data with
`repl-diskless-load disabled`, its default, and fails and tries again when the disk has no room.

## Failure modes

| What happens | Result |
| --- | --- |
| The connection breaks | Both go on. The replica answers with what it has, and continues where it was |
| The replica is away for too long | It gets a new copy by itself, and keeps the old data until then |
| The primary crashes and starts again | It keeps its term. What was never confirmed may be in the log, as today, and is then sent too |
| A replica loses power | It goes back to its last synchronized change and gets the rest again |
| The disk of the primary is almost full | Kept logs are deleted first. Replicas that needed them get a new copy |
| A log of the primary is damaged | The replica gets a new copy, as the points are in memory or segments. The server starts again only after a repair, as today. **Promote a replica instead,** since it has the changes undamaged |
| `nova-server repair --apply` changed a log or `RULES` | Positions can't be trusted anymore, so a new stream begins. Replicas refuse to follow it with `OTHER_STREAM`, and keep their data. The repair says this first |
| A database was restored from a backup | The same. A backup has no `REPLICATION` |
| Segments of the primary are damaged | The replica isn't affected, unless it needs a new copy |
| `REPLICATION` is missing or damaged | The server doesn't start, and says how to go on |
| A data directory was copied, and both run | The checksum of the last change shows it as soon as one follows the other |
| A server sends wrong messages on purpose | They are checked like a log. Messages have a limit, and no memory is reserved by a number in them. But whoever has the right `replicate` can read everything and make a primary stop accepting writes |
| A client without the right `replicate` sends a made-up term | `NOPERM`. [Nothing changes](#how-the-old-primary-finds-out) |
| The clock of a replica is wrong when it is promoted | The answer says so if it can be known. Nothing is deleted [for 10 minutes](#expired-points) |
| A replica with a shorter default limit is promoted | The same |

## Compatibility

- **Without `replication`, nothing changes,** and earlier builds can open the database.
- **With it,** earlier builds refuse the log with `UNSUPPORTED_RECORD` and the manifest with its version, and change
  nothing.
- **Turning it off** starts a log without these records. `REPLICATION` stays with the role "off", so the manifest still
  needs it. Going back to an earlier build means restoring a backup.
- A replica can't be started with `replication = false`. It has to be promoted first, or it would accept writes without
  a term.
- `nova-server backup` and all queries work on replicas. A backup there takes work off the primary.

## Security

- Between machines, use encryption (part 2 of [RFC 0010](0010-passwords-and-encryption.md)). A replica refuses an
  unencrypted connection to another machine unless `primary_allow_unencrypted` is set, since the password and all points
  would be readable.
- Passwords are only in files and variables, never in `REPLICATION` or in an answer.
- Connections of replicas have places of their own, so clients can't take them.

## Testing

Most of it runs without a network: `crates/replication` only gets messages and a clock, and returns messages.

- **Both sides in one test,** with a connection that loses, cuts, and delays messages at random, and with crashes of
  either side at every step. After random writes, deletions, limits, and series, both must agree with a map in memory.
- **Losing power** at every synchronization of either side, with the simulated disk of `power_loss.rs`.
- **Every confirmed change has exactly one position,** across logs and restarts. A write that was rolled back never
  appears.
- **A limit that is set back while the replica is cut off.** It must not have deleted anything.
- **A promotion with a clock that is a year ahead,** and one with a shorter default limit. Nothing may be deleted before
  the wait is over, nor if the clock or the limit is corrected in time.
- **Made-up terms** from a client without the right `replicate`, with the right but for another stream, and with a
  number that is far too high. The primary must go on accepting writes.
- **Promotion** with connections between three servers that break at every step. At no time do two servers accept writes
  if they can reach each other, and every confirmed change is on the new primary or in a file.
- **Two versions:** CI runs the last release as primary and the new build as replica. Until there is a release, a
  server in a test can speak other versions and kinds of records, as the next version would: a newer replica follows an
  older primary, an older one follows a newer primary that sends nothing new, and one that knows fewer kinds of records
  is refused at once and says so, with every point in place. A change that only a newer version can read stops a replica
  before it.
- **A slow replica,** one that reads nothing for a minute: writes on the primary take as long as without one.
- A fuzz target for the messages, and one for `REPLICATION`.
- Planted mistakes: sending before the synchronization, counting a batch twice, using the own clock for deleting,
  forgetting to store the new term.

**To measure before it is accepted as done:** how much a replica slows down writes, with the goal of less than 5%, the
time of a planned promotion, and how fast a replica catches up compared with the fastest writes.

## Rollout

| Step | Issue | What it contains |
| ---: | --- | --- |
| 1 | N-41 | The start of version 3, the record for other changes, `REPLICATION`, the mark for durable changes, and keeping logs. Nothing is sent yet |
| 2 | N-41 | The messages and both sides as code without a network, with the fuzz target |
| 3 | N-42 | Following, without a copy: only for a replica that begins together with an empty primary |
| 4 | N-42 | The copy. It needs part 1 of the backups (N-26) |
| 5 | N-43 | Refusing writes, metrics, `/ready`, and the documentation |
| 6 | N-44 | Planned promotion, then `FORCE` and the old primary |

The backups (N-26), users with rights, and encryption (N-18) are built, so nothing that this needs is missing. Only
the [questions for the owner](#questions-for-the-owner) are open.

## Changes on 2026-12-16

The first version is from 2026-12-14. These parts of Nova changed since, and the RFC follows them now:

| What changed in Nova | What changed here |
| --- | --- |
| Every new log is salted, and begins with a start of 4 KiB | The ID of the stream and the term go into the start, as its version 3. There is no record of its own for them |
| The salt must never be in an answer or a message | `CHANGES` has payloads, and the replica frames them itself |
| Logs have marks with the synchronized length and the time | Marks aren't changes and aren't sent. They answer half of an open question |
| `fast` is the default of the server | The table of what can be lost says so |
| The rights `read`, `write`, and `admin` exist | `replicate` is a fourth one |
| [RFC 0022](0022-protocol-versions.md) makes `HELLO` a command for clients | The first message of a replica is called `JOIN` |
| Backups and encryption are built | The rollout has no step that waits for them |
| Automatic failover has a design | [RFC 0026](0026-automatic-failover.md) |

## Changes while building it

These came up while Part 1 was built, and the code follows them:

| What the RFC said | What Nova does, and why |
| --- | --- |
| The start of a log gets version 3 with the stream and the term | A **position record** follows the start instead: a frame of its own with the marker `F9 FF`, the stream, the term, and the position before the next change. The start stays at version 2, so a server of an earlier version can still read the log as long as replication was never on, and a log can get a new term without a new start |
| `CONTINUE` has the terms and the position | It has the **ID of the stream** first, because a new replica that joined with zeros has to learn it |
| `COPY` has the position and the files | It has the ID of the stream first, for the same reason, then the terms and the CRC-32 of the last change in the copy, so that the replica can join with them later. The CRC-32 is 0 when the primary no longer has that change, and then only the terms are compared, which already shows that the histories agree |
| A replica stores a copy and starts from it | It stores the copy in `incoming.partial`, renames it to `incoming` once every file is durable and its CRC-32 is right, and stops serving. The server then starts again within the same process: before the engine opens, the copy takes the place of the data, as a restore would. An interrupted copy begins again from nothing, and what it wrote is deleted at once, so that it takes no room meanwhile. An interrupted installation is finished at the next start |
| Kept logs are in the directory `replication` | They are in `kept-logs`, because on macOS, whose disks don't tell capitals from small letters by default, `replication` would be the same name as the file `REPLICATION` |
| If storing the file fails, the record is removed from the log | The record **stays**, and the change is carried out again before anything else is written: the next write, deletion or change of a rule tries it first, and gets its error until it works. Taking a record out of a log that may already be on its way to a replica can't be done safely, and the log decides anyway |
| Commands in the log | A command is a change of its own, with the marker `F8 FF`, a version, and then its kind and parts: the series or selector as text, the range, or the limit in milliseconds. Replaying a log at a start skips commands, because they were carried out when they were written, and a replica stores a command exactly as it came, so that both logs have the same changes. Only a server with replication writes them, and only a rule that changes something gets one |
| The next start carries out the last record | It carries out a deletion only if the list of deletions lacks one that begins at that log, and it keeps a deletion in that list as long as its log is the last one, even if its points are gone. Otherwise a start could not tell a deletion that was never stored from one that is finished |
| `ROLLUP SET` is sent as a command | Its command also carries the **time the rollup was created**, on the primary's clock, because a rollup only covers points from then on. `ROLLUP REMOVE` and `TS.CREATE` are commands too. With replication, `TS.CREATE` holds the log for a moment, so that nothing comes in between |
| A replica calculates rollups like a primary | It **calculates none**. Its values arrive as writes once the primary has calculated them, so both have the same values. After each round, the log gets a [record](0019-rollups.md#on-a-replica) of how far it went, so a replica reads its values like a primary and calculates what came later from the points when it is asked. After a promotion, the new primary goes on after the last record |
| Points expire on a replica by its own clock | They expire by the **primary's clock**, which comes with `STATE` every second, and only once the replica has every change of a limit that the primary had made by then (`last_limit_change`). Until a replica has heard from its primary, nothing expires. Otherwise a replica could remove points that the primary still has, under a limit that it hadn't received yet |
| `max_replica_lag_ms` has no limit by default | It is **0 by default**, which sets no limit, as `replication_log_bytes = 0` and other settings do |
| Both sides show the distance in seconds | The primary measures it by its own clock: it notes which change it had each second, and a replica that confirmed a change is behind since the primary had the next one. `nova_replication_copies_total` counts the copies since the process started |
| `REPLICA` shows the role and the replicas | It shows them on **one line**, as `INFO` does, because the text protocol has one answer per line |
| A replica that takes over waits for its primary | The **primary closes the log for writes** under the same lock that writes take, so a write that started before can't slip in after the last position. Only the changes that the replica sends back are stored. A promotion is carried out by the task that follows the primary, so nothing else stores changes in the meantime |
| The old primary stores the address of the new one | It stores the **name** under which the replica joined (`replica_name`), since that is all it knows of it |
| After a promotion the wait for removing points begins again | It begins again whenever a new term begins, also on a server that was promoted with `FORCE` |
| `REPLICA OF` | Built. It **asks the other server first** with the `JOIN` of a replica, and changes nothing unless the answer is to continue or to send a copy, so a mistyped address or a server of other data can't change anything. A primary stops writes as for a handover while it asks, and accepts them again if the answer is no. The primary answers a replica whose history split with the new message `DIVERGED`, which has its terms, so that the replica can say how many changes the other one lacks: those after the first term that differs, in either history. The task that follows a primary runs on a primary too, and waits until it becomes a replica |
| `replaced-<term>-<time>.changes` | Built, as **`replaced/<term>-<time>.changes`**: a directory that the copy keeps, so that one name needs keeping rather than every file, with the time in UTC such as `20261216T104500Z`. It has the changes after the position that both histories share, read from the logs while writes are stopped, each with its length and CRC-32. Then the server writes the file `COPY_WANTED`, and its `JOIN` asks for a copy with a new flag at its end, which is sent only when set, so that an older primary reads every other `JOIN`. The copy deletes that file with the old data. Until the copy is in place, the replica doesn't stand, and only a person promotes it, with its old data: see the next row. The answer is `OK` with how many changes and points there are, over which time, and the file; `/status` doesn't say it yet. If the logs lack some of these changes, the answer is the new code **`CHANGES_LOST`**, and nothing changed. `nova-server changes <file>` prints `WRITE`, `DELETE`, and `RETENTION` commands, and a rollup or a description as a comment |
| A replica keeps its old data until the copy is in place | And a person can **go on with it**: `REPLICA PROMOTE FORCE`, through the voters, or `ALONE` promotes a replica that waits for a copy or receives one, with the data that it has, until the copy is renamed to `incoming`. Then the answer is `COPY_INCOMPLETE`, since the copy goes in place at once. Without a person, such a replica never stands. A lock keeps a complete copy from being renamed while the promotion runs. Once the role `primary` is stored, the server renames the files in `replaced` that `COPY_WANTED` names to end in `.restored`, since its data has those changes again, so that nobody sends them twice, and never over a file that has that name already; then it deletes `incoming.partial`, and last `COPY_WANTED`. `COPY_WANTED` names one file on each line, and is replaced by a new file once that is durable, so that a crash leaves the old names or the new ones. Only names of the form `<term>-<time>.changes` count: a path, a line that isn't text or anything else is ignored with a warning. A file that can't be renamed, or a `COPY_WANTED` that can't be read, gives a warning and doesn't stop the start: `COPY_WANTED` then stays, and the next start tries again. A crash in between leaves a replica that waits for its copy, or a primary on its old data that finishes these steps at its next start, where a server that isn't a replica deletes what a copy left. The answer is `OK` with what the server lacks: what the other primary confirmed after the position that both share, or after its own last change if it was only behind, in which term, and up to at least where its copy ended, with how many changes that is. Redis lets `REPLICAOF NO ONE` stop a transfer and keep the old data too, and Sentinel may promote such a replica by itself; Nova leaves it to a person, who reads what is lost |
| The replica says it before a promotion | Built: `REPLICA` shows `clock_off_ms` and `fits_primary=false`, `/status` shows `unfit_to_promote`, and the answer to `REPLICA PROMOTE` is `OK` followed by what differs |
| A replica can't read a segment | Its primary may still have the segment's points, so the replica **asks for a new copy** once a try has failed for an hour, and only for a segment whose points can't be intact by what the tries found, as the engine counts tries before it gives a segment up (RFC 0020): a disk that is gone for a moment costs no copy. The file **`LOST-COPY`**, which the copy keeps, says whether a copy is asked for, and when the next may be: a day after the last, also across restarts, and never later than that wait from now, also if the clock was ahead when the time was set. An older build ignores it. The replica drops its connection, and joins again with the flag of `JOIN` that asks for a copy. Unlike `COPY_WANTED`, this doesn't count as lacking data: the replica keeps its data and answers reads until the copy is complete, still stands in elections, and a person or the voters can promote it meanwhile. Then it goes on with its own data, which lacks only that segment and what the primary confirmed since, the copy ends, and the request with it. The copy's notes say which points it lacks, and its files come in the order of their paths, so `GAPS` comes before any segment. If its notes say that it lacks points which the replica doesn't say it lacks, by series and time whatever the segments, the copy would take points that only the replica still has. The replica drops it then, before its segments come, keeps its data, warns once, follows the primary again, and asks again after a week at the earliest. This also catches points that the primary lost while it made the copy. Once the copy is in place, the request ends |
| A replica refuses a change of its primary | It can't store anything after that change, which comes again each time it joins, so it **asks for a new copy**, which has the change, with the same file `COPY_WANTED`. Only a change counts that trying again can't change: a rule, rollup, or deletion that isn't valid, the limits on rules and rollups, which every server of a version shares, a rollup that exists already or doesn't exist, the name of a rollup that series of the replica use already, and a change to the values of a rollup. A deletion that cuts a period of a rollup whose points are gone on the replica [is carried out](0019-rollups.md#deleting-points). A disk or memory that is short or fails, the limits that the replica's settings set, and deletions that wait for their points are tried again, and a change that only a newer version can read keeps the replica where it is, since a copy can't help with any of them. The file **`REFUSED`**, which the copy keeps, says which change of which primary was refused and why, and counts the copies in a row. A refusal can come back after the copy: each server checks a new rollup against the series that it still has points for, and points expire by each server's own clock, and a newer primary can accept what an older replica refuses. So a refusal before the replica stored anything after the last one waits before the next copy, a minute, doubling up to an hour, and never longer than that, also if the clock was ahead when the time was set. Meanwhile the replica keeps its data and answers reads, and `REPLICA` and `/status` say which change was refused, why, and when the next copy comes. Another primary may not have the change, so a replica that follows another one joins it at once, and counts on if it sends the same change. The file goes once the replica stored a change after the refused one, and on a server that isn't a replica |
| The new primary calls the old one | Built, as the message **`SUCCESSOR`** of version 2 of the protocol, without automatic failover, where the voters tell the old primary. A server that took over keeps the address of the primary that it followed, and calls it until it answers, also after a restart, with pauses that double from a second to a minute; they start again from a second at a start and for a new takeover. The call ends only a wait: the old one must have stored "handing over". It checks that the stream is its own and that the caller's terms are its own with newer ones after them; then it stores the role "replaced" with the caller's name. A primary refuses the call with `STILL_PRIMARY`, stores nothing and goes on accepting writes, and the new primary shows in `/status`, `REPLICA` (`old_primary_writes`) and as a problem that two servers accept writes, until a person sends `REPLICA OF` to one of them. Only a server that waits answers `DIVERGED` or `OTHER_STREAM`, so these end the calls with the old one refusing writes. An older build refuses version 2 and stores no handover, and an address that can't be used, such as with a certificate that can't be read, means that nobody asked: then it isn't known whether the old one accepts writes, `/status` and `REPLICA` (`old_primary_unknown`) say so, and the calls go on, since an upgrade or a new certificate may change it. A server that hands over stores the replica that asked, in version 2 of `REPLICATION`, and lets that replica follow again once its handover no longer runs, if its last change is in a term of this server: it never wrote in one of its own, so the old primary goes on. While a handover runs, `REPLICA OF` is refused with the seconds to wait; after that it works as on a replaced server. `REPLICA` shows `handover`, `handover_to`, and `handover_term`, and `/status` says what the server waits for and what a person can do. Redis keeps the state of a `FAILOVER` only in memory, and a restart forgets it |
| Not built yet | `REPLICA COPY DISCARD`, a primary stepping down when a new primary calls it with `SUCCESSOR`, the wait of 5 seconds at a start, `min_replicas`, and a replica using the default limit that its primary sends; it compares it with its own instead. Without [automatic failover](0026-automatic-failover.md), other replicas don't follow a new primary by themselves. A primary can't step down on `SUCCESSOR`, since a copy of a replica's disk promoted with `FORCE` on another machine has the same stream and fitting terms: only a person can tell the two apart, and Redis without Sentinel leaves the old master a master too |

## Alternatives

- **Sending files** instead of changes. The replica would have the same segments and no work with merging. But it would
  be behind by a whole segment, or it would need the log anyway. Both servers would also have to merge in step.
- **The position as number of the log and place in it,** as PostgreSQL does. It needs no new record, but means nothing
  on another server, see [above](#positions).
- **A second log only for replicas.** The normal one wouldn't change, but every write would be synchronized twice.
- **Only writes in the stream,** with the small files sent whole after each change. Simpler, but nobody would know which
  writes a deletion came after.
- **A number in every record.** It would cost 8 bytes for each write, and a count gives the same.
- **Waiting for a replica before confirming.** See question 1. It can be added without changing anything here, since
  replicas report what they have.
- **Raft,** in which a majority decides. It needs three servers and waits for two of them with every write. N-45
  compares it for switching over automatically.
- **Emptying a server with `REPLICA OF`,** as Redis does. One wrong address would delete a database.

## Open questions

These don't block acceptance:

- Are 8 replicas, 10 seconds, and 5 seconds the right numbers?
- Should an old primary that is replaced in a planned promotion follow the new one by itself? It would need to know at
  which address others reach it.
- Can kept logs also serve for [restoring to a chosen
  moment](0020-backup-and-restore.md#part-3-restoring-to-a-chosen-moment)? The marks give the time in the log, at least
  once a second. What is missing is a way to stop at one of them, which RFC 0020 has to decide.
- Should replicas that ask at about the same time share a copy? Today each gets its own, one after the other, and one
  that asks while another copy is made tries again up to 10 seconds later. In Redis, replicas that ask while a copy is
  written to disk get the same file, and without a disk it waits 5 seconds for others before it starts one.

## Questions for the owner

**1. Should a write wait until the second server has it too?**

Think of a sensor that writes "21.5 degrees". Nova saves it on its disk and answers "OK". Half a second later, that
machine burns down.

- **A: Don't wait** (recommended, and how Redis does it). The answer comes as fast as today. In the example, the last
  second can be missing on the second server.
- **B: Always wait.** Nothing is missing. But every write takes longer, above all if the second server is far away. And
  if the second server breaks, writing stops on the first as well.

I recommend A. Waiting can be added later as a choice for single writes that matter.

**2. How long may the second server be away before everything is copied again?**

Say it is off for an hour because of an update. If Nova has kept the last hour, it only sends that. If not, it copies
the whole database, which can take hours for a large one. Keeping more needs more disk space.

I recommend keeping up to 4 GB, but never more than a tenth of the disk. That's about two hours with 10,000 values per
second, and days for most users. It can be changed.

**3. What should the second server do if it loses the first one?**

Someone has a dashboard that reads from the second server. The connection between the two breaks, so the numbers get
older and older.

- **A: Keep answering** (recommended), and show clearly how old the data is. Who wants to can set that it counts as "not
  ready" after, say, 30 seconds.
- **B: Refuse to answer.** Nobody sees old numbers, but the dashboard is empty, just when something is wrong.

**4. Who decides that the second server takes over?**

- **A: A person, with one command** (recommended for now). If the first server can't be reached, the command asks to say
  so on purpose with an extra word, because otherwise two servers could both accept writes.
- **B: Nova itself.** That's faster at night, but it needs at least three servers to be safe. With two, Nova can't tell
  whether the other one is off or only the cable is broken. There is a separate plan for it (N-45).

**5. May the second server delete its old copy to make room for a new one?**

It was away for a week and needs a new copy, but its disk has no room for the old and the new one at once. If it deletes
the old one first and the first server breaks an hour later, both are gone.

I recommend no. It stops, says how much room is missing, and keeps the old copy. A person can then decide otherwise with
a command.

**6. Should the first server stop accepting writes when it is alone?**

Only a choice for later, and off at first: "no second server for 10 seconds, so accept nothing more". It prevents two
servers from both accepting writes when the connection between them is cut. But if only the second server breaks, the
first stops too.

I recommend off, as a setting for those who need it.
