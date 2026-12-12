//! Writing immutable segment files.

use std::{mem, path::PathBuf};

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
    last_key: Option<SeriesKey>,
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
            last_key: None,
            incomplete: false,
        })
    }

    /// Adds a series and all of its points.
    ///
    /// Series must be added in ascending key order, each with at least one point and with strictly
    /// ascending timestamps.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::InvalidInput`] if the order is violated or there are no points, or
    /// another error if writing fails. The segment is then incomplete and can only be dropped.
    pub fn add_series(
        &mut self,
        key: &SeriesKey,
        points: impl IntoIterator<Item = Point>,
    ) -> Result<(), StorageError> {
        self.check_complete()?;
        self.incomplete = true;

        if self.last_key.as_ref().is_some_and(|last| last >= key) {
            return Err(StorageError::InvalidInput(
                "series must be in ascending key order",
            ));
        }
        let mut series = SeriesEntry {
            key: key.clone(),
            blocks: Vec::new(),
        };
        let mut timestamps = Vec::new();
        let mut values = Vec::new();
        let mut previous = None;
        for Point { timestamp, value } in points {
            if previous.is_some_and(|previous| previous >= timestamp) {
                return Err(StorageError::InvalidInput(
                    "points must be in strictly ascending time order",
                ));
            }
            previous = Some(timestamp);
            timestamps.push(timestamp);
            values.push(value);
            if timestamps.len() == MAX_BLOCK_POINTS {
                let block = self.write_block(&mem::take(&mut timestamps), &mem::take(&mut values));
                series.blocks.push(block?);
            }
        }
        if !timestamps.is_empty() {
            series.blocks.push(self.write_block(&timestamps, &values)?);
        }
        if series.blocks.is_empty() {
            return Err(StorageError::InvalidInput("a series must have points"));
        }

        index::encode_series(&mut self.index, &series)
            .ok_or(StorageError::InvalidInput("a series is too large to index"))?;
        self.last_key = Some(series.key);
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
        Segment::open(path)
    }

    fn check_complete(&self) -> Result<(), StorageError> {
        if self.incomplete {
            return Err(StorageError::InvalidInput(
                "an earlier series could not be written",
            ));
        }
        Ok(())
    }

    fn write_block(
        &mut self,
        timestamps: &[i64],
        values: &[f64],
    ) -> Result<BlockEntry, StorageError> {
        let stats = BlockStats::of(timestamps, values)
            .ok_or(StorageError::InvalidInput("a block has invalid points"))?;
        let mut block = encode_timestamps(timestamps);
        let timestamps_len = u32::try_from(block.len())
            .map_err(|_| StorageError::InvalidInput("a column is too long"))?;
        block.extend(encode_values(values));
        self.file.write(&block)?;

        let start = self.offset;
        self.offset += block.len() as u64;
        Ok(BlockEntry {
            stats,
            bytes: start..self.offset,
            timestamps_len,
            checksum: crc32fast::hash(&block),
        })
    }
}
