//! Dictionary encoding for lists of strings with many repeats, such as label names and values.

use std::collections::HashMap;

use crate::{
    CodecError,
    bits::{BitReader, BitWriter},
    varint,
};

/// Most strings one list can hold, counting repeats.
pub const MAX_STRINGS: usize = 65_536;
/// Longest string a list can hold, in bytes. This fits every valid metric name, label name, and
/// label value.
pub const MAX_STRING_BYTES: usize = 255;

const DICTIONARY: u8 = 6;

/// Encodes strings in order, storing each distinct one once.
///
/// # Panics
///
/// Panics if there are more than [`MAX_STRINGS`], or one is longer than [`MAX_STRING_BYTES`].
#[must_use]
pub fn encode_strings<S: AsRef<str>>(strings: &[S]) -> Vec<u8> {
    assert!(strings.len() <= MAX_STRINGS, "too many strings");
    let mut entries = Vec::new();
    let mut positions = HashMap::new();
    let indices: Vec<u64> = strings
        .iter()
        .map(|string| {
            let string = string.as_ref();
            *positions.entry(string).or_insert_with(|| {
                entries.push(string);
                entries.len() as u64 - 1
            })
        })
        .collect();

    let mut encoded = vec![DICTIONARY];
    varint::write(entries.len() as u64, &mut encoded);
    for entry in &entries {
        assert!(entry.len() <= MAX_STRING_BYTES, "string is too long");
        varint::write(entry.len() as u64, &mut encoded);
        encoded.extend(entry.as_bytes());
    }
    let width = index_width(entries.len());
    if width > 0 {
        let mut writer = BitWriter::new(&mut encoded);
        for index in indices {
            writer.write(index, width);
        }
        writer.finish();
    }
    encoded
}

/// Decodes exactly `count` strings. They borrow from `encoded`, so a short input cannot expand into
/// a large amount of text.
///
/// # Errors
///
/// Returns [`CodecError`] when the bytes are not an encoding of exactly `count` strings, or `count`
/// is more than [`MAX_STRINGS`].
pub fn decode_strings(encoded: &[u8], count: usize) -> Result<Vec<&str>, CodecError> {
    if count > MAX_STRINGS {
        return Err(CodecError::TooManyPoints);
    }
    let (&DICTIONARY, mut body) = encoded.split_first().ok_or(CodecError::UnknownCodec)? else {
        return Err(CodecError::UnknownCodec);
    };

    let distinct = read_len(&mut body, count)?;
    let mut entries = Vec::with_capacity(distinct);
    for _ in 0..distinct {
        let len = read_len(&mut body, MAX_STRING_BYTES)?;
        let entry = body.split_off(..len).ok_or(CodecError::Corrupt)?;
        entries.push(str::from_utf8(entry).map_err(|_| CodecError::Corrupt)?);
    }

    let width = index_width(distinct);
    let mut indices = BitReader::new(body);
    let strings = (0..count)
        .map(|_| {
            let index = if width > 0 {
                indices.read_usize(width)?
            } else {
                0
            };
            entries.get(index).copied().ok_or(CodecError::Corrupt)
        })
        .collect::<Result<_, _>>()?;
    indices.finish()?;
    Ok(strings)
}

fn read_len(encoded: &mut &[u8], max: usize) -> Result<usize, CodecError> {
    usize::try_from(varint::read(encoded)?)
        .ok()
        .filter(|len| *len <= max)
        .ok_or(CodecError::Corrupt)
}

/// Bits needed for the position of any of `distinct` entries. A single entry needs none.
const fn index_width(distinct: usize) -> usize {
    (usize::BITS - distinct.saturating_sub(1).leading_zeros()) as usize
}
