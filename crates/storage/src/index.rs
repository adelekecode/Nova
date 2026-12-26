//! The segment index: which series a segment holds, and where and what their blocks are. This also decodes
//! the index of version 1, which nothing writes anymore.

use std::{ops::Range, sync::Arc};

use nova_types::{
    Bounds, LabelSet, MetricName, STALE_MARKER, SeriesKey, Sum, TimeRun, ValueRun, is_stale_marker,
    is_strictly_ascending,
};

use crate::format::{ByteReader, HEADER_BYTES};

/// Most points in one block. It bounds how much is read and decoded to answer a narrow query.
pub const MAX_BLOCK_POINTS: usize = 4096;

/// Returns whether the columns of a block can have these lengths. No codec takes more than one byte for its name and
/// eight for each point, which is every value in full, and no block has more points than a column can. Twice that
/// leaves room for any codec. Checked before a block is read, this keeps a length in an index from taking more memory
/// than any block can need. The count in the index doesn't bound it, since it can be wrong while the block is intact.
pub(crate) fn check_column_lens(timestamps_len: u32, values_len: u32) -> Result<(), &'static str> {
    if u64::from(timestamps_len) > MAX_COLUMN_BYTES || u64::from(values_len) > MAX_COLUMN_BYTES {
        return Err("a block is longer than any block can be");
    }
    Ok(())
}

/// Length of the longest column, from [`check_column_lens`].
const MAX_COLUMN_BYTES: u64 = 2 * (1 + 8 * nova_compression::MAX_COLUMN_POINTS as u64);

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
    /// Number of points whose value is a [stale marker](is_stale_marker). `None` in segments of
    /// version 1.
    pub markers: Option<u32>,
    /// Sum of all values except stale markers in time order, as [`Sum`] adds them up. `None` in segments
    /// of version 1.
    pub sum: Option<f64>,
    /// The last value, which can be a stale marker. `None` in segments of version 1.
    pub last: Option<f64>,
}

impl BlockStats {
    /// Describes a block except for its sum, or returns `None` if it is not one the writer would
    /// produce.
    fn without_sum(timestamps: &[i64], values: &[f64]) -> Option<Self> {
        if timestamps.len() > MAX_BLOCK_POINTS
            || timestamps.len() != values.len()
            || !is_strictly_ascending(timestamps)
        {
            return None;
        }
        let bounds = Bounds::of(values);
        let (min, max) = bounds.range.unwrap_or((NO_NUMBERS, NO_NUMBERS));
        Some(Self {
            start: *timestamps.first()?,
            end: *timestamps.last()?,
            count: u32::try_from(timestamps.len()).ok()?,
            min,
            max,
            markers: u32::try_from(bounds.markers).ok(),
            sum: None,
            last: values.last().copied(),
        })
    }

    /// Describes a block, or returns `None` if it is not one the writer would produce.
    pub(crate) fn of(timestamps: &[i64], values: &[f64]) -> Option<Self> {
        Some(Self {
            sum: Some(sum_of(values)),
            ..Self::without_sum(timestamps, values)?
        })
    }

    /// Returns whether these are the statistics of a block, as far as they are known. Every bit counts:
    /// NaN equals itself, and `-0.0` does not equal `0.0`.
    ///
    /// Comparing the sum is optional, because adding up the values takes time.
    pub(crate) fn describe(&self, timestamps: &[i64], values: &[f64], compare_sum: bool) -> bool {
        Self::without_sum(timestamps, values).is_some_and(|found| self.matches(&found))
            && (!compare_sum
                || self
                    .sum
                    .is_none_or(|sum| sum.to_bits() == sum_of(values).to_bits()))
    }

    /// Like [`BlockStats::describe`] without the sum, for points as runs of timestamps at a regular interval and of
    /// repeated values.
    pub(crate) fn describe_runs(&self, timestamps: &[TimeRun], values: &[ValueRun]) -> bool {
        Self::of_runs(timestamps, values).is_some_and(|found| self.matches(&found))
    }

    /// Returns whether these statistics agree with those found in the points, apart from the sum.
    fn matches(&self, found: &Self) -> bool {
        let key = |stats: &Self| {
            let bounds = [stats.min, stats.max].map(f64::to_bits);
            (stats.start, stats.end, stats.count, bounds)
        };
        let is_last = |last: f64| found.last.map(f64::to_bits) == Some(last.to_bits());
        key(self) == key(found)
            && (self.markers.is_none() || self.markers == found.markers)
            && self.last.is_none_or(is_last)
    }

    /// Like [`BlockStats::without_sum`], for points as runs.
    fn of_runs(timestamps: &[TimeRun], values: &[ValueRun]) -> Option<Self> {
        let count = total_len(timestamps.iter().map(|run| run.len))?;
        if count as usize > MAX_BLOCK_POINTS
            || total_len(values.iter().map(|run| run.len))? != count
        {
            return None;
        }
        let mut end: Option<i64> = None;
        for run in timestamps {
            let ascending = run.len == 1 || run.step > 0;
            if !ascending || end.is_some_and(|end| end >= run.first) {
                return None;
            }
            end = Some(run.last()?);
        }
        let run_values: Vec<f64> = values.iter().map(|run| run.value).collect();
        let bounds = Bounds::of(&run_values);
        let (min, max) = bounds.range.unwrap_or((NO_NUMBERS, NO_NUMBERS));
        let markers = values
            .iter()
            .filter(|run| run.value.to_bits() == STALE_MARKER)
            .map(|run| run.len)
            .sum();
        Some(Self {
            start: timestamps.first()?.first,
            end: end?,
            count,
            min,
            max,
            markers: Some(markers),
            sum: None,
            last: values.last().map(|run| run.value),
        })
    }
}

/// Returns the number of points in runs, or `None` if one is empty or there are too many.
fn total_len(mut lens: impl Iterator<Item = u32>) -> Option<u32> {
    lens.try_fold(0_u32, |total, len| {
        (len > 0).then(|| total.checked_add(len))?
    })
}

fn sum_of(values: &[f64]) -> f64 {
    let mut sum = Sum::default();
    let is_value = |value: &f64| !is_stale_marker(*value);
    sum.extend(values.iter().copied().filter(is_value));
    sum.value()
}

/// Index entry of one series.
#[derive(Debug)]
pub struct SeriesEntry {
    /// Usually the one that the index of all series keeps, so that a segment needs no memory for names.
    pub key: Arc<SeriesKey>,
    /// Never empty, in ascending time order without overlaps.
    pub blocks: Vec<BlockEntry>,
}

/// Index entry of one block. A segment can have millions, so the fields take as little space as possible.
#[derive(Clone, Debug)]
pub struct BlockEntry {
    start: i64,
    end: i64,
    min: f64,
    max: f64,
    /// Meaningless in version 1, like `last` and `markers`.
    sum: f64,
    last: f64,
    /// Where the block is in the file. Not stored, since blocks follow each other without gaps.
    offset: u64,
    /// Both are at most [`MAX_BLOCK_POINTS`].
    count: u16,
    markers: u16,
    pub timestamps_len: u32,
    pub values_len: u32,
    pub checksums: Checksums,
}

/// How to tell that a block is intact.
#[derive(Clone, Copy, Debug)]
pub enum Checksums {
    /// Version 1 has one for both columns.
    Block(u32),
    /// Version 2 has one for each.
    Columns { timestamps: u32, values: u32 },
}

impl BlockEntry {
    /// Describes a block at a position in the file. The statistics are complete if the version of the
    /// checksums has all of them.
    pub fn new(
        stats: &BlockStats,
        offset: u64,
        timestamps_len: u32,
        values_len: u32,
        checksums: Checksums,
    ) -> Self {
        // A number that is too large stays so, and [`check_order`] refuses it.
        let narrow = |number: u32| u16::try_from(number).unwrap_or(u16::MAX);
        Self {
            start: stats.start,
            end: stats.end,
            min: stats.min,
            max: stats.max,
            sum: stats.sum.unwrap_or(NO_NUMBERS),
            last: stats.last.unwrap_or(NO_NUMBERS),
            offset,
            count: narrow(stats.count),
            markers: narrow(stats.markers.unwrap_or(0)),
            timestamps_len,
            values_len,
            checksums,
        }
    }

    pub fn stats(&self) -> BlockStats {
        let is_complete = matches!(self.checksums, Checksums::Columns { .. });
        BlockStats {
            start: self.start,
            end: self.end,
            count: self.count(),
            min: self.min,
            max: self.max,
            markers: is_complete.then_some(self.markers.into()),
            sum: is_complete.then_some(self.sum),
            last: is_complete.then_some(self.last),
        }
    }

    pub const fn start(&self) -> i64 {
        self.start
    }

    pub const fn end(&self) -> i64 {
        self.end
    }

    pub fn count(&self) -> u32 {
        self.count.into()
    }

    /// Byte positions in the file.
    pub fn bytes(&self) -> Range<u64> {
        // The offset was checked to leave room for the lengths.
        let len = u64::from(self.timestamps_len) + u64::from(self.values_len);
        self.offset..self.offset + len
    }
}

/// Appends the entry of one series to an index of version 1. Only copies of segments that have this version still
/// need it.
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
        let Checksums::Block(checksum) = block.checksums else {
            return None;
        };
        index.extend_from_slice(&block.start.to_le_bytes());
        index.extend_from_slice(&block.end.to_le_bytes());
        index.extend_from_slice(&block.count().to_le_bytes());
        index.extend_from_slice(&block.min.to_bits().to_le_bytes());
        index.extend_from_slice(&block.max.to_bits().to_le_bytes());
        index.extend_from_slice(&block.timestamps_len.to_le_bytes());
        index.extend_from_slice(&block.values_len.to_le_bytes());
        index.extend_from_slice(&checksum.to_le_bytes());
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

/// Checks whether a block with these statistics can follow another one of the same series.
pub fn check_order(previous: Option<&BlockEntry>, next: &BlockStats) -> Result<(), &'static str> {
    if next.count == 0 || next.count as usize > MAX_BLOCK_POINTS {
        return Err("a block has an invalid number of points");
    }
    if next.markers.is_some_and(|markers| markers > next.count) {
        return Err("a block has more markers than points");
    }
    if next.start > next.end || previous.is_some_and(|previous| previous.end >= next.start) {
        return Err("block times are out of order");
    }
    Ok(())
}

/// Decodes a whole index of version 1 whose blocks must fill the file from the header up to `blocks_end`.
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
            markers: None,
            sum: None,
            last: None,
        };
        let (timestamps_len, values_len) = (reader.u32()?, reader.u32()?);
        let checksums = Checksums::Block(reader.u32()?);
        check_column_lens(timestamps_len, values_len)?;
        check_order(blocks.last(), &stats)?;
        let block = BlockEntry::new(&stats, *offset, timestamps_len, values_len, checksums);
        // Cannot overflow: a 4 GiB index describes fewer than 2^27 blocks of at most 2^33 bytes.
        *offset = block.bytes().end;
        blocks.push(block);
    }
    Ok(blocks)
}

#[cfg(test)]
mod tests {
    use nova_compression::{MAX_COLUMN_POINTS, encode_timestamps, encode_values};

    use super::{MAX_BLOCK_POINTS, MAX_COLUMN_BYTES, check_column_lens};

    #[test]
    fn columns_of_any_points_fit_their_bound_and_longer_ones_do_not() {
        // Numbers without a pattern are what codecs pack worst.
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for count in [1, 2, 7, 100, MAX_BLOCK_POINTS, MAX_COLUMN_POINTS] {
            let mut timestamps: Vec<i64> = (0..count)
                .map(|_| i64::try_from(next() >> 2).unwrap())
                .collect();
            timestamps.sort_unstable();
            let values: Vec<f64> = (0..count).map(|_| f64::from_bits(next())).collect();
            let lens = [encode_timestamps(&timestamps), encode_values(&values)]
                .map(|column| u32::try_from(column.len()).unwrap());
            assert_eq!(check_column_lens(lens[0], lens[1]), Ok(()), "{count}");
        }
        let most = u32::try_from(MAX_COLUMN_BYTES).unwrap();
        assert_eq!(check_column_lens(most, most), Ok(()));
        assert!(check_column_lens(most + 1, 1).is_err());
        assert!(check_column_lens(1, most + 1).is_err());
        assert!(check_column_lens(u32::MAX, u32::MAX).is_err());
    }
}
