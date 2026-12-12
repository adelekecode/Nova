//! Run-length encoding of the differences between neighboring timestamps, so that any number of
//! timestamps at a regular interval takes a few bytes.

use super::delta::deltas;
use crate::{
    CodecError,
    runs::{read_run_len, runs},
    varint::{self, unzigzag, zigzag},
};

pub fn encoded_len(timestamps: &[i64]) -> usize {
    runs(deltas(timestamps))
        .map(|(delta, len)| varint::len(zigzag(delta)) + varint::len(len))
        .sum()
}

pub fn encode(timestamps: &[i64], encoded: &mut Vec<u8>) {
    for (delta, len) in runs(deltas(timestamps)) {
        varint::write(zigzag(delta), encoded);
        varint::write(len, encoded);
    }
}

pub fn decode(mut body: &[u8], timestamps: &mut [i64]) -> Result<(), CodecError> {
    let mut previous = 0_i64;
    let mut filled = 0;
    while filled < timestamps.len() {
        let delta = unzigzag(varint::read(&mut body)?);
        let len = read_run_len(&mut body, timestamps.len() - filled)?;
        for timestamp in &mut timestamps[filled..filled + len] {
            previous = previous.wrapping_add(delta);
            *timestamp = previous;
        }
        filled += len;
    }
    if body.is_empty() {
        Ok(())
    } else {
        Err(CodecError::Corrupt)
    }
}
