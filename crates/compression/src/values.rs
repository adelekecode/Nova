//! Codecs for value columns. They work on the bits of each value, so NaN payloads and negative zero
//! are preserved.

mod decimal;
mod value_runs;
mod xor;

use crate::{CodecError, MAX_COLUMN_POINTS, plain};

/// A way to encode values. The discriminant is the first byte of the encoding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ValueCodec {
    /// Every value in full.
    Plain = 0,
    /// The bits that differ from the previous value. Suits values that change a little at a time.
    Xor = 4,
    /// Each value once, with the number of times it repeats. Suits values that rarely change.
    Runs = 5,
    /// Whole numbers and a power of ten. Suits values with a few decimal places, and counters.
    Decimal = 8,
}

impl ValueCodec {
    /// Every codec. When several encode a column equally well, the first of them is used, so the
    /// ones with the simplest decoders are first. `Decimal` is last, because it was added later, and
    /// builds from before can't read it.
    pub const ALL: [Self; 4] = [Self::Plain, Self::Runs, Self::Xor, Self::Decimal];

    /// Returns the codec with the smallest encoding of these values. The sizes are computed
    /// exactly, without producing the encodings.
    #[must_use]
    pub fn smallest_for(values: &[f64]) -> Self {
        Self::ALL
            .into_iter()
            .min_by_key(|codec| codec.encoded_len(values))
            .unwrap_or(Self::Plain)
    }

    /// Returns the length of the encoding in bytes, including the codec byte.
    #[must_use]
    pub fn encoded_len(self, values: &[f64]) -> usize {
        1 + match self {
            Self::Plain => size_of_val(values),
            Self::Xor => xor::encoded_len(values),
            Self::Runs => value_runs::encoded_len(values),
            Self::Decimal => decimal::encoded_len(values),
        }
    }

    /// Encodes values with this codec, whether or not it suits them.
    ///
    /// # Panics
    ///
    /// Panics if there are more than [`MAX_COLUMN_POINTS`].
    #[must_use]
    pub fn encode(self, values: &[f64]) -> Vec<u8> {
        assert!(values.len() <= MAX_COLUMN_POINTS, "column is too long");
        let mut encoded = vec![self as u8];
        match self {
            Self::Plain => plain::encode(values.iter().map(|value| value.to_bits()), &mut encoded),
            Self::Xor => xor::encode(values, &mut encoded),
            Self::Runs => value_runs::encode(values, &mut encoded),
            Self::Decimal => decimal::encode(values, &mut encoded),
        }
        encoded
    }

    fn from_byte(byte: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|codec| *codec as u8 == byte)
    }
}

/// Reads `count` values as runs of equal ones, each with how many times it repeats, without unpacking them. That is
/// only possible for a column that [`ValueCodec::Runs`] encoded. Returns `false`, with nothing added to `runs`, for
/// any other.
///
/// Values count as equal when they have the same bits.
///
/// # Errors
///
/// Returns [`CodecError`] when the bytes are not an encoding of exactly `count` values, or `count` is more than
/// [`MAX_COLUMN_POINTS`].
pub fn decode_value_runs(
    encoded: &[u8],
    count: usize,
    runs: &mut Vec<(f64, usize)>,
) -> Result<bool, CodecError> {
    if count > MAX_COLUMN_POINTS {
        return Err(CodecError::TooManyPoints);
    }
    let (codec, body) = encoded.split_first().ok_or(CodecError::UnknownCodec)?;
    if ValueCodec::from_byte(*codec).ok_or(CodecError::UnknownCodec)? != ValueCodec::Runs {
        return Ok(false);
    }
    let start = runs.len();
    value_runs::decode_runs(body, count, runs).inspect_err(|_| runs.truncate(start))?;
    Ok(true)
}

/// Decodes exactly enough values to fill a buffer, without allocating.
///
/// After an error, the contents of the buffer are unspecified.
///
/// # Errors
///
/// Returns [`CodecError`] when the bytes are not an encoding of exactly that many values, or the
/// buffer is longer than [`MAX_COLUMN_POINTS`].
pub fn decode_values_into(encoded: &[u8], values: &mut [f64]) -> Result<(), CodecError> {
    if values.len() > MAX_COLUMN_POINTS {
        return Err(CodecError::TooManyPoints);
    }
    let (codec, body) = encoded.split_first().ok_or(CodecError::UnknownCodec)?;
    match ValueCodec::from_byte(*codec).ok_or(CodecError::UnknownCodec)? {
        ValueCodec::Plain => plain::decode(body, values, f64::from_bits),
        ValueCodec::Xor => xor::decode(body, values),
        ValueCodec::Runs => value_runs::decode(body, values),
        ValueCodec::Decimal => decimal::decode(body, values),
    }
}
