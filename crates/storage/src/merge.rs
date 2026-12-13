//! Combining several segments into one.

use std::{fs::File, sync::Arc};

use nova_types::Point;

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
    is_complete: bool,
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
}

impl Cursor {
    fn timestamp(&self) -> i64 {
        self.points[self.position].timestamp
    }

    /// Reads the next block once this one is used up. Returns false at the end of the series.
    fn refill(&mut self, inputs: &[Input]) -> Result<bool, StorageError> {
        if self.position < self.points.len() {
            return Ok(true);
        }
        let Input { segment, file, .. } = &inputs[self.input];
        let Some(points) = segment.read_block(file, self.series, self.next_block)? else {
            return Ok(false);
        };
        self.points = points;
        self.position = 0;
        self.next_block += 1;
        Ok(true)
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
            is_complete: false,
        })
    }

    /// Merges some more points: about one block, or the rest of a series if that is less. Returns
    /// whether there are more.
    ///
    /// # Errors
    ///
    /// Returns an error if an input cannot be read or is damaged, or if writing fails. The merge can
    /// then only be dropped.
    pub fn step(&mut self) -> Result<bool, StorageError> {
        if self.cursors.is_empty() && !self.start_series()? {
            self.is_complete = true;
            return Ok(false);
        }
        let mut merged = 0;
        while merged < MAX_BLOCK_POINTS {
            merged += self.take_earliest()?;
            // Those that are used up read their next block, or leave if there is none.
            let mut position = 0;
            while let Some(cursor) = self.cursors.get_mut(position) {
                if cursor.refill(&self.inputs)? {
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

    /// Makes the new segment durable under its final name and opens it.
    ///
    /// It is not live until it replaces its inputs with [`crate::SegmentStore::replace`].
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::InvalidInput`] if the merge is not complete, or another error if the
    /// segment cannot be written.
    pub fn finish(self) -> Result<Segment, StorageError> {
        if !self.is_complete {
            return Err(StorageError::InvalidInput("the merge is not complete"));
        }
        self.writer.finish()
    }

    /// Moves on to the next series that any input has. Returns false if there is none.
    fn start_series(&mut self) -> Result<bool, StorageError> {
        let next_key = |input: &Input| input.segment.key_at(input.next_series).cloned();
        let Some(key) = self.inputs.iter().filter_map(next_key).min() else {
            return Ok(false);
        };
        self.writer.start_series(&key)?;
        for (position, input) in self.inputs.iter_mut().enumerate() {
            if input.segment.key_at(input.next_series) == Some(&key) {
                self.cursors.push(Cursor {
                    input: position,
                    series: input.next_series,
                    next_block: 0,
                    points: Vec::new(),
                    position: 0,
                });
                input.next_series += 1;
            }
        }
        for cursor in &mut self.cursors {
            // A series always has at least one block, and a block at least one point.
            cursor.refill(&self.inputs)?;
        }
        Ok(true)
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
