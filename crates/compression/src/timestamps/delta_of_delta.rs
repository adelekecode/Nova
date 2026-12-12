//! Changes in the interval between timestamps, packed into as few bits as each one needs. This is
//! the timestamp encoding of the Gorilla paper, with sizes chosen for milliseconds and extended to
//! cover every integer.

use crate::{
    CodecError,
    bits::{BitReader, BitWriter},
};

/// The sizes a change can be stored in.
struct Size {
    /// Bits that introduce this size: one more 1 than the size before it, ended by a 0.
    prefix: u64,
    prefix_len: usize,
    /// Bits that hold the change itself, as a two's complement integer.
    width: usize,
}

const SIZES: [Size; 6] = [
    size(0b0, 1, 0),
    size(0b10, 2, 7),
    size(0b110, 3, 10),
    size(0b1110, 4, 16),
    size(0b1_1110, 5, 32),
    LARGEST,
];
/// Nothing is larger, so the prefix needs no 0 to end it.
const LARGEST: Size = size(0b1_1111, 5, 64);

const fn size(prefix: u64, prefix_len: usize, width: usize) -> Size {
    Size {
        prefix,
        prefix_len,
        width,
    }
}

pub fn encoded_len(timestamps: &[i64]) -> usize {
    let mut bits = 0;
    write_bits(timestamps, |_, count| bits += count);
    bits.div_ceil(8)
}

pub fn encode(timestamps: &[i64], encoded: &mut Vec<u8>) {
    let mut writer = BitWriter::new(encoded);
    write_bits(timestamps, |value, count| writer.write(value, count));
    writer.finish();
}

/// Passes the encoding to `write` as values and how many of their lowest bits to store.
fn write_bits(timestamps: &[i64], mut write: impl FnMut(u64, usize)) {
    let Some((&first, rest)) = timestamps.split_first() else {
        return;
    };
    write(first.cast_unsigned(), 64);
    let (mut previous, mut previous_delta) = (first, 0_i64);
    for &timestamp in rest {
        let delta = timestamp.wrapping_sub(previous);
        let change = delta.wrapping_sub(previous_delta);
        (previous, previous_delta) = (timestamp, delta);

        let bits = change.cast_unsigned();
        let size = SIZES
            .iter()
            .find(|size| sign_extend(bits, size.width) == change)
            .unwrap_or(&LARGEST);
        write(size.prefix, size.prefix_len);
        if size.width > 0 {
            write(bits, size.width);
        }
    }
}

pub fn decode(body: &[u8], timestamps: &mut [i64]) -> Result<(), CodecError> {
    let mut reader = BitReader::new(body);
    if let Some((first, rest)) = timestamps.split_first_mut() {
        *first = reader.read(64)?.cast_signed();
        let (mut previous, mut delta) = (*first, 0_i64);
        for timestamp in rest {
            let mut ones = 0;
            while ones < SIZES.len() - 1 && reader.read(1)? == 1 {
                ones += 1;
            }
            let width = SIZES[ones].width;
            if width > 0 {
                delta = delta.wrapping_add(sign_extend(reader.read(width)?, width));
            }
            previous = previous.wrapping_add(delta);
            *timestamp = previous;
        }
    }
    reader.finish()
}

/// Interprets the lowest `width` bits as a two's complement integer.
const fn sign_extend(bits: u64, width: usize) -> i64 {
    if width == 0 {
        return 0;
    }
    let unused = 64 - width;
    (bits << unused).cast_signed() >> unused
}
