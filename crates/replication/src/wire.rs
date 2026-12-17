//! Little-endian fields, as everywhere in Nova, and bounds-checked reading of bytes that nobody can be trusted with.

use thiserror::Error;

use crate::{Position, ServerId, StreamId, TermId};

/// Why bytes can't be what they claim. The text names the field.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[error("{0}")]
pub struct Damaged(pub &'static str);

const ENDS_EARLY: Damaged = Damaged("a field is cut short");

/// Adds fields to the end of a buffer.
pub struct Writer<'a>(pub &'a mut Vec<u8>);

impl Writer<'_> {
    pub fn u8(&mut self, value: u8) -> &mut Self {
        self.0.push(value);
        self
    }

    pub fn u32(&mut self, value: u32) -> &mut Self {
        self.0.extend_from_slice(&value.to_le_bytes());
        self
    }

    pub fn u64(&mut self, value: u64) -> &mut Self {
        self.0.extend_from_slice(&value.to_le_bytes());
        self
    }

    pub fn i64(&mut self, value: i64) -> &mut Self {
        self.0.extend_from_slice(&value.to_le_bytes());
        self
    }

    pub fn position(&mut self, position: Position) -> &mut Self {
        self.u64(position.get())
    }

    pub fn bytes16(&mut self, bytes: [u8; 16]) -> &mut Self {
        self.0.extend_from_slice(&bytes);
        self
    }

    /// Adds bytes with their length before them, as a `u32`. Nothing that Nova sends or stores comes near 4 GiB.
    pub fn bytes(&mut self, bytes: &[u8]) -> &mut Self {
        self.u32(count(bytes.len()));
        self.0.extend_from_slice(bytes);
        self
    }

    pub fn text(&mut self, text: &str) -> &mut Self {
        self.bytes(text.as_bytes())
    }
}

/// Returns a length or a number of items as it is sent and stored.
///
/// Nothing that Nova sends or stores comes near 4 GiB or four billion items, since a message has at most 1 MiB.
pub fn count(len: usize) -> u32 {
    u32::try_from(len).expect("far fewer than four billion")
}

/// Reads fields from the front of bytes.
pub struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self(bytes)
    }

    pub fn array<const N: usize>(&mut self) -> Result<[u8; N], Damaged> {
        let (taken, rest) = self.0.split_first_chunk().ok_or(ENDS_EARLY)?;
        self.0 = rest;
        Ok(*taken)
    }

    pub fn take(&mut self, len: usize) -> Result<&'a [u8], Damaged> {
        let (taken, rest) = self.0.split_at_checked(len).ok_or(ENDS_EARLY)?;
        self.0 = rest;
        Ok(taken)
    }

    pub fn u8(&mut self) -> Result<u8, Damaged> {
        self.array().map(|[byte]| byte)
    }

    pub fn u32(&mut self) -> Result<u32, Damaged> {
        self.array().map(u32::from_le_bytes)
    }

    pub fn u64(&mut self) -> Result<u64, Damaged> {
        self.array().map(u64::from_le_bytes)
    }

    pub fn i64(&mut self) -> Result<i64, Damaged> {
        self.array().map(i64::from_le_bytes)
    }

    pub fn position(&mut self) -> Result<Position, Damaged> {
        self.u64().map(Position::new)
    }

    pub fn flag(&mut self) -> Result<bool, Damaged> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Damaged("a flag is neither 0 nor 1")),
        }
    }

    pub fn stream(&mut self) -> Result<StreamId, Damaged> {
        self.array().map(StreamId::from_bytes)
    }

    pub fn server(&mut self) -> Result<ServerId, Damaged> {
        self.array().map(ServerId::from_bytes)
    }

    pub fn term_id(&mut self) -> Result<TermId, Damaged> {
        self.array().map(TermId::from_bytes)
    }

    /// Reads bytes with their length before them. The length can't make it reserve memory, because the bytes must be
    /// there already.
    pub fn bytes(&mut self) -> Result<&'a [u8], Damaged> {
        let len = self.u32()?;
        self.take(usize::try_from(len).map_err(|_| ENDS_EARLY)?)
    }

    pub fn text(&mut self) -> Result<&'a str, Damaged> {
        std::str::from_utf8(self.bytes()?).map_err(|_| Damaged("a text isn't UTF-8"))
    }

    /// Reads a count of items, each of which takes at least `least_bytes`. A larger count can't be right, so it
    /// can't make anyone reserve memory for items that aren't there.
    pub fn count(&mut self, least_bytes: usize) -> Result<usize, Damaged> {
        let count = usize::try_from(self.u32()?).map_err(|_| ENDS_EARLY)?;
        if count.saturating_mul(least_bytes) > self.0.len() {
            return Err(Damaged("a count is larger than what follows"));
        }
        Ok(count)
    }

    /// Fails unless everything was read.
    /// Whether every field was read.
    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn finish(&self) -> Result<(), Damaged> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(Damaged("bytes follow the last field"))
        }
    }
}
