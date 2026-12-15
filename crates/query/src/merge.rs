//! Combining the chunks of one series into a single sequence without duplicate timestamps.

use std::{
    cmp::{Ordering, Reverse},
    collections::{BinaryHeap, binary_heap::PeekMut},
    ops::Range,
};

use nova_types::{Point, SeriesKey, is_stale_marker};

use crate::{
    ChunkInfo, Columns, Query, QueryError, Source, Statistics, TimeRange,
    budget::Budget,
    plan::{PlannedChunk, plan},
};

/// Bytes a point takes in columns and in results.
pub const POINT_BYTES: u64 = size_of::<Point>() as u64;

/// The order in which to visit a series.
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Direction {
    OldestFirst,
    NewestFirst,
}

impl Direction {
    /// Maps a timestamp to a number that grows in this direction.
    const fn key(self, timestamp: i64) -> i64 {
        match self {
            Self::OldestFirst => timestamp,
            // Reverses the order like a negation, but cannot overflow.
            Self::NewestFirst => !timestamp,
        }
    }

    const fn chunk_key<C>(self, info: &ChunkInfo<C>) -> i64 {
        self.key(match self {
            Self::OldestFirst => info.first_timestamp,
            Self::NewestFirst => info.last_timestamp,
        })
    }
}

/// The next part of a series.
pub enum Piece {
    Point(Point),
    /// A whole chunk for which the plan allows using statistics.
    Statistics {
        first_timestamp: i64,
        last_timestamp: i64,
        count: u64,
        statistics: Statistics,
    },
}

impl Piece {
    /// Returns whether this has no measurements, and only says that the series ended.
    pub fn is_end(&self) -> bool {
        match self {
            Self::Point(point) => is_stale_marker(point.value),
            Self::Statistics {
                count, statistics, ..
            } => statistics.ends == Some(*count),
        }
    }

    pub const fn first_timestamp(&self) -> i64 {
        match self {
            Self::Point(point) => point.timestamp,
            Self::Statistics {
                first_timestamp, ..
            } => *first_timestamp,
        }
    }
}

/// Visits the points of a series that are in range, with the newest value for each timestamp.
///
/// That includes those that only say that the series ended, which [`Piece::is_end`] finds. Nova's own functions leave them
/// out, but not everyone who reads does.
///
/// Chunks are read only once their time is reached, and dropped when they are used up, so only
/// chunks that overlap each other are in memory at the same time.
pub struct Merge<'a, S: Source> {
    source: &'a S,
    series: &'a SeriesKey,
    range: TimeRange,
    direction: Direction,
    /// Chunks that have not been reached yet, with the next one at the end.
    pending: Vec<PlannedChunk<S::Chunk>>,
    active: BinaryHeap<Cursor<'a>>,
    list_bytes: u64,
}

impl<'a, S: Source> Merge<'a, S> {
    /// Starts to visit what a query needs of a series, which can be the statistics of some chunks.
    pub fn open(
        query: &Query,
        source: &'a S,
        (key, series): &'a (SeriesKey, S::Series),
        direction: Direction,
        budget: &mut Budget,
    ) -> Result<Self, QueryError> {
        let range = query.range();
        Self::start(Some(query), source, (key, series), range, direction, budget)
    }

    /// Starts to visit every point of a series in a range, from the oldest to the newest.
    pub fn open_points(
        source: &'a S,
        series: (&'a SeriesKey, &S::Series),
        range: TimeRange,
        budget: &mut Budget,
    ) -> Result<Self, QueryError> {
        Self::start(None, source, series, range, Direction::OldestFirst, budget)
    }

    fn start(
        query: Option<&Query>,
        source: &'a S,
        (key, series): (&'a SeriesKey, &S::Series),
        range: TimeRange,
        direction: Direction,
        budget: &mut Budget,
    ) -> Result<Self, QueryError> {
        budget.check()?;
        let range = source.visible_range(series, range);
        for (missing, points) in source.missing(series, range) {
            let start = missing.start().max(range.start());
            if let Ok(missing) = TimeRange::new(start, missing.end().min(range.end())) {
                budget.add_incomplete(key, missing, points)?;
            }
        }
        let mut chunks = source.chunks(series, range)?;
        for info in &mut chunks {
            if !source.hidden(&info.chunk).is_empty() {
                // They include the points to leave out.
                info.statistics = None;
            }
        }
        let listed = chunks.len() as u64;
        let list_bytes = listed.saturating_mul(size_of::<PlannedChunk<S::Chunk>>() as u64);
        budget.hold_memory(list_bytes)?;

        let mut pending = plan(query, range, chunks).map_err(|problem| QueryError::Corrupt {
            series: key.clone(),
            problem,
        })?;
        budget.explain.chunks_pruned += listed - pending.len() as u64;
        pending.sort_unstable_by_key(|chunk| Reverse(direction.chunk_key(&chunk.info)));
        Ok(Self {
            source,
            series: key,
            range,
            direction,
            pending,
            active: BinaryHeap::new(),
            list_bytes,
        })
    }

    /// Returns the next point or chunk statistics, or `None` at the end of the series.
    pub fn next(&mut self, budget: &mut Budget) -> Result<Option<Piece>, QueryError> {
        while let Some(chunk) = self.pending.pop_if(|chunk| {
            let key = self.direction.chunk_key(&chunk.info);
            self.active.peek().is_none_or(|cursor| key <= cursor.key)
        }) {
            if chunk.info.last_timestamp < self.range.start() {
                // It was in range until some points were skipped.
                budget.explain.chunks_pruned += 1;
                continue;
            }
            // Such a chunk overlaps no other, so nothing is active that should come first.
            if chunk.use_statistics
                && let Some(statistics) = chunk.info.statistics
            {
                budget.explain.chunks_from_statistics += 1;
                return Ok(Some(Piece::Statistics {
                    first_timestamp: chunk.info.first_timestamp,
                    last_timestamp: chunk.info.last_timestamp,
                    count: chunk.info.count,
                    statistics,
                }));
            }
            self.read(&chunk, budget)?;
        }

        let Some(newest) = self.active.peek() else {
            return Ok(None);
        };
        let (key, point) = (newest.key, newest.point());
        // Older chunks may hold a value for the same timestamp, which has to be skipped.
        while let Some(mut cursor) = self.active.peek_mut()
            && cursor.key == key
        {
            budget.tick()?;
            if !cursor.advance() {
                budget.release_memory(PeekMut::pop(cursor).bytes);
            }
        }
        Ok(Some(Piece::Point(point)))
    }

    /// Leaves out the points before a timestamp, and doesn't read chunks that only have such points.
    ///
    /// Only for visiting the oldest points first.
    pub fn skip_to(&mut self, timestamp: i64, budget: &mut Budget) {
        debug_assert!(self.direction == Direction::OldestFirst);
        if timestamp <= self.range.start() {
            return;
        }
        let Ok(range) = TimeRange::new(timestamp, self.range.end()) else {
            budget.explain.chunks_pruned += self.pending.len() as u64;
            self.pending.clear();
            for cursor in self.active.drain() {
                budget.release_memory(cursor.bytes);
            }
            return;
        };
        self.range = range;
        while let Some(mut cursor) = self.active.peek_mut()
            && cursor.key < timestamp
        {
            if !cursor.skip_to(timestamp) {
                budget.release_memory(PeekMut::pop(cursor).bytes);
            }
        }
    }

    /// Accounts for chunks that were never needed and memory that is still held.
    pub fn close(self, budget: &mut Budget) {
        budget.explain.chunks_pruned += self.pending.len() as u64;
        for cursor in &self.active {
            budget.release_memory(cursor.bytes);
        }
        budget.release_memory(self.list_bytes);
    }

    fn read(
        &mut self,
        chunk: &PlannedChunk<S::Chunk>,
        budget: &mut Budget,
    ) -> Result<(), QueryError> {
        let info = &chunk.info;
        let bytes = info.count.saturating_mul(POINT_BYTES);
        budget.check()?;
        budget.scan_chunk(info.count)?;
        budget.hold_memory(bytes)?;
        let columns = match self.source.read(&info.chunk) {
            Ok(columns) => columns,
            Err(error) if error.is_lost() => {
                budget.release_memory(bytes);
                budget.explain.chunks_lost += 1;
                let start = info.first_timestamp.max(self.range.start());
                let end = info.last_timestamp.min(self.range.end());
                if let Ok(range) = TimeRange::new(start, end) {
                    budget.add_incomplete(self.series, range, Some(info.count))?;
                }
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        verify(info, &columns).map_err(|problem| QueryError::Corrupt {
            series: self.series.clone(),
            problem,
        })?;
        let columns = leave_out(columns, self.source.hidden(&info.chunk));

        match Cursor::new(columns, self.range, self.direction, chunk.precedence, bytes) {
            Some(cursor) => self.active.push(cursor),
            None => budget.release_memory(bytes),
        }
        Ok(())
    }
}

/// Removes the points in some ranges, which are in order and don't overlap.
fn leave_out<'a>(columns: Columns<'a>, hidden: &[TimeRange]) -> Columns<'a> {
    if hidden.is_empty() {
        return columns;
    }
    let is_visible = |timestamp: i64| {
        let range = hidden.partition_point(|range| range.end() < timestamp);
        hidden
            .get(range)
            .is_none_or(|range| !range.contains(timestamp))
    };
    let points = columns.timestamps.iter().zip(columns.values.iter());
    let visible = points.filter(|(timestamp, _)| is_visible(**timestamp));
    let (timestamps, values): (Vec<i64>, Vec<f64>) = visible.unzip();
    Columns {
        timestamps: timestamps.into(),
        values: values.into(),
    }
}

/// Checks that a chunk's contents are ordered and match its description.
fn verify<C>(info: &ChunkInfo<C>, columns: &Columns) -> Result<(), &'static str> {
    let timestamps = &columns.timestamps;
    if timestamps.len() != columns.values.len() {
        return Err("chunk has a different number of timestamps and values");
    }
    if timestamps.len() as u64 != info.count {
        return Err("chunk has a different number of points than its description");
    }
    if timestamps.first() != Some(&info.first_timestamp)
        || timestamps.last() != Some(&info.last_timestamp)
    {
        return Err("chunk covers a different time span than its description");
    }
    if !timestamps.is_sorted_by(|a, b| a < b) {
        return Err("chunk timestamps are not strictly ascending");
    }
    Ok(())
}

/// A position in a chunk that has been read.
struct Cursor<'a> {
    columns: Columns<'a>,
    /// Indexes of the points that are in range and not yet visited. Never empty.
    remaining: Range<usize>,
    direction: Direction,
    /// [`Direction::key`] of the current timestamp.
    key: i64,
    precedence: usize,
    bytes: u64,
}

impl<'a> Cursor<'a> {
    /// Starts at the first point in range, or returns `None` if there is none.
    fn new(
        columns: Columns<'a>,
        range: TimeRange,
        direction: Direction,
        precedence: usize,
        bytes: u64,
    ) -> Option<Self> {
        let timestamps = &columns.timestamps;
        let start = timestamps.partition_point(|&timestamp| timestamp < range.start());
        let end = timestamps.partition_point(|&timestamp| timestamp <= range.end());
        if start == end {
            return None;
        }
        let mut cursor = Self {
            columns,
            remaining: start..end,
            direction,
            key: 0,
            precedence,
            bytes,
        };
        cursor.key = direction.key(cursor.point().timestamp);
        Some(cursor)
    }

    fn point(&self) -> Point {
        let index = match self.direction {
            Direction::OldestFirst => self.remaining.start,
            Direction::NewestFirst => self.remaining.end - 1,
        };
        Point::new(self.columns.timestamps[index], self.columns.values[index])
    }

    /// Moves to the next point, or returns `false` if there is none.
    fn advance(&mut self) -> bool {
        match self.direction {
            Direction::OldestFirst => self.remaining.start += 1,
            Direction::NewestFirst => self.remaining.end -= 1,
        }
        if self.remaining.is_empty() {
            return false;
        }
        self.key = self.direction.key(self.point().timestamp);
        true
    }

    /// Moves to the first point from a timestamp on, or returns `false` if there is none.
    fn skip_to(&mut self, timestamp: i64) -> bool {
        let remaining = &self.columns.timestamps[self.remaining.clone()];
        self.remaining.start += remaining.partition_point(|&earlier| earlier < timestamp);
        if self.remaining.is_empty() {
            return false;
        }
        self.key = self.direction.key(self.point().timestamp);
        true
    }
}

/// The greatest cursor, which a [`BinaryHeap`] returns first, is the next one to visit. For equal
/// timestamps that is the one from the newest chunk.
impl Ord for Cursor<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .key
            .cmp(&self.key)
            .then(self.precedence.cmp(&other.precedence))
    }
}

impl PartialOrd for Cursor<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Cursor<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Cursor<'_> {}
