# RFC 0007: Durability modes

- Status: implemented in `crates/wal`, `crates/engine`, and `crates/server`
- Roadmap: Milestone 3

## Problem

Nova synchronizes the log before it acknowledges a write, and lets writes that arrive together share that
([decision 0001](../adr/0001-group-commit.md)). One client that waits for each answer still gets only about
200 writes per second on a laptop's SSD. For many metrics, losing the last second when the power fails
would be acceptable, but there is no way to choose that.

## Goals

- Let operators choose between safety and speed. Speed is the default, as in Redis, since Nova starts by itself after
  losing power in every mode (see [The default](#the-default)).
- Say exactly what each mode can lose, and keep to that when the disk is slow or fails.
- Make it easy to see which mode a server uses.

## Non-goals

- A mode for each write or client.
- Skipping the log. Every mode writes it before it acknowledges.
- A mode without any limit on what can be lost. A large `max_unsynced_ms` comes close.

## Design

`durability` selects the mode.

| Mode | A write is acknowledged | Process ends or is killed | Power or operating system fails |
| --- | --- | --- | --- |
| `always` | after a synchronization of its own | Nothing is lost | Nothing is lost |
| `group` | after a synchronization that waiting writes share | Nothing is lost | Nothing is lost |
| `fast` (default) | once the operating system has it | Nothing is lost | The last writes are lost, up to `max_unsynced_ms` of them |

`always` and `group` give the same guarantee. With `always`, a failed synchronization refuses one write
instead of a group, and writes of many clients take turns. It exists for that, and as a baseline.

### The default

Until December 2026 the default was `group`, and `fast` was called `unsafe`. The owner decided that writes are
confirmed before they are on the disk by default, as Redis does with its usual settings, once Nova starts by itself
after losing power in that mode. It does: the unsynchronized end of a log is cut off by itself, and a damaged log is
read as far as it can be and kept ([damaged log](../guides/problems/damaged-log.md)). Nothing needs
`nova-server repair`.

`unsafe` is still accepted as another name for `fast`, from the config file, the environment, and the command line,
with a warning that says to write `fast`. Use `group` for data where even the last second matters.

The engine alone keeps `group` as its default, so that a program that embeds it loses nothing unless it asks for that.

### What `fast` promises

Acknowledged writes that losing power can undo were all stored within one period of `max_unsynced_ms`, 1000
by default. Two things ensure this:

- A thread synchronizes the log every half period if there is anything to synchronize. It doesn't lock the
  log meanwhile, so writes go on.
- If the oldest of these writes reaches the limit anyway, because the disk is slow, the next group
  synchronizes the log itself before it is stored. Clients then wait for the disk, as they would with
  `group`, but the promise holds.

The period limits which writes can be lost, not for how long. If the disk hangs while no more writes arrive,
those that were acknowledged stay in danger until it answers. `nova_unsynced_seconds` shows this.

The log is also synchronized before writes have to wait for memory, when Nova shuts down, and whenever it
starts a new log. The new log takes writes while the old one is synchronized, and says at its start that it
follows a log that isn't durable yet. If the old log turns out to be torn, recovery removes the new one
([RFC 0012](0012-full-and-slow-disks.md#a-new-log-without-waiting)). So a power failure still only takes writes
from the end, and never some before others that stay.

### When a synchronization fails

Some systems drop data that they failed to write and report success the next time, so trying again proves
nothing. The points are still in memory, though. Therefore:

1. Every write is refused until a synchronization succeeds, with `DISK_FULL` if there was no space, and with `IO`
   otherwise.
2. Then a new log is started. This seals the points in memory, and they are written to a segment, which is
   synchronized on its own.

A write that fails while earlier ones aren't synchronized leads to step 2 as well, since undoing it also
needs the disk.

### Opening a database

A log that was in use is synchronized before it is replayed, in every mode. It can hold writes that the last
process had not synchronized. Without this, later writes in a new log could outlive them, and recovery would
report damage.

## Failure modes

| What happens | Result |
| --- | --- |
| The process is killed | Nothing is lost. The operating system still has the writes |
| Power fails with `fast` | The last writes are lost. Nova cuts off the end of the log by itself, see below |
| The disk is slow with `fast` | Writes wait once the oldest unsynchronized one reaches the limit |
| A synchronization fails with `fast` | Writes are refused until one succeeds, then the points are stored again |
| Power fails between a failed synchronization and that | Writes since the last success can be lost, even if they are older than the limit |
| The disk claims to have synchronized but has not | No mode can help |

**The end of a log.** The operating system can write unsynchronized parts of a log in any order. After losing
power, the log can therefore end in a gap. Nova cuts off everything after the last synchronization by itself when it
starts, and `nova_log_cut_bytes_total` counts the bytes. With `group` this can only affect one group that was never
acknowledged. With `fast` it is the confirmed writes of the last moments. The beginning of a log, without which nothing
in it can be read, is durable in every mode before the first write.

## Compatibility

Files don't change, and the mode can be different at every start. `INFO` has a new field, `durability`, before
the counts. Since `fast` became the default, a server that was started without a mode confirms writes earlier than
before; set `durability = "group"` to keep the old behaviour. The old name `unsafe` keeps working.

## Observability

- When it starts with `fast`, the server logs what losing power would cost, and that `group` avoids it. `INFO` and
  `/status` show the mode. The old name `unsafe` gives a warning.
- `nova_unsynced_seconds` is the age of the oldest write that losing power would undo.
- `nova_log_sync_duration_seconds` and `nova_log_sync_failures_total` cover synchronizations that writes
  don't wait for.
- `nova_failing{task="sync"}` is 1 while writes are refused because of a failed one.

## Testing

- Losing power is simulated at every step of 60 writes that fill, move, and merge segments, by cutting each
  log back to what was synchronized. The database must open without a repair, and hold everything up to some
  write that is not older than the last synchronized one.
- The disk is made slower than the limit. The next write must synchronize before it is stored.
- Synchronizations fail in the background and in the foreground. Writes must be refused, and the points must
  reach a segment.
- A real server is stopped 24 times during writes, mostly by killing it. Every acknowledged write must be
  there.

The simulation doesn't reorder what was not synchronized. No test cuts the power of a real machine.

## Measurements

Apple M4 laptop, median of three runs. [All results and conditions](../../benchmarks/results/2026-12-13-durability-modes/README.md).

| Mode | 1 client, 1 point | 64 clients, 1 point | 64 clients, 37 points |
| --- | ---: | ---: | ---: |
| `always` | 204/s | 219/s | 8,569 points/s |
| `group` | 218/s | 7,846/s | 271,898 points/s |
| `fast` | 34,421/s | 167,209/s | 3,296,907 points/s |

## Alternatives

- **Synchronize in the background without making writes wait.** This is simpler, but on a slow disk the loss
  has no limit.
- **Let the operating system decide when to write.** Linux then keeps data in memory for about 30 seconds by
  default. With one synchronization every five minutes instead of every half second, 64 clients were not
  measurably faster.
- **Stop the server when a synchronization fails.** This is the safest answer for a log that is the only copy.
  Here memory has another, and reads can go on.
