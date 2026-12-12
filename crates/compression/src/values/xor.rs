//! The value encoding of the Gorilla paper. Neighboring values often share their sign, exponent,
//! and leading digits, so combining them with exclusive or leaves a short window of bits that
//! differ. Only that window is stored.

use crate::{
    CodecError,
    bits::{BitReader, BitWriter},
};

const LEADING_BITS: usize = 5;
const LEN_BITS: usize = 6;
/// Most leading zeros a window can describe. More are stored as part of the window.
const MAX_LEADING: usize = (1 << LEADING_BITS) - 1;

/// The part of a 64-bit word that holds every bit that differs.
#[derive(Clone, Copy)]
struct Window {
    leading: usize,
    /// From 1 to 64, and at most `64 - leading`.
    len: usize,
}

impl Window {
    /// Returns the smallest window around the set bits of a word that is not zero.
    fn around(word: u64) -> Self {
        let leading = (word.leading_zeros() as usize).min(MAX_LEADING);
        Self {
            leading,
            len: 64 - leading - word.trailing_zeros() as usize,
        }
    }

    const fn trailing(self) -> usize {
        64 - self.leading - self.len
    }

    const fn covers(self, other: Self) -> bool {
        self.leading <= other.leading && self.trailing() <= other.trailing()
    }
}

pub fn encoded_len(values: &[f64]) -> usize {
    let mut bits = 0;
    write_bits(values, |_, count| bits += count);
    bits.div_ceil(8)
}

pub fn encode(values: &[f64], encoded: &mut Vec<u8>) {
    let mut writer = BitWriter::new(encoded);
    write_bits(values, |value, count| writer.write(value, count));
    writer.finish();
}

/// Passes the encoding to `write` as values and how many of their lowest bits to store.
fn write_bits(values: &[f64], mut write: impl FnMut(u64, usize)) {
    let Some((first, rest)) = values.split_first() else {
        return;
    };
    let mut previous = first.to_bits();
    write(previous, 64);
    let mut last_window: Option<Window> = None;
    for value in rest {
        let difference = value.to_bits() ^ previous;
        previous = value.to_bits();
        if difference == 0 {
            write(0b0, 1);
            continue;
        }
        let smallest = Window::around(difference);
        let window = match last_window {
            // The last window may be wider than needed, but using it again saves describing a new
            // one.
            Some(last)
                if last.covers(smallest) && last.len <= smallest.len + LEADING_BITS + LEN_BITS =>
            {
                write(0b10, 2);
                last
            }
            _ => {
                write(0b11, 2);
                write(smallest.leading as u64, LEADING_BITS);
                write(smallest.len as u64 - 1, LEN_BITS);
                smallest
            }
        };
        write(difference >> window.trailing(), window.len);
        last_window = Some(window);
    }
}

pub fn decode(body: &[u8], values: &mut [f64]) -> Result<(), CodecError> {
    let mut reader = BitReader::new(body);
    if let Some((first, rest)) = values.split_first_mut() {
        let mut bits = reader.read(64)?;
        *first = f64::from_bits(bits);
        let mut last_window = None;
        for value in rest {
            if reader.read(1)? == 1 {
                if reader.read(1)? == 1 {
                    last_window = Some(read_window(&mut reader)?);
                }
                let window = last_window.ok_or(CodecError::Corrupt)?;
                bits ^= reader.read(window.len)? << window.trailing();
            }
            *value = f64::from_bits(bits);
        }
    }
    reader.finish()
}

fn read_window(reader: &mut BitReader<'_>) -> Result<Window, CodecError> {
    let leading = reader.read_usize(LEADING_BITS)?;
    let len = reader.read_usize(LEN_BITS)? + 1;
    if leading + len > 64 {
        return Err(CodecError::Corrupt);
    }
    Ok(Window { leading, len })
}
