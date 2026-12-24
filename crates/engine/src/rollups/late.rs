//! Periods that a rollup has stored, but that got points since, which it lacks.
//!
//! One time for each rollup says which periods are read from its stored values. A series can get points from before
//! that time: late ones, or all of its points, if they are old and another series has newer ones. The periods of these
//! points are calculated from the points of the series until the rollup has them, so they count at once, whatever their
//! timestamps. What a rollup lacks is in memory, or in the segments that it isn't done with, so nothing has to be kept for
//! each series.

use std::sync::Arc;

use nova_query::{QueryError, TimeRange};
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
}

impl<'v> Late<'v> {
    /// Looks at periods that start in a range.
    pub fn new(
        view: &'v View,
        rule: &'v RollupRule,
        rules: &'v Rules,
        starts: Option<TimeRange>,
        now: i64,
    ) -> Self {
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
        }
    }

    /// Returns the start of the first period of a series whose points are all still there. The values of those before
    /// can't be calculated anymore.
    pub fn first_known(&self, key: &SeriesKey) -> i64 {
        let mut start = self.place.frozen.max(kept_for(self.rule, self.rules, key));
        if self.rule.source().is_some() {
            start = start.max(self.rule.first_series_period());
        }
        self.rule.first_whole_period(start)
    }

    /// Returns the periods of a series that have points which the rollup may lack, in order and without overlaps.
    pub fn of(&self, series: &VisibleSeries) -> Result<Vec<TimeRange>, QueryError> {
        let (start, end) = self.range;
        let start = start.max(self.first_known(series.key()));
        // Nothing says which points the values have that came from a primary.
        if start > end || self.rule.times.is_followed() {
            return Ok(Vec::new());
        }
        let mut runs = Vec::new();
        self.in_memory(series.id(), (start, end), &mut runs);
        let mut files = OpenFiles::default();
        for segment in &self.disk {
            let Some(stored) = segment.get(series.key()) else {
                continue;
            };
            for block in stored.blocks(start, end) {
                match add_touched(self.rule, &block, &mut files, &mut runs) {
                    // Its points can't be read, so the stored value stays.
                    Ok(()) | Err(StorageError::DamagedBlock(_)) => {}
                    Err(error) => {
                        return Err(storage_error(error).into());
                    }
                }
            }
        }
        // A deletion has removed the values of periods that it covers in part, until they are calculated again.
        for deletion in self.view.deletions().waiting() {
            if deletion.target().includes(series.key()) {
                let waiting = deletion.waiting_values();
                for values in waiting.filter(|values| values.name == self.rule.rollup.name) {
                    if values.recalculate_first {
                        runs.push((values.start, values.start));
                    }
                    if values.recalculate_last {
                        runs.push((values.end, values.end));
                    }
                }
            }
        }
        if runs.is_empty() {
            return Ok(Vec::new());
        }
        let last = self.rule.period(end);
        let runs = joined(runs, self.rule.rollup.width_ms).into_iter();
        let runs = runs.map(|(first, until)| (first.max(start), until.min(last)));
        // A stored value has more points than what is left if some can't be read.
        let gaps = self.view.lost().of(series.key(), start, end);
        let gaps: Vec<_> = gaps
            .map(|((start, end), _)| (self.rule.period(start), self.rule.period(end)))
            .collect();
        let runs = runs.flat_map(|run| self.without(run, &gaps));
        Ok(runs
            .filter_map(|(first, last)| TimeRange::new(first, last).ok())
            .collect())
    }

    fn in_memory(&self, id: SeriesId, range: Run, runs: &mut Vec<Run>) {
        let period = |time| (self.rule.period(time), self.rule.period_end(time));
        for segment in self.memory {
            segment.periods(id, range, period, |period| runs.push((period, period)));
        }
    }

    /// Returns what is left of a run without some others.
    pub fn without(&self, run: Run, others: &[Run]) -> Vec<Run> {
        let width = self.rule.rollup.width_ms;
        let mut left = vec![run];
        for &(from, until) in others {
            left = left
                .into_iter()
                .flat_map(|(first, last)| {
                    let before = (first, last.min(from.saturating_sub(width)));
                    let after = (first.max(until.saturating_add(width)), last);
                    if until < first || last < from {
                        [Some((first, last)), None]
                    } else {
                        [Some(before), Some(after)]
                    }
                })
                .flatten()
                .filter(|(first, last)| first <= last)
                .collect();
        }
        left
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

    /// Lets reads know how far the rollups are.
    pub fn update_rollup_places(&self) {
        let files = self.lock_files();
        let places = Self::rollup_places(&files, self.read_memory().disk_segments());
        if **self.read_memory().rollups() != places {
            self.write_memory().set_rollups(places);
        }
    }
}

#[cfg(test)]
pub mod tests;
