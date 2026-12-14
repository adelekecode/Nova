//! The segment index: which series a segment holds, and where and what their blocks are.

use std::{ops::Range, sync::Arc};

use nova_types::{LabelSet, MetricName, SeriesKey};

use crate::format::{ByteReader, HEADER_BYTES};

/// Most points in one block. It bounds how much is read and decoded to answer a narrow query.
pub const MAX_BLOCK_POINTS: usize = 4096;

/// Stored as the minimum and maximum of a block that holds only NaN values.
const NO_NUMBERS: f64 = f64::from_bits(0x7FF8_0000_0000_0000);
/// What the entry of a block takes in the file.
const ENTRY_BYTES: usize = 48;

/// What is known about a block without reading it.
#[derive(Clone, Copy, Debug)]
pub struct BlockStats {
    /// Timestamp of the first point.
    pub start: i64,
    /// Timestamp of the last point.
    pub end: i64,
    /// Number of points, including those with NaN values.
    pub count: u32,
    /// Smallest value, ignoring NaN values, with `-0.0` below `0.0`. NaN if every value is NaN.
    pub min: f64,
    /// Largest value, ignoring NaN values, with `-0.0` below `0.0`. NaN if every value is NaN.
    pub max: f64,
}

impl BlockStats {
    /// Describes a block, or returns `None` if it is not one the writer would produce.
    pub(crate) fn of(timestamps: &[i64], values: &[f64]) -> Option<Self> {
        if timestamps.len() > MAX_BLOCK_POINTS
            || timestamps.len() != values.len()
            || !timestamps.is_sorted_by(|earlier, later| earlier < later)
        {
            return None;
        }
        let numbers = || values.iter().copied().filter(|value| !value.is_nan());
        Some(Self {
            start: *timestamps.first()?,
            end: *timestamps.last()?,
            count: u32::try_from(timestamps.len()).ok()?,
            min: numbers().min_by(f64::total_cmp).unwrap_or(NO_NUMBERS),
            max: numbers().max_by(f64::total_cmp).unwrap_or(NO_NUMBERS),
        })
    }

    /// Compares every field exactly. Unlike `==` on floats, NaN equals itself and `-0.0` does not
    /// equal `0.0`.
    pub(crate) fn same_as(&self, other: &Self) -> bool {
        let key = |stats: &Self| {
            (
                stats.start,
                stats.end,
                stats.count,
                stats.min.to_bits(),
                stats.max.to_bits(),
            )
        };
        key(self) == key(other)
    }
}

/// Index entry of one series.
#[derive(Debug)]
pub struct SeriesEntry {
    /// Usually the one that the index of all series keeps, so that a segment needs no memory for names.
    pub key: Arc<SeriesKey>,
    /// Never empty, in ascending time order without overlaps.
    pub blocks: Vec<BlockEntry>,
}

/// Index entry of one block.
#[derive(Debug)]
pub struct BlockEntry {
    pub stats: BlockStats,
    /// Byte positions in the file. Not stored, since blocks follow each other without gaps.
    pub bytes: Range<u64>,
    /// Length of the timestamp column. The value column takes the rest of the block.
    pub timestamps_len: u32,
    pub checksum: u32,
}

/// Appends the entry of one series to an index.
///
/// Returns `None` if a length does not fit its field.
pub fn encode_series(index: &mut Vec<u8>, series: &SeriesEntry) -> Option<()> {
    encode_text(index, series.key.metric.as_str())?;
    encode_len(index, series.key.labels.len())?;
    for (name, value) in series.key.labels.iter() {
        encode_text(index, name)?;
        encode_text(index, value)?;
    }
    index.extend_from_slice(&u32::try_from(series.blocks.len()).ok()?.to_le_bytes());
    for block in &series.blocks {
        let values_len = block.bytes.end - block.bytes.start - u64::from(block.timestamps_len);
        index.extend_from_slice(&block.stats.start.to_le_bytes());
        index.extend_from_slice(&block.stats.end.to_le_bytes());
        index.extend_from_slice(&block.stats.count.to_le_bytes());
        index.extend_from_slice(&block.stats.min.to_bits().to_le_bytes());
        index.extend_from_slice(&block.stats.max.to_bits().to_le_bytes());
        index.extend_from_slice(&block.timestamps_len.to_le_bytes());
        index.extend_from_slice(&u32::try_from(values_len).ok()?.to_le_bytes());
        index.extend_from_slice(&block.checksum.to_le_bytes());
    }
    Some(())
}

pub fn encode_text(index: &mut Vec<u8>, text: &str) -> Option<()> {
    encode_len(index, text.len())?;
    index.extend_from_slice(text.as_bytes());
    Some(())
}

fn encode_len(index: &mut Vec<u8>, len: usize) -> Option<()> {
    index.extend_from_slice(&u16::try_from(len).ok()?.to_le_bytes());
    Some(())
}

/// Decodes a whole index whose blocks must fill the file from the header up to `blocks_end`.
///
/// `share` is called with each key, and returns the one to keep.
///
/// Errors are reasons for a [`crate::StorageError::Damaged`]. Nothing is allocated on the strength
/// of a stored count alone, so memory use is proportional to the length of the index.
pub fn decode(
    index: &[u8],
    blocks_end: u64,
    mut share: impl FnMut(SeriesKey) -> Arc<SeriesKey>,
) -> Result<Vec<SeriesEntry>, &'static str> {
    let mut reader = ByteReader::new(index);
    let mut series: Vec<SeriesEntry> = Vec::new();
    let mut offset = HEADER_BYTES as u64;
    while !reader.is_empty() {
        let key = decode_key(&mut reader)?;
        if series.last().is_some_and(|previous| *previous.key >= key) {
            return Err("series are out of order");
        }
        let blocks = decode_blocks(&mut reader, &mut offset)?;
        series.push(SeriesEntry {
            key: share(key),
            blocks,
        });
    }
    if offset != blocks_end {
        return Err("index does not match the length of the blocks");
    }
    series.shrink_to_fit();
    Ok(series)
}

fn decode_key(reader: &mut ByteReader<'_>) -> Result<SeriesKey, &'static str> {
    let metric = MetricName::new(decode_text(reader)?).map_err(|_| "invalid metric name")?;
    let labels = (0..reader.u16()?)
        .map(|_| Ok((decode_text(reader)?, decode_text(reader)?)))
        .collect::<Result<Vec<_>, &'static str>>()?;
    let labels = LabelSet::new(labels).map_err(|_| "invalid labels")?;
    Ok(SeriesKey::new(metric, labels))
}

pub fn decode_text<'a>(reader: &mut ByteReader<'a>) -> Result<&'a str, &'static str> {
    let len = usize::from(reader.u16()?);
    std::str::from_utf8(reader.bytes(len)?).map_err(|_| "a name is not UTF-8")
}

/// Decodes the blocks of one series, the first of which starts at `offset`, and moves `offset` to
/// their end.
fn decode_blocks(
    reader: &mut ByteReader<'_>,
    offset: &mut u64,
) -> Result<Vec<BlockEntry>, &'static str> {
    let count = reader.u32()?;
    if count == 0 {
        return Err("a series has no blocks");
    }
    // Most series have few blocks, so that unused space would take more memory than they do.
    let most = reader.len() / ENTRY_BYTES;
    let mut blocks: Vec<BlockEntry> = Vec::with_capacity(most.min(count as usize));
    for _ in 0..count {
        let stats = BlockStats {
            start: reader.i64()?,
            end: reader.i64()?,
            count: reader.u32()?,
            min: f64::from_bits(reader.u64()?),
            max: f64::from_bits(reader.u64()?),
        };
        let timestamps_len = reader.u32()?;
        let values_len = reader.u32()?;
        let checksum = reader.u32()?;
        if stats.count == 0 || stats.count as usize > MAX_BLOCK_POINTS {
            return Err("a block has an invalid number of points");
        }
        let follows = blocks
            .last()
            .is_none_or(|previous| previous.stats.end < stats.start);
        if stats.start > stats.end || !follows {
            return Err("block times are out of order");
        }
        // Cannot overflow: a 4 GiB index describes fewer than 2^27 blocks of at most 2^33 bytes.
        let end = *offset + u64::from(timestamps_len) + u64::from(values_len);
        blocks.push(BlockEntry {
            stats,
            bytes: *offset..end,
            timestamps_len,
            checksum,
        });
        *offset = end;
    }
    Ok(blocks)
}
