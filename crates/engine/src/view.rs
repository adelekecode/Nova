//! The fixed view of memory and disk that one query reads.

use std::{
    borrow::Cow,
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet, btree_map},
    path::PathBuf,
    sync::{Arc, RwLockReadGuard},
};

use nova_index::{IndexError, Patterns, SeriesIndex};
use nova_metrics::Counter;
use nova_query::{
    ChunkInfo, Columns, Contents, Execution, Incomplete, Operation, Query, QueryError, Runs,
    Selection, Source, SourceError, Statistics, TimeRange,
};
use nova_storage::{
    BlockPoints, MAX_BLOCK_POINTS, MAX_OPEN_FILES, OpenFiles, Segment as DiskSegment, SegmentBlock,
    StorageError,
};
use nova_types::{LabelSet, MetricName, Selector, SeriesId, SeriesKey};

use crate::{
    deletions::{Deletion, Deletions, Hidden},
    gaps::{self, GapBook},
    is_hidden,
    memory::{Lost, Memory, RollupPlace, Segment},
    retention::Cutoffs,
};

/// How many series to match with regular expressions before checking the query's limits.
const SERIES_PER_CHECK: usize = 64;

/// How many keys of series to take at a time while holding the lock, to match them without it.
const KEYS_PER_PART: usize = 4096;

/// The series a query selects, and all segments as they were at one moment.
///
/// Segments on disk and sealed ones never change, so they are shared. The points that the query needs
/// from the active segment are copied. While the view exists, the memory of its segments is not
/// released, and their files are not deleted.
pub struct View {
    series: Vec<VisibleSeries>,
    /// Oldest first.
    disk: Arc<Vec<Arc<DiskSegment>>>,
    /// Points of whole segments that can't be read, or that this database never got.
    lost: Lost,
    /// Points like those of series that aren't in the index, but that a query asks for.
    lost_series: Vec<Incomplete>,
    /// Oldest first, and later than those on disk.
    memory: Vec<Arc<Segment>>,
    /// How far each rollup is with the segments on disk.
    rollups: Arc<Vec<RollupPlace>>,
    /// How many rounds of each rollup had recorded how far it is, see [`Memory::recorded_rounds`].
    recorded_rounds: Arc<BTreeMap<u64, u64>>,
    /// What was deleted by then.
    deletions: Arc<Deletions>,
}

/// A series with the first timestamp that the query can see.
pub struct VisibleSeries {
    key: Arc<SeriesKey>,
    id: SeriesId,
    start: i64,
    /// The last timestamp that the query can see.
    end: i64,
    /// What was deleted from it.
    deletions: Vec<Arc<Deletion>>,
}

impl VisibleSeries {
    pub fn key(&self) -> &SeriesKey {
        &self.key
    }

    pub const fn id(&self) -> SeriesId {
        self.id
    }
}

/// Which points of a series a query can see.
#[derive(Clone)]
pub struct Visible {
    /// The first timestamp that has not expired.
    pub start: i64,
    /// The last timestamp that can be seen. Values of rollups are hidden until their period is complete.
    pub end: i64,
    /// What was deleted from it.
    pub deletions: Vec<Arc<Deletion>>,
}

impl Visible {
    pub fn new(key: &SeriesKey, cutoffs: &Cutoffs, deletions: &Deletions) -> Self {
        Self {
            start: cutoffs.of(key),
            end: cutoffs.last_visible(key),
            deletions: deletions.of(key),
        }
    }
}

/// A series that is to be read, before its points are kept for that.
pub struct Found {
    pub id: SeriesId,
    pub key: Arc<SeriesKey>,
    pub visible: Visible,
    /// Which of its points are needed.
    pub range: TimeRange,
}

impl View {
    /// Captures what a query needs. Writes can't become visible while `read_memory` is locked, so
    /// anything that can take long happens without it.
    ///
    /// Comparing many series with the selectors of deletions can take long. So this uses `earlier` ones, from
    /// shortly before, and adds those that are newer. If one was removed since, none of the segments has its
    /// points anymore.
    ///
    /// Each list it makes counts toward the memory of the query before it is made: what the index finds, the series
    /// that are kept, and the entries of the view, which count until the query ends.
    pub fn open<'a>(
        query: &Query,
        execution: &mut Execution,
        cutoffs: &Cutoffs,
        earlier: &Deletions,
        read_memory: impl Fn() -> RwLockReadGuard<'a, Memory>,
    ) -> Result<Self, QueryError> {
        execution.check()?;
        let visible = |key: &SeriesKey| Visible::new(key, cutoffs, earlier);
        let (memory, ids, listed) = match query.selection() {
            Selection::Matching(selector) => {
                let patterns = Patterns::compile(selector).map_err(index_error)?;
                let is_costly = cutoffs.is_costly_for(&selector.metric)
                    || earlier.has_selectors(&selector.metric);
                let prepared = if patterns.is_empty() && !is_costly {
                    // Nothing was looked at, so every series is new.
                    Prepared::default()
                } else {
                    prepare(selector, &patterns, visible, execution, &read_memory)?
                };
                let mut matches = prepared.matches;
                let memory = read_memory();
                let (ids, ids_bytes) = select(&memory.index, selector, execution)?;
                // With regular expressions, the list grows with what matches, which may be few of many.
                let mut found = Vec::new();
                let mut listed = 0;
                if patterns.is_empty() {
                    listed = list_bytes::<(SeriesId, Arc<SeriesKey>, Visible)>(ids.len());
                    execution.hold_memory(listed)?;
                    found.reserve_exact(ids.len());
                }
                for id in ids {
                    let Some(key) = memory.index.shared_key(id) else {
                        continue;
                    };
                    let visible = match matches.remove(&id) {
                        Some(visible) => visible,
                        None if id < prepared.next_id => continue,
                        None if patterns.matches(&key) => visible(&key),
                        None => continue,
                    };
                    execution.hold_memory(deletions_bytes(&visible.deletions))?;
                    make_room(&mut found, &mut listed, execution)?;
                    found.push((id, key, visible));
                }
                execution.release_memory(ids_bytes + prepared.bytes);
                (memory, found, listed)
            }
            Selection::Series(keys) => {
                let visible_bytes = list_bytes::<Visible>(keys.len());
                execution.hold_memory(visible_bytes)?;
                let mut seen = Vec::with_capacity(keys.len());
                for key in keys {
                    let one = visible(key);
                    execution.hold_memory(deletions_bytes(&one.deletions))?;
                    seen.push(one);
                }
                let memory = read_memory();
                let listed = list_bytes::<(SeriesId, Arc<SeriesKey>, Visible)>(keys.len());
                execution.hold_memory(listed)?;
                let found = keys.iter().zip(seen).filter_map(|(key, visible)| {
                    let id = memory.index.id(key)?;
                    Some((id, memory.index.shared_key(id)?, visible))
                });
                let mut kept = Vec::with_capacity(keys.len());
                kept.extend(found);
                execution.release_memory(visible_bytes);
                (memory, kept, listed)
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
        let found = ids.into_iter().map(|(id, key, visible)| Found {
            id,
            key,
            visible,
            range: query.range(),
        });
        let view = Self::capture(&memory, found, last, earlier, execution)?;
        execution.release_memory(listed);
        Ok(view)
    }

    /// Keeps what the memory has of some series, of which each is there once. Those that have nothing in their range
    /// any more are left out. The entries of the view count toward the memory of the query before they are made, and
    /// until it ends.
    pub fn capture(
        memory: &Memory,
        found: impl ExactSizeIterator<Item = Found>,
        last: usize,
        earlier: &Deletions,
        execution: &mut Execution,
    ) -> Result<Self, QueryError> {
        let mut recent = Segment::default();
        execution.hold_memory(list_bytes::<VisibleSeries>(found.len()))?;
        let mut series = Vec::with_capacity(found.len());
        let deletions = memory.deletions();
        for Found {
            id,
            key,
            mut visible,
            range,
        } in found
        {
            let start = range.start().max(visible.start);
            let end = range.end().min(visible.end);
            if start > end {
                continue;
            }
            let had = deletions_bytes(&visible.deletions);
            deletions.add_since(earlier, &key, &mut visible.deletions);
            execution.hold_memory(deletions_bytes(&visible.deletions).saturating_sub(had))?;
            // Nothing is ever deleted from the active segment.
            let bytes = recent.copy_last(memory.active(), id, start, end, last);
            execution.hold_memory(bytes as u64)?;
            series.push(VisibleSeries {
                key,
                id,
                start,
                end,
                deletions: visible.deletions,
            });
        }
        recent.set_log(memory.active().log());
        let mut segments = memory.sealed();
        segments.push(Arc::new(recent));
        Ok(Self {
            series,
            disk: memory.disk(),
            lost: memory.lost().clone(),
            lost_series: Vec::new(),
            memory: segments,
            rollups: Arc::clone(memory.rollups()),
            recorded_rounds: Arc::clone(memory.recorded_rounds()),
            deletions,
        })
    }

    /// Notes for the answer where points can be missing of series that a query selects, but that aren't in the index. The
    /// segments that had them can't be read, so without this, it would be as if they had never existed.
    ///
    /// Nothing says what the series of some segments were. Whatever a selector finds may lack such series, which then
    /// go by the name of the metric alone.
    pub fn note_lost(&mut self, query: &Query, cutoffs: &Cutoffs) {
        let range = query.range();
        match query.selection() {
            Selection::Matching(selector) => {
                self.note_unknown_series(&selector.metric, range, Some(cutoffs));
            }
            Selection::Series(keys) => {
                let visible = |key| (cutoffs.of(key), cutoffs.last_visible(key));
                self.note_lost_series(keys.iter().map(|key| (key, range, visible(key))));
            }
        }
    }

    /// Does what [`View::note_lost`] does for a selector of a metric. Without cutoffs, points of any age count.
    pub fn note_unknown_series(
        &mut self,
        metric: &MetricName,
        range: TimeRange,
        cutoffs: Option<&Cutoffs>,
    ) {
        let key = SeriesKey::new(metric.clone(), LabelSet::default());
        let (mut start, mut end) = (range.start(), range.end());
        if let Some(cutoffs) = cutoffs {
            start = start.max(cutoffs.of_all(metric));
            if cutoffs.rollups().with_output(metric).is_some() {
                end = end.min(cutoffs.last_visible(&key));
            }
        }
        // A series without labels that was found says so itself.
        if start > end || self.series.iter().any(|series| *series.key == key) {
            return;
        }
        for ((start, end), points) in self.lost.of_unknown_series(start, end) {
            if let Ok(range) = TimeRange::new(start, end) {
                self.lost_series.push(Incomplete {
                    series: key.clone(),
                    range,
                    points,
                });
            }
        }
    }

    /// Does what [`View::note_lost`] does for some series, each with the times that are needed and that can be seen.
    pub fn note_lost_series<'k>(
        &mut self,
        wanted: impl Iterator<Item = (&'k SeriesKey, TimeRange, (i64, i64))>,
    ) {
        if self.lost.is_empty() {
            return;
        }
        let found: HashSet<&SeriesKey> = self.series.iter().map(|series| &*series.key).collect();
        for (key, range, (first, last)) in wanted {
            let (start, end) = (range.start().max(first), range.end().min(last));
            if start <= end && !found.contains(key) {
                self.lost_series
                    .extend(self.lost.of_series(key, start, end));
            }
        }
    }

    /// Returns how far a rollup is.
    pub fn place(&self, rollup: u64) -> RollupPlace {
        RollupPlace::find(&self.rollups, rollup)
    }

    /// Returns how many rounds of a rollup had recorded how far it is when this was captured.
    pub fn recorded_rounds(&self, rollup: u64) -> u64 {
        self.recorded_rounds.get(&rollup).copied().unwrap_or(0)
    }

    /// Returns the segments on disk after the first ones, and those in memory.
    pub fn segments_after(&self, done: usize) -> (&[Arc<DiskSegment>], &[Arc<Segment>]) {
        (self.disk.get(done..).unwrap_or_default(), &self.memory)
    }

    pub fn deletions(&self) -> &Deletions {
        &self.deletions
    }

    /// Returns what is known about points that no segment here has, although they may have existed.
    pub const fn lost(&self) -> &Lost {
        &self.lost
    }

    /// Returns what was noted since the last call.
    pub fn take_lost(&mut self) -> Vec<Incomplete> {
        std::mem::take(&mut self.lost_series)
    }

    /// Returns whether there may be series with points in a range that nobody knows.
    pub fn lacks_series(&self, range: TimeRange) -> bool {
        let unknown = self.lost.of_unknown_series(range.start(), range.end());
        !unknown.is_empty()
    }

    /// Returns the series, in the order in which they were found.
    pub fn series(&self) -> &[VisibleSeries] {
        &self.series
    }

    /// Returns how many bytes on disk the blocks take that have nothing but points of these series in their ranges, and
    /// adds the segments that have any of these points.
    pub fn measure_disk(&self, segments: &mut HashSet<PathBuf>) -> u64 {
        let mut bytes = 0;
        for segment in self.disk.iter() {
            for series in &self.series {
                let Some(stored) = segment.get(&series.key) else {
                    continue;
                };
                let blocks = stored.blocks(series.start, series.end);
                if blocks.len() == 0 {
                    continue;
                }
                let hidden = Hidden::on_disk(&series.deletions, segment);
                for block in blocks.filter(|block| !is_hidden(&hidden, block)) {
                    let stats = block.stats();
                    if series.start <= stats.start && stats.end <= series.end {
                        bytes += block.file_bytes();
                    }
                    if !segments.contains(segment.path()) {
                        segments.insert(segment.path().to_owned());
                    }
                }
            }
        }
        bytes
    }

    /// Returns a reader that counts the blocks it reads from disk.
    pub fn reader<'a>(&'a self, blocks_read: &'a Counter) -> Reader<'a> {
        Reader {
            view: self,
            blocks_read,
            files: RefCell::default(),
            spare: RefCell::default(),
            gaps: None,
            damaged: Vec::new(),
        }
    }
}

/// Most columns that a reader keeps for the next blocks it reads. Each holds at most one block, 64 KiB.
const MAX_SPARE_COLUMNS: usize = 4;

/// Most files of segments that one query has open at the same time: those of its reader, and one more while it looks for
/// periods of a rollup whose points came late, or reads a damaged block again.
pub const FILES_PER_QUERY: usize = MAX_OPEN_FILES + 1;

/// Reads from a view.
pub struct Reader<'a> {
    view: &'a View,
    blocks_read: &'a Counter,
    files: RefCell<OpenFiles<'a>>,
    /// Columns of blocks that a query no longer needs, whose memory the next blocks are read into.
    spare: RefCell<Vec<(Vec<i64>, Vec<f64>)>>,
    /// Without this, a damaged block fails the query.
    gaps: Option<gaps::Lost<'a>>,
    /// The number of each segment on disk of which a read found blocks damaged, in the order of the view's.
    damaged: Vec<Option<u64>>,
}

impl<'a> Reader<'a> {
    /// Goes on without blocks that can't be read, and notes them in a book.
    #[must_use]
    pub fn with_gaps(mut self, book: &'a GapBook, repeated: &'a Counter, noticed_ms: i64) -> Self {
        let lost = gaps::Lost::new(book, repeated, noticed_ms);
        let disk = self.view.disk.iter();
        self.damaged = disk.map(|segment| lost.damaged_number(segment)).collect();
        self.gaps = Some(lost);
        self
    }
}

/// What [`prepare`] found: the series that match, with what is visible of them, and the identifier that the next new
/// series got when it began. An identifier is never used for another series, so every lower one that isn't in the map
/// was looked at and doesn't match, and only higher ones are new since then.
struct Prepared {
    matches: HashMap<SeriesId, Visible>,
    next_id: SeriesId,
    /// What the map counts as the query's.
    bytes: u64,
    /// What its room counts, which [`Prepared::bytes`] includes.
    room_bytes: u64,
}

/// Nothing looked at, so that every series counts as new.
impl Default for Prepared {
    fn default() -> Self {
        Self {
            matches: HashMap::new(),
            next_id: SeriesId(0),
            bytes: 0,
            room_bytes: 0,
        }
    }
}

impl Prepared {
    /// Keeps a series that matches. The room for it counts before it is made.
    fn add(
        &mut self,
        id: SeriesId,
        visible: Visible,
        execution: &mut Execution,
    ) -> Result<(), QueryError> {
        if self.matches.len() == self.matches.capacity() {
            let room = (self.matches.capacity() * 2).max(16);
            let bytes = map_bytes::<SeriesId, Visible>(room);
            execution.hold_memory(bytes.saturating_sub(self.room_bytes))?;
            self.bytes += bytes.saturating_sub(self.room_bytes);
            self.room_bytes = self.room_bytes.max(bytes);
            self.matches.reserve(room - self.matches.len());
        }
        let deletions = deletions_bytes(&visible.deletions);
        execution.hold_memory(deletions)?;
        self.bytes += deletions;
        self.matches.insert(id, visible);
        Ok(())
    }
}

/// Does what can take long for every series that satisfies a selector's simple conditions: matches its
/// regular expressions, and finds what is visible of those that match. Rules and deletions may have regular
/// expressions too.
///
/// It holds the identifiers of those series, and the keys of a part of them at a time, and keeps only those that
/// match. Each part is taken while holding the lock, and matched without it.
fn prepare<'a>(
    selector: &Selector,
    patterns: &Patterns,
    visible: impl Fn(&SeriesKey) -> Visible,
    execution: &mut Execution,
    read_memory: impl Fn() -> RwLockReadGuard<'a, Memory>,
) -> Result<Prepared, QueryError> {
    // The first part is taken with the lock that finds the series.
    let mut locked = Some(read_memory());
    let index = &locked.as_ref().expect("just locked").index;
    let (ids, ids_bytes) = select(index, selector, execution)?;
    let next_id = index.next_id();
    let max_series = execution.limits().max_series;
    if patterns.is_empty() && ids.len() > max_series {
        return Err(QueryError::SeriesLimit(max_series));
    }
    let mut prepared = Prepared {
        next_id,
        ..Prepared::default()
    };
    let part_bytes = list_bytes::<(SeriesId, Option<Arc<SeriesKey>>)>(ids.len().min(KEYS_PER_PART));
    execution.hold_memory(part_bytes)?;
    let mut part = Vec::with_capacity(ids.len().min(KEYS_PER_PART));
    for some in ids.chunks(KEYS_PER_PART) {
        part.clear();
        let memory = locked.take().unwrap_or_else(&read_memory);
        part.extend(some.iter().map(|&id| (id, memory.index.shared_key(id))));
        drop(memory);
        for some in part.chunks(SERIES_PER_CHECK) {
            execution.check()?;
            for (id, key) in some {
                // One that was removed since doesn't match, and its identifier isn't used again.
                if let Some(key) = key.as_deref().filter(|key| patterns.matches(key)) {
                    prepared.add(*id, visible(key), execution)?;
                }
            }
        }
    }
    drop(locked);
    execution.release_memory(part_bytes + ids_bytes);
    Ok(prepared)
}

/// Makes room for one more entry in a list that grows with what is found, and counts the room before it is made.
/// `held` is what the list's room counts.
fn make_room<T>(
    list: &mut Vec<T>,
    held: &mut u64,
    execution: &mut Execution,
) -> Result<(), QueryError> {
    if list.len() < list.capacity() {
        return Ok(());
    }
    let room = (list.capacity() * 2).max(16);
    let bytes = list_bytes::<T>(room);
    execution.hold_memory(bytes.saturating_sub(*held))?;
    *held = (*held).max(bytes);
    list.reserve_exact(room - list.len());
    Ok(())
}

/// Finds the series that satisfy a selector, except its regular expressions. Its memory counts before the list is
/// made: as much as two of the longest lists that the index can make while it intersects them, and then the list that
/// it returns. Returns that list and its bytes.
fn select(
    index: &SeriesIndex,
    selector: &Selector,
    execution: &mut Execution,
) -> Result<(Vec<SeriesId>, u64), QueryError> {
    let most = list_bytes::<SeriesId>(index.most_selected(selector)).saturating_mul(2);
    execution.hold_memory(most)?;
    let ids = index.select_without_patterns(selector);
    let bytes = list_bytes::<SeriesId>(ids.capacity());
    execution.release_memory(most);
    execution.hold_memory(bytes)?;
    Ok((ids, bytes))
}

/// Bytes of a list of `count` entries.
const fn list_bytes<T>(count: usize) -> u64 {
    (count as u64).saturating_mul(size_of::<T>() as u64)
}

/// Bytes of a map with room for `count` entries: a table with a power of two of places, at least 8 for each 7
/// entries, and a byte for each place that says what it holds.
const fn map_bytes<K, V>(count: usize) -> u64 {
    let places = count.saturating_mul(8).div_ceil(7).next_power_of_two();
    (places as u64).saturating_mul(size_of::<(K, V)>() as u64 + 1)
}

/// Bytes of the list of deletions that a series has.
fn deletions_bytes(deletions: &Vec<Arc<Deletion>>) -> u64 {
    list_bytes::<Arc<Deletion>>(deletions.capacity())
}

/// Part of a series that can be read on its own.
pub enum Chunk<'a> {
    /// A block, and the deleted ranges in it.
    Disk(SegmentBlock<'a>, Vec<TimeRange>),
    InOrder(&'a [i64], &'a [f64]),
    Late(btree_map::Range<'a, i64, f64>),
}

impl<'a> Source for Reader<'a> {
    type Series = &'a VisibleSeries;
    type Chunk = Chunk<'a>;

    /// Lists the series that the view was opened for, whatever the selection.
    fn find_series(
        &self,
        selection: &Selection,
        limit: usize,
    ) -> Result<Vec<(SeriesKey, Self::Series)>, SourceError> {
        // The view was opened for a query and has what that selects. For a rule from one series into another, it has
        // both series, or only one if the other has no points, and each query reads one of them.
        let only = match selection {
            Selection::Series(keys) => <&[SeriesKey; 1]>::try_from(&**keys).ok(),
            Selection::Matching(_) => None,
        };
        let series = self.view.series.iter();
        let series = series.filter(|series| only.is_none_or(|[only]| *series.key == *only));
        let series = series.take(limit);
        // As much room as was counted.
        let mut found = Vec::with_capacity(self.most_series(selection, limit));
        found.extend(series.map(|series| (SeriesKey::clone(&series.key), series)));
        Ok(found)
    }

    fn most_series(&self, selection: &Selection, limit: usize) -> usize {
        let most = match selection {
            Selection::Series(keys) if keys.len() == 1 => 1,
            Selection::Series(_) | Selection::Matching(_) => self.view.series.len(),
        };
        most.min(limit)
    }

    fn visible_range(&self, series: &Self::Series, range: TimeRange) -> TimeRange {
        let start = series.start.max(range.start());
        // Series that expired before the end of the range are not part of the view, and neither are those of which
        // nothing can be seen yet.
        TimeRange::new(start, range.end().min(series.end)).unwrap_or(range)
    }

    fn missing(&self, series: &Self::Series, range: TimeRange) -> Vec<(TimeRange, Option<u64>)> {
        let (start, end) = (range.start(), range.end());
        let missing = self.view.lost.of(&series.key, start, end);
        let ranges = missing
            .filter_map(|((start, end), points)| Some((TimeRange::new(start, end).ok()?, points)));
        ranges.collect()
    }

    /// Lists what was noted for the query that the view was opened for, whatever the selection.
    fn lost_series(&self, _selection: &Selection, range: TimeRange) -> Vec<Incomplete> {
        let lost = self.view.lost_series.iter();
        let within = lost.filter_map(|lost| {
            let start = lost.range.start().max(range.start());
            let end = lost.range.end().min(range.end());
            Some(Incomplete {
                range: TimeRange::new(start, end).ok()?,
                ..lost.clone()
            })
        });
        within.collect()
    }

    fn chunks(
        &self,
        VisibleSeries {
            key, id, deletions, ..
        }: &Self::Series,
        range: TimeRange,
    ) -> Result<Vec<ChunkInfo<Chunk<'a>>>, SourceError> {
        let (start, end) = (range.start(), range.end());
        let mut chunks = Vec::new();
        for (number, segment) in self.view.disk.iter().enumerate() {
            let Some(series) = segment.get(key) else {
                continue;
            };
            let damaged = self.damaged.get(number).copied().flatten();
            let hidden = Hidden::on_disk(deletions, segment);
            let blocks = series.blocks(start, end);
            let visible = blocks.filter(|block| !is_hidden(&hidden, block));
            chunks.extend(visible.map(|block| {
                let stats = block.stats();
                // The totals of a block that a read found damaged count no more than its points: a query reads it, and
                // says that they are missing.
                let is_damaged = damaged
                    .zip(self.gaps.as_ref())
                    .is_some_and(|(number, lost)| lost.has_at(number, block.file_range().start));
                ChunkInfo {
                    chunk: Chunk::Disk(block, hidden.within(stats.start, stats.end)),
                    first_timestamp: stats.start,
                    last_timestamp: stats.end,
                    count: u64::from(stats.count),
                    statistics: (!is_damaged).then_some(Statistics {
                        min: stats.min,
                        max: stats.max,
                        // Version 1 of the format has none of the following, so a query that needs them reads
                        // the block.
                        sum: stats.sum,
                        first_value: None,
                        last_value: stats.last,
                        ends: stats.markers.map(u64::from),
                    }),
                }
            }));
        }
        for segment in &self.view.memory {
            let hidden = Hidden::in_memory(deletions, segment.log());
            for (start, end) in hidden.around(start, end) {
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
        }
        Ok(chunks)
    }

    fn hidden<'b>(&'b self, chunk: &'b Chunk<'a>) -> &'b [TimeRange] {
        match chunk {
            Chunk::Disk(_, hidden) => hidden,
            Chunk::InOrder(..) | Chunk::Late(_) => &[],
        }
    }

    fn read(&self, chunk: &Chunk<'a>) -> Result<Columns<'_>, SourceError> {
        let (timestamps, values) = match chunk {
            Chunk::Disk(block, _) => {
                self.blocks_read.increment();
                let files = &mut self.files.borrow_mut();
                let spare = self.spare.borrow_mut().pop().unwrap_or_default();
                let (timestamps, values) = match &self.gaps {
                    Some(lost) => gaps::read_block(lost, files, block, spare)
                        .map_err(storage_error)?
                        .ok_or_else(|| SourceError::lost("CORRUPT", "a block can't be read"))?,
                    None => block
                        .read_columns_into(files, spare)
                        .map_err(storage_error)?,
                };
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

    fn recycle(&self, columns: Columns<'_>) {
        // Only the columns of a block are worth keeping: those of memory are borrowed, and late points are few.
        if let (Cow::Owned(timestamps), Cow::Owned(values)) = (columns.timestamps, columns.values)
            && timestamps.capacity() <= MAX_BLOCK_POINTS
            && values.capacity() <= MAX_BLOCK_POINTS
        {
            let mut spare = self.spare.borrow_mut();
            if spare.len() < MAX_SPARE_COLUMNS {
                spare.push((timestamps, values));
            }
        }
    }

    /// Reads a block on disk as runs where both its columns store them so, and everything else as [`Source::read`]
    /// does.
    fn read_runs(&self, chunk: &Chunk<'a>) -> Result<Contents<'_>, SourceError> {
        let Chunk::Disk(block, _) = chunk else {
            return self.read(chunk).map(Contents::Columns);
        };
        self.blocks_read.increment();
        let files = &mut self.files.borrow_mut();
        let points = match &self.gaps {
            Some(lost) => gaps::read_points(lost, files, block)
                .map_err(storage_error)?
                .ok_or_else(|| SourceError::lost("CORRUPT", "a block can't be read"))?,
            None => block.read_points(files).map_err(storage_error)?,
        };
        Ok(match points {
            BlockPoints::Columns((timestamps, values)) => Contents::Columns(Columns {
                timestamps: Cow::Owned(timestamps),
                values: Cow::Owned(values),
            }),
            BlockPoints::Runs(timestamps, values) => Contents::Runs(Runs { timestamps, values }),
        })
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

pub fn storage_error(error: StorageError) -> SourceError {
    SourceError::new(error.code(), error)
}

#[cfg(test)]
mod tests;
