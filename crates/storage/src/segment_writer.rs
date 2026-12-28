//! Writing immutable segment files.

use std::{mem, path::PathBuf, sync::Arc};

use nova_compression::{encode_timestamps, encode_values};
use nova_types::{Point, SeriesKey, SeriesText, ShareKeys};

use crate::{
    BlockStats, MAX_BLOCK_POINTS, Segment, StorageError,
    files::UnpublishedFile,
    index::{BlockEntry, Checksums},
    index_copy::{self, Image},
    index_v2::{HEADER_BYTES, IndexBuilder},
};

/// Writes a new segment, which exists only once [`SegmentWriter::finish`] succeeds.
///
/// Create one with [`crate::SegmentStore::create_segment`]. Dropping it discards the segment. Only
/// the current block and the index are held in memory.
#[derive(Debug)]
pub struct SegmentWriter {
    file: UnpublishedFile,
    offset: u64,
    index: IndexBuilder,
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
        // The header comes last, since it describes the rest.
        file.write(&[0; HEADER_BYTES])?;
        Ok(Self {
            file,
            offset: HEADER_BYTES as u64,
            index: IndexBuilder::default(),
            keys: Vec::new(),
            blocks: Vec::new(),
            timestamps: Vec::new(),
            values: Vec::new(),
            last_timestamp: None,
            incomplete: false,
        })
    }

    /// Returns how many series are in the index so far, with the one being written. The index holds an entry for
    /// each until the segment is finished.
    #[must_use]
    pub const fn series(&self) -> usize {
        self.keys.len()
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
        let key = key.ok_or(StorageError::InvalidInput("a series must have points"))?;
        self.index.add(key, blocks);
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
        if self.index.is_empty() {
            return Err(StorageError::InvalidInput("a segment must have series"));
        }
        let encoded = self.index.encode(self.offset);
        let (header, sections) = encoded.ok_or(StorageError::InvalidInput(
            "the segment has too many series, names, or blocks",
        ))?;
        self.file.write(&sections)?;
        let header = header.encode();
        self.file.write_start(&header)?;

        let path = self.file.path().to_owned();
        // Replacing a live segment would destroy data, so refuse even though stores never reuse a
        // name.
        if path
            .try_exists()
            .map_err(|error| StorageError::io(&path, error))?
        {
            return Err(StorageError::InvalidInput("the segment already exists"));
        }
        // The copy comes first, so that a live segment never lacks it. One without a segment is an orphan.
        let len = self.offset + sections.len() as u64;
        let image = Image::new(len, header.to_vec(), sections);
        let image = image.ok_or(StorageError::InvalidInput("the index overlaps the header"))?;
        index_copy::write(&path, &image)?;
        self.file.publish()?;
        // What was written is read back, so these are the same keys in the same order.
        Segment::open_sharing(
            path,
            ReadBack {
                keys: self.keys.into_iter().peekable(),
            },
        )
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
        let timestamps = encode_timestamps(timestamps);
        let values = encode_values(values);
        let len = |column: &[u8]| {
            u32::try_from(column.len())
                .map_err(|_| StorageError::InvalidInput("a column is too long"))
        };
        let checksums = Checksums::Columns {
            timestamps: crc32fast::hash(&timestamps),
            values: crc32fast::hash(&values),
        };
        let entry = BlockEntry::new(
            &stats,
            self.offset,
            len(&timestamps)?,
            len(&values)?,
            checksums,
        );
        self.file.write(&timestamps)?;
        self.file.write(&values)?;
        self.offset = entry.bytes().end;
        self.blocks.push(entry);
        self.timestamps.clear();
        self.values.clear();
        Ok(())
    }
}

/// Gives the keys that a segment was written with to the same segment as it is read back, so that it makes none.
struct ReadBack {
    keys: std::iter::Peekable<std::vec::IntoIter<Arc<SeriesKey>>>,
}

impl ShareKeys for ReadBack {
    fn known(&mut self, text: &dyn SeriesText) -> Option<Arc<SeriesKey>> {
        self.keys.next_if(|key| <dyn SeriesText>::eq(&**key, text))
    }

    fn share(&mut self, found: SeriesKey) -> Arc<SeriesKey> {
        let key = self.keys.next().filter(|key| **key == found);
        key.unwrap_or_else(|| Arc::new(found))
    }
}
