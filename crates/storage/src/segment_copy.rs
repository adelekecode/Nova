//! Copies a segment into a backup, also if the disk has damaged it.

use std::{
    fs::File,
    io::ErrorKind,
    mem,
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

use nova_types::SeriesKey;

use crate::{
    BackupEntry, BackupFile, GapFault, Segment, StorageError, damaged,
    files::{self, UnpublishedFile},
    format,
    index::{self, BlockEntry},
    index_v2::{self, IndexBuilder},
    repair::is_unreadable,
    segment::{self, MAGIC, VERSION_1},
    segment_number,
};

/// The index is written in parts of about this size.
const PART_BYTES: usize = 64 * 1024;

/// The pauses before a part that the disk couldn't read is read again: at once, after a second, and after ten more,
/// as before a file is changed because of damage. Once a part never read, those after it in the segment are read again
/// only once, at once, so that a disk with many bad sectors keeps a copy waiting for seconds and not for minutes. A
/// backup does the same for whole segments after [`UNREAD_SEGMENTS`]. Tests wait less.
pub(crate) const PAUSES: &[Duration] = if cfg!(any(test, feature = "test-hooks")) {
    &[
        Duration::ZERO,
        Duration::from_millis(10),
        Duration::from_millis(50),
    ]
} else {
    damaged::IN_BACKGROUND
};

/// After this many segments with a part that the disk never read, a backup reads parts of the others again only once,
/// at once.
pub(crate) const UNREAD_SEGMENTS: u32 = 3;

/// A segment that was copied into a backup.
#[derive(Debug)]
pub struct CopiedSegment {
    /// The copy, for the list of the backup.
    pub entry: BackupEntry,
    /// Whether the original can be opened again, from its own index or from the copy of it next to the segment. Otherwise,
    /// only this copy has the index, from memory.
    pub is_original_usable: bool,
    /// The blocks that the copy lacks, as [`BackupEntry::damaged_blocks`] counts them, in the order of the index.
    pub lacking: Vec<LackingBlock>,
    /// Whether the disk never read a part of the original, also one that doesn't count, such as a part of the index or
    /// a block whose points have all expired.
    pub has_unread_part: bool,
}

/// A block that a copy lacks: one that the disk never read, which became zeros, or whose bytes are damaged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LackingBlock {
    /// The position of its series in key order, as [`Segment::series`] gives them.
    pub series: usize,
    /// Its position in the series.
    pub block: usize,
    /// Why it lacks it.
    pub fault: GapFault,
}

/// Copies a segment into the directory of a backup, which must have a directory for segments. The copy has its
/// name once it is complete and durable.
///
/// Blocks are copied as they are, and compared with their checksums. A part that the disk can't read is read again
/// after pauses, and one that it never reads becomes zeros, so that all others keep their place. The index is written
/// from memory, unless that of the original is intact.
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
    go_on: impl FnMut(u64) -> bool,
) -> Result<Option<CopiedSegment>, StorageError> {
    copy_segment_with(segment, backup, keep_from, go_on, PAUSES)
}

/// Copies a segment as [`copy_segment`] does, with other pauses before a part that the disk can't read is read again.
pub(crate) fn copy_segment_with(
    segment: &Segment,
    backup: &Path,
    keep_from: impl Fn(&SeriesKey) -> i64,
    mut go_on: impl FnMut(u64) -> bool,
    pauses: &'static [Duration],
) -> Result<Option<CopiedSegment>, StorageError> {
    let number = segment_number(segment).ok_or(StorageError::InvalidInput(
        "the segment has another name than those of a store",
    ))?;
    let file = BackupFile::Segment(number);
    let mut copy = Copy::start(segment, file.path(backup), pauses)?;
    let sections = if segment.is_version_1() {
        copy.add_known(&format::header(MAGIC, VERSION_1))?;
        None
    } else {
        let (header, sections) = copy.read_index(segment)?;
        copy.write(&header)?;
        Some(sections)
    };
    let mut lacking = Vec::new();
    for (series_position, series) in segment.entries().iter().enumerate() {
        let keep_from = keep_from(&series.key);
        for (position, block) in series.blocks.iter().enumerate() {
            let fault = copy.add_block(block)?;
            if let Some(fault) = fault.filter(|_| block.end() >= keep_from) {
                lacking.push(LackingBlock {
                    series: series_position,
                    block: position,
                    fault,
                });
            }
            let bytes = block.bytes();
            if !go_on(bytes.end - bytes.start) {
                return Ok(None);
            }
        }
    }
    match sections {
        Some(sections) => copy.write(&sections)?,
        None => copy.add_index_1(segment)?,
    }
    let is_original_usable = copy.is_same_file || Segment::open(segment.path()).is_ok();
    let has_unread_part = copy.has_unread_part;
    let (bytes, checksum) = copy.finish()?;
    Ok(Some(CopiedSegment {
        entry: BackupEntry {
            file,
            bytes,
            checksum,
            damaged_blocks: u32::try_from(lacking.len()).unwrap_or(u32::MAX),
        },
        is_original_usable,
        lacking,
        has_unread_part,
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
    /// Whether the original has the same header and index, as far as they were compared, and nothing at its end.
    is_same_file: bool,
    /// The pauses before a part that the disk can't read is read again, see [`PAUSES`].
    pauses: &'static [Duration],
    /// Whether a part was never read.
    has_unread_part: bool,
}

impl<'a> Copy<'a> {
    fn start(
        segment: &'a Segment,
        to: PathBuf,
        pauses: &'static [Duration],
    ) -> Result<Self, StorageError> {
        let from = segment.path();
        // Opened first, so that nothing is created if this fails.
        let input = segment::open_file(from)?;
        let metadata = input.metadata();
        let len = metadata
            .map_err(|error| StorageError::io(from, error))?
            .len();
        Ok(Self {
            from,
            input,
            output: UnpublishedFile::create(to)?,
            position: 0,
            hasher: crc32fast::Hasher::new(),
            buffer: Vec::new(),
            is_same_file: len == segment.file_bytes(),
            pauses,
            has_unread_part: false,
        })
    }

    /// Returns the header and the sections of the index, for a segment of version 2. They are those of the original
    /// if it is intact. Otherwise, they are written again, which can give other bytes for the same index.
    fn read_index(
        &mut self,
        segment: &Segment,
    ) -> Result<([u8; index_v2::HEADER_BYTES], Vec<u8>), StorageError> {
        let blocks = segment.entries().iter().flat_map(|series| &series.blocks);
        let blocks_end = blocks.last().map_or(0, |block| block.bytes().end);
        if self.is_same_file {
            let mut header = [0; index_v2::HEADER_BYTES];
            let is_read = self.read_again(0, header.len(), |_| true)?.is_none();
            header.copy_from_slice(&self.buffer);
            let len = self.part_len(segment.file_bytes() - blocks_end)?;
            if is_read
                && self.read_again(blocks_end, len, |_| true)?.is_none()
                && index_v2::is_intact(&header, &self.buffer, segment.file_bytes())
            {
                return Ok((header, mem::take(&mut self.buffer)));
            }
        }
        self.is_same_file = false;
        let mut index = IndexBuilder::default();
        for series in segment.entries() {
            index.add(&series.key, series.blocks.clone());
        }
        let encoded = index.encode(blocks_end);
        let (header, sections) =
            encoded.ok_or(StorageError::InvalidInput("the index is too large"))?;
        Ok((header.encode(), sections))
    }

    /// Copies a block, and returns why the copy lacks it, if it does.
    fn add_block(&mut self, block: &BlockEntry) -> Result<Option<GapFault>, StorageError> {
        let range = block.bytes();
        debug_assert_eq!(self.position, range.start);
        let len = self.part_len(range.end - range.start)?;
        let fault = self.read_again(self.position, len, |bytes| {
            segment::intact_columns(bytes, block).is_ok()
        })?;
        let bytes = mem::take(&mut self.buffer);
        self.write(&bytes)?;
        self.buffer = bytes;
        Ok(fault)
    }

    /// Writes the index and the footer of version 1. In parts, because the index can be large.
    fn add_index_1(&mut self, segment: &Segment) -> Result<(), StorageError> {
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
        let is_read = self
            .read_again(self.position, bytes.len(), |_| true)?
            .is_none();
        self.is_same_file &= is_read && self.buffer == bytes;
        self.write(bytes)
    }

    /// The bytes of a part as a length in memory, which only a platform with addresses of 32 bits can't hold.
    fn part_len(&self, bytes: u64) -> Result<usize, StorageError> {
        let error = || StorageError::damaged(self.from, "a part is too large for this platform");
        usize::try_from(bytes).map_err(|_| error())
    }

    /// Reads a part of the original into the buffer, as [`Self::read`] does, and returns `None` if the disk read it and
    /// `is_intact` accepts it, or else why not. A part that the disk can't read is read again after each pause, and one
    /// whose bytes `is_intact` refuses only once more at once, since bytes that arrive wrong are mostly damaged on the
    /// disk. The buffer then has the bytes of the last read, or zeros if that failed.
    fn read_again(
        &mut self,
        position: u64,
        len: usize,
        is_intact: impl Fn(&[u8]) -> bool,
    ) -> Result<Option<GapFault>, StorageError> {
        let range = position..position + len as u64;
        let mut tries = 0;
        loop {
            let fault = match self.read(position, len)? {
                None if is_intact(&self.buffer) => return Ok(None),
                None => GapFault::Damaged,
                Some(fault) => fault,
            };
            let is_read = fault == GapFault::Damaged;
            let pauses = if is_read {
                damaged::AT_START
            } else {
                self.pauses
            };
            let Some(&pause) = pauses.get(tries) else {
                if !is_read {
                    self.pauses = damaged::AT_START;
                    self.has_unread_part = true;
                }
                return Ok(Some(fault));
            };
            tries += 1;
            thread::sleep(pause);
            damaged::forget_cache(&self.input, Some(&range));
        }
    }

    /// Reads bytes of the original into the buffer, and returns `None`. If the disk can't, these are zeros, and the
    /// result says why: the disk can't read them, or the file ends before them.
    fn read(&mut self, position: u64, len: usize) -> Result<Option<GapFault>, StorageError> {
        self.buffer.clear();
        self.buffer.resize(len, 0);
        let fault = match files::read_exact_at(&self.input, &mut self.buffer, position) {
            Ok(()) => return Ok(None),
            Err(error) if is_unreadable(&error) => GapFault::Unreadable,
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => GapFault::Missing,
            Err(error) => return Err(StorageError::io(self.from, error)),
        };
        // Some of them may have been read.
        self.buffer.fill(0);
        Ok(Some(fault))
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
