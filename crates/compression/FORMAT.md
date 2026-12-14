# Compression formats

This document specifies the bytes produced by `nova-compression`, so that another implementation can
read and write them. `tests/codecs/format.rs` holds a fixed example of every format.

The formats are used inside other files. They carry neither a checksum nor the number of points, so
whatever stores an encoding must store both. Without a checksum, damage can go unnoticed and decode
to different points.

## Codec bytes

The first byte of every encoding names its codec. The rest is the *body*. A byte is never given a
second meaning: changing a format requires a new codec byte, and readers reject bytes they don't
know.

| Byte | Codec | Used for |
| ---: | --- | --- |
| 0 | Plain | Timestamps, values, blocks |
| 1 | Delta | Timestamps |
| 2 | Delta of delta | Timestamps |
| 3 | Delta runs | Timestamps |
| 4 | XOR | Values |
| 5 | Value runs | Values |
| 6 | Dictionary | Lists of strings |
| 7 | LZ4 | Blocks |
| 8 | Decimal | Values |

## Limits

| Limit | Value |
| --- | ---: |
| Points in a column | 65,536 |
| Strings in a list, counting repeats | 65,536 |
| Bytes in a string | 255 |
| Bytes in a block | 4,194,304 |

## Conventions

- Timestamps are signed 64-bit integers. Values are 64-bit IEEE 754 numbers and are handled only as
  their 64 bits, so NaN payloads and negative zero are preserved.
- All arithmetic on timestamps wraps around at 64 bits, in two's complement.
- A *varint* is an unsigned 64-bit integer stored seven bits per byte, least significant first.
  Every byte except the last has its highest bit set. Only the shortest form is valid, so a varint
  has 1 to 10 bytes, its last byte is not 0 unless it is the only one, and a tenth byte can only be
  1.
- *Zigzag* maps a signed integer `n` to the unsigned integer `(n << 1) ^ (n >> 63)`, where `>>`
  copies the sign bit. 0, -1, 1, -2, 2 become 0, 1, 2, 3, 4.
- A *bit stream* fills each byte from its most significant bit, and writes each number starting with
  its most significant bit. Unused bits at the end of the last byte are 0.
- The reader knows how many points to expect. A body that holds fewer or more is invalid, as is
  anything after its end, including nonzero unused bits.
- A column without points has an empty body.

## Timestamps

### 0: plain

Every timestamp as 8 little-endian bytes.

### 1: delta

For every timestamp, the varint of the zigzag of its difference from the previous timestamp. The
first timestamp is its difference from 0.

### 2: delta of delta

A bit stream. The first timestamp is written in 64 bits. For every later timestamp, let `delta` be
its difference from the previous timestamp, and let `change` be the difference of `delta` from the
previous `delta`, which is 0 for the second timestamp. `change` is written as a prefix, followed by
its lowest bits in two's complement:

| Prefix | Bits that follow | Range of `change` |
| --- | ---: | --- |
| `0` | 0 | 0 |
| `10` | 7 | -64 to 63 |
| `110` | 10 | -512 to 511 |
| `1110` | 16 | -32,768 to 32,767 |
| `11110` | 32 | -2^31 to 2^31 - 1 |
| `11111` | 64 | Everything else |

Writers use the first row that fits. Readers accept any row.

### 3: delta runs

The same differences as codec 1, with equal neighbors combined. Each run is the varint of the zigzag
of the difference, followed by the varint of how many times it occurs in a row. Runs repeat until
all timestamps are covered. A run of 0, or one that goes past the last timestamp, is invalid.

## Values

### 0: plain

Every value as 8 little-endian bytes.

### 4: XOR

A bit stream. The first value is written in 64 bits. For every later value, let `x` be the exclusive
or of its bits with those of the previous value:

- `0` means that `x` is 0.
- `10` means that all set bits of `x` are inside the last window. The bits of `x` in that window
  follow. This is invalid before any window was described.
- `11` describes a new window. It is followed by 5 bits for the number of leading zeros `z`, 6 bits
  for the length of the window minus one, and the bits of `x` in that window. `z` plus the length
  must not be more than 64.

A window of length `n` after `z` leading zeros covers the bits that remain when `x` is shifted right
by `64 - z - n`. It stays the last window until another one is described.

Writers describe the smallest window that holds all set bits of `x`, counting at most 31 leading
zeros. They use the last window instead if it holds all set bits of `x` and is at most 11 bits
longer than that smallest window, because describing a window costs 11 bits.

### 5: value runs

Equal neighbors are combined, comparing their bits. Each run is the value as 8 little-endian bytes,
followed by the varint of how many times it occurs in a row. Runs repeat until all values are
covered. A run of 0, or one that goes past the last value, is invalid.

### 8: decimal

Every value is a whole number divided by a power of ten, which is the same for the whole column. Values that
can't be given back exactly that way are *exceptions* and are also stored in full.

1. One byte: twice the number of decimal places `p`, plus the *base*, which is 0 or 1. `p` is at most 22.
2. The varint of the number of exceptions. For each, in the order of their positions: the varint of how many
   values are between it and the previous exception, or the start of the column, and its bits as 8
   little-endian bytes. An exception after the last value is invalid.
3. The varint of the zigzag of the first whole number.
4. The other whole numbers, in groups of 128. The last group can be smaller. A group is:
   - the number of bits `w` that each of its differences takes, one byte, at most 56
   - the varint of the zigzag of its smallest difference
   - a bit stream of its own, with each difference minus the smallest one in `w` bits. If `w` is 0, it is
     empty.

With base 0, a difference is that from the first whole number, and with base 1, that from the previous one.
All arithmetic on whole numbers wraps around at 64 bits, in two's complement.

A value is its whole number, converted to the nearest 64-bit float, divided by 10^`p`, and rounded to the
nearest float. If two floats are equally near, the one with an even last bit is used, as is usual for IEEE 754.
Exceptions then replace the values at their positions. Their whole numbers have no meaning, but are there, so
that the other differences don't depend on exceptions.

Writers only use whole numbers from -2^53 to 2^53, all of which floats hold exactly. They compare the bits of
each result with those of the value, so negative zero and NaN are always exceptions. How they choose `p` and the
base is up to them. For the whole number of an exception, Nova repeats the one before, or uses the first that
follows if there is none.

## Lists of strings

### 6: dictionary

1. The varint of the number of distinct strings `d`. It must not be more than the number of strings
   in the list.
2. Every distinct string: the varint of its length in bytes, then its UTF-8 bytes. Writers order
   them by first appearance.
3. A bit stream with the position of every string of the list among the distinct ones, counting from
   0. Each position takes as many bits as are needed to write `d - 1`. If `d` is 0 or 1, this part
   is empty.

A position that is not less than `d` is invalid.

## Blocks

A block is the codec byte, then the length of the original block as 4 little-endian bytes, then the
body. A length over the limit is invalid.

### 0: plain

The body is the original block.

### 7: LZ4

The body is in the [LZ4 block format](https://github.com/lz4/lz4/blob/dev/doc/lz4_Block_format.md),
without a frame, a dictionary, or a length of its own.

Readers check the declared length before allocating memory for it. It must be more than the length
of the body, since writers store blocks that LZ4 doesn't shrink as plain. It must be at most 255
times the length of the body, since LZ4 cannot expand data further than that. Decompression must
then produce exactly the declared length.

## Choosing a codec

Every codec for a kind of data can encode any column, so the choice is up to the writer and readers
must accept all of them. Nova computes the exact size of each encoding without producing it, then
uses the smallest. If sizes are equal, it prefers the first in this order:

- Timestamps: plain, delta runs, delta, delta of delta.
- Values: plain, value runs, XOR, decimal.
