# RFC 0016: Longer names and labels

- Status: accepted on 14 December 2026, and implemented. The [decisions](#decisions) were made by the owner.
  [What was built](#what-was-built) says where it differs from the plan
- Roadmap: before the first release

## Problem

Nova refuses a series with 33 labels, or a value with 256 bytes. The path of a file, a web address, or the labels
of a Kubernetes object are sometimes longer. Such points are lost, although there is room for them. A value with a
line break is refused too.

This has to change before the first release. Later, every build that people already use would take the new data for
damaged.

## Goals

- One rule that can be said in a sentence, and that no existing series breaks.
- Any text can be a value, and comes back unchanged through every command, client, export, and restart.
- The server doesn't use more memory for this than the limits that it has.
- An older build never mistakes new data for damaged data.

## Non-goals

- Values that aren't UTF-8.
- Text as the value of a point. This is only about labels.
- Less memory for long names.

## The rule

> The name of the metric and all labels have at most 12,288 bytes together, where each label counts two more. There
> are at most 256 labels.

The two bytes stand for `=` and `,`. So the size is about the length of the series as it is written, without
quotes.

| What | Before | Now |
| --- | ---: | ---: |
| Whole series | 10,527 bytes, from the limits below | **12,288 bytes** |
| Labels | 32 | **256** |
| Name of the metric | 255 bytes | No limit of its own |
| Name of a label | 64 bytes | No limit of its own |
| Value | 255 bytes | No limit of its own |
| Characters in a value | All except control characters | All |
| Empty value | Refused | Refused |

The labels that `TS.CREATE` gives a series (its description) have the same limit, counted on their own. Counting
them with the key would refuse descriptions that were possible before.

### Why 12,288

1. **No existing series may break.** The longest before had 255 + 32 × (64 + 255 + 2) = 10,527 bytes. So 8,192 isn't
   enough.
2. **One point has to fit into the log.** A frame there held 16,384 bytes when this was decided, and 16 KiB of names would
   have left no room for the rest.
3. It leaves room for what Nova itself adds, see below.

### What readers accept

**Everything that reads accepts 12,800 bytes,** 512 more than clients can write: the log, segments, `DESCRIPTIONS`,
and the client libraries. The values of a rollup are series whose name is longer than that of their source, such as
`cpu:1m:count` for `cpu` ([RFC 0019](0019-rollups.md#names-that-get-longer)). Without this, a series at the limit
couldn't have a rollup, or a reader would take the log with its values for damaged.

| A series with | A client writes it | Nova writes it for a rollup | A reader |
| --- | --- | --- | --- |
| Up to 12,288 bytes | Yes | Yes | Accepts it |
| 12,289 to 12,800 bytes | `INVALID_LABELS` | Yes | Accepts it |
| More, or more than 256 labels | `INVALID_LABELS` | No | Reports damage, because nothing can have written it |

A selector for one series has the higher limit, too. Otherwise, such a rollup couldn't be queried.

### Bytes, not characters

Every other limit counts bytes, and memory and disks do too. For somebody who writes other scripts, 12,288 bytes
are:

| Text | Characters |
| --- | ---: |
| English | 12,288 |
| Arabic, Cyrillic, Greek | 6,144 |
| Chinese, Japanese, Hindi | 4,096 |
| Emoji | 3,072 or fewer |

Letters with accents, as in Yoruba, take 2 to 5 bytes. The error says both numbers in bytes: "the series has 13,001
bytes of names and labels, and at most 12,288 are allowed".

### Why the number of labels needs a limit

A label takes far more memory than its text, however short it is: up to about 230 bytes if its value is in no other
series.

| Series | Text | Memory, if no value is shared |
| --- | ---: | ---: |
| 2 labels, one of them very long | 12 KB | 25 KB |
| 256 labels of 48 bytes | 12 KB | 72 KB |
| 256 labels of 4 bytes | 1 KB | 60 KB |
| 3,000 labels of 4 bytes, without a limit | 12 KB | 700 KB |

These numbers come from the formulas in `crates/index/src/memory.rs`. [What was built](#what-was-built) has measurements.

## Line breaks and other control characters

The text protocol ends a command at a line break, so a value needs escapes. Today there are only `\"` and `\\`. All
others are refused, so no text changes its meaning.

| Escape | Character |
| --- | --- |
| `\n`, `\r`, `\t` | Line break, carriage return, tab |
| `\u{1b}` | Any other, by its number in hexadecimal |

- Nova always writes control characters like this in text answers, so an answer stays one line. This includes
  U+0080 to U+009F, and the two line separators U+2028 and U+2029.
- In commands through RESP, both forms work: an escape, or the character itself inside the quotes.
- `TS.CREATE … LABELS` takes its values as they are, without escapes. RESP has lengths, so `TS.MRANGE` returns them
  unchanged.
- An error in RESP never contains a line break, as today. Names in errors and log lines are escaped, and cut after
  100 characters, so that a message stays readable.
- NUL is allowed and is written as `\u{0}`.
- JSON and PromQL have escapes of their own, and need nothing from this.

## Memory

### How many of the longest series fit

All series together can [take](../COMMANDS.md#formats-and-limits) three quarters of `max_memory_bytes`, and each
counts twice, because segments need an index of them too. Calculated for series that are all as large as in the
first column:

| Each series has | Memory | With 1 GiB | With 2 GiB, the default | With 8 GiB |
| --- | ---: | ---: | ---: | ---: |
| 3 short labels, as today | 0.6 KB | 670,000 | 1,300,000, so `max_series` comes first | `max_series` |
| 20 labels with 1 KB together, of which 2 are its own | 3.4 KB | 120,000 | 240,000 | 960,000 |
| 12,288 bytes, of which most are shared with others | 12.7 KB | 32,000 | 63,000 | 250,000 |
| **12,288 bytes, with one long value of its own** | 25 KB | 16,000 | **32,000** | 130,000 |
| **12,288 bytes, with 256 values of its own** | 72 KB | 5,600 | **11,000** | 45,000 |

So for long series, the limit on memory comes first, and not `max_series`.

**What a client gets if the next series doesn't fit:** `SERIES_MEMORY_LIMIT`, nothing is written, and the message
names the setting to raise. Points of series that exist are still accepted, and queries work. Over HTTP, the status
is 422, since sending it again doesn't help. Prometheus gets 400, and the rest of its request is stored.

### Other limits

Numbers alone say less about memory if series differ this much in size. So these limits look at the size, too:

| Limit | Then |
| --- | --- |
| New series of one address, 100,000 at once and 1,000 per second | **This limit was removed** after this RFC was accepted, and `max_new_series_per_second` has no effect. Long series are limited by the memory that they take, as [above](#memory), and by `max_series` |
| Writes that wait in the queue | **They have a limit in bytes.** Others wait in their connections |
| A log, which ends after 1,000,000 points or 64 MiB of them in memory | **It also ends once it has 1 GiB,** which limits how long a start takes |
| New series of `TS.CREATE` in a pipeline | They are stored together once they have 1 MiB, and the memory is checked for each |
| Answers of `QUERY` and `LIST` | Escapes make text longer, so the escaped length counts. A page of `LIST` also ends after 1 MiB, with `MORE` |

The time limit of a query needs no change. It is checked after every 64 series that a regular expression looks at,
which have less than 1 MiB of names and labels.

Comparing long keys when segments are merged costs more if they have a long common start. This has to be measured.

## File formats

**Readers accept any text as the name of a label** from part 1 on, long before a writer allows [such
names](#other-characters-in-names-of-labels).

### Log

The records before this had one byte for the length of a name or value, and for the number of labels. **Longer ones need a
new kind of record.** It must

- have room for 256 labels, and for lengths up to 12,800 bytes,
- hold one point of the longest series together with its time and value,
- be one that older builds report as being from a newer version, and not as damage.

The kind is `FC FF` ([RFC 0003](0003-labels.md#salted-logs)). **It is only used if a label, or the number of labels, doesn't fit
into one byte.** Everything else keeps its layout, so the batches of earlier clients need no more room.

Other names that the old rules don't allow, such as a short value with a line break, need no kind of their own: older builds refuse
the whole log, because it has the new format. That format came after this RFC was accepted, and it also raised the limit of a frame to
32,768 bytes. So a batch of up to 16,384 bytes by the count of earlier clients always fits, even if one long name makes all lengths in
it longer.

### Segments

Lengths have enough room in versions 1 and 2. But a reader checks each key when it opens the file, and an older
build would report `invalid labels` as damage.

- **Version 2 accepts the new rule from its first build on,** so no build ever knows it without that. Nothing else
  has to change in it: names and counts have numbers of any length, each name is stored once, and the longest fits
  into one part of the index many times.
- **No segment of version 1 ever has such a key.** All segments are written in version 2 from then on, and a merge
  of both gives version 2.

### Other files

| File | Change |
| --- | --- |
| `DESCRIPTIONS` | Lengths have 32 bits, and a record holds 1 MiB, so there is enough room. The reader has to accept the new rule. An older build can't read such a name, refuses to start, and deletes nothing |
| `RULES` | The selectors are text. A rule with a new escape needs the [next version](0019-rollups.md#rules-next-version) of the file. The file has at most 64 MiB, and `RETENTION SET` refuses more, as today |
| `MANIFEST`, `DELETIONS` | None, apart from selectors in the second, as in `RULES` |

The list of strings in `crates/compression/src/dictionary.rs` is made for at most 255 bytes each
(`MAX_STRING_BYTES`). Segments don't use it, and nothing may start to without changing that.

## What else changes

### Server

| Part | Change |
| --- | --- |
| `crates/types` | The limits, `MetricName`, `LabelSet`, and the functions that read and write values. `LabelSet` doesn't know the metric, so `SeriesKey::new` has to check the total, and can then fail. There are two limits, for writing and for reading |
| `LIST`, `TOP`, `MEMORY` | Escapes in answers. `AFTER` accepts the same. Names of metrics are in quotes as before if they couldn't be one, which now depends on 12,288 bytes and not on 255 |
| Errors | `INVALID_LABELS` and `INVALID_METRIC` say the size and the limit. The codes stay the same |
| HTTP | `SERIES_MEMORY_LIMIT` gets the status 422. [RFC 0015](0015-http.md) has it in its table now |
| `max_request_bytes` | The default of 256 KiB is enough. A batch that fits into the log has at most 96 KiB as text, even if every character is an escape, as long as numbers are in a short form. The warning for a low setting starts there, and no longer at 8,192 |

### Clients

| Client | Change |
| --- | --- |
| `nova-cli` | Its batches for an import have at most 8,192 bytes, less than one long series. They get 96 KiB, and still at most 16 KiB in the log. Tables shorten long names, and `--json` doesn't. Direction marks of Unicode are shown as symbols, like control characters |
| Import and export | CSV expects one line for each record. Escapes keep it that way for the column `series`. In other columns, and in files of other programs, line breaks in quotes have to work |
| Rust | `requests.rs` calculates the size in the log, and has to know the new kind of record. The longest request is 8,192 bytes by default, and becomes 96 KiB |
| Python, `nova_timeseries` | `_answers.py` has the three limits, refuses control characters, and only knows `\"` and `\\`. `_writer.py` calculates the size in the log. Texts in errors and in the README, and `checks.py` |
| Node.js | `src/names.ts` has the same limits and escapes, `checkText` refuses control characters, and `src/outbox.ts` calculates the size in the log. `checks.ts` |
| Grafana, Go, Java | They read labels through RESP, so they need no change. `clients/check.py` gets a series at the limit, and a value with a line break |

**A package that reads only the old escapes can't read an answer with `\n`.** So the packages must know them before
the server writes any. They accept 12,800 bytes in answers, and refuse more than 12,288 before they send it.

### Tools and documents

- **Fuzzing:** the targets for the log, its repair, segments, descriptions, and the
  protocol get the new rule and the new kind of record. Their longest input has to be above 16 KiB, so that it can
  have a long series.
- **Documents that name the old limits:**

| Where | What |
| --- | --- |
| `docs/COMMANDS.md`, "Formats and limits" | 255 bytes for metrics, 32 labels, 64 bytes for names, 255 for values. The new rule, and how many long series fit |
| `docs/COMMANDS.md`, where series and answers are described | The escapes |
| `docs/COMMANDS.md`, "Import and export" | 8,192 bytes for a batch |
| `docs/OPERATIONS.md`, settings | `max_request_bytes` and `max_memory_bytes`. `max_new_series_per_second` was removed, and needs nothing |
| `docs/REDIS.md`, "What is different" | "A metric of up to 255 letters", and which values labels can have |
| RFC 0003, 0009, and 0011 | A line at the limits that points to this RFC. The rest describes how it was |
| RFC 0017 and 0019 | Nothing. They already name the new limits |
| `CHANGELOG.md` | One entry, and what earlier builds do |
| Comments in `crates/types`, and the message for wrong names | The numbers |

## Other characters in names of labels

Before this, the name of a label had letters, digits, and `_`. Now it can have any characters. Prometheus allows any
text since version 3, and OpenTelemetry has dots in nearly all of its names, such as `service.name` and
`http.route`. Without this, Nova refuses such series, or somebody has to set up replacing the dots with `_` before
they are sent. Names of metrics can have dots already, and labels from `TS.CREATE` can have any text as their name.

```text
WRITE requests{service.name="shop","http route"="/cart"} 1700000000000 1
QUERY requests{service.name="shop"} 1700000000000 1700003600000 SUM BY service.name,"http route"
```

| Where | What changes |
| --- | --- |
| **The rule** | A name without quotes starts with a letter from `a` to `z` or `A` to `Z`, or with `_`. Digits and dots can follow. Any other name is in quotes, with the escapes of values. `__name__` stays reserved, and a name can't be empty |
| **Query language** | Conditions, `BY`, `LIST VALUES`, and `TOP VALUES` accept names in quotes. A comma or a space in quotes doesn't end the name. Nova writes quotes only where they are needed, so nothing changes for the names of today |
| **Equal names** | Two names are the same only if their bytes are. `a.b` and `a_b` are two labels, and Nova never replaces one by the other. `é` can be written in two ways, and Nova doesn't change either |
| **PromQL** | Its own syntax, which has both forms: `{service.name="shop"}`, and `{"service.name"="shop"}`, which older versions of Prometheus need as well. Its names without quotes can also have letters of other alphabets, so the parser of PromQL has a rule of its own. The same for `by` and `without` |
| **Prometheus** | Series that [RFC 0017](0017-receive-data-from-prometheus.md) would refuse because of their names are stored |
| **Redis clients** | Nothing for `LABELS`. In a key, the name is written as in Nova's commands. A condition in `FILTER` ends the name at the first `=` or `!=`, so a label with `=` in its name can't be found this way |
| **Python** | Labels are given as keywords, which can't have dots. `series_name("requests", **{"service.name": "shop"})` works. Answers are read with the new rule |
| **Node.js** | `{ "service.name": "shop" }` works as it is, once the check of names allows it |
| **`nova-cli`** | Completes names with quotes where needed. A column `service.name` in a CSV file becomes a label |
| **Files** | Nothing, since readers accept such names from part 1 on |

**What it costs:** somebody who mistypes a name in quotes gets a new label and not an error. And two ways of
writing the same name, `host` and `"host"`, have to be known everywhere.

Names of metrics don't change here. They can have letters, digits, `_`, `-`, `.`, and `:`. Other
characters there are rare, and a metric without quotes is what starts a selector.

## Compatibility

| Direction | What happens |
| --- | --- |
| New build, old database | Needs no steps. Everything is valid by the new rule |
| Older build, new database | It doesn't start, and says that the log is from a newer version. Its repair refuses as well. The [format of the log](0003-labels.md#salted-logs) causes this, also without such names |
| Older build, segment of version 2 | It doesn't start, with `UNSUPPORTED_VERSION`. Its repair leaves the file alone |
| Older client, new server | Works until an answer has a new escape, or a name over the old limits. It then reports an answer that it can't read |
| New client, older server | The server refuses the series with `INVALID_LABELS` |

Recovery doesn't apply the limits on numbers of series or memory, as today.

## Failure modes

- **Crash:** nothing new. A batch is one frame, whatever its kind.
- **A wrong length in a damaged record:** a reader never reserves memory for a stored length before it knows that
  the bytes exist.
- **Unusual input:** a request full of escapes or of tiny labels, and many names that differ only at the end. All
  of them stay within the limits above, and each is a case for a measurement.

## Testing

1. **The limit itself:** 12,288 bytes pass and 12,289 don't, and the same for 256 labels. Each with one long value,
   with many short labels, with letters of 2 to 4 bytes, through every protocol, and after a restart. Readers
   accept 12,800 bytes, and not one more.
2. **Today's longest series** is written with the older build, read with the new one, and written to again.
3. **Any text as a value:** random text goes through commands, the log, segments, `DESCRIPTIONS`, `LIST`, CSV,
   JSON, and each client, and is the same afterwards.
4. **The exact bytes** of the new kind of record, and that a batch without such names has the bytes that it had
   before.
5. **An older build** opens each new file, and repairs each with `--apply`. Nothing may be lost. This needs the
   binary of a fixed commit, as golden files can't show it.
6. **Cut and damaged at every byte,** as for the other records.
7. **Memory:** the longest series, of each kind in the table, are created until one is refused. The process stays
   below 1.3 times the limit, and points of existing series are still accepted. The numbers in the table are
   corrected.
8. **Errors** about names with control characters, in both protocols: each is one line, and the next answer
   follows.
9. **Speed:** writes with ordinary labels are measured before and after. They should take the same time.

## Rollout

Each part can be merged alone, and **nothing is written in a new way before every reader knows it:**

1. **Readers.** Nothing writes new names yet.
   - Segments of version 2, as part of that format.
   - `DESCRIPTIONS`.
   - The log, with the new kind of record.
2. **[Other limits](#other-limits)** that look at the size.
3. **Escapes.** Commands and answers know `\n` and the others. The limits stay.
4. **Clients:** the packages for Python and Node.js, the Rust client, and `nova-cli` read the escapes and longer
   names.
5. **Writers:** the new limits, the documents, and the test with the older build.
6. **Other characters in names of labels,** as [described above](#other-characters-in-names-of-labels).

Parts 1 to 4 change almost nothing that a user sees. Part 5 needs all of them, and deleting points has to be merged
before it, because its files have selectors too. All of this has to be done before the first release. Rollups need
part 1, and receiving data from Prometheus needs part 5.

## Alternatives

- **8,192 bytes.** It would make today's longest series invalid. Accepting those that exist makes two rules.
- **16,384 bytes.** It doesn't fit into one frame of the log.
- **Only larger limits for each part.** It is simpler, but 256 values with 4 KB each would be 1 MB for one series.
- **No limit.** A request already limits it to 256 KiB. One series could then take that much in every segment's
  index.
- **Storing long names once, and only their number in each record.** This is the best for the size of the log, and
  a much larger change. RFC 0003 has the same idea for series.
- **Cutting values that are too long.** Two series could become one, and nobody would notice.

## Decisions

The owner decided on 14 December 2026:

1. **The limits are raised before the first release,** and not later.
2. **There is one generous limit for the metric and all labels together:** 12,288 bytes, and 256 labels.
3. **Values can have any characters,** also line breaks.
4. **Names of labels can have dots and any other characters.** Only unusual ones need quotes.

## What was built

All six parts. Where the build differs from the text above, or the text left something open:

- **The text protocol** reads a word with quotes anywhere in it as one word, so that a list such as
  `BY host,"http route"` keeps its spaces. `QUERY … BY` takes names in quotes.
- **Errors** write control characters as escapes in every answer, whatever made them. Names of series and labels in
  messages about limits and damaged data are cut after 100 characters.
- **A series over 12,800 bytes** is refused with the limit for writing, 12,288, in the message, and the size of all of it.
- **`nova-cli`** refuses a series over 12,288 bytes at its line in an import, before the server would refuse the whole
  batch, and counts what a point takes in the log from the names and labels, not from their text. It completes names of
  labels in quotes where they need them.
- **Replicas.** A replica's `JOIN` says the newest kind of record that it can store, 2 from this build on. A primary
  refuses one that knows fewer with `REPLICA_TOO_OLD`, so replicas are upgraded before their primary, as
  [RFC 0021](0021-replication.md#servers-with-different-versions) describes.
- **Tests.** They change nothing in the format.
  - The fuzz targets `segment`, `wal_replay` and `wal_repair` make series with 12,800 bytes and with 256 labels.
  - There is no test with the binary of an older build, because no build without the longer names was ever released.
    Each week, `scripts/upgrade_soak.py` upgrades servers from the version of `main` before the latest one.
  - `scripts/long_series.py` creates series of 12,288 bytes until one is refused, and compares what Nova counts with the
    memory of the process. With `max_memory_bytes` of 256 MiB on macOS, on 29 December 2026:

    | Each series has | Series | Counted for each | The process when full | 15 seconds later |
    | --- | ---: | ---: | ---: | ---: |
    | 40 labels, all but one shared with the others | 6,150 | 16.5 KB | 114 MiB | 123 MiB |
    | 2 labels, with one long value of its own | 4,025 | 25 KB | 109 MiB | 213 MiB |
    | 256 labels, with 256 values of its own | 1,329 | 76 KB | 116 MiB | 131 MiB |
    | 5 ordinary labels, to compare | 114,688 | 1.1 KB | 133 MiB | 162 MiB |

    Each ended with `SERIES_MEMORY_LIMIT`, and points of series that exist were still accepted. The process always stayed
    below the limit. Nova counted 96 to 97 MiB for the long series, and 116 for the ordinary ones. Fifteen seconds later, the
    points are on the disk, and macOS keeps freed memory for the process.

## Open questions

- Whether 1 GiB for a log is the right size. Measurements in part 2 decide this. (A second question, about 4 KiB for
  a series counted towards new series per second, went with that limit.)
