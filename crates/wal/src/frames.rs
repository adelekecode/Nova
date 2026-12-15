//! Reading frames from a log, shared by startup recovery and offline repair so that both agree on
//! what is intact.

use std::io::{self, Read};

use crc32fast::Hasher;

use crate::{HEADER_BYTES, MAGIC, MAX_PAYLOAD_BYTES, WalError, WalRecord, payload};

/// Length of the longest valid frame.
const MAX_FRAME_BYTES: usize = HEADER_BYTES + MAX_PAYLOAD_BYTES as usize;
const READ_BYTES: u64 = 64 * 1024;

/// What a position in a log holds.
pub enum Frame {
    /// An intact frame of `len` bytes.
    Complete { len: usize, records: Vec<WalRecord> },
    /// The log ends partway through this frame, as after an interrupted append.
    Unfinished,
    /// A frame of `len` bytes that matches its checksum, but holds something that this version doesn't know.
    Unknown { len: usize },
    /// Data that was never written this way, or that changed since. The frame that [`crate::Wal::mark_moved`] writes
    /// is also reported here, as [`WalError::Moved`], if it is the first one.
    Damaged(WalError),
}

/// Reads a log sequentially, exposing enough bytes at each position to recognize any frame.
pub struct FrameReader<R> {
    reader: R,
    buffer: Vec<u8>,
    start: usize,
    offset: u64,
}

impl<R: Read> FrameReader<R> {
    pub const fn new(reader: R) -> Self {
        Self {
            reader,
            buffer: Vec::new(),
            start: 0,
            offset: 0,
        }
    }

    /// The current position in the log.
    pub const fn offset(&self) -> u64 {
        self.offset
    }

    /// Returns the bytes at the current position: enough for the longest frame, or everything left
    /// in the log if that is less. Empty only at the end.
    pub fn window(&mut self) -> io::Result<&[u8]> {
        if self.buffer.len() - self.start < MAX_FRAME_BYTES {
            self.buffer.drain(..self.start);
            self.start = 0;
            self.reader
                .by_ref()
                .take(READ_BYTES)
                .read_to_end(&mut self.buffer)?;
        }
        let available = &self.buffer[self.start..];
        Ok(&available[..available.len().min(MAX_FRAME_BYTES)])
    }

    /// Moves past `len` bytes of the current window.
    pub const fn advance(&mut self, len: usize) {
        self.start += len;
        self.offset += len as u64;
    }
}

/// Identifies the frame at the start of a window from [`FrameReader::window`]. `offset` is where that is in the log.
pub fn parse(window: &[u8], offset: u64) -> Frame {
    match parse_frame(window) {
        Frame::Unfinished if hides_durable_data(window) => {
            Frame::Damaged(WalError::Corrupt("incomplete frame before the end"))
        }
        // It replaces a whole log. Elsewhere, values happen to have the same bytes.
        Frame::Damaged(WalError::Moved) if offset > 0 => {
            Frame::Damaged(WalError::Corrupt("a marker that isn't at the start"))
        }
        frame => frame,
    }
}

fn parse_frame(window: &[u8]) -> Frame {
    let Some((header, rest)) = window.split_first_chunk::<HEADER_BYTES>() else {
        return Frame::Unfinished;
    };
    if header[0..4] != MAGIC {
        return Frame::Damaged(WalError::Corrupt("invalid magic bytes"));
    }
    let payload_len = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    if payload_len > MAX_PAYLOAD_BYTES {
        return Frame::Damaged(WalError::Corrupt("payload exceeds limit"));
    }
    let checksum = u32::from_le_bytes([header[8], header[9], header[10], header[11]]);
    let Some(contents) = rest.get(..payload_len as usize) else {
        // The checksum does not cover the length field. If less data than declared matches the
        // checksum, the frame was fully written and its length was damaged later.
        return if starts_with_payload(rest, checksum) {
            Frame::Damaged(WalError::Corrupt("invalid payload length"))
        } else {
            Frame::Unfinished
        };
    };
    if crc32fast::hash(contents) != checksum {
        return Frame::Damaged(WalError::Corrupt("checksum mismatch"));
    }
    let len = HEADER_BYTES + contents.len();
    match payload::decode(contents) {
        Ok(records) => Frame::Complete { len, records },
        Err(WalError::UnsupportedRecord) => Frame::Unknown { len },
        Err(error) => Frame::Damaged(error),
    }
}

fn starts_with_payload(available: &[u8], checksum: u32) -> bool {
    let mut hasher = Hasher::new();
    available.iter().any(|byte| {
        hasher.update(std::slice::from_ref(byte));
        hasher.clone().finalize() == checksum
    })
}

/// Returns whether intact frames follow an apparently unfinished one.
///
/// An interrupted append is always the last thing in a log. If anything intact comes after it, the
/// log kept growing, so discarding the rest would lose acknowledged writes.
fn hides_durable_data(window: &[u8]) -> bool {
    (1..window.len()).any(|start| {
        matches!(
            parse_frame(&window[start..]),
            Frame::Complete { .. } | Frame::Unknown { .. }
        )
    })
}
