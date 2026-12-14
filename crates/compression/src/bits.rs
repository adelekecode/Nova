//! Reading and writing streams of bits, most significant bit first.

use crate::CodecError;

/// Appends bits to a byte buffer.
pub struct BitWriter<'a> {
    bytes: &'a mut Vec<u8>,
    /// Bits not yet in `bytes`, starting at the most significant one.
    pending: u64,
    /// How many bits are pending, always less than 64.
    used: usize,
}

impl<'a> BitWriter<'a> {
    pub const fn new(bytes: &'a mut Vec<u8>) -> Self {
        Self {
            bytes,
            pending: 0,
            used: 0,
        }
    }

    /// Writes the lowest `count` bits of `value`, from 1 to 64. Higher bits are ignored.
    pub fn write(&mut self, value: u64, count: usize) {
        let aligned = value << (64 - count);
        self.pending |= aligned >> self.used;
        let total = self.used + count;
        if total < 64 {
            self.used = total;
            return;
        }
        self.bytes.extend(self.pending.to_be_bytes());
        self.pending = if self.used == 0 {
            0
        } else {
            aligned << (64 - self.used)
        };
        self.used = total - 64;
    }

    /// Fills the last byte with zero bits.
    pub fn finish(self) {
        let bytes = self.pending.to_be_bytes();
        self.bytes.extend(&bytes[..self.used.div_ceil(8)]);
    }
}

/// Reads bits written by [`BitWriter`].
pub struct BitReader<'a> {
    bytes: &'a [u8],
    /// Bits of the first byte that were already read, always less than 8.
    used: usize,
}

impl<'a> BitReader<'a> {
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, used: 0 }
    }

    /// Reads `count` bits, from 1 to 64.
    pub fn read(&mut self, count: usize) -> Result<u64, CodecError> {
        let (word, available) = self.peek();
        if count > available {
            return Err(CodecError::Corrupt);
        }
        let total = self.used + count;
        self.bytes = &self.bytes[total / 8..];
        self.used = total % 8;
        Ok(word >> (64 - count))
    }

    /// Reads `count` bits that hold a length or a position.
    pub fn read_usize(&mut self, count: usize) -> Result<usize, CodecError> {
        usize::try_from(self.read(count)?).map_err(|_| CodecError::Corrupt)
    }

    /// Checks that nothing is left except the zero bits that fill the last byte.
    pub fn finish(self) -> Result<(), CodecError> {
        match (self.bytes, self.used) {
            ([], _) => Ok(()),
            ([last], 1..) if last.trailing_zeros() as usize >= 8 - self.used => Ok(()),
            _ => Err(CodecError::Corrupt),
        }
    }

    /// Returns the next 64 bits, and how many of them are really there.
    fn peek(&self) -> (u64, usize) {
        if let Some((word, rest)) = self.bytes.split_first_chunk::<8>() {
            let word = u64::from_be_bytes(*word) << self.used;
            return match rest.first() {
                Some(next) => (word | (u64::from(*next) >> (8 - self.used)), 64),
                None => (word, 64 - self.used),
            };
        }
        let mut word = [0; 8];
        word[..self.bytes.len()].copy_from_slice(self.bytes);
        (
            u64::from_be_bytes(word) << self.used,
            self.bytes.len() * 8 - self.used,
        )
    }
}

/// Reads numbers of the same width, at most 56 bits, that were written as a bit stream of their own, and
/// moves `bytes` past them. Faster than a [`BitReader`], because the length is only checked once.
pub fn unpack(bytes: &mut &[u8], width: usize, numbers: &mut [u64]) -> Result<(), CodecError> {
    if width == 0 {
        numbers.fill(0);
        return Ok(());
    }
    let bits = numbers.len() * width;
    let packed = bytes
        .split_off(..bits.div_ceil(8))
        .ok_or(CodecError::Corrupt)?;
    let unused = packed.len() * 8 - bits;
    if packed
        .last()
        .is_some_and(|last| (last.trailing_zeros() as usize) < unused)
    {
        return Err(CodecError::Corrupt);
    }
    // A number starts within the first of 8 bytes, so these always hold all of it.
    let shift = 64 - width;
    for (position, number) in numbers.iter_mut().enumerate() {
        let start = position * width;
        let rest = &packed[start / 8..];
        let word = rest.first_chunk().copied().unwrap_or_else(|| {
            let mut word = [0; 8];
            word[..rest.len()].copy_from_slice(rest);
            word
        });
        *number = (u64::from_be_bytes(word) << (start % 8)) >> shift;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{BitReader, BitWriter, unpack};
    use crate::CodecError;

    #[test]
    fn every_width_round_trips_at_every_alignment() {
        for offset in 1..=64 {
            let mut bytes = Vec::new();
            let mut writer = BitWriter::new(&mut bytes);
            writer.write(1, offset);
            for width in 1..=64 {
                writer.write(u64::MAX, width);
                writer.write(0, width);
                writer.write(1, width);
            }
            writer.finish();

            let mut reader = BitReader::new(&bytes);
            assert_eq!(reader.read(offset), Ok(1));
            for width in 1..=64 {
                let context = format!("width {width} after {offset} bits");
                assert_eq!(
                    reader.read(width),
                    Ok(u64::MAX >> (64 - width)),
                    "{context}"
                );
                assert_eq!(reader.read(width), Ok(0), "{context}");
                assert_eq!(reader.read(width), Ok(1), "{context}");
            }
            assert_eq!(reader.finish(), Ok(()));
        }
    }

    #[test]
    fn reading_past_the_end_is_an_error() {
        let mut reader = BitReader::new(&[0xFF, 0xFF]);
        assert_eq!(reader.read(17), Err(CodecError::Corrupt));
        assert_eq!(reader.read(15), Ok(0x7FFF));
        assert_eq!(reader.read(2), Err(CodecError::Corrupt));
        assert_eq!(reader.read(1), Ok(1));
        assert_eq!(reader.read(1), Err(CodecError::Corrupt));
    }

    #[test]
    fn only_zero_bits_may_fill_the_last_byte() {
        let finish_after = |bytes: &[u8], count| {
            let mut reader = BitReader::new(bytes);
            reader.read(count).unwrap();
            reader.finish()
        };
        assert_eq!(finish_after(&[0b1010_0000], 3), Ok(()));
        assert_eq!(finish_after(&[0b1010_0000], 8), Ok(()));
        assert_eq!(finish_after(&[0b1010_0001], 3), Err(CodecError::Corrupt));
        assert_eq!(finish_after(&[0b1010_0000, 0], 3), Err(CodecError::Corrupt));
        assert_eq!(finish_after(&[0, 0], 8), Err(CodecError::Corrupt));
    }

    #[test]
    fn numbers_of_one_width_are_unpacked_at_once() {
        for width in 0..=56 {
            for count in 0..20_u64 {
                let mask = (1 << width) - 1;
                let numbers: Vec<_> = (0..count)
                    .map(|number| number.wrapping_mul(0x9E37_79B9_7F4A_7C15) & mask)
                    .collect();
                let mut packed = Vec::new();
                if width > 0 {
                    let mut writer = BitWriter::new(&mut packed);
                    for number in &numbers {
                        writer.write(*number, width);
                    }
                    writer.finish();
                }
                let len = packed.len();
                packed.push(0xFF);
                let mut rest = &packed[..];
                let mut found = vec![9; numbers.len()];
                assert_eq!(unpack(&mut rest, width, &mut found), Ok(()));
                assert_eq!((found, rest), (numbers, &[0xFF][..]), "{width} bits");

                if let Some(short) = len.checked_sub(1) {
                    let mut found = vec![0; usize::try_from(count).unwrap()];
                    let cut = unpack(&mut &packed[..short], width, &mut found);
                    assert_eq!(cut, Err(CodecError::Corrupt));
                }
            }
        }
        let mut numbers = [0; 3];
        assert_eq!(
            unpack(&mut &[0b1010_0001][..], 1, &mut numbers),
            Err(CodecError::Corrupt)
        );
    }
}
