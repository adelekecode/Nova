# RFC 0027: Previews and a record of administrative commands

- Status: accepted on 24 December 2026, and implemented. [COMMANDS.md](../COMMANDS.md) describes how to use it
- Roadmap: Milestone 8, "Administrative dry-run and explain commands", and Milestone 10, "Audit logging for
  administrative actions"

## Problem

`DELETE MATCHING` and `RETENTION SET` can remove a great many points, and nothing says how many before they do. The
guide tells people to look first with `QUERY … COUNT`, which says nothing about files, and `RETENTION SET` has
nothing to look with at all. Afterwards, nothing says who removed the points, or from where. The server log has a
line for a deletion, without the user.

## Goals

- Before a command removes data, an operator can see what it would remove: series, points, segments, and bytes.
- A preview decides with the same code as the command, and a test compares the two.
- Afterwards, each administrative command is on record with its time, user, address, and result.
- The record never has a password or the value of a point. It takes a limited number of bytes, in memory and on
  disk.
- Writing and reading points takes no longer than before.

## Non-goals

- A record of writes and queries. Its costs would be very different.
- Undoing a command.
- Protection from somebody who controls the machine of the server. They can change any file.

## What Redis does

Read in the source of Redis 8.4.0:

| Redis | What it keeps |
| --- | --- |
| `ACL LOG` | Refusals only: failed logins, and commands, keys, and channels that a user may not use. In memory, 128 entries (`acllog-max-len`). An event that equals one of the latest 10 within 60 seconds raises its count instead of adding an entry. `ACL LOG RESET` empties it |
| `SLOWLOG` | Commands that took more than 10 ms, whoever sent them. In memory, 128 entries, each with at most 32 arguments of 128 bytes |
| `MONITOR` | Shows commands to a client while it is connected. Commands with the flag `admin` are left out |
| `ACL DRYRUN` | Whether a user may run a command. It doesn't say what the command would do |

So Redis has no record of who carried out an administrative command, and no preview of what one removes. It takes
care to keep passwords out: the arguments of `ACL SETUSER` and of `AUTH` are replaced before `SLOWLOG` and `MONITOR`
see them.

Nova takes over a record in memory with a limit, which a command shows, and the counting of equal refusals. It
differs in three places:

- **Commands that were carried out are recorded too.** They are what an operator asks about later.
- **The limit is in bytes.** A selector can have several KiB, so a number of entries says little about memory.
- **Refusals have a part of their own.** In a single list, whoever guesses passwords could push out the entries that
  matter, and that is just when they do.

## Previews

`EXPLAIN` before a command shows what the command would do, and does nothing. It already does this for `QUERY`.

| Command | What it shows |
| --- | --- |
| `EXPLAIN DELETE …`, with everything that `DELETE` accepts | What the deletion would hide at once, and [remove from files](../OPERATIONS.md#deleted-points) within a day |
| `EXPLAIN RETENTION SET <selector> <limit>` | What would expire with this rule and hasn't yet, and what would be kept that has expired and is still there |
| `EXPLAIN RETENTION REMOVE <selector>` | The same without the rule |
| `EXPLAIN MERGE` | The merges that would run now, one after the other |

The answer is one line, as for `EXPLAIN QUERY`:

```text
EXPLAIN series=12 points=34000 segments=3 bytes=81920 returning_points=0 rollups=0 blocks_lost=0 periods_removed=0 periods_recalculated=0
```

`series` counts those with at least one such point. `points` are those that a query could read before the command
and not after it, so a point that was replaced counts once. `segments` and `bytes` are the files on disk that have
some of them, and the blocks in these that have nothing else, which is what the disk gets back. Points that are only
in memory so far count in `points` alone. For a rule, `returning_points` says how many expired points could be read
again. `rollups` counts those that would lose values too, and `blocks_lost` the damaged blocks whose points are missing
in the count.

For rollups and rules into another series, a deletion takes away the values of the periods that it covers whole, and
calculates again those that it covers in part. `periods_removed` and `periods_recalculated` count them, once for each
rollup, from the times of the deletion and of the rollup alone, without reading a point: only periods between the
earliest and the latest point of the database count, but some of these may have no value, so they are the most that can
change. A deletion that would have to calculate again a period whose points have expired is refused with
`ROLLUP_FROZEN`, and so is its `EXPLAIN`.

**The same code.** A deletion is previewed with the same matching as the real one, and a rule with the same `Rules`
that the command would store. What is then counted goes through a query, so it has the same limits:
`query_timeout_ms`, the memory of a query, and a place among those that run. A preview that takes too long fails
like a query, and says nothing half true.

**Changes in between.** A preview counts what there is when it runs. Nothing is locked until the command follows,
because that would stop writes. A rule also keeps removing: what expires tomorrow isn't in the count.

**Who may ask:** those who may run the command.

`nova-server repair` shows what it would do without `--apply` already, and stays as it is.

`EXPLAIN MERGE` shows the merges with the same function that decides them, and from the same count as
`nova_merges_waiting`: `EXPLAIN merges=4 segments=24 points=1200000 bytes=5898240`. `segments` and `points` are those on
disk now that would be written again. `bytes` is what all of the merges read, so some of it counts more than once.

## The record

### What is recorded

| Kind | Commands |
| --- | --- |
| Points removed | `DELETE`, `RETENTION SET`, `RETENTION REMOVE`, `ROLLUP REMOVE` |
| Rules | `ROLLUP SET` |
| Backups | `BACKUP START`, and offline `repair --apply` and `restore` |
| Replication | `REPLICA PROMOTE`, `REPLICA OF`, and a promotion by automatic failover |
| Users | A change of the files with passwords and certificates: the names of users that came, went, or changed |
| Refusals | Failed logins, and commands that the user has no right to |

**What counts is the effect, and not the name.** Every way to remove points or to change rules is recorded, whatever
protocol it arrives in. So `TS.CREATERULE` and `TS.DELETERULE` are, as `ROLLUP SET` and `ROLLUP REMOVE` are. Others
that come later, such as `TS.DEL` and `TS.ALTER`, or commands over HTTP, belong in the record from the start.

Previews, lists, queries, and writes aren't recorded. Neither is `TS.CREATE` with a limit: every client that may
write can send it, often once for each of a million series, and it changes nothing about points that exist.

Each entry has a number, the time, the user, the address of the client, the command, and its result: `OK`, the code
of the error, or `UNANSWERED` if the connection ended before the answer, when the command may have been carried out.

### No passwords and no values

An entry is never made from what the client sent. It is made from the parsed command, by a function that names each
command and writes the parts that may be seen: selectors, series, times, limits, and names. A command that is added
later doesn't compile until somebody decides this for it, as is the case for rights already. `AUTH` and `HELLO`
become the entry `LOGIN` without any arguments.

**The user of a failed login is only recorded if there is such a user.** People type a password in place of the
name. The check compares digests, as for logins, so its time tells nothing about which users exist.

**Of a refused command, only the name is recorded,** without its arguments. Whoever sent it had no right to it, so its
text would only let that client fill the record.

An address of a primary, as in `REPLICA OF`, is recorded without anything before an `@`, since some people write a
password there.

Text of more than 1 KiB, such as a long selector, is cut, and the entry says how long it was.

**Nobody can make up a line.** Line breaks, other control characters, and invisible ones that change how a terminal
shows text are escaped once, when the entry is made. So the answer to `AUDIT`, the log, and the file all have the same
harmless text.

### Where it is kept

1. **In memory.** `AUDIT [<count>]` shows the newest entries. A quarter of the memory is for refusals. Within each
   part, the oldest go first.
2. **In the server log,** one line for each entry with the target `nova::audit`. Refusals with the same user, address,
   command and code are counted in one entry and have one line, for a minute after the first.
3. **In a file,** if `audit_file` is set: one JSON object per line. Before it would grow beyond `audit_file_bytes`,
   it is renamed to the same name with `.1` at the end, in place of an earlier one. So it takes at most twice as
   much. A line is in the file, and synchronized, before the client has its answer. Refusals aren't in the file,
   because somebody who guesses passwords from many addresses could fill it, and so remove what it is for.

**A thread of its own writes the file,** and no lock of the engine is held meanwhile. Only the client that sent the
command waits for its line, and for at most 10 seconds. A takeover by automatic failover hands its entry over and goes
on, and so does stopping the server. Lines that wait for the disk take at most 1 MiB. Those that don't fit are missing
in the file, and `/status` says so.

**Lines that arrive while the disk synchronizes others are written together,** in their order and with one
synchronization, so that many clients don't wait in line. Each client has its answer only after that. If the disk gets
full on the way, the lines that are whole stay, the next one is missing, and those after it are tried again. If the
synchronization fails, all of them count as missing and are cut off again, because a later one that succeeds says nothing
about them: the system may have forgotten that it didn't write them. One synchronization covers at most 64 KiB.

**The file is opened each time that lines are written,** since administrative commands are rare. So another program can
move it away, and a disk that was gone can come back, without a restart. Nova creates it with the mode 0600. It has to
be a normal file: a symbolic link isn't followed, because whoever can write to the directory could make Nova write
anywhere with one. A path inside the data directory is refused at the start, where `repair`, `restore`, and backups
would meet it.

`repair --apply` and `restore` run without a server. They write to the log and, if it is set, to the file.

### Failure modes

- **The file can't be written,** as on a full disk: the command is carried out and answered, since deleting is a way
  out of that. The entry is in memory and in the log, and `/status` and `DOCTOR` report the problem until an entry
  was written again.
- **The file can't be used at the start,** such as when its directory is missing: the server starts, and reports the
  same problem. A mistake in the settings is refused, as always.
- **The disk with the file hangs:** the client has its answer after 10 seconds, and `/status` reports the problem.
  Everyone else notices nothing.
- **The server stops while a line is written:** it doesn't wait. The entry of the last command may then only be in the
  log. In all other cases, a client that has its answer has its line in the file, or `/status` reports a problem.
- **A crash between the command and its entry:** the client had no answer. The server log has the line of the engine
  for a deletion.
- **A file that ends in the middle of a line,** after a crash: the next entry begins on a new line.
- **Many refusals:** equal ones are counted in one entry, and others only push out refusals.

### Replicas

Each server records what was sent to it. A deletion that a replica receives from its primary is on the record of the
primary.

## Commands and settings

| Name | Meaning |
| --- | --- |
| `EXPLAIN DELETE`, `EXPLAIN RETENTION SET`, `EXPLAIN RETENTION REMOVE`, `EXPLAIN MERGE` | Previews. Right `admin` |
| `AUDIT [<count>]` | The newest entries, 100 without a count. Right `admin` |
| `audit_memory_bytes` | Default 1 MiB, and at least 64 KiB. Without any memory, equal refusals couldn't be counted, and each would be a line in the log |
| `audit_file` | A path outside of the data directory. Not set by default |
| `audit_file_bytes` | Default 64 MiB, and at least 64 KiB |

Clients can't empty the record: that would remove what they just did.

## Compatibility

No file of the database changes, so going back to an earlier version is possible. `EXPLAIN` and `AUDIT` followed by
these words were errors before.

## Testing

- Each preview, then its command: the points that queries return before and after differ by exactly what the preview
  said. This runs with points in memory, in several segments, replaced, deleted before, and expired.
- A password as every argument of every command, over each protocol: it is never in the record, the log, or the
  file.
- Entries of every size: the memory never exceeds its limit, and refusals never push out a command.
- The file at its limit, on a full disk, after a crash in the middle of a line, and as a symbolic link.
- A disk that hangs: other clients go on, a promotion and a stop don't wait, and the client has its answer in time.

## Alternatives

- **A word after the command,** such as `DELETE … PREVIEW`. Whoever forgets it has deleted the points.
- **The name `ACL LOG`.** Clients of Redis would expect its fields, and only refusals.
- **A table in Nova itself.** Entries aren't numbers, and a deletion could remove them.

## Decisions

1. Previews are commands with `EXPLAIN` in front.
2. The name is `AUDIT`. Only `admin` can read it, and nobody can empty it.
3. The record is on by default in memory, with 1 MiB, and in the server log. The file is off until it has a path.
4. Refusals are recorded in a part of their own, and left out of the file.
5. A command goes on if the file can't be written.
6. A failed login shows the name only of users that exist.
