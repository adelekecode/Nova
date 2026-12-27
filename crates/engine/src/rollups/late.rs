//! Periods that a rollup has stored, but that got points since, which it lacks.
//!
//! One time for each rollup says which periods are read from its stored values. A series can get points from before
//! that time: late ones, or all of its points, if they are old and another series has newer ones. The periods of these
//! points are calculated from the points of the series until the rollup has them, so they count at once, whatever their
//! timestamps. What a rollup lacks is in memory, or in the segments that it isn't done with, so nothing has to be kept for
//! each series.

use std::sync::{Arc, PoisonError};

use nova_query::{Execution, QueryError, TimeRange, without};
use nova_storage::{OpenFiles, Segment as DiskSegment, SegmentBlock, StorageError};
use nova_types::{SeriesId, SeriesKey};

use super::{RollupRule, read::kept_for};
use crate::{
    Shared,
    deletions::Files,
    memory::{RollupPlace, Segment},
    retention::Rules,
    view::{View, VisibleSeries, storage_error},
};

/// If a block has points in more periods than this, its timestamps are read to find out which ones.
const MAX_GUESSED_PERIODS: u64 = 16;
/// Periods that follow each other, by the starts of the first and the last one.
pub type Run = (i64, i64);

/// Memory for each run that is found: in its list, in a copy that is in order, and in those without the ones that lack
/// points.
const RUN_BYTES: u64 = 4 * size_of::<Run>() as u64;

/// Runs that a query finds, which count as its memory.
struct Found<'e, 'q> {
    runs: Vec<Run>,
    width: i64,
    held: u64,
    execution: &'e mut Execution<'q>,
}

impl Found<'_, '_> {
    fn add(&mut self, (first, last): Run) -> Result<(), QueryError> {
        self.execution.work(1)?;
        if let Some((start, end)) = self.runs.last_mut()
            && *start <= first
            && first <= end.saturating_add(self.width)
        {
            *end = last.max(*end);
            return Ok(());
        }
        if self.runs.len() == self.runs.capacity() {
            let more = self.runs.len().max(4);
            self.execution.hold_memory(more as u64 * RUN_BYTES)?;
            self.runs.reserve_exact(more);
            self.held += more as u64 * RUN_BYTES;
        }
        self.runs.push((first, last));
        Ok(())
    }
}

/// Finds the periods of series that lack points in a rollup.
pub struct Late<'v> {
    view: &'v View,
    rule: &'v RollupRule,
    rules: &'v Rules,
    place: RollupPlace,
    disk: Vec<&'v DiskSegment>,
    memory: &'v [Arc<Segment>],
    /// The first and the last timestamp of the periods to look at.
    range: Run,
    is_following: bool,
}

impl<'v> Late<'v> {
    /// Looks at periods that start in a range.
    pub fn new(
        shared: &Shared,
        view: &'v View,
        rule: &'v RollupRule,
        rules: &'v Rules,
        starts: Option<TimeRange>,
    ) -> Self {
        let now = shared.now().wall;
        let place = view.place(rule.number);
        // Older values aren't kept.
        let kept = rule.first_whole_period(rule.rollup.retention.cutoff(now));
        let range = starts.map_or((i64::MAX, i64::MIN), |starts| {
            (starts.start().max(kept), rule.period_end(starts.end()))
        });
        let (disk, memory) = view.segments_after(place.done);
        let disk = disk.iter().map(Arc::as_ref).filter(|segment| {
            let span = segment.span();
            span.is_some_and(|(first, last)| first <= range.1 && range.0 <= last)
        });
        Self {
            view,
            rule,
            rules,
            place,
            disk: disk.collect(),
            memory,
            range,
            is_following: shared.is_following(),
        }
    }

    /// Returns the start of the first period of a series whose points are all still there. The values of those before
    /// can't be calculated anymore.
    pub fn first_known(&self, key: &SeriesKey) -> i64 {
        self.first_kept(key)
            .max(self.rule.first_whole_period(self.place.frozen))
    }

    /// Returns the start of the first period of a series that the rollup had all points of.
    fn first_kept(&self, key: &SeriesKey) -> i64 {
        let mut start = kept_for(self.rule, self.rules, key);
        if self.rule.source().is_some() {
            start = start.max(self.rule.first_series_period());
        }
        self.rule.first_whole_period(start)
    }

    /// Returns the start of the first period that can be calculated again if a deletion cut it. Until that is done, the
    /// points that are left in it stay, also once they have expired. So it doesn't matter that points of other series
    /// are gone, which [`Late::first_known`] can't tell apart. A replica may have to let them go to make room.
    fn first_waiting(&self, key: &SeriesKey) -> i64 {
        if self.is_following {
            self.first_known(key)
        } else {
            self.first_kept(key)
        }
    }

    /// Returns the periods of a series that have points which the rollup may lack, in order and without overlaps. The
    /// list counts as memory of the query, and so does what it takes to find them, until they are found.
    pub fn of(
        &self,
        series: &VisibleSeries,
        execution: &mut Execution<'_>,
    ) -> Result<Vec<TimeRange>, QueryError> {
        let (first, end) = self.range;
        let start = first.max(self.first_known(series.key()));
        let first_waiting = first.max(self.first_waiting(series.key()));
        if first_waiting > end {
            return Ok(Vec::new());
        }
        let mut found = Found {
            runs: Vec::new(),
            width: self.rule.rollup.width_ms,
            held: 0,
            execution,
        };
        if start <= end {
            self.in_memory(series.id(), (start, end), &mut found)?;
        }
        let mut touched = Vec::new();
        for segment in self.disk.iter().filter(|_| start <= end) {
            let Some(stored) = segment.get(series.key()) else {
                continue;
            };
            // Only one file at a time, next to those that a query has open.
            let mut files = OpenFiles::default();
            for block in stored.blocks(start, end) {
                match add_touched(self.rule, &block, &mut files, &mut touched) {
                    // Its points can't be read, so the stored value stays.
                    Ok(()) | Err(StorageError::DamagedBlock(_)) => {}
                    Err(error) => {
                        return Err(storage_error(error).into());
                    }
                }
                for run in touched.drain(..) {
                    found.add(run)?;
                }
            }
        }
        // Blocks can begin before the range.
        for (first, _) in &mut found.runs {
            *first = start.max(*first);
        }
        found.runs.retain(|(first, last)| first <= last);
        // A deletion has removed the values of periods that it covers in part, until they are calculated again.
        for deletion in self.view.deletions().waiting() {
            if deletion.target().includes(series.key()) {
                let waiting = deletion.waiting_values();
                for values in waiting.filter(|values| values.name == self.rule.rollup.name) {
                    if values.recalculate_first && values.start >= first_waiting {
                        found.add((values.start, values.start))?;
                    }
                    if values.recalculate_last && values.end >= first_waiting {
                        found.add((values.end, values.end))?;
                    }
                }
            }
        }
        let Found { runs, held, .. } = found;
        if runs.is_empty() {
            return Ok(Vec::new());
        }
        let last = self.rule.period(end);
        let runs = joined(runs, self.rule.rollup.width_ms).into_iter();
        let runs = runs.map(|(first, until)| (first, until.min(last)));
        let runs: Vec<_> = runs.filter(|(first, until)| first <= until).collect();
        // A stored value has more points than what is left if some can't be read.
        let gaps = self.view.lost().of(series.key(), first_waiting, end);
        let gaps: Vec<_> = gaps
            .map(|((start, end), _)| (self.rule.period(start), self.rule.period(end)))
            .collect();
        let runs = self.without(&runs, &gaps).into_iter();
        let runs = runs.filter_map(|(first, last)| TimeRange::new(first, last).ok());
        let runs: Vec<_> = runs.collect();
        execution.release_memory(held);
        execution.hold_memory(size_of_val(&*runs) as u64)?;
        Ok(runs)
    }

    fn in_memory(
        &self,
        id: SeriesId,
        range: Run,
        found: &mut Found<'_, '_>,
    ) -> Result<(), QueryError> {
        let period = |time| (self.rule.period(time), self.rule.period_end(time));
        for segment in self.memory {
            segment.periods(id, range, period, |period| found.add((period, period)))?;
        }
        Ok(())
    }

    /// Returns the timestamps of the periods of runs, from the start of the first to the end of the last one of each.
    pub fn whole(&self, runs: &[Run]) -> Vec<TimeRange> {
        let runs = runs.iter();
        runs.filter_map(|&(first, last)| TimeRange::new(first, self.rule.period_end(last)).ok())
            .collect()
    }

    /// Returns what is left of runs, which are in order and don't overlap, without some others.
    pub fn without(&self, runs: &[Run], others: &[Run]) -> Vec<Run> {
        let left = without(&self.whole(runs), self.whole(others)).into_iter();
        left.map(|run| (run.start(), self.rule.period(run.end())))
            .collect()
    }
}

/// Adds the periods in which a block has points, and perhaps a few more.
pub fn add_touched<'b>(
    rule: &RollupRule,
    block: &SegmentBlock<'b>,
    files: &mut OpenFiles<'b>,
    runs: &mut Vec<Run>,
) -> Result<(), StorageError> {
    let stats = block.stats();
    let (first, last) = (rule.period(stats.start), rule.period(stats.end));
    let count = last.abs_diff(first) / rule.rollup.width_ms.unsigned_abs() + 1;
    if count <= MAX_GUESSED_PERIODS.max(u64::from(stats.count)) {
        runs.push((first, last));
        return Ok(());
    }
    let (timestamps, _) = block.read_columns(files)?;
    for period in timestamps.iter().map(|&time| rule.period(time)) {
        if runs.last().is_none_or(|(_, last)| *last != period) {
            runs.push((period, period));
        }
    }
    Ok(())
}

/// Returns the same periods as runs in order, with gaps between them.
pub fn joined(mut runs: Vec<Run>, width: i64) -> Vec<Run> {
    runs.sort_unstable();
    let mut joined: Vec<Run> = Vec::with_capacity(runs.len());
    for (first, last) in runs {
        match joined.last_mut() {
            Some((_, end)) if first <= end.saturating_add(width) => *end = last.max(*end),
            _ => joined.push((first, last)),
        }
    }
    joined
}

impl Shared {
    /// Returns whether any series may have points from before a time that a rollup lacks. This looks only at the times of
    /// whole segments, so without such points a read doesn't have to look at those of each series.
    ///
    /// With a single source, it looks at that one. The values that a round has just written are older than that time as
    /// well, so in the segments that they are in, others tell nothing.
    pub fn may_have_late(&self, rule: &RollupRule, boundary: i64) -> bool {
        let memory = self.read_memory();
        memory.has_late_points(rule.number, boundary, rule.source())
            || memory.deletions().waiting().next().is_some()
    }

    /// Finds how far each rollup is with the segments on disk that the memory has. It has to know whenever the segments
    /// or the manifest change, or it would take stored values for complete that aren't.
    pub fn rollup_places(files: &Files, disk: &[Arc<DiskSegment>]) -> Vec<RollupPlace> {
        let live = files.store.segments();
        let position =
            |segment: &Arc<DiskSegment>| disk.iter().rposition(|known| Arc::ptr_eq(known, segment));
        let places = files.store.rollups().iter().map(|progress| {
            let done = files.store.readable_before(progress.done_segments);
            // The memory can still have the segments that were merged into the last one.
            let last = live[..done].iter().rev().find_map(position);
            RollupPlace {
                number: progress.number,
                done: last.map_or(0, |last| last + 1),
                frozen: progress.frozen,
            }
        });
        places.collect()
    }

    /// Lets reads know how far the rollups are. A replica learns of a primary's rounds this way.
    pub fn update_rollup_places(&self) {
        let files = self.lock_files();
        let places = Self::rollup_places(&files, self.read_memory().disk_segments());
        if **self.read_memory().rollups() != places {
            // Not while a read that waits for no round finds the series with values.
            let recording = self
                .round_records
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            self.write_memory().note_recorded_rounds(None, places);
            drop(recording);
        }
    }
}

#[cfg(test)]
pub mod tests;
