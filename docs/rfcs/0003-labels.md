# RFC 0003: Labels in commands and the log

- Status: implemented
- Roadmap: Milestones 3 and 6

## Problem

A metric name alone can't say which host, region, or device a point belongs to. Clients had to build
that into the name, where it can't be searched or grouped. Labels have to be part of what identifies a
series, in commands and in the log, without breaking existing clients or databases.

## Goals

- A series is a metric name and a set of labels, in any order.
- Commands without labels, and logs written before labels existed, keep working unchanged.
- One client can't exhaust memory by creating series, and can't affect other clients' writes by trying.

Selecting several series by label is not part of this. `RANGE` still reads exactly one series. Queries
over many are specified in [RFC 0002](0002-query-semantics.md) and [RFC 0005](0005-serving-queries.md).

## Commands

Wherever a command takes a metric name, it can take a series:

```text
WRITE cpu.usage{host="web-01",region="lagos"} 1700000000000 42.5
```

> [RFC 0016](0016-longer-names-and-labels.md) replaced these limits: a series has at most 12,288 bytes of names and
> labels and 256 labels, names and values can have any text, and values have more escapes. The rest describes how it was.

- Names match `[A-Za-z_][A-Za-z0-9_]*` and have at most 64 bytes.
- Values are in double quotes, with `\"` and `\\` as the only escapes. They have 1 to 255 bytes and no
  control characters. They can contain spaces.
- A series has at most 32 labels, and each name occurs once.
- Whitespace is allowed around names, `=`, and values. A comma after the last label is not.
- `cpu{}` is the same series as `cpu`, which is a different series from `cpu{host="a"}`.

Errors in labels have the code `INVALID_LABELS`. Before, a name with a brace in it was an
`INVALID_METRIC`.

## Log format

Frames don't change. Their payload starts with two bytes that tell what it holds:

| First bytes | Payload |
| --- | --- |
| `FF FF` | A batch without labels |
| `FE FF` | A batch with labels |
| `FD FF` and nothing else, in the first frame | The log's contents were moved, see [RFC 0001](0001-segment-storage.md#the-marker-for-log-0). In any other frame, this is damage |
| any other `.. FF` | Reserved for later versions |
| anything else | One point without labels, starting with the length of its metric name |

A batch continues with the number of records (`u16`). Every integer is little-endian. A record is:

| Field | Size | Present |
| --- | --- | --- |
| Length of the metric name | 2 | always |
| Metric name | variable | always |
| Number of labels | 1 | in a batch with labels |
| For each label: length of the name, name, length of the value, value | 1, variable, 1, variable | in a batch with labels |
| Timestamp, `i64` | 8 | always |
| Value, the bits of an `f64` | 8 | always |

One point with labels is stored as a batch of one. Labels are written in ascending order of their names.
Writes without labels keep their earlier layout.

The largest payload grows from 1 KiB to 16 KiB, so that a point of any valid series fits.

### Salted logs

*Added in December 2026.* Each entry has a checksum over its header, so Nova always knows where it ends. Nova writes all logs
like this. It can still read earlier ones, but never adds to them: the next start moves their points to a segment, and begins
a new log.

Such a log begins with a start of 4,108 bytes. It is a frame as above with a payload of 4,096 bytes, so that earlier builds
refuse to open the log:

| Position | Size | Field |
| ---: | ---: | --- |
| 0 | 12 | Header of the frame. It is the same in every salted log |
| 12 | 2 | `FB FF` |
| 14 | 2 | Version of the format, 2 |
| 16 | 4 | The salt, a random number that only this log has |
| 20 | 4 | CRC-32 of the 8 bytes before |
| 24 | 4,072 | Zeros |
| 4,096 | 12 | The same 12 bytes as at 12, in case one of them is damaged |

After that, each frame is:

| Size | Field |
| ---: | --- |
| 4 | Length of the payload, from 1 to 32,768 |
| 4 | CRC-32 of the payload |
| 4 | CRC-32 of these 8 bytes, starting from the salt |
| variable | Payload |

The payload is the same as above, with one more kind. `FC FF` is a batch with labels, where the number of labels and all
lengths take 2 bytes. Nova only writes it if one of them doesn't fit into a byte. `FB FF` and `FD FF` are damage in these frames.

Names in these logs can be longer than those that clients can write today, see
[RFC 0016](0016-longer-names-and-labels.md#what-readers-accept).

**A log gets its name once its start is durable.** Nova writes it to a file that ends in `.new`, synchronizes that, renames it, and
synchronizes the directory. So a crash never leaves a log with a part of its start, and no write can become durable before it. The
next start removes such a file. A log that has nothing but its start has no writes, and can be replaced.

If a payload is damaged, a repair leaves out exactly this frame and goes on where it ends. So if bytes are missing in the
middle of the file, which is rare, the write after them is lost too.

If both copies of the salt are damaged, a repair changes nothing. If only the first one is
damaged, the format is unclear, and a repair has to be told which one it is. The salt could be calculated from an intact header, but Nova
doesn't do that yet.

## Limits

Creating a series is refused beyond a limit on all series (1,000,000), on series of one metric (100,000),
and on distinct values of one label name (100,000). All three can be configured. A refused write is
refused alone, even if it was going to share a synchronization with others, and never reaches the log.

Limits don't apply to recovery. Everything in the log was acknowledged, so it is loaded even if a limit
was lowered since.

## Compatibility

- **Upgrading** needs no steps.
- **Downgrading** isn't possible once Nova has started with the database, because it then begins a [salted log](#salted-logs).
  An earlier version refuses to start, says that the log is from a newer one, and changes nothing. Before salted logs, it worked until the log holds a series with labels, or a batch larger than 1 KiB. An
  earlier version then refuses to start and leaves the log alone. It wrongly calls the log damaged, and
  **its `repair --apply` would remove the newer records**. It keeps the original log as a backup.
- **Later versions** can add record kinds under the reserved values. This version and later ones report
  them as `UNSUPPORTED_RECORD`, and refuse to repair the log. Any change to the frame itself, including its
  largest size, needs another version of the [start](#salted-logs).

## Failure modes

A cut or damaged record with labels is treated like any other: an unfinished final frame is removed, and
anything else stops startup. If a group of writes fails, the series created for it are removed from memory.

## Testing

- The exact bytes of every layout, and the largest valid series.
- Logs with labels cut and damaged at every byte.
- Random series, including quotes, braces, and spaces in values, through the parser and back.
- Writes over a limit inside a group, after a failed group, and after a restart with a lower limit.

## Alternatives

- **Separate words for labels**, as in `WRITE cpu 100 1.5 host=a`. `BATCH` would need a separator between
  points, and the same series would look different in different commands.
- **Assigning series numbers and logging only those.** This makes records smaller, but recovery would
  depend on a second structure that maps numbers to series. It is worth reconsidering once checkpoints
  exist.
- **New magic bytes for frames with labels.** Two kinds of frames would complicate finding the next intact
  frame after damage, for no benefit over a marker in the payload.

## Unresolved questions

None. When this was written, the limits only counted series, and a million of them with the longest labels would have
used more than 10 GB. Since then, `max_memory_bytes` limits the memory for points and series.
