//! The message inside a body, in the encoding of Protocol Buffers.
//!
//! Everything is read from the bytes where they are. Nothing is collected, however much there is.

use std::borrow::Cow;

use crate::{Malformed, Series};

/// A number that has more than 64 bits, or doesn't end.
const NUMBER: Malformed = Malformed("it has a number that can't be read");
const KIND: Malformed = Malformed("a field has another type than in a message of Prometheus");

/// The value of a field.
#[derive(Clone, Copy, Debug)]
pub enum Value<'a> {
    Number(u64),
    Eight([u8; 8]),
    Four,
    Bytes(&'a [u8]),
}

impl<'a> Value<'a> {
    pub const fn bytes(self) -> Result<&'a [u8], Malformed> {
        match self {
            Self::Bytes(bytes) => Ok(bytes),
            _ => Err(KIND),
        }
    }

    pub fn text(self) -> Result<&'a str, Malformed> {
        std::str::from_utf8(self.bytes()?).map_err(|_| Malformed("a text isn't valid UTF-8"))
    }

    /// Reads a number that can be negative.
    pub const fn signed(self) -> Result<i64, Malformed> {
        match self {
            Self::Number(number) => Ok(number.cast_signed()),
            _ => Err(KIND),
        }
    }

    pub const fn float(self) -> Result<f64, Malformed> {
        match self {
            Self::Eight(bytes) => Ok(f64::from_le_bytes(bytes)),
            _ => Err(KIND),
        }
    }
}

/// The fields of a message, in the order in which they were written.
#[derive(Clone, Copy, Debug)]
pub struct Fields<'a>(pub &'a [u8]);

impl<'a> Fields<'a> {
    /// Returns the number and the value of the next field, or `None` at the end.
    pub fn next(&mut self) -> Result<Option<(u32, Value<'a>)>, Malformed> {
        let Self(rest) = self;
        if rest.is_empty() {
            return Ok(None);
        }
        let tag = u32::try_from(read_varint(rest)?).map_err(|_| NUMBER)?;
        let value = match tag & 7 {
            0 => Value::Number(read_varint(rest)?),
            1 => Value::Eight(*take(rest)?),
            2 => {
                let length = usize::try_from(read_varint(rest)?).unwrap_or(usize::MAX);
                let (bytes, after) = rest.split_at_checked(length).ok_or(SHORT)?;
                *rest = after;
                Value::Bytes(bytes)
            }
            5 => {
                take::<4>(rest)?;
                Value::Four
            }
            // Groups, which nobody uses anymore, and numbers without a meaning.
            _ => return Err(KIND),
        };
        match tag >> 3 {
            0 => Err(Malformed("a field has the number 0")),
            number => Ok(Some((number, value))),
        }
    }

    /// Does the same for a message that was read completely before.
    pub fn next_again(&mut self) -> Option<(u32, Value<'a>)> {
        self.next().expect("the same bytes were read before")
    }
}

const SHORT: Malformed = Malformed("it ends in the middle of a field");

fn take<'a, const N: usize>(rest: &mut &'a [u8]) -> Result<&'a [u8; N], Malformed> {
    let (bytes, after) = rest.split_first_chunk().ok_or(SHORT)?;
    *rest = after;
    Ok(bytes)
}

/// Reads a number that has 7 bits in each byte, and the lowest ones first.
pub fn read_varint(rest: &mut &[u8]) -> Result<u64, Malformed> {
    let mut number = 0;
    for shift in (0..64).step_by(7) {
        let [byte] = *take(rest)?;
        let bits = u64::from(byte & 0x7f);
        // The last byte has room for only one bit.
        if shift == 63 && bits > 1 {
            return Err(NUMBER);
        }
        number |= bits << shift;
        if byte & 0x80 == 0 {
            return Ok(number);
        }
    }
    Err(NUMBER)
}

/// How much there is in a message.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Totals {
    /// Series, also those without any samples.
    pub series: usize,
    /// Samples, which are Nova's points.
    pub samples: usize,
    /// Histograms of the new kind, in one value each.
    pub histograms: usize,
    /// Links from samples to something else.
    pub exemplars: usize,
}

/// A complete message that can be read without errors.
#[derive(Clone, Debug)]
pub struct WriteRequest<'a> {
    message: Cow<'a, [u8]>,
    totals: Totals,
}

impl<'a> WriteRequest<'a> {
    /// Reads a whole message, and only remembers how much is in it.
    ///
    /// Fields that version 1.0 doesn't have are skipped. So are the descriptions of metrics, which Nova doesn't store.
    ///
    /// # Errors
    ///
    /// Fails if any part of it is malformed.
    pub fn read(message: impl Into<Cow<'a, [u8]>>) -> Result<Self, Malformed> {
        let message = message.into();
        let mut totals = Totals::default();
        let mut fields = Fields(&message);
        while let Some((number, value)) = fields.next()? {
            if number == 1 {
                let found = Series::read(value.bytes()?)?;
                totals.series += 1;
                totals.samples += found.samples;
                totals.histograms += found.histograms;
                totals.exemplars += found.exemplars;
            }
        }
        Ok(Self { message, totals })
    }

    /// Returns how much is in it.
    #[must_use]
    pub const fn totals(&self) -> Totals {
        self.totals
    }

    /// Returns one series after the other. The same one can be there several times.
    #[must_use]
    pub fn series(&self) -> SeriesList<'_> {
        SeriesList(Fields(&self.message))
    }
}

/// The series of a message that weren't read yet. Copying this remembers the place.
#[derive(Clone, Debug)]
pub struct SeriesList<'a>(Fields<'a>);

impl<'a> Iterator for SeriesList<'a> {
    type Item = Series<'a>;

    fn next(&mut self) -> Option<Series<'a>> {
        while let Some((number, value)) = self.0.next_again() {
            if let (1, Value::Bytes(bytes)) = (number, value) {
                return Some(Series::new(bytes));
            }
        }
        None
    }
}
