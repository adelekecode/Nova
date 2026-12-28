//! Reading immutable segment files.

use std::{
    fs::{self, File},
    io::{self, ErrorKind},
    iter,
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nova_compression::{
    CodecError, decode_timestamp_runs, decode_timestamps, decode_timestamps_into,
    decode_value_runs, decode_values, decode_values_into,
};
use nova_types::{Keep, Point, SeriesKey, ShareKeys, TimeRun, ValueRun};

use crate::{
    BlockFault, BlockStats, DamagedBlock, StorageError, damaged, files,
    format::{self, HEADER_BYTES},
    index::{self, BlockEntry, Checksums, MAX_BLOCK_POINTS, SeriesEntry},
    index_copy::{self, CopyCheck, CopyFault, CopyState, Image},
    index_v2::{self, Header},
    repair::is_unreadable,
};

pub const MAGIC: [u8; 4] = *b"NVSG";
/// The first version, which this can only read.
pub const VERSION_1: u32 = 1;
/// The version that this build writes.
pub const NEWEST_VERSION: u32 = index_v2::VERSION;

/// Returns the version of the format of a segment, from its header.
///
/// # Errors
///
/// Returns an error if the file can't be read, isn't a segment, or has a version that this build doesn't know.
pub fn segment_version(path: &Path) -> Result<u32, StorageError> {
    let mut start = [0; HEADER_BYTES];
    let file = File::open(path).map_err(|error| StorageError::io(path, error))?;
    let mut file = files::Reads(file);
    io::Read::read_exact(&mut file, &mut start).map_err(|error| match error.kind() {
        ErrorKind::UnexpectedEof => {
            StorageError::damaged(path, "file is too short to be a segment")
        }
        _ => StorageError::io(path, error),
    })?;
    format::check_header(path, start, MAGIC, &[VERSION_1, NEWEST_VERSION])
}
const END_MAGIC: [u8; 4] = *b"NVSF";
const FOOTER_BYTES: usize = 16;
/// The timestamps and the values of a block.
pub type Columns = (Vec<i64>, Vec<f64>);

/// The points of a block, from [`SegmentBlock::read_points`].
#[derive(Clone, Debug, PartialEq)]
pub enum BlockPoints {
    Columns(Columns),
    /// Timestamps at regular intervals and repeated values, which cover the same points.
    Runs(Vec<TimeRun>, Vec<ValueRun>),
}

/// Most files that one [`OpenFiles`] keeps open.
pub const MAX_OPEN_FILES: usize = 16;

/// An open segment: an immutable file holding the points of many series.
///
/// Only the index is kept in memory. The file is opened whenever blocks are read, so that the number
/// of segments is not limited by how many files a process can keep open. Threads can share one
/// segment.
#[derive(Debug)]
pub struct Segment {
    file: Arc<SegmentFile>,
    series: Vec<SeriesEntry>,
    points: u64,
    /// The first and the last timestamp, or `None` if there are no points.
    span: Option<(i64, i64)>,
    /// Where the index is in the file: after a start of this length, and after the blocks.
    index_parts: (u64, u64),
    /// Whether the index in the file is damaged, so that the one in its copy is used.
    uses_copy: bool,
}

/// The file of a segment. Keeping this takes up far less memory than the index does.
#[derive(Debug)]
pub struct SegmentFile {
    path: PathBuf,
    bytes: u64,
    is_replaced: AtomicBool,
    /// Whether the file goes once nothing uses it, but its copy of the index stays. See [`SegmentStore::release`].
    ///
    /// [`SegmentStore::release`]: crate::SegmentStore::release
    is_released: AtomicBool,
}

impl SegmentFile {
    /// Returns where the file is.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the size of the file.
    #[must_use]
    pub const fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Returns whether the file is only there until nothing uses it anymore, because a store has others in its place.
    #[must_use]
    pub fn is_replaced(&self) -> bool {
        self.is_replaced.load(Ordering::Relaxed)
    }

    /// Reads the index again, from the copy of it if the one in the file is damaged.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Segment::open`].
    pub fn open(self: &Arc<Self>) -> Result<Segment, StorageError> {
        let file = open_file(&self.path)?;
        let (index, uses_copy) = read_index_or_copy(&self.path, &file, Keep(Arc::new))?;
        Ok(Segment::new(Arc::clone(self), index, uses_copy))
    }
}

impl Drop for SegmentFile {
    fn drop(&mut self) {
        if *self.is_replaced.get_mut() {
            // If this fails, the file is an orphan that the next start removes.
            let _ = crate::watch::on_disk(|| fs::remove_file(&self.path));
            index_copy::remove(&self.path);
        } else if *self.is_released.get_mut() {
            // If this fails, the space stays used until the segment is removed from the manifest.
            let _ = crate::watch::on_disk(|| fs::remove_file(&self.path));
        }
    }
}

impl Segment {
    /// Opens a segment, reading its header, footer, and index but none of its blocks.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read, has an unsupported version, or its header,
    /// footer, or index is damaged.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, StorageError> {
        Self::open_sharing(path.into(), Keep(Arc::new))
    }

    /// Like [`Segment::open`], but keeps what `share` returns for each key, in ascending order.
    ///
    /// If the start or the index of the file is damaged, or can't be read, this uses the copy of the index if that
    /// is intact. The blocks are still read from the file, and those that are damaged or missing too are reported
    /// as damaged.
    pub(crate) fn open_sharing(path: PathBuf, share: impl ShareKeys) -> Result<Self, StorageError> {
        let file = open_file(&path)?;
        let (index, uses_copy) = read_index_or_copy(&path, &file, share)?;
        Ok(Self::with_index(path, index, uses_copy))
    }

    /// Keeps what `share` returns for each key, as [`Segment::open_sharing`] does, for a segment that was opened
    /// without it. The key of a series that `share` knows already goes at once.
    pub(crate) fn share_keys(&mut self, mut share: impl ShareKeys) {
        let series = std::mem::take(&mut self.series).into_iter();
        // Each key has no other owner yet, so it moves without a copy.
        let shared = series.map(|SeriesEntry { key, blocks }| SeriesEntry {
            key: share.share(Arc::unwrap_or_clone(key)),
            blocks,
        });
        self.series = shared.collect();
    }

    fn with_index(path: PathBuf, index: Index, uses_copy: bool) -> Self {
        let file = SegmentFile {
            path,
            bytes: index.file_bytes,
            is_replaced: AtomicBool::new(false),
            is_released: AtomicBool::new(false),
        };
        Self::new(Arc::new(file), index, uses_copy)
    }

    fn new(file: Arc<SegmentFile>, index: Index, uses_copy: bool) -> Self {
        let Index {
            series,
            file_bytes: _,
            parts: index_parts,
        } = index;
        let blocks = || series.iter().flat_map(|entry| &entry.blocks);
        let points = blocks().map(|block| u64::from(block.count())).sum();
        let first = blocks().map(BlockEntry::start).min();
        let last = blocks().map(BlockEntry::end).max();
        Self {
            file,
            series,
            points,
            span: first.zip(last),
            index_parts,
            uses_copy,
        }
    }

    /// Opens only the copy of a segment's index, without the segment, for example because that is missing. Its
    /// series and their times can be used, but reading points fails.
    pub(crate) fn open_index_copy(
        path: PathBuf,
        share: impl ShareKeys,
    ) -> Result<Self, StorageError> {
        let copy = index_copy::read(&path, index_copy::MAX_BYTES)?;
        let index = read_index(&path, &copy, share)?;
        Ok(Self::with_index(path, index, true))
    }

    /// Returns whether the index in the file is damaged, so that the copy of it is used.
    #[must_use]
    pub const fn uses_index_copy(&self) -> bool {
        self.uses_copy
    }

    /// Returns whether the file with the copy of the index exists. It may still be damaged.
    #[must_use]
    pub fn has_index_copy(&self) -> bool {
        index_copy::copy_path(self.path()).exists()
    }

    /// Compares the copy of the index with the file, and returns what is wrong with the copy, if anything is. If the
    /// index in the file is damaged, the copy is all there is, and nothing can be said about it.
    ///
    /// # Errors
    ///
    /// Returns an error if the file can't be read, or if it isn't clear whether the copy can.
    pub fn index_copy_fault(&self) -> Result<Option<CopyFault>, StorageError> {
        let state = self.check_index_copy(&mut CopyCheck::default(), || false)?;
        Ok(match state {
            CopyState::Faulty(fault) => Some(fault),
            CopyState::Intact | CopyState::Unfinished => None,
        })
    }

    /// Does the same in steps, for a thread that has other work too. Goes on where `check` stopped, and stops again once
    /// `is_over` says so, but always compares some more. `check` must have begun with this segment.
    ///
    /// # Errors
    ///
    /// Returns an error if the file can't be read, or if it isn't clear whether the copy can.
    pub fn check_index_copy(
        &self,
        check: &mut CopyCheck,
        is_over: impl FnMut() -> bool,
    ) -> Result<CopyState, StorageError> {
        if self.uses_copy {
            return Ok(CopyState::Intact);
        }
        let path = self.path();
        let file = open_file(path)?;
        let (start, blocks_end) = self.index_parts;
        let parts = (self.file_bytes(), start, blocks_end);
        index_copy::compare(path, parts, check, is_over, |bytes, at| {
            let read = Positioned::read_at(&file, bytes, at);
            read.map_err(|error| StorageError::io(path, error))
        })
    }

    /// Writes the copy of the index again from the file, after reading it back as a check. The copy can be missing
    /// because an older version wrote the segment, or it can be damaged.
    ///
    /// # Errors
    ///
    /// Returns an error if the index in the file is damaged, or the copy can't be written.
    pub fn write_index_copy(&self) -> Result<(), StorageError> {
        if self.uses_copy {
            return Err(StorageError::damaged(
                self.path(),
                "the index is damaged, so only its copy has it",
            ));
        }
        let path = self.path();
        let file_bytes = self.file_bytes();
        let file = open_file(path)?;
        let (start, blocks_end) = self.index_parts;
        let head = read_bytes(path, &file, 0, start)?;
        let tail = read_bytes(path, &file, blocks_end, file_bytes)?;
        let image = Image::new(file_bytes, head, tail)
            .ok_or_else(|| StorageError::damaged(path, "the index overlaps its start"))?;
        // The file can have been damaged since it was opened.
        let found = read_index(path, &image, Keep(Arc::new))?;
        if found.series.len() != self.series.len() {
            return Err(StorageError::damaged(path, "the index has changed"));
        }
        index_copy::write(path, &image)
    }

    /// The file this segment is stored in.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.file.path
    }

    /// Returns the file, which stays for as long as this is kept, even without the segment.
    #[must_use]
    pub const fn file(&self) -> &Arc<SegmentFile> {
        &self.file
    }

    /// Returns the first and the last timestamp of all series, or `None` if there are no points.
    #[must_use]
    pub const fn span(&self) -> Option<(i64, i64)> {
        self.span
    }

    /// Returns the number of points in the segment.
    #[must_use]
    pub const fn points(&self) -> u64 {
        self.points
    }

    /// Returns the size of the file.
    #[must_use]
    pub fn file_bytes(&self) -> u64 {
        self.file.bytes
    }

    /// Returns the size of the copy of the index, which is written next to the file.
    #[must_use]
    pub fn index_copy_bytes(&self) -> u64 {
        let (start, blocks_end) = self.index_parts;
        index_copy::copy_bytes(start, self.file.bytes - blocks_end)
    }

    /// Deletes the file once nothing uses it anymore, so that reads which already started
    /// can finish.
    pub(crate) fn remove_when_unused(&self) {
        self.file.is_replaced.store(true, Ordering::Relaxed);
    }

    /// Deletes the file once nothing uses it anymore, but not the copy of its index.
    pub(crate) fn release_when_unused(&self) {
        self.file.is_released.store(true, Ordering::Relaxed);
    }

    /// Returns the whole index.
    pub(crate) fn entries(&self) -> &[SeriesEntry] {
        &self.series
    }

    /// Whether this has the first version of the format. Only that one can have no blocks.
    pub(crate) fn is_version_1(&self) -> bool {
        let mut blocks = self.series.iter().flat_map(|entry| &entry.blocks);
        let first = blocks.next();
        first.is_none_or(|block| matches!(block.checksums, Checksums::Block(_)))
    }

    /// Returns the key of the series at a position in key order.
    pub(crate) fn key_at(&self, series: usize) -> Option<&Arc<SeriesKey>> {
        self.series.get(series).map(|entry| &entry.key)
    }

    /// Counts the blocks, and the points in them, that end before a timestamp, for the series at a
    /// position in key order.
    pub(crate) fn blocks_before(&self, series: usize, timestamp: i64) -> (usize, u64) {
        let blocks = &self.series[series].blocks;
        let count = blocks.partition_point(|block| block.end() < timestamp);
        let points = blocks[..count].iter();
        (count, points.map(|block| u64::from(block.count())).sum())
    }

    /// Reads a block of the series at a position in key order. Returns `None` if the series has no
    /// such block.
    pub(crate) fn read_block(
        &self,
        file: &File,
        series: usize,
        block: usize,
    ) -> Result<Option<Vec<Point>>, StorageError> {
        let entry = &self.series[series];
        if block >= entry.blocks.len() {
            return Ok(None);
        }
        let series = SegmentSeries {
            segment: self,
            entry,
        };
        let block = SegmentBlock {
            series,
            position: block,
        };
        block.read_from(file).map(Some)
    }

    /// Estimates how much memory the index uses, in bytes, without the keys. This visits every series.
    #[must_use]
    pub fn index_bytes(&self) -> usize {
        self.series().map(|series| series.index_bytes()).sum()
    }

    /// Returns every series in ascending key order.
    #[must_use]
    pub fn series(&self) -> impl ExactSizeIterator<Item = SegmentSeries<'_>> {
        self.series.iter().map(|entry| SegmentSeries {
            segment: self,
            entry,
        })
    }

    /// Finds one series, or returns `None` if the segment has no points for it.
    #[must_use]
    pub fn get(&self, key: &SeriesKey) -> Option<SegmentSeries<'_>> {
        let found = self
            .series
            .binary_search_by(|entry| (*entry.key).cmp(key))
            .ok()?;
        Some(SegmentSeries {
            segment: self,
            entry: &self.series[found],
        })
    }
}

/// One series in a segment.
#[derive(Clone, Copy, Debug)]
pub struct SegmentSeries<'a> {
    segment: &'a Segment,
    entry: &'a SeriesEntry,
}

impl<'a> SegmentSeries<'a> {
    /// The series' identity.
    #[must_use]
    pub fn key(&self) -> &'a SeriesKey {
        &self.entry.key
    }

    /// The series' identity, in the form that the segment shares with others.
    #[must_use]
    pub const fn shared_key(&self) -> &'a Arc<SeriesKey> {
        &self.entry.key
    }

    /// Estimates how much memory the series uses in the index of its segment, in bytes. The key isn't part of it,
    /// because segments share it with each other and with the index of all series.
    #[must_use]
    pub fn index_bytes(&self) -> usize {
        size_of::<SeriesEntry>() + self.entry.blocks.capacity() * size_of::<BlockEntry>()
    }

    /// Estimates how much less memory the index takes, in bytes, once this and the same series in another segment
    /// are merged.
    ///
    /// A merge fills the blocks up. So what it saves of them depends on the places that aren't used.
    #[must_use]
    pub fn bytes_saved_by_merging(&self, other: &Self) -> usize {
        let unused = |series: &Self| -> usize {
            let blocks = series.entry.blocks.iter();
            blocks
                .map(|block| MAX_BLOCK_POINTS - block.count() as usize)
                .sum()
        };
        let unused = unused(self).min(unused(other));
        size_of::<SeriesEntry>() + unused * size_of::<BlockEntry>() / MAX_BLOCK_POINTS
    }

    /// Returns the blocks that can hold points from `start` to `end` inclusive, in time order.
    ///
    /// A block lying entirely within the range can contribute to an aggregate through its
    /// [`SegmentBlock::stats`] without being read, as long as no newer segment or memory holds
    /// points in the same time span that replace some of its own.
    #[must_use]
    pub fn blocks(
        &self,
        start: i64,
        end: i64,
    ) -> impl ExactSizeIterator<Item = SegmentBlock<'a>> + Clone + use<'a> {
        let series = *self;
        let blocks = &self.entry.blocks;
        let first = blocks.partition_point(|block| block.end() < start);
        let last = blocks.partition_point(|block| block.start() <= end);
        (first..last).map(move |position| SegmentBlock { series, position })
    }

    /// Reads the points from `start` to `end` inclusive, in time order.
    ///
    /// Blocks outside the range are not read. To limit memory use over a long range, iterate over
    /// [`SegmentSeries::blocks`] instead.
    ///
    /// # Errors
    ///
    /// Returns an error if a block in the range cannot be read or is damaged.
    pub fn read_range(&self, start: i64, end: i64) -> Result<Vec<Point>, StorageError> {
        let mut points = Vec::new();
        let blocks = self.blocks(start, end);
        if blocks.len() == 0 {
            return Ok(points);
        }
        let mut files = OpenFiles::default();
        let mut columns = Columns::default();
        for block in blocks {
            columns = block.read_into(&mut files, columns, true)?;
            let (timestamps, values) = &columns;
            let block = timestamps.iter().zip(values);
            let in_range = block.filter(|(timestamp, _)| (start..=end).contains(*timestamp));
            points.extend(in_range.map(|(timestamp, value)| Point::new(*timestamp, *value)));
        }
        Ok(points)
    }
}

/// One block of a series in a segment.
#[derive(Clone, Copy, Debug)]
pub struct SegmentBlock<'a> {
    series: SegmentSeries<'a>,
    position: usize,
}

impl<'a> SegmentBlock<'a> {
    /// Describes the block without reading it.
    #[must_use]
    pub fn stats(&self) -> BlockStats {
        self.entry().stats()
    }

    /// Returns the segment that has the block.
    #[must_use]
    pub const fn segment(&self) -> &'a Segment {
        self.series.segment
    }

    /// Returns the series that the block is part of.
    #[must_use]
    pub fn key(&self) -> &'a SeriesKey {
        self.series.key()
    }

    /// Returns the size of the block in the file.
    #[must_use]
    pub fn file_bytes(&self) -> u64 {
        let bytes = self.file_range();
        bytes.end - bytes.start
    }

    /// Returns where the block is in the file.
    #[must_use]
    pub fn file_range(&self) -> Range<u64> {
        self.entry().bytes()
    }

    /// Reads all points of the block, in time order.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::DamagedBlock`] if the block fails its checksum or does not hold what
    /// the index says, or another error if it cannot be read.
    pub fn read(&self) -> Result<Vec<Point>, StorageError> {
        self.read_from(&open_file(self.series.segment.path())?)
    }

    /// Reads all points of the block as separate columns of timestamps and values, in time order.
    ///
    /// This is for queries, so it doesn't compare the sum in the index with the values, which would make
    /// reading about 8% slower.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`SegmentBlock::read`], except for a wrong sum.
    pub fn read_columns(&self, files: &mut OpenFiles<'a>) -> Result<Columns, StorageError> {
        self.read_columns_from(files.get(self.series.segment)?, false)
    }

    /// Reads all points of the block like [`SegmentBlock::read_columns`], but as runs of timestamps at a regular
    /// interval and of repeated values, if both columns store them so. Queries add those up without unpacking them.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`SegmentBlock::read_columns`].
    pub fn read_points(&self, files: &mut OpenFiles<'a>) -> Result<BlockPoints, StorageError> {
        let (file, bytes) = files.get_with_buffer(self.series.segment)?;
        let entry = self.entry();
        self.read_bytes_into(file, bytes)?;
        decode_points(bytes, entry).map_err(|fault| self.damaged(fault).into())
    }

    /// Reads all points of the block like [`SegmentBlock::read_columns`], into the memory of other columns, and
    /// returns them. Reading many blocks so allocates only for the first one.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`SegmentBlock::read_columns`]. The columns are lost then.
    pub fn read_columns_into(
        &self,
        files: &mut OpenFiles<'a>,
        columns: Columns,
    ) -> Result<Columns, StorageError> {
        self.read_into(files, columns, false)
    }

    fn read_into(
        &self,
        files: &mut OpenFiles<'a>,
        columns: Columns,
        compare_sum: bool,
    ) -> Result<Columns, StorageError> {
        let (file, bytes) = files.get_with_buffer(self.series.segment)?;
        self.read_bytes_into(file, bytes)?;
        decode_block_into(bytes, self.entry(), compare_sum, columns)
            .map_err(|fault| self.damaged(fault).into())
    }

    /// Like [`SegmentBlock::read_bytes`], into a buffer that keeps its memory.
    fn read_bytes_into(&self, file: &File, bytes: &mut Vec<u8>) -> Result<(), StorageError> {
        let path = self.series.segment.path();
        let range = self.entry().bytes();
        let len = usize::try_from(range.end - range.start)
            .map_err(|_| StorageError::damaged(path, "a part is too large for this platform"))?;
        // Bytes that are there already are overwritten, not cleared first.
        bytes.resize(len, 0);
        match Positioned::read_at(file, bytes, range.start) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => {
                Err(self.damaged(BlockFault::Missing).into())
            }
            Err(error) => Err(StorageError::io(path, error)),
        }
    }

    /// Like [`SegmentBlock::read_columns`], but reads the bytes as often as [`damaged::read_part_again`] does, after
    /// asking the system to forget what it had of them. This finds out whether a block that looked damaged really is.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`SegmentBlock::read_columns`], from the last attempt.
    pub fn read_columns_again(
        &self,
        files: &mut OpenFiles<'a>,
        pauses: &[Duration],
    ) -> Result<Columns, StorageError> {
        let file = files.get(self.series.segment)?;
        let entry = self.entry();
        let check = |bytes: &[u8]| {
            decode_block(bytes, entry, false).map_err(|fault| self.damaged(fault).into())
        };
        damaged::read_part_again(
            self.series.segment.path(),
            file,
            entry.bytes(),
            pauses,
            check,
        )
    }

    /// Like [`SegmentBlock::read_columns`], but compares everything.
    pub(crate) fn check_columns(&self, files: &mut OpenFiles<'a>) -> Result<Columns, StorageError> {
        self.read_columns_from(files.get(self.series.segment)?, true)
    }

    /// Reads the points of a block for a merge. A block that turns out damaged, or that the disk can't read, is read
    /// again once at once, as a query does. One that the disk still can't read is then a damaged block whose fault
    /// says so, so that a merge can set its segment apart and go on with others.
    fn read_from(&self, file: &File) -> Result<Vec<Point>, StorageError> {
        let read = match self.read_columns_from(file, true) {
            Err(error) if damaged::is_damage(&error) => {
                let path = self.series.segment.path();
                let check = |bytes: &[u8]| {
                    decode_block(bytes, self.entry(), true)
                        .map_err(|fault| self.damaged(fault).into())
                };
                damaged::read_part_again(path, file, self.entry().bytes(), damaged::AT_START, check)
            }
            read => read,
        };
        let (timestamps, values) = read.map_err(|error| match error {
            StorageError::Io { source, .. } if is_unreadable(&source) => {
                self.damaged(BlockFault::Unreadable).into()
            }
            error => error,
        })?;
        Ok(timestamps
            .into_iter()
            .zip(values)
            .map(|(timestamp, value)| Point::new(timestamp, value))
            .collect())
    }

    fn read_columns_from(&self, file: &File, compare_sum: bool) -> Result<Columns, StorageError> {
        let path = self.series.segment.path();
        let entry = self.entry();
        let range = entry.bytes();
        let bytes = self.read_bytes(path, file, range)?;
        decode_block(&bytes, entry, compare_sum).map_err(|fault| self.damaged(fault).into())
    }

    /// Reads the bytes of this block. A file that ends before them is damaged, which only a segment that was
    /// opened with the copy of its index can notice.
    fn read_bytes(
        &self,
        path: &Path,
        file: &File,
        range: Range<u64>,
    ) -> Result<Vec<u8>, StorageError> {
        match read_bytes(path, file, range.start, range.end) {
            Err(StorageError::Io { source, .. }) if source.kind() == ErrorKind::UnexpectedEof => {
                Err(self.damaged(BlockFault::Missing).into())
            }
            bytes => bytes,
        }
    }

    /// Reads the points of a block whose index entry describes them wrongly, or returns `None` if they can't be
    /// told reliably.
    ///
    /// The bytes have to match their checksum, and the first and the last time have to be right. These two
    /// leave only one possible number of points, because times ascend: fewer points would end earlier, and more
    /// would end later.
    pub(crate) fn recover_columns(
        &self,
        files: &mut OpenFiles<'a>,
    ) -> Result<Option<Columns>, StorageError> {
        let path = self.series.segment.path();
        let entry = self.entry();
        let file = files.get(self.series.segment)?;
        let bytes = match self.read_bytes(path, file, entry.bytes()) {
            Err(StorageError::DamagedBlock(_)) => return Ok(None),
            bytes => bytes?,
        };
        let Ok(columns) = intact_columns(&bytes, entry) else {
            return Ok(None);
        };
        let stats = entry.stats();
        // The stored number is right more often than not.
        let counts = iter::once(stats.count as usize).chain(1..=MAX_BLOCK_POINTS);
        for count in counts {
            let (timestamps, values) = match decode_columns(columns, count) {
                Ok(columns) => columns,
                Err(BlockFault::Column(CodecError::UnknownCodec)) => {
                    let fault = BlockFault::Column(CodecError::UnknownCodec);
                    return Err(self.damaged(fault).into());
                }
                Err(_) => continue,
            };
            let has_same_times =
                |found: BlockStats| (found.start, found.end) == (stats.start, stats.end);
            if BlockStats::of(&timestamps, &values).is_some_and(has_same_times) {
                return Ok(Some((timestamps, values)));
            }
        }
        Ok(None)
    }

    /// Describes this block as damaged.
    pub(crate) fn damaged(&self, fault: BlockFault) -> DamagedBlock {
        DamagedBlock {
            path: self.series.segment.path().to_owned(),
            series: self.series.key().clone(),
            block: self.position,
            bytes: self.entry().bytes(),
            fault,
        }
    }

    fn entry(&self) -> &'a BlockEntry {
        &self.series.entry.blocks[self.position]
    }
}

/// Keeps files open between reads of blocks, since opening one takes a good part of the time that
/// reading a block does, and the memory that the bytes of the last block took.
#[derive(Debug, Default)]
pub struct OpenFiles<'a> {
    files: Vec<(&'a Segment, File)>,
    bytes: Vec<u8>,
}

impl<'a> OpenFiles<'a> {
    /// Returns the file of a segment, closing another one if too many are open.
    pub(crate) fn get(&mut self, segment: &'a Segment) -> Result<&File, StorageError> {
        let position = self.position(segment)?;
        Ok(&self.files[position].1)
    }

    /// Like [`OpenFiles::get`], with the buffer for the bytes of a block.
    fn get_with_buffer(
        &mut self,
        segment: &'a Segment,
    ) -> Result<(&File, &mut Vec<u8>), StorageError> {
        let position = self.position(segment)?;
        Ok((&self.files[position].1, &mut self.bytes))
    }

    fn position(&mut self, segment: &'a Segment) -> Result<usize, StorageError> {
        let found = self
            .files
            .iter()
            .position(|(open, _)| std::ptr::eq(*open, segment));
        if let Some(position) = found {
            return Ok(position);
        }
        let file = open_file(segment.path())?;
        if self.files.len() == MAX_OPEN_FILES {
            self.files.remove(0);
        }
        self.files.push((segment, file));
        Ok(self.files.len() - 1)
    }
}

/// What a segment contains, and which of its blocks are damaged.
#[derive(Debug, Default)]
pub struct SegmentReport {
    /// Number of series.
    pub series: u64,
    /// Number of blocks, intact or not.
    pub blocks: u64,
    /// Points in the intact blocks.
    pub points: u64,
    /// The damaged blocks, in file order.
    pub damage: Vec<DamagedBlock>,
}

/// Reads a whole segment and reports every damaged block.
///
/// # Errors
///
/// Returns an error if the file cannot be read, or if its header, footer, or index is damaged,
/// since blocks cannot be located without them. Damaged blocks are part of the report, not an
/// error.
pub fn verify_segment(path: &Path) -> Result<SegmentReport, StorageError> {
    let segment = Segment::open(path)?;
    let mut report = SegmentReport::default();
    for series in segment.series() {
        report.series += 1;
        for block in series.blocks(i64::MIN, i64::MAX) {
            report.blocks += 1;
            match block.read() {
                Ok(points) => report.points += points.len() as u64,
                Err(StorageError::DamagedBlock(damage)) => report.damage.push(damage),
                Err(error) => return Err(error),
            }
        }
    }
    Ok(report)
}

/// Encodes the footer of version 1, which lets a reader find and check the index from the end of the file.
///
/// Returns `None` if the index is too long.
pub fn footer(index: &[u8]) -> Option<[u8; FOOTER_BYTES]> {
    footer_for(index.len() as u64, crc32fast::hash(index))
}

/// Does the same for an index with this length and checksum.
pub fn footer_for(len: u64, checksum: u32) -> Option<[u8; FOOTER_BYTES]> {
    let mut footer = [0; FOOTER_BYTES];
    footer[..4].copy_from_slice(&u32::try_from(len).ok()?.to_le_bytes());
    footer[4..8].copy_from_slice(&checksum.to_le_bytes());
    let checksum = crc32fast::hash(&footer[..8]);
    footer[8..12].copy_from_slice(&checksum.to_le_bytes());
    footer[12..].copy_from_slice(&END_MAGIC);
    Some(footer)
}

/// What a segment's index says.
struct Index {
    series: Vec<SeriesEntry>,
    /// The size of the file.
    file_bytes: u64,
    /// The length of the start, and where the blocks end.
    parts: (u64, u64),
}

/// Where an index can be read from: the segment, or the copy of its index.
trait Positioned {
    fn len(&self) -> io::Result<u64>;

    /// Fills a buffer from a position in the segment.
    fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()>;

    /// Returns whether the bytes from `start` to `end` are there to be read. Checked before memory is taken for
    /// them, since a length can be wrong.
    fn holds(&self, start: u64, end: u64) -> bool;
}

impl Positioned for File {
    fn len(&self) -> io::Result<u64> {
        Ok(self.metadata()?.len())
    }

    fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
        files::read_exact_at(self, buffer, offset)
    }

    /// The length of a file comes from the system, so a part within it is there. A part beyond its end, which
    /// only an index read from the copy can describe, fails to read, after its memory was taken. The lengths of
    /// blocks are checked against their points for that.
    fn holds(&self, _start: u64, _end: u64) -> bool {
        true
    }
}

impl Positioned for Image {
    fn len(&self) -> io::Result<u64> {
        Ok(self.segment_len())
    }

    fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
        self.read_exact_at(buffer, offset)
    }

    /// The copy holds only the start and the end of the segment. Its length says where the end is, but that is
    /// never believed as the size of a part: a part has to be in the copy.
    fn holds(&self, start: u64, end: u64) -> bool {
        self.holds(start, end)
    }
}

/// Returns whether an error opening a segment means that its start or index is damaged, so that the copy of its
/// index may help. A newer version is no damage, and errors such as too many open files say nothing about the data.
/// Returns how many series the segment at `path` has, as the start of its file says, without reading its index. `None`
/// for a file of the first version, which says it only at its end, and for one whose start can't be read or is damaged:
/// opening it finds out why.
pub(crate) fn series_count(path: &Path) -> Option<usize> {
    let file = open_file(path).ok()?;
    let len = file.len().ok()?;
    if len < index_v2::HEADER_BYTES as u64 {
        return None;
    }
    let mut header = [0; index_v2::HEADER_BYTES];
    file.read_at(&mut header, 0).ok()?;
    let start: [u8; HEADER_BYTES] = header[..HEADER_BYTES].try_into().ok()?;
    let version = format::check_header(path, start, MAGIC, &[VERSION_1, index_v2::VERSION]).ok()?;
    if version != index_v2::VERSION {
        return None;
    }
    let header = Header::decode(&header, len).ok()?;
    usize::try_from(header.series_count()).ok()
}

/// Reads the index of a segment from its file, or from the copy of the index if the one in the file is damaged or
/// can't be read. Also returns whether it is from the copy.
fn read_index_or_copy(
    path: &Path,
    file: &File,
    mut share: impl ShareKeys,
) -> Result<(Index, bool), StorageError> {
    match read_index(path, file, &mut share) {
        Ok(index) => Ok((index, false)),
        Err(error) if is_damage(&error) => {
            let copy = index_copy::read(path, index_copy::MAX_BYTES).and_then(|copy| {
                // Damage can shorten a file, but never lengthen it. So the copy is of another segment.
                let len = file.len().map_err(|error| StorageError::io(path, error))?;
                if len > copy.segment_len() {
                    return Err(StorageError::damaged(
                        path,
                        "the copy of the index is of another segment",
                    ));
                }
                Ok(copy)
            });
            let index = copy.and_then(|copy| read_index(path, &copy, &mut share));
            // The copy can't be used if it is damaged as well, but it isn't what failed first.
            Ok((index.map_err(|_| error)?, true))
        }
        Err(error) => Err(error),
    }
}

pub(crate) fn is_damage(error: &StorageError) -> bool {
    match error {
        StorageError::Damaged { .. } => true,
        StorageError::Io { source, .. } => is_unreadable(source),
        _ => false,
    }
}

/// Reads the index of a segment.
fn read_index(
    path: &Path,
    file: &impl Positioned,
    share: impl ShareKeys,
) -> Result<Index, StorageError> {
    let damaged = |reason| StorageError::damaged(path, reason);
    let read_error = |error| StorageError::io(path, error);

    let len = file.len().map_err(read_error)?;
    let too_short = || damaged("file is too short to be a segment");
    if len < HEADER_BYTES as u64 {
        return Err(too_short());
    }
    let mut start = [0; HEADER_BYTES];
    file.read_at(&mut start, 0).map_err(read_error)?;
    let versions = [VERSION_1, index_v2::VERSION];
    let (series, parts) = if format::check_header(path, start, MAGIC, &versions)? == VERSION_1 {
        read_index_v1(path, file, len, share)?
    } else {
        if len < index_v2::HEADER_BYTES as u64 {
            return Err(too_short());
        }
        let mut header = [0; index_v2::HEADER_BYTES];
        file.read_at(&mut header, 0).map_err(read_error)?;
        let header = Header::decode(&header, len).map_err(damaged)?;
        let read_at = |bytes: &mut [u8], offset: u64| {
            if !file.holds(offset, offset + bytes.len() as u64) {
                return Err(damaged("a part of the index is not there"));
            }
            file.read_at(bytes, offset).map_err(read_error)
        };
        index_v2::check_sections(&header, read_at, damaged)?;
        let sections = read_bytes(path, file, header.blocks_end(), len)?;
        let series = index_v2::decode(&header, &sections, share).map_err(damaged)?;
        (series, (index_v2::HEADER_BYTES as u64, header.blocks_end()))
    };
    Ok(Index {
        series,
        file_bytes: len,
        parts,
    })
}

/// Returns the index of a segment of version 1, whose file has this length, and where its parts are.
fn read_index_v1(
    path: &Path,
    file: &impl Positioned,
    len: u64,
    share: impl ShareKeys,
) -> Result<(Vec<SeriesEntry>, (u64, u64)), StorageError> {
    let damaged = |reason| StorageError::damaged(path, reason);
    let read_error = |error| StorageError::io(path, error);

    // Everything between the header and the footer: the blocks, then the index.
    let body_len = len
        .checked_sub((HEADER_BYTES + FOOTER_BYTES) as u64)
        .ok_or_else(|| damaged("file is too short to be a segment"))?;
    let index_end = HEADER_BYTES as u64 + body_len;

    let mut found = [0; FOOTER_BYTES];
    file.read_at(&mut found, index_end).map_err(read_error)?;
    if found[12..] != END_MAGIC {
        return Err(damaged("file does not end with a segment footer"));
    }
    let checksum = u32::from_le_bytes([found[8], found[9], found[10], found[11]]);
    if crc32fast::hash(&found[..8]) != checksum {
        return Err(damaged("footer checksum mismatch"));
    }
    let index_len = u64::from(u32::from_le_bytes([found[0], found[1], found[2], found[3]]));
    if index_len > body_len {
        return Err(damaged("index is longer than the file"));
    }

    let index_start = index_end - index_len;
    let index = read_bytes(path, file, index_start, index_end)?;
    if footer(&index) != Some(found) {
        return Err(damaged("index checksum mismatch"));
    }
    let series = index::decode(&index, index_start, share).map_err(damaged)?;
    Ok((series, (HEADER_BYTES as u64, index_start)))
}

pub fn open_file(path: &Path) -> Result<File, StorageError> {
    crate::watch::on_disk(|| nova_wal::sync::open_regular(File::options().read(true), path))
        .map_err(|error| {
            // Something else has its name, such as a pipe, which would make reading wait.
            if error.kind() == io::ErrorKind::InvalidData {
                StorageError::damaged(path, "it isn't a regular file")
            } else {
                StorageError::io(path, error)
            }
        })
}

/// Reads part of a file, or of the copy of its index. Memory is taken only for a part that is there.
fn read_bytes(
    path: &Path,
    file: &impl Positioned,
    start: u64,
    end: u64,
) -> Result<Vec<u8>, StorageError> {
    if start > end || !file.holds(start, end) {
        return Err(StorageError::damaged(
            path,
            "a part of the index is not there",
        ));
    }
    let len = usize::try_from(end - start)
        .map_err(|_| StorageError::damaged(path, "a part is too large for this platform"))?;
    let mut bytes = vec![0; len];
    file.read_at(&mut bytes, start)
        .map_err(|error| StorageError::io(path, error))?;
    Ok(bytes)
}

fn decode_block(
    bytes: &[u8],
    entry: &BlockEntry,
    compare_sum: bool,
) -> Result<Columns, BlockFault> {
    let columns = intact_columns(bytes, entry)?;
    let stats = entry.stats();
    let (timestamps, values) = decode_columns(columns, stats.count as usize)?;
    // Range reads and aggregates rely on the statistics, so they have to describe these points.
    if !stats.describe(&timestamps, &values, compare_sum) {
        return Err(BlockFault::Points);
    }
    Ok((timestamps, values))
}

/// Like [`decode_block`], into the memory of other columns.
fn decode_block_into(
    bytes: &[u8],
    entry: &BlockEntry,
    compare_sum: bool,
    (mut timestamps, mut values): Columns,
) -> Result<Columns, BlockFault> {
    let (encoded_timestamps, encoded_values) = intact_columns(bytes, entry)?;
    let stats = entry.stats();
    let count = stats.count as usize;
    if count > MAX_BLOCK_POINTS {
        return Err(BlockFault::Points);
    }
    // A buffer that already has this length, as most do, isn't written twice.
    timestamps.resize(count, 0);
    values.resize(count, 0.0);
    decode_timestamps_into(encoded_timestamps, &mut timestamps).map_err(BlockFault::Column)?;
    decode_values_into(encoded_values, &mut values).map_err(BlockFault::Column)?;
    if !stats.describe(&timestamps, &values, compare_sum) {
        return Err(BlockFault::Points);
    }
    Ok((timestamps, values))
}

/// Decodes a block as runs if both columns store them so, and as columns otherwise. Both are checked like
/// [`decode_block`] checks columns, without the sum.
fn decode_points(bytes: &[u8], entry: &BlockEntry) -> Result<BlockPoints, BlockFault> {
    let columns = intact_columns(bytes, entry)?;
    let stats = entry.stats();
    let count = stats.count as usize;
    if let Some(runs) = decode_runs(columns, count)? {
        if let BlockPoints::Runs(timestamps, values) = &runs
            && !stats.describe_runs(timestamps, values)
        {
            return Err(BlockFault::Points);
        }
        return Ok(runs);
    }
    let (timestamps, values) = decode_columns(columns, count)?;
    if !stats.describe(&timestamps, &values, false) {
        return Err(BlockFault::Points);
    }
    Ok(BlockPoints::Columns((timestamps, values)))
}

/// Reads both columns as [`BlockPoints::Runs`], or returns `None` if either uses another codec.
fn decode_runs(
    (timestamps, values): (&[u8], &[u8]),
    count: usize,
) -> Result<Option<BlockPoints>, BlockFault> {
    // The values are checked first: a column of repeated values is rarer than one of regular timestamps.
    let mut value_runs = Vec::new();
    if !decode_value_runs(values, count, &mut value_runs).map_err(BlockFault::Column)? {
        return Ok(None);
    }
    let mut time_runs = Vec::new();
    if !decode_timestamp_runs(timestamps, count, &mut time_runs).map_err(BlockFault::Column)? {
        return Ok(None);
    }
    // A run is no longer than a column, which is no longer than `u32::MAX`.
    let len = |len: usize| u32::try_from(len).map_err(|_| BlockFault::Points);
    let timestamps = time_runs
        .into_iter()
        .map(|(first, step, run)| {
            Ok(TimeRun {
                first,
                step,
                len: len(run)?,
            })
        })
        .collect::<Result<_, BlockFault>>()?;
    let values = value_runs
        .into_iter()
        .map(|(value, run)| {
            Ok(ValueRun {
                value,
                len: len(run)?,
            })
        })
        .collect::<Result<_, BlockFault>>()?;
    Ok(Some(BlockPoints::Runs(timestamps, values)))
}

/// Divides a block into its two encoded columns, if they match their checksums.
pub fn intact_columns<'a>(
    bytes: &'a [u8],
    entry: &BlockEntry,
) -> Result<(&'a [u8], &'a [u8]), BlockFault> {
    let (timestamps, values) = bytes
        .split_at_checked(entry.timestamps_len as usize)
        .ok_or(BlockFault::Points)?;
    let is_intact = match entry.checksums {
        Checksums::Block(checksum) => crc32fast::hash(bytes) == checksum,
        Checksums::Columns {
            timestamps: expected,
            values: expected_values,
        } => crc32fast::hash(timestamps) == expected && crc32fast::hash(values) == expected_values,
    };
    if is_intact {
        Ok((timestamps, values))
    } else {
        Err(BlockFault::Checksum)
    }
}

fn decode_columns(
    (timestamps, values): (&[u8], &[u8]),
    count: usize,
) -> Result<Columns, BlockFault> {
    let timestamps = decode_timestamps(timestamps, count).map_err(BlockFault::Column)?;
    let values = decode_values(values, count).map_err(BlockFault::Column)?;
    Ok((timestamps, values))
}
