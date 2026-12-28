# RFC 0025: Store the index, or not

- Status: accepted on 15 December 2026: the index isn't stored. The comparison has to be
  [repeated on a Linux server](#measure-it-again-on-linux)
- Roadmap: Milestone 6, "Stable internal series IDs" and "Index persistence and recovery" (N-35)

**Decision: don't store the index.** In a test, a start became slower with it, and nothing that is planned needs numbers for
series that last. [What would change this answer](#what-would-change-this-answer) is below.

## Problem

Nova keeps an index of all series in memory. Each start creates it again from the names in the segments and logs. Two things
could be better if it were stored:

1. **The time of a start.** It grows with the number of series.
2. **The number of each series.** A series gets a new one at every start, so nothing that is stored or sent may use it.

`nova-index` could save an index to a file and load it again, but the engine never used it.

## How long a start takes today

Measured on 14 December 2026 on an Apple M4 laptop, with three points for each series and the files in the system's cache.

| Series | Start |
| ---: | --- |
| 100,000 | 0.2 to 0.3 s |
| 300,000 | 0.8 to 0.9 s |
| 1,000,000, the default limit | 3 to 8 s |

About two thirds of this create the index. That sounds as if storing it would save two thirds. It doesn't:

- **Loading it creates it too.** The hash tables and the lists for each label have to be filled for every series, whether
  its name comes from a segment or from an index file.
- **The names in the segments have to be read anyway.** Each segment needs to know which series it has, and shares their names
  with the index. So each one is still looked up once for each segment.

Measured with these two functions as they were, in milliseconds. Each is the median of four rounds in one process,
with the range in parentheses.

| What | 100,000 series | 500,000 series |
| --- | ---: | ---: |
| **Today:** read the segments and create the index | **345** (298–391) | **3,619** (3,060–4,489) |
| Load the index from its file | 367 (361–378) | 1,978 (1,649–2,419) |
| Then read the segments, with names from that index | 160 (156–160) | 2,141 (1,834–2,279) |
| **With a stored index, together** | **525** (520–538) | **4,119** (3,483–4,698) |
| Write the index file, 98 bytes for each series | 79 (74–120) | 416 (386–438) |

- **A stored index makes a start slower, not faster:** by about half with 100,000 series. With 500,000, the ranges
  overlap, so there is at least no gain to see.
- **Even an index that loaded in no time** would leave 160 of 345 ms, and 2.1 of 3.6 seconds. No file format can save more
  than that difference, as long as segments have names.
- The database with 100,000 series had one segment, and the one with 500,000 had six. Other programs were compiling at the
  same time, so these numbers are only good for comparing the rows with each other.

## What was decided

1. **The engine goes on creating the index at every start.** The segments and logs stay the only record of which series
   exist.
2. **Stable numbers are left to the first feature that needs them.** It decides how long they have to last, see below.
3. **The functions for saving and loading are removed,** with their format, tests, and fuzz target. Otherwise every change
   of names has to keep up with them. The history still has them.
4. **The start becomes faster in other ways,** in this order. Each is measured by itself:
   1. Reserve space in the hash tables before they are filled. This made a start with 300,000 series about 15% faster in a trial.
   2. Read several segments at the same time. This stays out if it saves less than a third.

## Why not store it anyway

- **Two records can contradict each other.** A series could be in the index but have no points, or the other way round, after
  a crash, a deletion, an expiry, or a repair. Today that can't happen.
- **Every start would have to check the file** against the manifest and the logs, and create the index as today if it doesn't
  fit. So the code of today stays, and the slow start comes back exactly when something went wrong.
- **Writing it costs something too.** With many series it's a large file, and it would have to be written again whenever
  segments change.

## Two goals of N-35 exclude each other

The plan asks that a series keeps its number for good, and that a lost index file is created again from the segments. Segments
have names and no numbers, so the numbers would be different afterwards.

One of these has to be true:

- **The file is only a help.** It can be lost at any time. Then nothing durable may use its numbers, and there is no reason
  for stable ones.
- **The file is part of the data.** Then losing it is losing data, and it needs the same care as the manifest: written before
  the first use of each number, in every backup, and checked by `repair`.

## What replication needs

A smaller replication stream was the strongest reason for stable numbers. It doesn't need them:

- The design for replication ([RFC 0021](0021-replication.md)) sends the records of the log as they are. They have
  names, and both servers keep an index of their own.
- If names ever take too much of the stream, the sender can number the series of one connection. It sends a name with the
  first point, and a short number afterwards. The receiver forgets the numbers when the connection ends. Nothing has to be
  stored for that, and it works between servers with different histories.

## Measure it again on Linux

These numbers are from a laptop, and Nova is judged on Linux servers. The comparison has to be repeated there, with 100,000 and
1,000,000 series, and once with nothing in the system's cache.

**What doesn't depend on the machine:** loading fills the same tables as creating, and the names in the segments have to be read
in both cases. So a stored index can save at most the difference between reading segments with an index that is there already and
reading them without one.

**What can be different there:** how large this difference is. Memory that answers slowly makes filling tables more expensive, and
a slow disk makes reading more expensive. A stored index only wins if loading it takes less time than that difference.

## What would change this answer

- **On the Linux server, a start with a stored index takes less than two thirds of the time,** after the two steps above, and
  it saves more than a second with 1,000,000 series.
- **A feature has to store numbers for series.** For example, a new kind of segment without names.
- **Databases have far more than 1,000,000 series,** and a start takes longer than people accept.

## Compatibility

Nothing changes for databases, clients, or settings.

## Testing

`scripts/restart.py` measures a start again, so this decision can be checked with every release.

## Alternatives

**Store the index and use it if it fits.** The measurements above show what this would save at best.

**Store the hash tables themselves, so that nothing has to be created.** The file could be used as it is, without filling
tables. It would need tables made for this, checks against damage in each access, and a new design of every change to the
index. That is far more work and risk than a few seconds at the start justify.
