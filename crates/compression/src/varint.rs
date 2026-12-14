//! Variable-length integers: seven bits per byte, least significant first, with the high bit set on
//! every byte but the last.

use crate::CodecError;

/// Number of bytes [`write`] uses for a value, from 1 to 10.
pub fn len(value: u64) -> usize {
    (64 - value.leading_zeros()).max(1).div_ceil(7) as usize
}

/// Appends a value as a variable-length integer.
pub fn write(mut value: u64, encoded: &mut Vec<u8>) {
    while value >= 0x80 {
        encoded.push(value.to_le_bytes()[0] | 0x80);
        value >>= 7;
    }
    encoded.push(value.to_le_bytes()[0]);
}

/// Reads a variable-length integer and moves `encoded` past it. Only the shortest form is accepted.
///
/// # Errors
///
/// Returns [`CodecError::Corrupt`] if there is none, or it doesn't fit.
pub fn read(encoded: &mut &[u8]) -> Result<u64, CodecError> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let byte = *encoded.split_off_first().ok_or(CodecError::Corrupt)?;
        let bits = u64::from(byte & 0x7F);
        let overflows = shift == 63 && bits > 1;
        let redundant = shift > 0 && byte == 0;
        if overflows || redundant {
            return Err(CodecError::Corrupt);
        }
        value |= bits << shift;
        if byte < 0x80 {
            return Ok(value);
        }
    }
    Err(CodecError::Corrupt)
}

/// Maps signed integers to unsigned ones so that values near zero stay small: 0, -1, 1, -2, 2 become
/// 0, 1, 2, 3, 4.
pub const fn zigzag(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)).cast_unsigned()
}

/// Reverses [`zigzag`].
pub const fn unzigzag(value: u64) -> i64 {
    (value >> 1).cast_signed() ^ -((value & 1).cast_signed())
}

#[cfg(test)]
mod tests {
    use super::{len, read, unzigzag, write, zigzag};
    use crate::CodecError;

    #[test]
    fn values_around_every_length_boundary_round_trip() {
        for shift in 0..64 {
            let power = 1_u64 << shift;
            for value in [power - 1, power, power | 1, u64::MAX - power] {
                let mut encoded = Vec::new();
                write(value, &mut encoded);
                assert_eq!(encoded.len(), len(value), "{value}");
                let mut rest = &encoded[..];
                assert_eq!(read(&mut rest), Ok(value));
                assert!(rest.is_empty());
                assert_eq!(zigzag(unzigzag(value)), value);
            }
        }
        assert_eq!([0, -1, 1, -2, 2].map(zigzag), [0, 1, 2, 3, 4]);
        assert_eq!([i64::MAX, i64::MIN].map(zigzag), [u64::MAX - 1, u64::MAX]);
    }

    #[test]
    fn malformed_values_are_rejected() {
        let too_large = [&[0xFF_u8; 9][..], &[0x02]].concat();
        let too_long = [0x80; 11];
        let not_shortest = [0x81, 0x00];
        for mut encoded in [&[][..], &[0x80], &too_large[..], &too_long, &not_shortest] {
            assert_eq!(read(&mut encoded), Err(CodecError::Corrupt));
        }
    }
}
