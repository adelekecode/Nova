//! Copies a segment into a backup, also if the disk has damaged it.

use std::{
    fs::File,
    io::ErrorKind,
    mem,
    path::{Path, PathBuf},
};

use nova_types::SeriesKey;

use crate::{
    BackupEntry, BackupFile, Segment, StorageError,
    files::{self, UnpublishedFile},
    format,
    index::{self, BlockEntry},
    repair::is_unreadable,
    segment::{self, MAGIC, VERSION},
    segment_number,
};

/// The index is written in parts of about this size.
const PART_BYTES: usize = 64 * 1024;

/// A segment that was copied into a backup.
#[derive(Debug)]
pub struct CopiedSegment {
    /// The copy, for the list of the backup.
    pub entry: BackupEntry,
    /// Whether the index and the length of the original are as they should be. Otherwise, the copy has them
    /// from memory, but the original can't be opened again.
    pub is_original_usable: bool,
}

/// Copies a segment into the directory of a backup, which must have a directory for segments. The copy has its
/// name once it is complete and durable.
///
/// Blocks are copied as they are, and compared with their checksums. One that the disk can't read becomes zeros,
/// so that all others keep their place. Everything else is written from memory.
///
/// `keep_from` returns the first timestamp of a series that has not expired. A damaged block doesn't count if
/// everything in it has. `go_on` gets the length of each block after it was copied, and returns whether to
/// continue. If not, the result is `None`, and there is no copy.
///
/// # Errors
///
/// Returns an error if the original can't be opened, or the copy can't be written.
pub fn copy_segment(
    segment: &Segment,
    backup: &Path,
    keep_from: impl Fn(&SeriesKey) -> i64,
    mut go_on: impl FnMut(u64) -> bool,
) -> Result<Option<CopiedSegment>, StorageError> {
    let number = segment_number(segment).ok_or(StorageError::InvalidInput(
        "the segment has another name than those of a store",
    ))?;
    let file = BackupFile::Segment(number);
    let mut copy = Copy::start(segment, file.path(backup))?;
    let mut damaged_blocks = 0;
    for series in segment.entries() {
        let keep_from = keep_from(&series.key);
        for block in &series.blocks {
            let is_intact = copy.add_block(block)?;
            if !is_intact && block.stats.end >= keep_from {
                damaged_blocks += 1;
            }
            if !go_on(block.bytes.end - block.bytes.start) {
                return Ok(None);
            }
        }
    }
    copy.add_index(segment)?;
    let is_original_usable = copy.is_same_file;
    let (bytes, checksum) = copy.finish()?;
    Ok(Some(CopiedSegment {
        entry: BackupEntry {
            file,
            bytes,
            checksum,
            damaged_blocks,
        },
        is_original_usable,
    }))
}

struct Copy<'a> {
    from: &'a Path,
    input: File,
    output: UnpublishedFile,
    /// The same in both files.
    position: u64,
    hasher: crc32fast::Hasher,
    buffer: Vec<u8>,
    /// Whether the original has everything that was written from memory so far, and nothing at its end.
    is_same_file: bool,
}

impl<'a> Copy<'a> {
    fn start(segment: &'a Segment, to: PathBuf) -> Result<Self, StorageError> {
        let from = segment.path();
        // Opened first, so that nothing is created if this fails.
        let input = segment::open_file(from)?;
        let metadata = input.metadata();
        let len = metadata
            .map_err(|error| StorageError::io(from, error))?
            .len();
        let mut copy = Self {
            from,
            input,
            output: UnpublishedFile::create(to)?,
            position: 0,
            hasher: crc32fast::Hasher::new(),
            buffer: Vec::new(),
            is_same_file: len == segment.file_bytes(),
        };
        copy.add_known(&format::header(MAGIC, VERSION))?;
        Ok(copy)
    }

    /// Copies a block, and returns whether it is intact.
    fn add_block(&mut self, block: &BlockEntry) -> Result<bool, StorageError> {
        debug_assert_eq!(self.position, block.bytes.start);
        let len = usize::try_from(block.bytes.end - block.bytes.start).map_err(|_| {
            StorageError::damaged(self.from, "a part is too large for this platform")
        })?;
        let is_read = self.read(len)?;
        let bytes = mem::take(&mut self.buffer);
        self.write(&bytes)?;
        let is_intact = is_read && crc32fast::hash(&bytes) == block.checksum;
        self.buffer = bytes;
        Ok(is_intact)
    }

    /// Writes the index and the footer. In parts, because the index can be large.
    fn add_index(&mut self, segment: &Segment) -> Result<(), StorageError> {
        let too_large = || StorageError::InvalidInput("the index is too large");
        let start = self.position;
        let mut checksum = crc32fast::Hasher::new();
        let mut part = Vec::new();
        let mut series = segment.entries().iter().peekable();
        while let Some(entry) = series.next() {
            index::encode_series(&mut part, entry).ok_or_else(too_large)?;
            if part.len() >= PART_BYTES || series.peek().is_none() {
                checksum.update(&part);
                self.add_known(&part)?;
                part.clear();
            }
        }
        let len = self.position - start;
        let footer = segment::footer_for(len, checksum.finalize()).ok_or_else(too_large)?;
        self.add_known(&footer)
    }

    /// Writes bytes that don't come from the original, and compares them with those that it has there.
    fn add_known(&mut self, bytes: &[u8]) -> Result<(), StorageError> {
        let is_read = self.read(bytes.len())?;
        self.is_same_file &= is_read && self.buffer == bytes;
        self.write(bytes)
    }

    /// Reads the next bytes of the original into the buffer. If the disk can't, these are zeros, and the result
    /// is `false`.
    fn read(&mut self, len: usize) -> Result<bool, StorageError> {
        self.buffer.clear();
        self.buffer.resize(len, 0);
        match files::read_exact_at(&self.input, &mut self.buffer, self.position) {
            Ok(()) => Ok(true),
            Err(error) if is_unreadable(&error) || error.kind() == ErrorKind::UnexpectedEof => {
                // Some of them may have been read.
                self.buffer.fill(0);
                Ok(false)
            }
            Err(error) => Err(StorageError::io(self.from, error)),
        }
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), StorageError> {
        self.output.write(bytes)?;
        self.hasher.update(bytes);
        self.position += bytes.len() as u64;
        Ok(())
    }

    /// Makes the copy durable, and returns its length and checksum.
    fn finish(self) -> Result<(u64, u32), StorageError> {
        self.output.publish()?;
        Ok((self.position, self.hasher.finalize()))
    }
}
