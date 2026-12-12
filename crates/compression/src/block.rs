//! General-purpose compression for blocks of bytes that no column codec fits.

use std::borrow::Cow;

use crate::CodecError;

/// Longest block that can be compressed, in bytes. Decompression never allocates more than this.
pub const MAX_BLOCK_BYTES: usize = 4 * 1024 * 1024;

const STORED: u8 = 0;
const LZ4: u8 = 7;
/// No LZ4 input byte can produce more output than this: it extends a copy by up to 255 bytes.
const MAX_EXPANSION: usize = 255;

/// Compresses a block with LZ4, or stores it unchanged if that would not make it smaller.
///
/// # Panics
///
/// Panics if the block is longer than [`MAX_BLOCK_BYTES`].
#[must_use]
pub fn compress_block(block: &[u8]) -> Vec<u8> {
    assert!(block.len() <= MAX_BLOCK_BYTES, "block is too long");
    let len = u32::try_from(block.len()).expect("the block limit fits in 32 bits");
    let compressed = lz4_flex::block::compress(block);
    let (codec, body) = if compressed.len() < block.len() {
        (LZ4, &compressed[..])
    } else {
        (STORED, block)
    };
    [&[codec][..], &len.to_le_bytes(), body].concat()
}

/// Restores a block, borrowing it if it was stored unchanged.
///
/// The declared length is checked against [`MAX_BLOCK_BYTES`] and against what the compressed bytes
/// could possibly produce before any memory is allocated for it.
///
/// # Errors
///
/// Returns [`CodecError`] when the bytes are not a block of the length they declare.
pub fn decompress_block(encoded: &[u8]) -> Result<Cow<'_, [u8]>, CodecError> {
    let (codec, rest) = encoded.split_first().ok_or(CodecError::UnknownCodec)?;
    if ![STORED, LZ4].contains(codec) {
        return Err(CodecError::UnknownCodec);
    }
    let (len, body) = rest.split_first_chunk().ok_or(CodecError::Corrupt)?;
    let len = u32::from_le_bytes(*len) as usize;
    if len > MAX_BLOCK_BYTES {
        return Err(CodecError::Corrupt);
    }
    if *codec == STORED {
        return if body.len() == len {
            Ok(Cow::Borrowed(body))
        } else {
            Err(CodecError::Corrupt)
        };
    }
    if body.len() >= len || len > body.len() * MAX_EXPANSION {
        return Err(CodecError::Corrupt);
    }
    let mut block = vec![0; len];
    match lz4_flex::block::decompress_into(body, &mut block) {
        Ok(written) if written == len => Ok(Cow::Owned(block)),
        _ => Err(CodecError::Corrupt),
    }
}
