//! Differences between neighboring timestamps as variable-length integers.

use crate::{
    CodecError,
    varint::{self, unzigzag, zigzag},
};

/// Returns the difference of each timestamp from the one before it, starting from zero.
pub fn deltas(timestamps: &[i64]) -> impl Iterator<Item = i64> {
    let mut previous = 0_i64;
    timestamps.iter().map(move |&timestamp| {
        let delta = timestamp.wrapping_sub(previous);
        previous = timestamp;
        delta
    })
}

pub fn encoded_len(timestamps: &[i64]) -> usize {
    deltas(timestamps)
        .map(|delta| varint::len(zigzag(delta)))
        .sum()
}

pub fn encode(timestamps: &[i64], encoded: &mut Vec<u8>) {
    for delta in deltas(timestamps) {
        varint::write(zigzag(delta), encoded);
    }
}

pub fn decode(mut body: &[u8], timestamps: &mut [i64]) -> Result<(), CodecError> {
    let mut previous = 0_i64;
    for timestamp in timestamps {
        previous = previous.wrapping_add(unzigzag(varint::read(&mut body)?));
        *timestamp = previous;
    }
    if body.is_empty() {
        Ok(())
    } else {
        Err(CodecError::Corrupt)
    }
}
