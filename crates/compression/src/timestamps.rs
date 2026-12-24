//! Codecs for timestamp columns. All of them accept any sequence, including unsorted ones, because
//! their arithmetic wraps around instead of overflowing.

mod delta;
mod delta_of_delta;
mod delta_runs;

use crate::{CodecError, MAX_COLUMN_POINTS, plain};

/// A way to encode timestamps. The discriminant is the first byte of the encoding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum TimestampCodec {
    /// Every timestamp in full.
    Plain = 0,
    /// The difference from the previous timestamp, as a variable-length integer. Suits irregular
    /// timestamps that are close together.
    Delta = 1,
    /// The change in that difference, packed into bits. Suits nearly regular timestamps.
    DeltaOfDelta = 2,
    /// Each interval once, with the number of times it repeats. Suits regular timestamps.
    DeltaRuns = 3,
}

impl TimestampCodec {
    /// Every codec. When several encode a column equally well, the first of them is used, so the
    /// ones with the simplest decoders are first.
    pub const ALL: [Self; 4] = [
        Self::Plain,
        Self::DeltaRuns,
        Self::Delta,
        Self::DeltaOfDelta,
    ];

    /// Returns the codec with the smallest encoding of these timestamps. The sizes are computed
    /// exactly, without producing the encodings.
    #[must_use]
    pub fn smallest_for(timestamps: &[i64]) -> Self {
        Self::ALL
            .into_iter()
            .min_by_key(|codec| codec.encoded_len(timestamps))
            .unwrap_or(Self::Plain)
    }

    /// Returns the length of the encoding in bytes, including the codec byte.
    #[must_use]
    pub fn encoded_len(self, timestamps: &[i64]) -> usize {
        1 + match self {
            Self::Plain => size_of_val(timestamps),
            Self::Delta => delta::encoded_len(timestamps),
            Self::DeltaOfDelta => delta_of_delta::encoded_len(timestamps),
            Self::DeltaRuns => delta_runs::encoded_len(timestamps),
        }
    }

    /// Encodes timestamps with this codec, whether or not it suits them.
    ///
    /// # Panics
    ///
    /// Panics if there are more than [`MAX_COLUMN_POINTS`].
    #[must_use]
    pub fn encode(self, timestamps: &[i64]) -> Vec<u8> {
        assert!(timestamps.len() <= MAX_COLUMN_POINTS, "column is too long");
        let mut encoded = vec![self as u8];
        match self {
            Self::Plain => plain::encode(
                timestamps.iter().map(|timestamp| timestamp.cast_unsigned()),
                &mut encoded,
            ),
            Self::Delta => delta::encode(timestamps, &mut encoded),
            Self::DeltaOfDelta => delta_of_delta::encode(timestamps, &mut encoded),
            Self::DeltaRuns => delta_runs::encode(timestamps, &mut encoded),
        }
        encoded
    }

    fn from_byte(byte: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|codec| *codec as u8 == byte)
    }
}

/// Reads `count` timestamps as runs at a regular interval, without unpacking them: the first timestamp of each run,
/// the interval to the next one, and the number of timestamps in the run. That is only possible for a column that
/// [`TimestampCodec::DeltaRuns`] encoded. Returns `false`, with nothing added to `runs`, for any other.
///
/// The arithmetic wraps around like that of the decoder, so a damaged column can give timestamps out of order.
///
/// # Errors
///
/// Returns [`CodecError`] when the bytes are not an encoding of exactly `count` timestamps, or `count` is more than
/// [`MAX_COLUMN_POINTS`].
pub fn decode_timestamp_runs(
    encoded: &[u8],
    count: usize,
    runs: &mut Vec<(i64, i64, usize)>,
) -> Result<bool, CodecError> {
    if count > MAX_COLUMN_POINTS {
        return Err(CodecError::TooManyPoints);
    }
    let (codec, body) = encoded.split_first().ok_or(CodecError::UnknownCodec)?;
    if TimestampCodec::from_byte(*codec).ok_or(CodecError::UnknownCodec)?
        != TimestampCodec::DeltaRuns
    {
        return Ok(false);
    }
    let start = runs.len();
    delta_runs::decode_runs(body, count, runs).inspect_err(|_| runs.truncate(start))?;
    Ok(true)
}

/// Decodes exactly enough timestamps to fill a buffer, without allocating.
///
/// After an error, the contents of the buffer are unspecified.
///
/// # Errors
///
/// Returns [`CodecError`] when the bytes are not an encoding of exactly that many timestamps, or
/// the buffer is longer than [`MAX_COLUMN_POINTS`].
pub fn decode_timestamps_into(encoded: &[u8], timestamps: &mut [i64]) -> Result<(), CodecError> {
    if timestamps.len() > MAX_COLUMN_POINTS {
        return Err(CodecError::TooManyPoints);
    }
    let (codec, body) = encoded.split_first().ok_or(CodecError::UnknownCodec)?;
    match TimestampCodec::from_byte(*codec).ok_or(CodecError::UnknownCodec)? {
        TimestampCodec::Plain => plain::decode(body, timestamps, u64::cast_signed),
        TimestampCodec::Delta => delta::decode(body, timestamps),
        TimestampCodec::DeltaOfDelta => delta_of_delta::decode(body, timestamps),
        TimestampCodec::DeltaRuns => delta_runs::decode(body, timestamps),
    }
}
