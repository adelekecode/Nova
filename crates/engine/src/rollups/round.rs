//! Calculating the values of a rollup from points, and storing them.

use std::{
    collections::BTreeSet,
    sync::Arc,
    time::{Duration, Instant},
};

use nova_metrics::Counter;
use nova_query::{
    Aggregation, Execution, Function, Limits, Operation, PeriodSummary, Query, QueryError,
    Selection, SystemClock, TimeRange,
};
use nova_storage::{OpenFiles, RollupFunctions, Segment, SegmentBlock, StorageError};
use nova_types::{Point, STALE_MARKER, SeriesKey};
use tracing::{debug, warn};

use super::{
    RollupRule,
    late::{Run, add_touched, joined},
};
#[cfg(test)]
use crate::checkpoint::Stage;
use crate::{
    EngineError, Origin, PreparedWrite, Shared, deletions::Deletions, retention::Cutoffs,
    view::View,
};

/// Most periods of a series to calculate at once.
const PERIODS_PER_VIEW: u64 = 4096;
/// Values to collect before they are stored. Those of one view can be more.
const VALUES_PER_WRITE: usize = 4096;
/// Values take about this much in a frame of the log, next to the names of their series.
const VALUE_BYTES: usize = 32;
/// Values to put into one frame. It can be more if the names are long, but a single value always fits.
const MAX_FRAME_BYTES: usize = 8 * 1024;
/// How often to try again while memory has no room for more points, and how long to wait in between.
const ATTEMPTS: u32 = 50;
const ATTEMPT_DELAY: Duration = Duration::from_millis(100);
/// Values are calculated for as long as it takes, and only until the engine closes.
const LIMITS: Limits = Limits {
    max_series: usize::MAX,
    max_points_scanned: u64::MAX,
    max_result_points: u64::MAX,
    max_memory_bytes: u64::MAX,
    timeout: Duration::MAX,
};

/// Why no more values can be calculated now.
#[derive(Debug)]
pub enum Halt {
    /// The engine closes.
    Stopped,
    /// The rollup was removed, or this server follows a primary now, which calculates the values.
    Changed,
    Failed(String),
}

impl From<EngineError> for Halt {
    fn from(error: EngineError) -> Self {
        Self::Failed(error.to_string())
    }
}

impl From<nova_storage::WalError> for Halt {
    fn from(error: nova_storage::WalError) -> Self {
        EngineError::from(error).into()
    }
}

/// Values of one series that aren't stored yet.
struct Calculated {
    key: Arc<SeriesKey>,
    /// What they were calculated for. Some of these periods may have no points.
    runs: Vec<Run>,
    periods: Vec<PeriodSummary>,
    /// Periods whose values are stored, but whose points all became markers, so their values become markers too.
    ended: Vec<i64>,
}

/// Calculates values from some segments, or for some periods.
pub struct Round<'a> {
    shared: &'a Shared,
    rule: &'a RollupRule,
    /// Whether this rests as long as it works.
    is_catching_up: bool,
    /// Whether this only calculates what a deletion left. See [`Round::calculate_again`].
    is_again: bool,
    waiting: Vec<Calculated>,
    waiting_values: usize,
    /// The deletions that all of these know.
    seen: Arc<Deletions>,
    /// When the last values were stored.
    since: Instant,
    /// Series whose values could not be created, because a limit is reached.
    pub refused: BTreeSet<SeriesKey>,
}

impl<'a> Round<'a> {
    /// While a rollup is catching up, this rests as long as it works, so that others can use the disk and the processor.
    pub fn new(shared: &'a Shared, rule: &'a RollupRule, is_catching_up: bool) -> Self {
        Self {
            shared,
            rule,
            is_catching_up,
            is_again: false,
            waiting: Vec::new(),
            waiting_values: 0,
            seen: shared.deletions(),
            since: Instant::now(),
            refused: BTreeSet::new(),
        }
    }

    /// Calculates the values of all periods that have points in some segments, and stores them. With `only`, other
    /// series are left out.
    pub fn calculate(
        &mut self,
        segments: &[Arc<Segment>],
        only: Option<&BTreeSet<SeriesKey>>,
    ) -> Result<(), Halt> {
        let series = segments.iter().flat_map(|segment| segment.series());
        let mut keys: Vec<&SeriesKey> = series.map(|series| series.key()).collect();
        keys.retain(|key| key.metric == self.rule.rollup.selector.metric);
        keys.sort_unstable();
        keys.dedup();
        for key in keys {
            self.check()?;
            let is_included = only.is_none_or(|only| only.contains(key));
            if is_included && self.rule.selects(key) {
                let runs = self.touched(segments, key, only.is_none())?;
                self.add(&Arc::new(key.clone()), &runs)?;
            }
        }
        self.store()
    }

    /// Calculates the values of some periods again that a deletion has cut, and stores them.
    ///
    /// Their points stay until this is done, also once they have expired. Those of other series don't, and the rollup
    /// has one time for all before which its values are final. So that time says nothing about these periods.
    pub fn calculate_again(&mut self, keys: &[Arc<SeriesKey>], runs: &[Run]) -> Result<(), Halt> {
        self.is_again = true;
        for key in keys {
            self.check()?;
            self.add(key, runs)?;
        }
        self.store()
    }

    fn check(&self) -> Result<(), Halt> {
        if self.shared.rollup_signals.stop.is_cancelled() {
            return Err(Halt::Stopped);
        }
        Ok(())
    }

    /// Returns the periods in which a series has points in some segments, as runs in order with gaps between them. There
    /// can be a few more.
    fn touched(
        &self,
        segments: &[Arc<Segment>],
        key: &SeriesKey,
        count_late: bool,
    ) -> Result<Vec<Run>, Halt> {
        let frozen = self.shared.frozen_time(self.rule.number);
        let mut runs = Vec::new();
        for segment in segments {
            let Some(series) = segment.get(key) else {
                continue;
            };
            // Only one file at a time, next to those that a query has open.
            let mut files = OpenFiles::default();
            for block in series.blocks(i64::MIN, i64::MAX) {
                if count_late && block.stats().start < frozen {
                    self.count_late(&block, frozen, &mut files);
                }
                self.add_touched(&block, &mut files, &mut runs)?;
            }
        }
        Ok(joined(runs, self.rule.rollup.width_ms))
    }

    fn add_touched<'b>(
        &self,
        block: &SegmentBlock<'b>,
        files: &mut OpenFiles<'b>,
        runs: &mut Vec<Run>,
    ) -> Result<(), Halt> {
        match add_touched(self.rule, block, files, runs) {
            Ok(()) => Ok(()),
            Err(StorageError::DamagedBlock(damage)) => {
                warn!(
                    rollup = self.rule.rollup.name,
                    %damage,
                    "skipped a damaged block, so values of a rollup are missing"
                );
                self.shared.metrics.rollup_skipped_periods.increment();
                Ok(())
            }
            Err(error) => Err(EngineError::from(error).into()),
        }
    }

    /// Returns how many periods a run has.
    fn count(&self, (first, last): Run) -> u64 {
        last.abs_diff(first) / self.rule.rollup.width_ms.unsigned_abs() + 1
    }

    /// Returns how long some periods are together.
    fn length(&self, periods: u64) -> i64 {
        let periods = i64::try_from(periods).unwrap_or(i64::MAX);
        periods.saturating_mul(self.rule.rollup.width_ms)
    }

    /// Counts the points of a block whose values can't change anymore.
    fn count_late<'b>(&self, block: &SegmentBlock<'b>, frozen: i64, files: &mut OpenFiles<'b>) {
        let stats = block.stats();
        let late = if stats.end < frozen {
            u64::from(stats.count)
        } else {
            // If it is damaged, this is noticed later.
            let timestamps = block.read_columns(files).map(|columns| columns.0);
            timestamps.map_or(0, |timestamps| {
                timestamps.partition_point(|&time| time < frozen) as u64
            })
        };
        self.shared.metrics.rollup_late_points.add(late);
    }

    /// Calculates the values of a series for some periods.
    fn add(&mut self, key: &Arc<SeriesKey>, runs: &[Run]) -> Result<(), Halt> {
        for runs in self.pieces(runs) {
            self.calculate_piece(Arc::clone(key), runs)?;
            if self.waiting_values >= VALUES_PER_WRITE {
                self.store()?;
            }
        }
        Ok(())
    }

    /// Divides runs so that each group has few enough periods for one view.
    fn pieces(&self, runs: &[Run]) -> Vec<Vec<Run>> {
        let width = self.rule.rollup.width_ms;
        let mut pieces = Vec::new();
        let (mut piece, mut room) = (Vec::new(), PERIODS_PER_VIEW);
        for &run in runs {
            let mut rest = Some(run);
            while let Some((first, last)) = rest {
                let count = self.count((first, last)).min(room);
                // This is at most `last`, so it can't overflow.
                let end = first + self.length(count - 1);
                piece.push((first, end));
                rest = (end < last).then(|| (end + width, last));
                room -= count;
                if room == 0 {
                    pieces.push(std::mem::take(&mut piece));
                    room = PERIODS_PER_VIEW;
                }
            }
        }
        if !piece.is_empty() {
            pieces.push(piece);
        }
        pieces
    }

    fn calculate_piece(&mut self, key: Arc<SeriesKey>, runs: Vec<Run>) -> Result<(), Halt> {
        if self.waiting.is_empty() {
            self.seen = self.shared.deletions();
        }
        let (periods, empty) = self.summarize(&key, &runs)?;
        let ended = self.stored(&key, &empty)?;
        if periods.is_empty() && ended.is_empty() {
            return Ok(());
        }
        self.waiting_values += (periods.len() + ended.len()) * self.rule.outputs.len();
        self.waiting.push(Calculated {
            key,
            runs,
            periods,
            ended,
        });
        Ok(())
    }

    /// Calculates the values from the points as they are now. Also returns the periods that have no points that count,
    /// and could still have values from before.
    fn summarize(
        &self,
        key: &SeriesKey,
        runs: &[Run],
    ) -> Result<(Vec<PeriodSummary>, Vec<i64>), Halt> {
        let (Some(&(first, _)), Some(&(_, last))) = (runs.first(), runs.last()) else {
            return Ok((Vec::new(), Vec::new()));
        };
        let selection = || Selection::Series(vec![key.clone()]);
        let stop = &self.shared.rollup_signals.stop;
        let range = TimeRange::new(first, self.rule.period_end(last)).map_err(failed)?;
        let operation = Operation::Aggregate(Aggregation {
            function: Function::Avg,
            bucket_width: Some(self.rule.rollup.width_ms),
            group_by: None,
        });
        let query = Query::new(selection(), range, operation).map_err(failed)?;
        // Points that have expired count as long as they are there.
        let rules = self.shared.rules.get();
        let limit = rules.of(key);
        let cutoffs = Cutoffs::none(rules);
        let mut execution = Execution::new(&LIMITS, &SystemClock, stop);
        let read_memory = || self.shared.read_memory();
        let view = View::open(
            &query,
            &mut execution,
            &cutoffs,
            &self.shared.deletions(),
            read_memory,
        )
        .map_err(failed)?;
        // After the view. So whatever is removed from now on is still in it, and whatever was removed before is noticed.
        let frozen = self.shared.frozen_time(self.rule.number);
        let mut start = limit.cutoff(self.rule.created);
        if !self.is_again {
            start = start.max(frozen);
        }
        // One that `TS.CREATERULE` made has no values of points from before it.
        if self.rule.destination().is_some() {
            start = start.max(self.rule.first_series_period());
        }
        let start = self.rule.first_whole_period(start);

        let blocks_read = Counter::default();
        let reader = view.reader(&blocks_read);
        let (mut periods, mut empty) = (Vec::new(), Vec::new());
        let mut skipped = 0;
        // Those that are left, the next one last.
        let mut left: Vec<Run> = runs.iter().rev().copied().collect();
        while let Some((first, last)) = left.pop() {
            let first = first.max(start);
            if first > last {
                continue;
            }
            let range = TimeRange::new(first, last).map_err(failed)?;
            let execution = Execution::new(&LIMITS, &SystemClock, stop);
            let width = self.rule.rollup.width_ms;
            match execution.summarize(selection(), range, width, &reader) {
                Ok(summaries) => {
                    // Periods that miss points which can't be read keep the values that they had.
                    let missing = summaries.incomplete;
                    let is_complete = |start: i64| {
                        let end = self.rule.period_end(start);
                        let mut gaps = missing.iter().map(|missing| missing.range);
                        gaps.all(|gap| gap.end() < start || gap.start() > end)
                    };
                    let found = summaries.series.into_iter();
                    let mut found = found.flat_map(|series| series.periods).peekable();
                    let mut start = first;
                    loop {
                        let period = found.next_if(|period| period.start == start);
                        match period {
                            _ if !is_complete(start) => skipped += 1,
                            Some(period) => periods.push(period),
                            None => empty.push(start),
                        }
                        if start >= last {
                            break;
                        }
                        start += width;
                    }
                }
                Err(error) if is_damage(&error) => {
                    let count = self.count((first, last));
                    if count == 1 {
                        skipped += 1;
                        continue;
                    }
                    // Only the periods that need the damaged block are skipped.
                    let middle = first + self.length(count / 2);
                    left.push((middle, last));
                    left.push((first, middle - width));
                }
                Err(error) => return Err(failed(error)),
            }
        }
        if skipped > 0 {
            warn!(
                rollup = self.rule.rollup.name,
                series = %key,
                periods = skipped,
                "skipped values of a rollup because of a damaged block"
            );
            self.shared.metrics.rollup_skipped_periods.add(skipped);
        }
        Ok((periods, empty))
    }

    /// Returns those of some periods that have values, which are always stored together.
    fn stored(&self, key: &SeriesKey, periods: &[i64]) -> Result<Vec<i64>, Halt> {
        let (Some(&first), Some(&last)) = (periods.first(), periods.last()) else {
            return Ok(Vec::new());
        };
        let Some((_, output)) = self.rule.outputs(&key.labels).into_iter().next() else {
            return Ok(Vec::new());
        };
        let range = TimeRange::new(first, last).map_err(failed)?;
        let selection = Selection::Series(vec![output]);
        let query = Query::new(selection, range, Operation::Points).map_err(failed)?;
        let cutoffs = Cutoffs::none(self.shared.rules.get());
        let stop = &self.shared.rollup_signals.stop;
        let mut execution = Execution::new(&LIMITS, &SystemClock, stop);
        let read_memory = || self.shared.read_memory();
        let deletions = self.shared.deletions();
        let view = View::open(&query, &mut execution, &cutoffs, &deletions, read_memory)
            .map_err(failed)?;
        let blocks_read = Counter::default();
        let stored = match execution.run(&query, &view.reader(&blocks_read)) {
            Ok(result) => result.series,
            // Then the values stay as they are, like those of points that can't be read.
            Err(error) if is_damage(&error) => return Ok(Vec::new()),
            Err(error) => return Err(failed(error)),
        };
        // Markers are left out, so values that are markers already aren't found again.
        let stored: BTreeSet<i64> = stored
            .iter()
            .flat_map(|series| series.points.iter().map(|point| point.timestamp))
            .collect();
        Ok(periods
            .iter()
            .copied()
            .filter(|period| stored.contains(period))
            .collect())
    }

    /// Stores what was calculated. If some of the points were deleted in the meantime, it is calculated again first.
    fn store(&mut self) -> Result<(), Halt> {
        let mut attempts = 0;
        while !self.waiting.is_empty() {
            self.check()?;
            #[cfg(test)]
            self.shared.reach(Stage::RollupCalculated)?;
            let written = {
                let mut log = self.shared.lock_log();
                let locked = Instant::now();
                if self.shared.is_following() {
                    return Err(Halt::Changed);
                }
                // No deletion is accepted while the log is locked.
                let deletions = self.shared.deletions();
                let metric = &self.rule.rollup.selector.metric;
                if deletions.concern_since(&self.seen, metric) {
                    None
                } else {
                    let rules = self.shared.rules.get();
                    let rule = rules.rollups().get(self.rule.number);
                    if rule.is_none_or(|rule| rule.is_removed) {
                        return Err(Halt::Changed);
                    }
                    let (writes, owners) = self.prepare()?;
                    let points: Vec<_> = writes.iter().map(PreparedWrite::points).collect();
                    let results = self.shared.store_writes(&mut log, writes, Origin::Rollup)?;
                    Some((results, owners, points, locked.elapsed()))
                }
            };
            let Some((results, owners, points, held)) = written else {
                for Calculated { key, runs, .. } in self.take_waiting() {
                    self.calculate_piece(key, runs)?;
                }
                continue;
            };
            // How long writes waited for the log because of it.
            debug!(
                rollup = self.rule.rollup.name,
                series = owners.iter().collect::<std::collections::BTreeSet<_>>().len(),
                values = points.iter().sum::<usize>(),
                held = ?held,
                "stored values of a rollup"
            );

            let mut again = BTreeSet::new();
            let mut shortage = None;
            for ((result, owner), points) in results.into_iter().zip(owners).zip(points) {
                match result {
                    Ok(_) => self.shared.metrics.rollup_points.add(points as u64),
                    Err(error @ EngineError::MemoryLimit(_)) => {
                        shortage = Some(error);
                        again.insert(owner);
                    }
                    Err(EngineError::SeriesMemoryLimit { .. } | EngineError::Index(_)) => {
                        self.refused
                            .insert(SeriesKey::clone(&self.waiting[owner].key));
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            let waiting = self.take_waiting().into_iter().enumerate();
            let waiting = waiting.filter(|(position, _)| again.contains(position));
            self.waiting = waiting.map(|(_, calculated)| calculated).collect();
            self.rest();
            if let Some(shortage) = shortage {
                attempts += 1;
                if attempts == ATTEMPTS {
                    return Err(shortage.into());
                }
                self.shared.rollup_signals.rest(ATTEMPT_DELAY);
            }
        }
        Ok(())
    }

    fn take_waiting(&mut self) -> Vec<Calculated> {
        self.waiting_values = 0;
        std::mem::take(&mut self.waiting)
    }

    /// Makes writes of what was calculated, and tells for each of them where its values are from. None has values of
    /// several series, since it is refused as a whole.
    fn prepare(&self) -> Result<(Vec<PreparedWrite>, Vec<usize>), Halt> {
        let (mut writes, mut owners) = (Vec::new(), Vec::new());
        for (owner, calculated) in self.waiting.iter().enumerate() {
            let outputs = self.rule.outputs(&calculated.key.labels);
            let bytes: usize = outputs
                .iter()
                .map(|(_, key)| key.to_string().len() + VALUE_BYTES)
                .sum();
            // With very long names, not even one value of each function fits into a frame.
            let functions = if bytes > MAX_FRAME_BYTES {
                1
            } else {
                outputs.len()
            };
            let periods = (MAX_FRAME_BYTES / bytes).max(1);
            let ended = calculated.ended.iter().map(|&start| (start, None));
            let calculated = calculated.periods.iter();
            let all: Vec<_> = calculated
                .map(|period| (period.start, Some(period)))
                .chain(ended)
                .collect();
            for outputs in outputs.chunks(functions) {
                for periods in all.chunks(periods) {
                    let values = periods.iter().flat_map(|&(start, period)| {
                        outputs.iter().map(move |(function, key)| {
                            let value = period.map_or(f64::from_bits(STALE_MARKER), |period| {
                                value(period, *function)
                            });
                            (key.clone(), Point::new(start, value))
                        })
                    });
                    writes.push(PreparedWrite::batch(values)?);
                    owners.push(owner);
                }
            }
        }
        Ok((writes, owners))
    }

    /// Waits as long as this worked since the last time, while the rollup catches up.
    fn rest(&mut self) {
        let worked = self.since.elapsed();
        if self.is_catching_up && !worked.is_zero() {
            self.shared.rollup_signals.rest(worked);
        }
        self.since = Instant::now();
    }
}

impl Shared {
    /// Returns the time before which values of a rollup can't change anymore.
    fn frozen_time(&self, number: u64) -> i64 {
        let files = self.lock_files();
        let mut progress = files.store.rollups().iter();
        let progress = progress.find(|progress| progress.number == number);
        progress.map_or(i64::MIN, |progress| progress.frozen)
    }
}

fn value(period: &PeriodSummary, function: RollupFunctions) -> f64 {
    #[expect(clippy::cast_precision_loss, reason = "a period never has 2^52 points")]
    let count = period.count as f64;
    match function {
        RollupFunctions::MIN => period.min,
        RollupFunctions::MAX => period.max,
        RollupFunctions::SUM => period.sum,
        // As a query calculates it. Which NaN a division returns depends on the platform.
        RollupFunctions::AVG => {
            let average = period.sum / count;
            if average.is_nan() { f64::NAN } else { average }
        }
        _ => count,
    }
}

/// Returns whether trying again can't help.
fn is_damage(error: &QueryError) -> bool {
    match error {
        QueryError::Corrupt { .. } => true,
        QueryError::Source(error) => error.code() == "CORRUPT",
        _ => false,
    }
}

fn failed(error: QueryError) -> Halt {
    match error {
        QueryError::Cancelled => Halt::Stopped,
        error => Halt::Failed(error.to_string()),
    }
}
