//! Combining the chunks of one series into a single sequence without duplicate timestamps.

use std::{
    cmp::{Ordering, Reverse},
    collections::{BinaryHeap, binary_heap::PeekMut},
    ops::Range,
};

use nova_types::{Point, SeriesKey, is_stale_marker};

use crate::{
    ChunkInfo, Columns, Contents, Query, QueryError, Runs, Source, Statistics, TimeRange,
    budget::Budget,
    plan::{PlannedChunk, plan},
    runs,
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

/// The next part of a series, from [`Merge::next_run`].
pub enum Run<'a> {
    /// Points that follow each other, without any from other chunks between them. Never empty.
    Points(&'a [i64], &'a [f64]),
    /// Like [`Piece::Statistics`].
    Statistics {
        first_timestamp: i64,
        count: u64,
        statistics: Statistics,
    },
    /// The points of a chunk that overlaps no other, as runs, without those outside the range. Only after
    /// [`Merge::read_runs`].
    Runs(Runs),
}

/// The next part of a series.
pub enum Piece {
    Point(Point),
    /// A whole chunk for which the plan allows using statistics.
    Statistics {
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
    /// The chunk that the last run is from. It isn't active, and can be used up.
    lent: Option<Cursor<'a>>,
    list_bytes: u64,
    /// Whether chunks that overlap no other may be read as runs.
    runs: bool,
    /// Memory held for the runs of the last run.
    runs_bytes: u64,
}

/// What [`Merge::reach_chunks`] found.
enum Reached<C> {
    /// Every chunk that the next point can be in has been read.
    Points,
    /// A chunk that isn't read, because its statistics are enough.
    Statistics(ChunkInfo<C>, Statistics),
    /// The points in range of a chunk that overlaps no other, as runs.
    Runs(Runs),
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
            lent: None,
            list_bytes,
            runs: false,
            runs_bytes: 0,
        })
    }

    /// Lets [`Merge::next_run`] return chunks that overlap no other and have nothing hidden as runs, if the source
    /// reads them so. Only for visiting the oldest points first.
    #[must_use]
    pub const fn read_runs(mut self) -> Self {
        self.runs = true;
        self
    }

    /// Reads chunks until the next point is in one of them, or the next thing is the statistics of a chunk.
    fn reach_chunks(&mut self, budget: &mut Budget) -> Result<Reached<S::Chunk>, QueryError> {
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
                return Ok(Reached::Statistics(chunk.info, statistics));
            }
            let is_alone = self.active.is_empty()
                && self
                    .pending
                    .last()
                    .is_none_or(|next| next.info.first_timestamp > chunk.info.last_timestamp);
            if self.runs && is_alone && self.source.hidden(&chunk.info.chunk).is_empty() {
                if let Some(runs) = self.read_alone(&chunk, budget)? {
                    return Ok(Reached::Runs(runs));
                }
            } else {
                self.read(&chunk, budget)?;
            }
        }
        Ok(Reached::Points)
    }

    /// Returns the next points or chunk statistics, or `None` at the end of the series.
    ///
    /// Only for visiting the oldest points first. Looking at many points at once is much faster than one after the
    /// other, and chunks rarely overlap.
    pub fn next_run(&mut self, budget: &mut Budget) -> Result<Option<Run<'_>>, QueryError> {
        debug_assert!(self.direction == Direction::OldestFirst);
        if let Some(lent) = self.lent.take() {
            if lent.remaining.is_empty() {
                give_back(self.source, lent, budget);
            } else {
                self.active.push(lent);
            }
        }
        budget.release_memory(std::mem::take(&mut self.runs_bytes));
        match self.reach_chunks(budget)? {
            Reached::Points => {}
            Reached::Statistics(info, statistics) => {
                return Ok(Some(Run::Statistics {
                    first_timestamp: info.first_timestamp,
                    count: info.count,
                    statistics,
                }));
            }
            Reached::Runs(runs) => return Ok(Some(Run::Runs(runs))),
        }
        let Some(mut newest) = self.active.pop() else {
            return Ok(None);
        };
        let key = newest.key;
        // Older chunks may hold a value for the same timestamp, which has to be skipped.
        while let Some(mut older) = self.active.peek_mut()
            && older.key == key
        {
            budget.tick()?;
            if !older.advance() {
                give_back(self.source, PeekMut::pop(older), budget);
            }
        }
        // Until here, no other chunk has a point. Both can only begin later than this one.
        let active = self.active.peek().map(|cursor| cursor.key);
        let pending = self.pending.last().map(|chunk| chunk.info.first_timestamp);
        let next = active.into_iter().chain(pending).min();
        let run = newest.take_before(next);
        budget.work(run.len() as u64)?;
        let Cursor { columns, .. } = &*self.lent.insert(newest);
        Ok(Some(Run::Points(
            &columns.timestamps[run.clone()],
            &columns.values[run],
        )))
    }

    /// Returns the next point or chunk statistics, or `None` at the end of the series.
    pub fn next(&mut self, budget: &mut Budget) -> Result<Option<Piece>, QueryError> {
        debug_assert!(!self.runs, "runs are only for `next_run`");
        match self.reach_chunks(budget)? {
            Reached::Points | Reached::Runs(_) => {}
            Reached::Statistics(info, statistics) => {
                return Ok(Some(Piece::Statistics {
                    last_timestamp: info.last_timestamp,
                    count: info.count,
                    statistics,
                }));
            }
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
                give_back(self.source, PeekMut::pop(cursor), budget);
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
                give_back(self.source, cursor, budget);
            }
            return;
        };
        self.range = range;
        while let Some(mut cursor) = self.active.peek_mut()
            && cursor.key < timestamp
        {
            if !cursor.skip_to(timestamp) {
                give_back(self.source, PeekMut::pop(cursor), budget);
            }
        }
    }

    /// Accounts for chunks that were never needed and memory that is still held.
    pub fn close(self, budget: &mut Budget) {
        budget.explain.chunks_pruned += self.pending.len() as u64;
        for cursor in self.active.into_iter().chain(self.lent) {
            give_back(self.source, cursor, budget);
        }
        budget.release_memory(self.list_bytes + self.runs_bytes);
    }

    fn read(
        &mut self,
        chunk: &PlannedChunk<S::Chunk>,
        budget: &mut Budget,
    ) -> Result<(), QueryError> {
        let source = self.source;
        let Some((columns, bytes)) = self.fetch(chunk, budget, |chunk| source.read(chunk))? else {
            return Ok(());
        };
        self.add_columns(chunk, columns, bytes, budget)
    }

    /// Reads a chunk that overlaps no other and has nothing hidden, and returns its points in range if the source
    /// reads them as runs.
    fn read_alone(
        &mut self,
        chunk: &PlannedChunk<S::Chunk>,
        budget: &mut Budget,
    ) -> Result<Option<Runs>, QueryError> {
        let source = self.source;
        let Some((contents, bytes)) = self.fetch(chunk, budget, |chunk| source.read_runs(chunk))?
        else {
            return Ok(None);
        };
        let runs = match contents {
            Contents::Columns(columns) => {
                return self
                    .add_columns(chunk, columns, bytes, budget)
                    .map(|()| None);
            }
            Contents::Runs(runs) => runs,
        };
        budget.release_memory(bytes);
        runs::verify(&chunk.info, &runs).map_err(|problem| QueryError::Corrupt {
            series: self.series.clone(),
            problem,
        })?;
        let Some(runs) = runs.within(self.range) else {
            return Ok(None);
        };
        budget.work(runs.len())?;
        let bytes = (runs.timestamps.len() * size_of::<nova_types::TimeRun>()
            + runs.values.len() * size_of::<nova_types::ValueRun>()) as u64;
        budget.hold_memory(bytes)?;
        self.runs_bytes = bytes;
        Ok(Some(runs))
    }

    /// Reads a chunk with `read`, and holds memory for its points, which it returns with the contents. Returns `None`
    /// for a chunk that is lost.
    fn fetch<T>(
        &self,
        chunk: &PlannedChunk<S::Chunk>,
        budget: &mut Budget,
        read: impl FnOnce(&S::Chunk) -> Result<T, crate::SourceError>,
    ) -> Result<Option<(T, u64)>, QueryError> {
        let info = &chunk.info;
        let bytes = info.count.saturating_mul(POINT_BYTES);
        budget.check()?;
        budget.scan_chunk(info.count)?;
        budget.hold_memory(bytes)?;
        match read(&info.chunk) {
            Ok(contents) => Ok(Some((contents, bytes))),
            Err(error) if error.is_lost() => {
                budget.release_memory(bytes);
                budget.explain.chunks_lost += 1;
                let start = info.first_timestamp.max(self.range.start());
                let end = info.last_timestamp.min(self.range.end());
                if let Ok(range) = TimeRange::new(start, end) {
                    budget.add_incomplete(self.series, range, Some(info.count))?;
                }
                Ok(None)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Checks the columns of a chunk, and visits them from now on.
    fn add_columns(
        &mut self,
        chunk: &PlannedChunk<S::Chunk>,
        columns: Columns<'a>,
        bytes: u64,
        budget: &mut Budget,
    ) -> Result<(), QueryError> {
        let info = &chunk.info;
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

/// Releases the memory of a cursor that is done, and gives its columns back to the source.
fn give_back<S: Source>(source: &S, cursor: Cursor<'_>, budget: &mut Budget) {
    budget.release_memory(cursor.bytes);
    source.recycle(cursor.columns);
}

/// Removes the points in some ranges, which are in order and don't overlap.
fn leave_out<'a>(columns: Columns<'a>, hidden: &[TimeRange]) -> Columns<'a> {
    if hidden.is_empty() {
        return columns;
    }
    let (mut timestamps, mut values) = (Vec::new(), Vec::new());
    let (mut later, mut later_values) = (&*columns.timestamps, &*columns.values);
    for range in hidden {
        let visible = count_before(later, range.start());
        timestamps.extend_from_slice(&later[..visible]);
        values.extend_from_slice(&later_values[..visible]);
        let after = range.end().checked_add(1);
        let after = after.map_or(later.len(), |after| count_before(later, after));
        (later, later_values) = (&later[after..], &later_values[after..]);
    }
    timestamps.extend_from_slice(later);
    values.extend_from_slice(later_values);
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
    if !nova_types::is_strictly_ascending(timestamps) {
        return Err("chunk timestamps are not strictly ascending");
    }
    Ok(())
}

/// Counts the timestamps before another one, which is fast if they are few or the slice is short.
pub fn count_before(timestamps: &[i64], timestamp: i64) -> usize {
    // Doubles the number of those to look at until one is too late.
    let mut end = 8;
    while timestamps.get(end).is_some_and(|last| *last < timestamp) {
        end *= 2;
    }
    let start = if end > 8 { end / 2 } else { 0 };
    let end = end.min(timestamps.len());
    start + timestamps[start..end].partition_point(|earlier| *earlier < timestamp)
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

    /// Moves past the points before a timestamp, or past all of them, and returns where they are. The current point
    /// is always among them.
    fn take_before(&mut self, timestamp: Option<i64>) -> Range<usize> {
        let remaining = &self.columns.timestamps[self.remaining.clone()];
        let count = timestamp.map_or(remaining.len(), |timestamp| {
            count_before(remaining, timestamp).max(1)
        });
        let taken = self.remaining.start..self.remaining.start + count;
        self.remaining.start = taken.end;
        if !self.remaining.is_empty() {
            self.key = self.direction.key(self.point().timestamp);
        }
        taken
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
