//! Reading frames from a log, shared by startup recovery and offline repair so that both agree on
//! what is intact.

use std::io::{self, Read};

use crc32fast::Hasher;

use crate::{
    DAMAGED_START, HEADER_BYTES, LogPosition, MAGIC, MAX_PAYLOAD_BYTES, Mark, WalError, WalRecord,
    format::{Format, MAX_PLAIN_PAYLOAD_BYTES, START_BYTES, Start, header_checksum, recognize},
    payload,
};

const READ_BYTES: u64 = 64 * 1024;

/// What a position in a log holds.
pub enum Frame {
    /// An intact frame of `len` bytes.
    Complete { len: usize, records: Vec<WalRecord> },
    /// An intact mark of `len` bytes, which says how far the log was synchronized. Only salted logs have them.
    Mark { len: usize, mark: Mark },
    /// An intact record of `len` bytes that says where the log begins in the stream of replication. Only salted logs
    /// have one, as their first frame.
    Position { len: usize, position: LogPosition },
    /// An intact command of `len` bytes, such as a deletion, which the engine carried out when it wrote it. Only salted
    /// logs have them.
    Command { len: usize, command: Vec<u8> },
    /// The log ends partway through this frame, as after an interrupted append.
    Unfinished,
    /// A frame of `len` bytes that only a newer version can read. Only salted logs have them.
    Unknown { len: usize },
    /// Data that was never written this way, or that changed since. The frame that [`crate::Wal::mark_moved`] writes
    /// is also reported here, as [`WalError::Moved`], if it is the first one.
    ///
    /// The next frame begins after `len` bytes at the earliest.
    Damaged { len: usize, error: WalError },
}

/// Reads a log sequentially, exposing enough bytes at each position to recognize any frame.
pub struct FrameReader<R> {
    reader: R,
    format: Format,
    buffer: Vec<u8>,
    start: usize,
    offset: u64,
}

impl<R: Read> FrameReader<R> {
    /// Reads a plain log, unless [`FrameReader::begin`] or [`FrameReader::skip_start`] is called first.
    pub const fn new(reader: R) -> Self {
        Self {
            reader,
            format: Format::Plain,
            buffer: Vec::new(),
            start: 0,
            offset: 0,
        }
    }

    /// The current position in the log.
    pub const fn offset(&self) -> u64 {
        self.offset
    }

    /// Reads a log of a known format from `offset` on, which `reader` begins at. It must be where a frame begins.
    pub const fn resume(reader: R, format: Format, offset: u64) -> Self {
        Self {
            reader,
            format,
            buffer: Vec::new(),
            start: 0,
            offset,
        }
    }

    /// Finds out the format of the log, and moves to its first write.
    ///
    /// Returns an error if the start is damaged, or if a newer version wrote it. Damage to the first write of a plain log
    /// can also be found only when that is read.
    pub fn begin(&mut self) -> Result<Format, WalError> {
        match recognize(self.window()?) {
            Start::Salted(salt) => {
                self.skip_start(salt)?;
                Ok(self.format)
            }
            Start::Plain => Ok(Format::Plain),
            Start::Damaged(_) | Start::Unclear(_) => Err(DAMAGED_START),
            Start::Newer => Err(WalError::UnsupportedRecord),
        }
    }

    /// Moves past the start of a salted log, or to the end of a shorter one. Only valid at the beginning.
    pub fn skip_start(&mut self, salt: u32) -> io::Result<()> {
        let len = self.window()?.len().min(START_BYTES);
        self.advance(len);
        self.format = Format::Salted(salt);
        Ok(())
    }

    /// Returns the bytes at the current position: enough for the longest frame, or everything left
    /// in the log if that is less. Empty only at the end.
    pub fn window(&mut self) -> io::Result<&[u8]> {
        let max = HEADER_BYTES + self.format.max_payload_bytes() as usize;
        if self.buffer.len() - self.start < max {
            self.buffer.drain(..self.start);
            self.start = 0;
            self.reader
                .by_ref()
                .take(READ_BYTES)
                .read_to_end(&mut self.buffer)?;
        }
        let available = &self.buffer[self.start..];
        Ok(&available[..available.len().min(max)])
    }

    /// Moves past `len` bytes of the current window.
    pub const fn advance(&mut self, len: usize) {
        self.start += len;
        self.offset += len as u64;
    }
}

/// Identifies the frame at the start of a window from [`FrameReader::window`]. `offset` is where that is in the log.
///
/// Inside a damaged part, stray bytes can look like a frame that was cut off. Whether it was doesn't matter there, so
/// this saves the time to find out.
pub fn parse(format: Format, window: &[u8], offset: u64, is_in_damage: bool) -> Frame {
    match format {
        Format::Salted(salt) => parse_salted(window, salt),
        Format::Plain => match parse_plain(window, offset) {
            Frame::Unfinished if !is_in_damage => explain_unfinished(window, offset),
            frame => frame,
        },
    }
}

/// The header has a checksum of its own. So if it is intact, the frame ends where its length says.
fn parse_salted(window: &[u8], salt: u32) -> Frame {
    let Some((header, rest)) = window.split_first_chunk::<HEADER_BYTES>() else {
        return Frame::Unfinished;
    };
    let [len, payload_checksum, checksum] = fields(header);
    if !(1..=MAX_PAYLOAD_BYTES).contains(&len) || header_checksum(&header[..8], salt) != checksum {
        return damaged("damaged header");
    }
    let Some(contents) = rest.get(..len as usize) else {
        return Frame::Unfinished;
    };
    let len = HEADER_BYTES + contents.len();
    if crc32fast::hash(contents) != payload_checksum {
        let error = WalError::Corrupt("checksum mismatch");
        return Frame::Damaged { len, error };
    }
    if payload::is_mark(contents) {
        return match payload::decode_mark(contents) {
            Ok(mark) => Frame::Mark { len, mark },
            Err(WalError::UnsupportedRecord) => Frame::Unknown { len },
            Err(error) => Frame::Damaged { len, error },
        };
    }
    if payload::is_position(contents) {
        return match payload::decode_position(contents) {
            Ok(position) => Frame::Position { len, position },
            Err(WalError::UnsupportedRecord) => Frame::Unknown { len },
            Err(error) => Frame::Damaged { len, error },
        };
    }
    if payload::is_command(contents) {
        return match payload::decode_command(contents) {
            Ok(command) => Frame::Command {
                len,
                command: command.to_vec(),
            },
            Err(WalError::UnsupportedRecord) => Frame::Unknown { len },
            Err(error) => Frame::Damaged { len, error },
        };
    }
    match payload::decode(contents) {
        Ok(records) => Frame::Complete { len, records },
        Err(WalError::UnsupportedRecord) => Frame::Unknown { len },
        Err(error) => Frame::Damaged { len, error },
    }
}

/// Nothing protects the length of a plain frame, so after damage, the next one can begin at any byte.
fn parse_plain(window: &[u8], offset: u64) -> Frame {
    let Some((header, rest)) = window.split_first_chunk::<HEADER_BYTES>() else {
        return Frame::Unfinished;
    };
    if header[..4] != MAGIC {
        return damaged("invalid magic bytes");
    }
    let [_, len, checksum] = fields(header);
    if len > MAX_PLAIN_PAYLOAD_BYTES {
        return damaged("payload exceeds limit");
    }
    let Some(contents) = rest.get(..len as usize) else {
        return Frame::Unfinished;
    };
    if crc32fast::hash(contents) != checksum {
        return damaged("checksum mismatch");
    }
    match payload::decode_plain(contents, offset == 0) {
        Ok(records) => Frame::Complete {
            len: HEADER_BYTES + contents.len(),
            records,
        },
        Err(error) => Frame::Damaged { len: 1, error },
    }
}

const fn damaged(reason: &'static str) -> Frame {
    Frame::Damaged {
        len: 1,
        error: WalError::Corrupt(reason),
    }
}

/// Every header has three numbers, or magic bytes and two.
fn fields(header: &[u8; HEADER_BYTES]) -> [u32; 3] {
    let (chunks, _) = header.as_chunks::<4>();
    [chunks[0], chunks[1], chunks[2]].map(u32::from_le_bytes)
}

/// Finds out whether a plain frame that goes beyond the end was really cut off.
fn explain_unfinished(window: &[u8], offset: u64) -> Frame {
    // The checksum does not cover the length field. If less data than declared matches the
    // checksum, the frame was fully written and its length was damaged later.
    if starts_with_payload(window) {
        damaged("invalid payload length")
    } else if hides_durable_data(window, offset) {
        damaged("incomplete frame before the end")
    } else {
        Frame::Unfinished
    }
}

fn starts_with_payload(window: &[u8]) -> bool {
    let Some((header, available)) = window.split_first_chunk::<HEADER_BYTES>() else {
        return false;
    };
    let [.., checksum] = fields(header);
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
fn hides_durable_data(window: &[u8], offset: u64) -> bool {
    (1..window.len()).any(|start| {
        let frame = parse_plain(&window[start..], offset + start as u64);
        matches!(frame, Frame::Complete { .. })
    })
}
