# Index snapshot format

A snapshot holds every live series with its identifier. Posting lists, tombstones, and statistics
are not stored, because they follow from the series.

Integers are little-endian and unsigned. Checksums are CRC-32 (IEEE), as in the write-ahead log.

## Layout

```text
header | body | body checksum[u32]
```

The header has the same layout in every version, so that a newer format can be told from damage:

| Field | Type | Meaning |
| --- | --- | --- |
| Magic | 4 bytes | `NVIX` |
| Version | u32 | 1 |
| Checksum | u32 | Of the 8 bytes above |

The body:

| Field | Type | Meaning |
| --- | --- | --- |
| Next identifier | u64 | Higher than every identifier ever assigned, at most 2^63 |
| Series count | u64 | Number of series that follow |
| Series | | In strictly ascending order of identifier |

Each series:

| Field | Type | Meaning |
| --- | --- | --- |
| Identifier | u64 | Lower than the next identifier |
| Metric | text | A valid metric name |
| Label count | u8 | At most 32 |
| Labels | text pairs | Name and value of each label, written in ascending order of name |

A text is its length in bytes as a u8, followed by that many bytes of UTF-8.

## Reading

A reader rejects the whole file if either checksum is wrong, the file ends early or continues after
the body checksum, or any rule above is broken. The same series must not appear twice, and metric
names and labels must satisfy the rules in `nova_types`. Labels in another order are accepted.

The next identifier is stored separately because the series with the highest identifier may have been
removed. Without it, that identifier would be assigned again after a restart.

## Writing

1. Write the complete snapshot to `<name>.tmp` in the same directory.
2. Synchronize that file.
3. Rename it to `<name>`, which replaces the previous snapshot in one step.
4. Synchronize the directory.

A crash before step 3 leaves the previous snapshot in place. The temporary file may remain. It is
never read, and the next save overwrites it.

Identifiers assigned after a snapshot are not in it. Anything durable that refers to series by
identifier must be written only after a snapshot that contains them is durable.
