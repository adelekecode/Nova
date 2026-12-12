//! Run lengths, shared by the codecs that store repeated items once.

use crate::{CodecError, varint};

/// Collapses equal neighbors into one item and the number of times it repeats.
pub fn runs<T: PartialEq>(items: impl Iterator<Item = T>) -> impl Iterator<Item = (T, u64)> {
    let mut items = items.peekable();
    std::iter::from_fn(move || {
        let item = items.next()?;
        let mut len = 1;
        while items.next_if_eq(&item).is_some() {
            len += 1;
        }
        Some((item, len))
    })
}

/// Reads a run length, which must be between one and the number of points still to be filled.
pub fn read_run_len(encoded: &mut &[u8], remaining: usize) -> Result<usize, CodecError> {
    let len = usize::try_from(varint::read(encoded)?).map_err(|_| CodecError::Corrupt)?;
    // The encoder never writes an empty run.
    if len == 0 || len > remaining {
        return Err(CodecError::Corrupt);
    }
    Ok(len)
}
