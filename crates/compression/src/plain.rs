//! The plain codec: every point as eight little-endian bytes. It is the reference the other codecs
//! are checked against, and the fallback for data that none of them make smaller.

use crate::CodecError;

pub fn encode(words: impl Iterator<Item = u64>, encoded: &mut Vec<u8>) {
    for word in words {
        encoded.extend(word.to_le_bytes());
    }
}

pub fn decode<T>(
    body: &[u8],
    points: &mut [T],
    from_word: impl Fn(u64) -> T,
) -> Result<(), CodecError> {
    let (words, rest) = body.as_chunks::<8>();
    if words.len() != points.len() || !rest.is_empty() {
        return Err(CodecError::Corrupt);
    }
    for (point, word) in points.iter_mut().zip(words) {
        *point = from_word(u64::from_le_bytes(*word));
    }
    Ok(())
}
