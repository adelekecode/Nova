//! Combining several segments into one, or leaving points out of one.

use std::{
    fs::File,
    ops::{AddAssign, RangeInclusive},
    sync::Arc,
    vec,
};

use nova_types::{Point, SeriesKey};

use crate::{MAX_BLOCK_POINTS, Segment, SegmentWriter, StorageError, segment::open_file};

/// Writes the points of several segments to a new one, a little at a time.
///
/// Create one with [`crate::SegmentStore::start_merge`], and call [`SegmentMerge::step`] until it
/// returns false. Dropping it discards the new segment. One block of each input, the block being
/// written, and the new index are held in memory.
#[derive(Debug)]
pub struct SegmentMerge {
    /// Oldest first.
    inputs: Vec<Input>,
    /// Where each input with points left for the current series is, oldest input first.
    cursors: Vec<Cursor>,
    writer: SegmentWriter,
    /// Whether the writer has any series.
    has_series: bool,
    left_out: LeftOut,
    is_complete: bool,
}

/// Which points of a series a merge keeps.
#[derive(Clone, Debug, Default)]
pub struct Keep {
    /// The first timestamp to keep. Earlier points are left out because they expired.
    pub from: i64,
    /// For each input, the ranges of deleted timestamps. They are in order and don't overlap. Inputs at the end
    /// that nothing was deleted from can be missing.
    ///
    /// Deleted points are left out before the inputs are combined, so they never replace a point of an earlier
    /// input.
    pub deleted: Vec<Vec<RangeInclusive<i64>>>,
}

impl From<i64> for Keep {
    fn from(from: i64) -> Self {
        Self {
            from,
            deleted: Vec::new(),
        }
    }
}

/// How many points a merge left out.
#[derive(Clone, Copy, Debug, Default)]
struct LeftOut {
    expired: u64,
    deleted: u64,
}

impl AddAssign for LeftOut {
    fn add_assign(&mut self, other: Self) {
        self.expired += other.expired;
        self.deleted += other.deleted;
    }
}

#[derive(Debug)]
struct Input {
    segment: Arc<Segment>,
    /// Kept open, because reading many small blocks would otherwise mostly open files.
    file: File,
    next_series: usize,
}

#[derive(Debug)]
struct Cursor {
    input: usize,
    series: usize,
    next_block: usize,
    /// The points of the block before `next_block`. At least one is left after `position`.
    points: Vec<Point>,
    position: usize,
    /// The first timestamp to keep.
    from: i64,
    /// In order, without overlaps.
    deleted: Vec<RangeInclusive<i64>>,
    /// The positions of blocks in which every point was deleted, and how many points each has, in order. They
    /// don't have to be read, so damage to them doesn't matter.
    deleted_blocks: std::iter::Peekable<vec::IntoIter<(usize, u64)>>,
}

impl Cursor {
    fn timestamp(&self) -> i64 {
        self.points[self.position].timestamp
    }

    /// Reads the next block with points to keep once this one is used up. Returns false at the end of the
    /// series.
    fn refill(&mut self, inputs: &[Input], left_out: &mut LeftOut) -> Result<bool, StorageError> {
        let Input { segment, file, .. } = &inputs[self.input];
        while self.position == self.points.len() {
            let is_next = |(block, _): &(usize, u64)| *block == self.next_block;
            if let Some((_, points)) = self.deleted_blocks.next_if(is_next) {
                left_out.deleted += points;
                self.next_block += 1;
                continue;
            }
            let Some(points) = segment.read_block(file, self.series, self.next_block)? else {
                return Ok(false);
            };
            self.points = points;
            self.position = 0;
            self.next_block += 1;
            *left_out += self.leave_out();
        }
        Ok(true)
    }

    /// Removes the expired and the deleted points of a block.
    fn leave_out(&mut self) -> LeftOut {
        let mut left_out = LeftOut::default();
        let is_first_kept = |point: &Point| point.timestamp >= self.from;
        if self.deleted.is_empty() && self.points.first().is_some_and(is_first_kept) {
            return left_out;
        }
        self.points.retain(|&Point { timestamp, .. }| {
            let range = self
                .deleted
                .partition_point(|range| *range.end() < timestamp);
            let is_expired = timestamp < self.from;
            let is_deleted = self
                .deleted
                .get(range)
                .is_some_and(|range| range.contains(&timestamp));
            left_out.expired += u64::from(is_expired);
            left_out.deleted += u64::from(is_deleted && !is_expired);
            !is_expired && !is_deleted
        });
        left_out
    }
}

impl SegmentMerge {
    pub(crate) fn new(
        inputs: &[Arc<Segment>],
        writer: SegmentWriter,
    ) -> Result<Self, StorageError> {
        let open = |segment: &Arc<Segment>| {
            Ok(Input {
                segment: Arc::clone(segment),
                file: open_file(segment.path())?,
                next_series: 0,
            })
        };
        Ok(Self {
            inputs: inputs
                .iter()
                .map(open)
                .collect::<Result<_, StorageError>>()?,
            cursors: Vec::new(),
            writer,
            has_series: false,
            left_out: LeftOut::default(),
            is_complete: false,
        })
    }

    /// Merges some more points: about one block, or the rest of a series if that is less. Returns
    /// whether there are more.
    ///
    /// `keep` returns which points of a series to keep, or just the first timestamp. The others are left out,
    /// and so are series without any points to keep. It is called once for each series, in ascending order.
    ///
    /// # Errors
    ///
    /// Returns an error if an input cannot be read or is damaged, or if writing fails. The merge can
    /// then only be dropped.
    pub fn step<K: Into<Keep>>(
        &mut self,
        keep: impl Fn(&SeriesKey) -> K,
    ) -> Result<bool, StorageError> {
        if self.cursors.is_empty() && !self.start_series(|key| keep(key).into())? {
            self.is_complete = true;
            return Ok(false);
        }
        let mut merged = 0;
        while merged < MAX_BLOCK_POINTS {
            merged += self.take_earliest()?;
            // Those that are used up read their next block, or leave if there is none.
            let mut position = 0;
            while let Some(cursor) = self.cursors.get_mut(position) {
                if cursor.refill(&self.inputs, &mut self.left_out)? {
                    position += 1;
                } else {
                    self.cursors.remove(position);
                }
            }
            if self.cursors.is_empty() {
                self.writer.end_series()?;
                break;
            }
        }
        Ok(true)
    }

    /// Returns how many points were left out so far because they are too old, counting those that an
    /// input replaced in another one as well.
    #[must_use]
    pub const fn expired(&self) -> u64 {
        self.left_out.expired
    }

    /// Returns how many points were left out so far because they were deleted. One that had expired as well is
    /// counted only once, either here or as expired.
    #[must_use]
    pub const fn deleted(&self) -> u64 {
        self.left_out.deleted
    }

    /// Returns how many series the new segment has so far, each once however many inputs have it.
    #[must_use]
    pub const fn series(&self) -> usize {
        self.writer.series()
    }

    /// Makes the new segment durable under its final name and opens it. Returns `None` if it would be
    /// empty, since every point was left out.
    ///
    /// It is not live until it replaces its inputs with [`crate::SegmentStore::replace`].
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::InvalidInput`] if the merge is not complete, or another error if the
    /// segment cannot be written.
    pub fn finish(self) -> Result<Option<Segment>, StorageError> {
        if !self.is_complete {
            return Err(StorageError::InvalidInput("the merge is not complete"));
        }
        if !self.has_series {
            return Ok(None);
        }
        self.writer.finish().map(Some)
    }

    /// Moves on to the next series with points to keep in any input. Returns false if there is none.
    fn start_series(&mut self, keep: impl Fn(&SeriesKey) -> Keep) -> Result<bool, StorageError> {
        let next_key = |input: &Input| input.segment.key_at(input.next_series).cloned();
        while let Some(key) = self.inputs.iter().filter_map(next_key).min() {
            let Keep { from, deleted } = keep(&key);
            let mut deleted = deleted.into_iter();
            for (position, input) in self.inputs.iter_mut().enumerate() {
                let deleted = deleted.next().unwrap_or_default();
                if input.segment.key_at(input.next_series) == Some(&key) {
                    let series = input.next_series;
                    input.next_series += 1;
                    // Blocks that are left out don't have to be read, so damage to them doesn't matter.
                    let (next_block, points) = input.segment.blocks_before(series, from);
                    self.left_out.expired += points;
                    self.cursors.push(Cursor {
                        input: position,
                        series,
                        next_block,
                        points: Vec::new(),
                        position: 0,
                        from,
                        deleted_blocks: deleted_blocks(&input.segment, &key, next_block, &deleted),
                        deleted,
                    });
                }
            }
            let mut position = 0;
            while let Some(cursor) = self.cursors.get_mut(position) {
                if cursor.refill(&self.inputs, &mut self.left_out)? {
                    position += 1;
                } else {
                    self.cursors.remove(position);
                }
            }
            if !self.cursors.is_empty() {
                self.writer.start_series(&key)?;
                self.has_series = true;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Writes the point at the earliest timestamp, and those after it that no other input has a say
    /// in. Returns how many were written.
    fn take_earliest(&mut self) -> Result<usize, StorageError> {
        let first = self.cursors.iter().map(Cursor::timestamp).min();
        let first = first.expect("a series being merged has points left");
        let mut tied = 0;
        let mut newest = 0;
        let mut next_other: Option<i64> = None;
        for (position, cursor) in self.cursors.iter().enumerate() {
            let timestamp = cursor.timestamp();
            if timestamp == first {
                tied += 1;
                newest = position;
            } else {
                next_other = Some(next_other.map_or(timestamp, |other| other.min(timestamp)));
            }
        }
        if tied > 1 {
            let cursor = &self.cursors[newest];
            let point = cursor.points[cursor.position].clone();
            self.writer.add_points([point])?;
            for cursor in &mut self.cursors {
                if cursor.timestamp() == first {
                    cursor.position += 1;
                }
            }
            return Ok(1);
        }
        let cursor = &mut self.cursors[newest];
        let left = &cursor.points[cursor.position..];
        let count = next_other.map_or(left.len(), |other| {
            left.partition_point(|point| point.timestamp < other)
        });
        self.writer.add_points(left[..count].iter().cloned())?;
        cursor.position += count;
        Ok(count)
    }
}

/// Lists the blocks of a series from a position on in which every point was deleted, with their points.
fn deleted_blocks(
    segment: &Segment,
    key: &SeriesKey,
    first: usize,
    deleted: &[RangeInclusive<i64>],
) -> std::iter::Peekable<vec::IntoIter<(usize, u64)>> {
    let mut found = Vec::new();
    if !deleted.is_empty()
        && let Some(series) = segment.get(key)
    {
        let blocks = series.blocks(i64::MIN, i64::MAX).enumerate().skip(first);
        for (position, block) in blocks {
            let stats = block.stats();
            let range = deleted.partition_point(|range| *range.end() < stats.end);
            if deleted
                .get(range)
                .is_some_and(|range| *range.start() <= stats.start)
            {
                found.push((position, u64::from(stats.count)));
            }
        }
    }
    found.into_iter().peekable()
}
