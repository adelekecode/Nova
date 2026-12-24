//! Codecs for the columns of Nova's immutable segments, and for the names and other bytes stored
//! next to them.
//!
//! An encoded column is self-describing: its first byte names the codec. Decoding never trusts its
//! input, so damaged or hostile bytes produce an error rather than a panic or an unbounded
//! allocation. Damage can also decode to different points without an error, so whatever stores a
//! column must add a checksum.
//!
//! `FORMAT.md` specifies every encoding.

mod bits;
mod block;
mod dictionary;
mod plain;
mod runs;
mod timestamps;
mod values;
mod varint;

use std::fmt;

pub use block::{MAX_BLOCK_BYTES, compress_block, decompress_block};
pub use dictionary::{MAX_STRING_BYTES, MAX_STRINGS, decode_strings, encode_strings};
pub use timestamps::{TimestampCodec, decode_timestamp_runs, decode_timestamps_into};
pub use values::{ValueCodec, decode_value_runs, decode_values_into};
pub use varint::{read as read_varint, write as write_varint};

/// Most points one column can hold, which bounds how much memory decoding can use.
pub const MAX_COLUMN_POINTS: usize = 65_536;

/// Why a column, list of strings, or block could not be decoded.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodecError {
    /// The codec byte is missing or not known to this version.
    UnknownCodec,
    /// The data does not decode to what was expected.
    Corrupt,
    /// More than [`MAX_COLUMN_POINTS`] points or [`MAX_STRINGS`] strings were requested.
    TooManyPoints,
}

impl fmt::Display for CodecError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::UnknownCodec => "unknown column codec",
            Self::Corrupt => "corrupt column",
            Self::TooManyPoints => "column holds too many points",
        })
    }
}

impl std::error::Error for CodecError {}

/// Encodes timestamps with the codec that makes them smallest.
///
/// # Panics
///
/// Panics if there are more than [`MAX_COLUMN_POINTS`].
#[must_use]
pub fn encode_timestamps(timestamps: &[i64]) -> Vec<u8> {
    TimestampCodec::smallest_for(timestamps).encode(timestamps)
}

/// Decodes exactly `count` timestamps.
///
/// # Errors
///
/// Returns [`CodecError`] when the bytes are not an encoding of exactly `count` timestamps.
pub fn decode_timestamps(encoded: &[u8], count: usize) -> Result<Vec<i64>, CodecError> {
    if count > MAX_COLUMN_POINTS {
        return Err(CodecError::TooManyPoints);
    }
    let mut timestamps = vec![0; count];
    decode_timestamps_into(encoded, &mut timestamps)?;
    Ok(timestamps)
}

/// Encodes values with the codec that makes them smallest, preserving every bit, including those of
/// NaN values.
///
/// # Panics
///
/// Panics if there are more than [`MAX_COLUMN_POINTS`].
#[must_use]
pub fn encode_values(values: &[f64]) -> Vec<u8> {
    ValueCodec::smallest_for(values).encode(values)
}

/// Decodes exactly `count` values.
///
/// # Errors
///
/// Returns [`CodecError`] when the bytes are not an encoding of exactly `count` values.
pub fn decode_values(encoded: &[u8], count: usize) -> Result<Vec<f64>, CodecError> {
    if count > MAX_COLUMN_POINTS {
        return Err(CodecError::TooManyPoints);
    }
    let mut values = vec![0.0; count];
    decode_values_into(encoded, &mut values)?;
    Ok(values)
}
