//! The newest point of series, which is what `TS.GET` and `TS.MGET` answer.
//!
//! A query for the last point reads every segment that has points of a series. The newest point is mostly in the
//! segment that takes new points, and every other segment says how late its points are, so most series need
//! nothing else. Where that isn't certain, such as after a deletion or when the newest point only says that the
//! series ended, a query finds it as before.

use std::{borrow::Borrow, cell::OnceCell, sync::Arc};

use nova_query::{
    Cancellation, Execution, Incomplete, Limits, Operation, Query, QueryError, Selection,
    SystemClock, TimeRange,
};
use nova_storage::{Segment as DiskSegment, SegmentBlock};
use nova_types::{LabelFilter, Point, SeriesId, SeriesKey, is_stale_marker};

use crate::{
    Engine, Metrics,
    deletions::{Deletion, Deletions, Hidden},
    memory::{Memory, Segment},
    retention::Cutoffs,
    view::{Found, View, Visible},
};

/// A series and its newest point, from [`Engine::latest_matching`].
#[derive(Clone, Debug, PartialEq)]
pub struct Latest {
    pub series: Arc<SeriesKey>,
    /// `None` if the series has no point that can be read.
    pub point: Option<Point>,
}

/// The newest points of series, and what a query that was needed for some of them found.
#[derive(Clone, Debug, PartialEq)]
pub struct LatestRead<T> {
    pub latest: T,
    /// Points that can't be read, as [`QueryResult::incomplete`](nova_query::QueryResult) says.
    pub incomplete: Vec<Incomplete>,
    /// How many points the query read, or 0 if none was needed.
    pub points_scanned: u64,
}

impl<T> LatestRead<T> {
    fn map<U>(self, change: impl FnOnce(T) -> U) -> LatestRead<U> {
        LatestRead {
            latest: change(self.latest),
            incomplete: self.incomplete,
            points_scanned: self.points_scanned,
        }
    }
}

impl Engine {
    /// Returns the newest point of a series that can be read, or `None` if there is none. Points that only say that
    /// the series ended are left out, and so are points that can't be read.
    ///
    /// This is what a query for the last point at any time returns, but it usually needs no query.
    ///
    /// # Errors
    ///
    /// Returns an error if a query is needed and fails, as [`Engine::query`] does.
    pub fn latest(
        &self,
        series: &SeriesKey,
        limits: &Limits,
        cancellation: &Cancellation,
    ) -> Result<LatestRead<Option<Point>>, QueryError> {
        let read = self.latest_of(std::slice::from_ref(series), limits, cancellation)?;
        Ok(read.map(|mut latest| latest.pop().flatten()))
    }

    /// Returns the series that satisfy all filters, as [`Engine::find_series`] finds them, each with its newest
    /// point as [`Engine::latest`] returns it. They are in ascending order, and all of them are read at the same
    /// moment.
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::SeriesLimit`] if more series than the limits allow satisfy the filters, or an error
    /// if a query is needed and fails.
    pub fn latest_matching(
        &self,
        filters: &[LabelFilter],
        limits: &Limits,
        cancellation: &Cancellation,
    ) -> Result<LatestRead<Vec<Latest>>, QueryError> {
        self.latest_matching_of(filters, limits, cancellation, &|_| true)
    }

    /// Does what [`Engine::latest_matching`] does, but only for series of the metrics that `metrics` accepts.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Engine::latest_matching`], and counts only those series for its limit.
    pub fn latest_matching_of(
        &self,
        filters: &[LabelFilter],
        limits: &Limits,
        cancellation: &Cancellation,
        metrics: Metrics<'_>,
    ) -> Result<LatestRead<Vec<Latest>>, QueryError> {
        let max_series = limits.max_series;
        // One more than allowed, to notice that there are too many.
        let series = self.find_shared(filters, max_series.saturating_add(1), metrics);
        if series.len() > max_series {
            return Err(QueryError::SeriesLimit(max_series));
        }
        let read = self.latest_of(&series, limits, cancellation)?;
        Ok(read.map(|latest| {
            let latest = series.into_iter().zip(latest);
            latest
                .map(|(series, point)| Latest { series, point })
                .collect()
        }))
    }

    /// Returns the newest point of each series, in the same order.
    fn latest_of<K: Borrow<SeriesKey>>(
        &self,
        keys: &[K],
        limits: &Limits,
        cancellation: &Cancellation,
    ) -> Result<LatestRead<Vec<Option<Point>>>, QueryError> {
        let mut execution = Execution::new(limits, &SystemClock, cancellation);
        execution.check()?;
        let cutoffs = self.shared.visible();
        let memory = self.shared.read_memory();
        let deletions = memory.deletions();
        let look = Look::new(&memory, &cutoffs, &deletions);
        let mut latest = Vec::with_capacity(keys.len());
        let mut unsure = Vec::new();
        let mut missing = Vec::new();
        for (position, key) in keys.iter().enumerate() {
            let key = key.borrow();
            let newest = memory.index.id(key).map(|id| (id, look.newest(key, id)));
            // The query for the others says itself what it lacks.
            let is_unsure = matches!(newest, Some((_, Newest::Unsure)));
            if !is_unsure && !memory.lost().is_empty() {
                let mut start = cutoffs.of(key);
                // Earlier points than the newest one don't matter. Another one at the same time might.
                if let Some((_, Newest::Point(point))) = &newest {
                    start = start.max(point.timestamp);
                }
                let end = cutoffs.last_visible(key);
                if start <= end {
                    missing.extend(memory.lost().of_series(key, start, end));
                }
            }
            latest.push(match newest {
                Some((_, Newest::Point(point))) => Some(point),
                None | Some((_, Newest::Nothing)) => None,
                Some((id, Newest::Unsure)) => {
                    unsure.push((position, id));
                    None
                }
            });
        }
        if unsure.is_empty() {
            return Ok(LatestRead {
                latest,
                incomplete: missing,
                points_scanned: 0,
            });
        }

        // A query reads the others as they are now, so that all of them are from the same moment.
        let range = TimeRange::new(i64::MIN, i64::MAX)?;
        let mut found = Vec::with_capacity(unsure.len());
        let mut positions = Vec::with_capacity(unsure.len());
        for (position, id) in unsure {
            let Some(key) = memory.index.shared_key(id) else {
                continue;
            };
            let visible = Visible::new(&key, &cutoffs, &deletions);
            positions.push((Arc::clone(&key), position));
            found.push(Found {
                id,
                key,
                visible,
                range,
            });
        }
        let view = View::capture(&memory, found.into_iter(), 1, &deletions, &mut execution)?;
        drop(memory);
        let keys = positions.iter().map(|(key, _)| SeriesKey::clone(key));
        let query = Query::new(Selection::Series(keys.collect()), range, Operation::Last(1))?;
        let result = self.run_view(&view, &query, execution)?;
        positions.sort_unstable();
        for series in result.series {
            let position = positions.binary_search_by(|(key, _)| key.as_ref().cmp(&series.key));
            if let Ok(position) = position {
                latest[positions[position].1] = series.points.into_iter().next_back();
            }
        }
        missing.extend(result.incomplete.into_iter().filter(|gap| {
            let found = positions.binary_search_by(|(key, _)| key.as_ref().cmp(&gap.series));
            let point = found
                .ok()
                .and_then(|found| latest[positions[found].1].as_ref());
            point.is_none_or(|point| point.timestamp <= gap.range.end())
        }));
        Ok(LatestRead {
            latest,
            incomplete: missing,
            points_scanned: result.explain.points_scanned,
        })
    }
}

/// What is known about the newest point of a series without a query.
#[derive(Debug, PartialEq)]
enum Newest {
    Point(Point),
    /// No point can be read.
    Nothing,
    /// Only a query can tell.
    Unsure,
}

/// The newest point of a series in one segment.
enum Candidate<'a> {
    InMemory(Point),
    /// The last block of the series in a segment on disk, which is at a position in the list.
    OnDisk(usize, SegmentBlock<'a>),
}

impl Candidate<'_> {
    fn timestamp(&self) -> i64 {
        match self {
            Self::InMemory(point) => point.timestamp,
            Self::OnDisk(_, block) => block.stats().end,
        }
    }
}

/// Finds the newest points of series in the segments as they are while the memory is locked.
struct Look<'a> {
    memory: &'a Memory,
    cutoffs: &'a Cutoffs,
    /// No point of any series from then on has expired.
    kept_from: i64,
    deletions: &'a Deletions,
}

impl<'a> Look<'a> {
    fn new(memory: &'a Memory, cutoffs: &'a Cutoffs, deletions: &'a Deletions) -> Self {
        Self {
            memory,
            cutoffs,
            kept_from: cutoffs.latest(),
            deletions,
        }
    }

    /// Returns what a query for the last point of a series would. That is the point with the latest timestamp that
    /// can be seen, from the newest segment that has one there, unless it only says that the series ended.
    ///
    /// Segments whose points are all earlier than one that was found are skipped. If a point that was deleted can be
    /// among the others, or the newest point is in a block that a query would read, this is [`Newest::Unsure`].
    fn newest(&self, key: &SeriesKey, id: SeriesId) -> Newest {
        let end = self.cutoffs.last_visible(key);
        // Only looked for if some segment has a later point than those before.
        let of_series = OnceCell::new();
        let deleted = || -> &[Arc<Deletion>] {
            if self.deletions.is_empty() {
                return &[];
            }
            of_series.get_or_init(|| self.deletions.of(key))
        };

        let mut newest: Option<Candidate> = None;
        // Of two segments with the same timestamp, the newer one has the point.
        let is_later = |newest: &Option<Candidate>, timestamp: Option<i64>| match newest {
            Some(newest) => timestamp.is_some_and(|timestamp| timestamp > newest.timestamp()),
            None => timestamp.is_some(),
        };
        for segment in self.memory.newest_first() {
            if !is_later(&newest, segment.newest()) {
                continue;
            }
            let Some(point) = segment.newest_until(id, end) else {
                continue;
            };
            if !is_later(&newest, Some(point.timestamp)) {
                continue;
            }
            if !Hidden::in_memory(deleted(), segment.log()).is_empty() {
                return Newest::Unsure;
            }
            newest = Some(Candidate::InMemory(point));
        }
        let disk = self.memory.disk_segments();
        for (position, segment) in disk.iter().enumerate().rev() {
            let after = match &newest {
                Some(newest) => match newest.timestamp().checked_add(1) {
                    Some(after) => after,
                    None => break,
                },
                None => i64::MIN,
            };
            if segment.span().is_none_or(|(_, last)| last < after) {
                continue;
            }
            let Some(block) = segment
                .get(key)
                .and_then(|series| series.blocks(after, end).last())
            else {
                continue;
            };
            // Only reading the block tells which of its points can be seen.
            if block.stats().end > end || !Hidden::on_disk(deleted(), segment).is_empty() {
                return Newest::Unsure;
            }
            newest = Some(Candidate::OnDisk(position, block));
        }

        let Some(newest) = newest else {
            return Newest::Nothing;
        };
        let is_kept =
            |timestamp: i64| timestamp >= self.kept_from || timestamp >= self.cutoffs.of(key);
        // Every other point of the series up to the end is earlier.
        if !is_kept(newest.timestamp()) {
            return Newest::Nothing;
        }
        match newest {
            Candidate::InMemory(point) if is_stale_marker(point.value) => Newest::Unsure,
            Candidate::InMemory(point) => Newest::Point(point),
            Candidate::OnDisk(position, block) => {
                let stats = block.stats();
                // A query answers with what the index says about the block if it has all of the block's points,
                // and no other part of the series has points at the same time. It reads the block otherwise.
                let last = stats.last.filter(|value| !is_stale_marker(*value));
                let Some(last) = last.filter(|_| is_kept(stats.start)) else {
                    return Newest::Unsure;
                };
                if self.overlaps(key, id, end, (position, stats.start)) {
                    return Newest::Unsure;
                }
                Newest::Point(Point::new(stats.end, last))
            }
        }
    }

    /// Returns whether a segment other than the one on disk at a position may have points of a series from `start`
    /// up to `end`.
    fn overlaps(
        &self,
        key: &SeriesKey,
        id: SeriesId,
        end: i64,
        (position, start): (usize, i64),
    ) -> bool {
        let has_later = |newest: Option<i64>| newest.is_some_and(|newest| newest >= start);
        let mut in_memory = self
            .memory
            .newest_first()
            .filter(|segment| has_later(segment.newest()));
        if in_memory.any(|segment: &Segment| {
            let point = segment.newest_until(id, end);
            has_later(point.map(|point| point.timestamp))
        }) {
            return true;
        }
        let disk = self.memory.disk_segments().iter().enumerate();
        let mut others = disk.filter(|&(other, segment)| {
            other != position && has_later(segment.span().map(|(_, last)| last))
        });
        others.any(|(_, segment): (usize, &Arc<DiskSegment>)| {
            let series = segment.get(key);
            series.is_some_and(|series| series.blocks(start, end).len() > 0)
        })
    }
}

#[cfg(test)]
mod tests;
