//! The fixed view of memory and disk that one query reads.

use std::{
    borrow::Cow,
    cell::RefCell,
    collections::{HashMap, btree_map},
    sync::{Arc, RwLockReadGuard},
};

use nova_index::{IndexError, Patterns};
use nova_metrics::Counter;
use nova_query::{
    ChunkInfo, Columns, Execution, Operation, Query, QueryError, Selection, Source, SourceError,
    Statistics, TimeRange,
};
use nova_storage::{OpenFiles, Segment as DiskSegment, SegmentBlock, StorageError};
use nova_types::{Selector, SeriesId, SeriesKey};

use crate::{
    memory::{Memory, Segment},
    retention::Cutoffs,
};

/// How many series to match with regular expressions before checking the query's limits.
const SERIES_PER_CHECK: usize = 64;

/// The series a query selects, and all segments as they were at one moment.
///
/// Segments on disk and sealed ones never change, so they are shared. The points that the query needs
/// from the active segment are copied. While the view exists, the memory of its segments is not
/// released, and their files are not deleted.
pub struct View {
    series: Vec<VisibleSeries>,
    /// Oldest first.
    disk: Arc<Vec<Arc<DiskSegment>>>,
    /// Oldest first, and later than those on disk.
    memory: Vec<Arc<Segment>>,
}

/// A series with the first timestamp that the query can see.
pub struct VisibleSeries {
    key: Arc<SeriesKey>,
    id: SeriesId,
    start: i64,
}

impl View {
    /// Captures what a query needs. Writes can't become visible while `read_memory` is locked, so
    /// anything that can take long happens without it.
    pub fn open<'a>(
        query: &Query,
        execution: &mut Execution,
        cutoffs: &Cutoffs,
        read_memory: impl Fn() -> RwLockReadGuard<'a, Memory>,
    ) -> Result<Self, QueryError> {
        execution.check()?;
        let (memory, ids) = match query.selection() {
            Selection::Matching(selector) => {
                let patterns = Patterns::compile(selector).map_err(index_error)?;
                let prepared = prepare(selector, &patterns, cutoffs, execution, &read_memory)?;
                // Only series that were created since then are missing.
                let start_of = |id, key: &SeriesKey| match prepared.get(&id) {
                    Some(start) => *start,
                    None => patterns.matches(key).then(|| cutoffs.of(key)),
                };
                let memory = read_memory();
                let ids = memory.index.select_without_patterns(selector);
                let found = ids.into_iter().filter_map(|id| {
                    let key = memory.index.shared_key(id)?;
                    let first_visible = start_of(id, &key)?;
                    Some((id, key, first_visible))
                });
                let found: Vec<_> = found.collect();
                (memory, found)
            }
            Selection::Series(keys) => {
                let starts: Vec<_> = keys.iter().map(|key| cutoffs.of(key)).collect();
                let memory = read_memory();
                let found = keys.iter().zip(starts).filter_map(|(key, first_visible)| {
                    let id = memory.index.id(key)?;
                    Some((id, memory.index.shared_key(id)?, first_visible))
                });
                let found: Vec<_> = found.collect();
                (memory, found)
            }
        };
        let max_series = execution.limits().max_series;
        if ids.len() > max_series {
            return Err(QueryError::SeriesLimit(max_series));
        }

        let last = match query.operation() {
            Operation::Last(count) => *count,
            Operation::Points | Operation::First(_) | Operation::Aggregate(_) => usize::MAX,
        };
        let (start, end) = (query.range().start(), query.range().end());
        let mut recent = Segment::default();
        let mut series = Vec::with_capacity(ids.len());
        for (id, key, first_visible) in ids {
            let start = start.max(first_visible);
            if start > end {
                continue;
            }
            let bytes = recent.copy_last(memory.active(), id, start, end, last);
            execution.hold_memory(bytes as u64)?;
            series.push(VisibleSeries { key, id, start });
        }
        let mut segments = memory.sealed();
        segments.push(Arc::new(recent));
        Ok(Self {
            series,
            disk: memory.disk(),
            memory: segments,
        })
    }

    /// Returns a reader that counts the blocks it reads from disk.
    pub fn reader<'a>(&'a self, blocks_read: &'a Counter) -> Reader<'a> {
        Reader {
            view: self,
            blocks_read,
            files: RefCell::default(),
        }
    }
}

/// Reads from a view.
pub struct Reader<'a> {
    view: &'a View,
    blocks_read: &'a Counter,
    files: RefCell<OpenFiles<'a>>,
}

/// Does what can take long for every series that satisfies a selector's simple conditions: matches its
/// regular expressions, and finds the first visible timestamp of those that match. The rules for that may
/// have regular expressions too. Returns nothing if neither takes long.
fn prepare<'a>(
    selector: &Selector,
    patterns: &Patterns,
    cutoffs: &Cutoffs,
    execution: &Execution,
    read_memory: impl Fn() -> RwLockReadGuard<'a, Memory>,
) -> Result<HashMap<SeriesId, Option<i64>>, QueryError> {
    if patterns.is_empty() && !cutoffs.is_costly_for(&selector.metric) {
        return Ok(HashMap::new());
    }
    let memory = read_memory();
    let ids = memory.index.select_without_patterns(selector);
    let max_series = execution.limits().max_series;
    if patterns.is_empty() && ids.len() > max_series {
        return Err(QueryError::SeriesLimit(max_series));
    }
    let candidates: Vec<_> = ids
        .into_iter()
        .filter_map(|id| Some((id, memory.index.shared_key(id)?)))
        .collect();
    drop(memory);

    let start_of = |key: &SeriesKey| patterns.matches(key).then(|| cutoffs.of(key));
    let mut prepared = HashMap::with_capacity(candidates.len());
    for some in candidates.chunks(SERIES_PER_CHECK) {
        execution.check()?;
        prepared.extend(some.iter().map(|(id, key)| (*id, start_of(key))));
    }
    Ok(prepared)
}

/// Part of a series that can be read on its own.
pub enum Chunk<'a> {
    Disk(SegmentBlock<'a>),
    InOrder(&'a [i64], &'a [f64]),
    Late(btree_map::Range<'a, i64, f64>),
}

impl<'a> Source for Reader<'a> {
    type Series = &'a VisibleSeries;
    type Chunk = Chunk<'a>;

    /// Lists the series that the view was opened for, whatever the selection.
    fn find_series(
        &self,
        _selection: &Selection,
        limit: usize,
    ) -> Result<Vec<(SeriesKey, Self::Series)>, SourceError> {
        let series = self.view.series.iter().take(limit);
        Ok(series
            .map(|series| (SeriesKey::clone(&series.key), series))
            .collect())
    }

    fn visible_range(&self, series: &Self::Series, range: TimeRange) -> TimeRange {
        let start = series.start.max(range.start());
        // Series that expired before the end of the range are not part of the view.
        TimeRange::new(start, range.end()).unwrap_or(range)
    }

    fn chunks(
        &self,
        VisibleSeries { key, id, .. }: &Self::Series,
        range: TimeRange,
    ) -> Result<Vec<ChunkInfo<Chunk<'a>>>, SourceError> {
        let (start, end) = (range.start(), range.end());
        let mut chunks = Vec::new();
        for series in self.view.disk.iter().filter_map(|segment| segment.get(key)) {
            chunks.extend(series.blocks(start, end).map(|block| {
                let stats = block.stats();
                ChunkInfo {
                    chunk: Chunk::Disk(block),
                    first_timestamp: stats.start,
                    last_timestamp: stats.end,
                    count: u64::from(stats.count),
                    statistics: Some(Statistics {
                        min: stats.min,
                        max: stats.max,
                        sum: None,
                        first_value: None,
                        last_value: None,
                    }),
                }
            }));
        }
        for segment in &self.view.memory {
            let (timestamps, values) = segment.in_order(*id, start, end);
            if let (Some(&first), Some(&last)) = (timestamps.first(), timestamps.last()) {
                let chunk = Chunk::InOrder(timestamps, values);
                chunks.push(describe(chunk, first, last, timestamps.len()));
            }
            // Late points are at other timestamps than those in order, so neither replaces any of
            // the other.
            let late = segment.late(*id, start, end);
            if let (Some((&first, _)), Some((&last, _))) =
                (late.clone().next(), late.clone().next_back())
            {
                let count = late.clone().count();
                chunks.push(describe(Chunk::Late(late), first, last, count));
            }
        }
        Ok(chunks)
    }

    fn read(&self, chunk: &Chunk<'a>) -> Result<Columns<'_>, SourceError> {
        let (timestamps, values) = match chunk {
            Chunk::Disk(block) => {
                self.blocks_read.increment();
                let (timestamps, values) = block
                    .read_columns(&mut self.files.borrow_mut())
                    .map_err(storage_error)?;
                (Cow::Owned(timestamps), Cow::Owned(values))
            }
            Chunk::InOrder(timestamps, values) => {
                (Cow::Borrowed(*timestamps), Cow::Borrowed(*values))
            }
            Chunk::Late(points) => {
                let (timestamps, values): (Vec<i64>, Vec<f64>) = points.clone().unzip();
                (Cow::Owned(timestamps), Cow::Owned(values))
            }
        };
        Ok(Columns { timestamps, values })
    }
}

const fn describe(chunk: Chunk, first: i64, last: i64, count: usize) -> ChunkInfo<Chunk> {
    ChunkInfo {
        chunk,
        first_timestamp: first,
        last_timestamp: last,
        count: count as u64,
        statistics: None,
    }
}

pub fn index_error(error: IndexError) -> SourceError {
    SourceError::new(error.code(), error)
}

fn storage_error(error: StorageError) -> SourceError {
    SourceError::new(error.code(), error)
}

#[cfg(test)]
mod tests;
