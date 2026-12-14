//! Writing immutable segment files.

use std::{mem, path::PathBuf, sync::Arc};

use nova_compression::{encode_timestamps, encode_values};
use nova_types::{Point, SeriesKey};

use crate::{
    BlockStats, MAX_BLOCK_POINTS, Segment, StorageError,
    files::UnpublishedFile,
    format::{self, HEADER_BYTES},
    index::{self, BlockEntry, SeriesEntry},
    segment::{self, MAGIC, VERSION},
};

/// Writes a new segment, which exists only once [`SegmentWriter::finish`] succeeds.
///
/// Create one with [`crate::SegmentStore::create_segment`]. Dropping it discards the segment. Only
/// the current block and the index are held in memory.
#[derive(Debug)]
pub struct SegmentWriter {
    file: UnpublishedFile,
    offset: u64,
    index: Vec<u8>,
    /// The series in the index, and the one being written.
    keys: Vec<Arc<SeriesKey>>,
    /// The blocks of the series being written, and the points that are not in a block yet.
    blocks: Vec<BlockEntry>,
    timestamps: Vec<i64>,
    values: Vec<f64>,
    last_timestamp: Option<i64>,
    /// Set while a series is partly written, and left set if that fails.
    incomplete: bool,
}

impl SegmentWriter {
    pub(crate) fn create(path: PathBuf) -> Result<Self, StorageError> {
        let mut file = UnpublishedFile::create(path)?;
        file.write(&format::header(MAGIC, VERSION))?;
        Ok(Self {
            file,
            offset: HEADER_BYTES as u64,
            index: Vec::new(),
            keys: Vec::new(),
            blocks: Vec::new(),
            timestamps: Vec::new(),
            values: Vec::new(),
            last_timestamp: None,
            incomplete: false,
        })
    }

    /// Adds a series and all of its points.
    ///
    /// Series must be added in ascending key order, each with at least one point and with strictly
    /// ascending timestamps. The finished segment shares the key instead of having a copy.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::InvalidInput`] if the order is violated or there are no points, or
    /// another error if writing fails. The segment is then incomplete and can only be dropped.
    pub fn add_series(
        &mut self,
        key: &Arc<SeriesKey>,
        points: impl IntoIterator<Item = Point>,
    ) -> Result<(), StorageError> {
        self.start_series(key)?;
        self.add_points(points)?;
        self.end_series()
    }

    /// Starts a series. Its points follow in any number of [`SegmentWriter::add_points`] calls, and
    /// [`SegmentWriter::end_series`] completes it.
    pub(crate) fn start_series(&mut self, key: &Arc<SeriesKey>) -> Result<(), StorageError> {
        self.check_complete()?;
        self.incomplete = true;

        if self.keys.last().is_some_and(|last| last >= key) {
            return Err(StorageError::InvalidInput(
                "series must be in ascending key order",
            ));
        }
        self.keys.push(Arc::clone(key));
        self.last_timestamp = None;
        Ok(())
    }

    pub(crate) fn add_points(
        &mut self,
        points: impl IntoIterator<Item = Point>,
    ) -> Result<(), StorageError> {
        for Point { timestamp, value } in points {
            if self.last_timestamp.is_some_and(|last| last >= timestamp) {
                return Err(StorageError::InvalidInput(
                    "points must be in strictly ascending time order",
                ));
            }
            self.last_timestamp = Some(timestamp);
            self.timestamps.push(timestamp);
            self.values.push(value);
            if self.timestamps.len() == MAX_BLOCK_POINTS {
                self.write_block()?;
            }
        }
        Ok(())
    }

    pub(crate) fn end_series(&mut self) -> Result<(), StorageError> {
        if !self.timestamps.is_empty() {
            self.write_block()?;
        }
        let blocks = mem::take(&mut self.blocks);
        let key = self.keys.last().filter(|_| !blocks.is_empty());
        let key = key
            .map(Arc::clone)
            .ok_or(StorageError::InvalidInput("a series must have points"))?;
        let series = SeriesEntry { key, blocks };
        index::encode_series(&mut self.index, &series)
            .ok_or(StorageError::InvalidInput("a series is too large to index"))?;
        self.incomplete = false;
        Ok(())
    }

    /// Makes the segment durable under its final name and opens it.
    ///
    /// The segment is not live until it is committed to its store.
    ///
    /// # Errors
    ///
    /// Returns an error if an earlier call failed or the segment cannot be written. A crash or a
    /// failure leaves either no segment or a complete one that is not live.
    pub fn finish(mut self) -> Result<Segment, StorageError> {
        self.check_complete()?;
        let footer = segment::footer(&self.index).ok_or(StorageError::InvalidInput(
            "the segment has too many series or blocks",
        ))?;
        self.file.write(&self.index)?;
        self.file.write(&footer)?;

        let path = self.file.path().to_owned();
        // Replacing a live segment would destroy data, so refuse even though stores never reuse a
        // name.
        if path
            .try_exists()
            .map_err(|error| StorageError::io(&path, error))?
        {
            return Err(StorageError::InvalidInput("the segment already exists"));
        }
        self.file.publish()?;
        // What was written is read back, so these are the same keys in the same order.
        let mut keys = self.keys.into_iter();
        Segment::open_sharing(path, |found| {
            let key = keys.next().filter(|key| **key == found);
            key.unwrap_or_else(|| Arc::new(found))
        })
    }

    fn check_complete(&self) -> Result<(), StorageError> {
        if self.incomplete {
            return Err(StorageError::InvalidInput(
                "an earlier series could not be written",
            ));
        }
        Ok(())
    }

    /// Writes the points that were added since the last block.
    fn write_block(&mut self) -> Result<(), StorageError> {
        let (timestamps, values) = (&self.timestamps, &self.values);
        let stats = BlockStats::of(timestamps, values)
            .ok_or(StorageError::InvalidInput("a block has invalid points"))?;
        let mut block = encode_timestamps(timestamps);
        let timestamps_len = u32::try_from(block.len())
            .map_err(|_| StorageError::InvalidInput("a column is too long"))?;
        block.extend(encode_values(values));
        self.file.write(&block)?;

        let start = self.offset;
        self.offset += block.len() as u64;
        self.blocks.push(BlockEntry {
            stats,
            bytes: start..self.offset,
            timestamps_len,
            checksum: crc32fast::hash(&block),
        });
        self.timestamps.clear();
        self.values.clear();
        Ok(())
    }
}
