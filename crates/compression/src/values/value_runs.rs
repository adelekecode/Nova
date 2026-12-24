//! Run-length encoding of repeated values.

use crate::{
    CodecError,
    runs::{read_run_len, runs},
    varint,
};

/// Returns runs of identical bits. Comparing the values themselves would merge zero with negative
/// zero and split every run of NaN.
fn value_runs(values: &[f64]) -> impl Iterator<Item = (u64, u64)> {
    runs(values.iter().map(|value| value.to_bits()))
}

pub fn encoded_len(values: &[f64]) -> usize {
    value_runs(values)
        .map(|(_, len)| size_of::<u64>() + varint::len(len))
        .sum()
}

pub fn encode(values: &[f64], encoded: &mut Vec<u8>) {
    for (bits, len) in value_runs(values) {
        encoded.extend(bits.to_le_bytes());
        varint::write(len, encoded);
    }
}

pub fn decode(mut body: &[u8], values: &mut [f64]) -> Result<(), CodecError> {
    let mut filled = 0;
    while filled < values.len() {
        let (bits, rest) = body.split_first_chunk().ok_or(CodecError::Corrupt)?;
        body = rest;
        let len = read_run_len(&mut body, values.len() - filled)?;
        values[filled..filled + len].fill(f64::from_bits(u64::from_le_bytes(*bits)));
        filled += len;
    }
    if body.is_empty() {
        Ok(())
    } else {
        Err(CodecError::Corrupt)
    }
}

/// Reads the runs themselves, each value with how many times it repeats, without filling a column.
pub fn decode_runs(
    mut body: &[u8],
    count: usize,
    runs: &mut Vec<(f64, usize)>,
) -> Result<(), CodecError> {
    let mut filled = 0;
    while filled < count {
        let (bits, rest) = body.split_first_chunk().ok_or(CodecError::Corrupt)?;
        body = rest;
        let len = read_run_len(&mut body, count - filled)?;
        runs.push((f64::from_bits(u64::from_le_bytes(*bits)), len));
        filled += len;
    }
    if body.is_empty() {
        Ok(())
    } else {
        Err(CodecError::Corrupt)
    }
}
