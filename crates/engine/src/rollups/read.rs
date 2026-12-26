//! Queries by the name of a rollup, such as `QUERY cpu:1m … AVG EVERY 3600000`.
//!
//! The periods that the rollup has are read from its values. The later ones are calculated from the points, and so are
//! those that got points since, so that nothing is missing or late. All of it is read from one view.

use std::{
    collections::BTreeMap,
    sync::{Arc, PoisonError},
};

use nova_index::Patterns;
use nova_query::{
    Cancellation, Execution, Function, Limits, Query, QueryError, QueryResult, RollupRead,
    SystemClock, TimeRange,
};
use nova_types::{Selector, SeriesKey};

use super::{RollupFunctions, RollupRule, SERIES_PER_LOCK, late::Late};
use crate::{
    Engine,
    retention::Rules,
    view::{Found, View, Visible, index_error},
};

/// How many times a read by the name of a rollup starts again because rounds of it were recorded, before it keeps them
/// from that.
pub(super) const ATTEMPTS_BETWEEN_ROUNDS: usize = 3;

/// The functions that a query can read, with those that a rollup keeps.
const KEPT: [(Function, RollupFunctions); 4] = [
    (Function::Min, RollupFunctions::MIN),
    (Function::Max, RollupFunctions::MAX),
    (Function::Sum, RollupFunctions::SUM),
    (Function::Count, RollupFunctions::COUNT),
];

impl Engine {
    /// Runs a query whose metric is the name of a rollup.
    pub(crate) fn query_rollup(
        &self,
        rule: &RollupRule,
        selector: &Selector,
        query: &Query,
        limits: &Limits,
        cancellation: &Cancellation,
    ) -> Result<QueryResult, QueryError> {
        // An attempt counts towards the limits from its start, so that a query isn't refused for another one. There is
        // hardly ever a second one, since values have to become visible during the first.
        for attempt in 0.. {
            // A read of many series takes long enough for rounds to be recorded during each attempt. After a few, it
            // keeps them from being recorded while it finds its series, which is short next to a round.
            let waits = attempt >= ATTEMPTS_BETWEEN_ROUNDS;
            if let Some(result) =
                self.try_query_rollup(rule, selector, query, (limits, cancellation), waits)?
            {
                return Ok(result);
            }
        }
        unreachable!("there is no last attempt")
    }

    /// Returns `None` if points were removed in the meantime that this would have needed, or if a round of the rollup
    /// recorded values that this may not have found. If `waits`, no round of it is recorded while it finds them.
    fn try_query_rollup(
        &self,
        rule: &RollupRule,
        selector: &Selector,
        query: &Query,
        (limits, cancellation): (&Limits, &Cancellation),
        waits: bool,
    ) -> Result<Option<QueryResult>, QueryError> {
        // The series with the values are found first, and what the rollup lacks only later. A round can write the first
        // values of a series in between and record that it is done with its points. Then this has neither.
        let recording = waits.then(|| {
            self.shared
                .round_records
                .read()
                .unwrap_or_else(PoisonError::into_inner)
        });
        let rounds = Arc::clone(self.shared.read_memory().recorded_rounds());
        let rounds = rounds.get(&rule.number).copied().unwrap_or(0);
        let width = rule.rollup.width_ms;
        let kept = KEPT
            .iter()
            .filter(|(_, kept)| rule.rollup.functions.contains(*kept));
        let kept: Vec<_> = kept.map(|(function, _)| *function).collect();
        let needed = RollupRead::needs(&rule.rollup.name, width, &kept, query.operation())?;
        let values = KEPT
            .iter()
            .filter(|(function, _)| needed.contains(function));
        let values =
            values.filter_map(|(function, kept)| Some((*function, rule.output(*kept)?.clone())));
        let last_visible = rule.times.last_visible();
        let mut read = RollupRead {
            name: selector.metric.clone(),
            width,
            // Nothing can be seen before a new rollup has caught up.
            boundary: if last_visible == i64::MIN {
                i64::MIN
            } else {
                last_visible.saturating_add(1)
            },
            late: BTreeMap::new(),
            points: rule.rollup.selector.metric.clone(),
            values: values.collect(),
        };
        // The values of each function are series of their own, and the points are one more.
        let wider = Limits {
            max_series: limits.max_series.saturating_mul(read.values.len() + 1),
            ..*limits
        };
        let mut execution = Execution::new(&wider, &SystemClock, cancellation);
        let (stored, calculated) = read.ranges(query.range());
        let mut wanted = Vec::new();
        if let Some(range) = stored {
            for (_, metric) in &read.values {
                let values = Selector {
                    metric: metric.clone(),
                    matchers: selector.matchers.clone(),
                };
                self.find_rollup_series(
                    &values,
                    range,
                    limits.max_series,
                    &mut wanted,
                    &execution,
                )?;
            }
        }
        let late = stored.filter(|_| self.shared.may_have_late(rule, read.boundary));
        let points = match (late, calculated) {
            (Some(late), calculated) => {
                let end = calculated.map_or_else(|| rule.period_end(late.end()), TimeRange::end);
                Some(TimeRange::new(late.start(), end)?)
            }
            (None, calculated) => calculated,
        };
        if let Some(range) = points {
            let mut matchers = rule.rollup.selector.matchers.clone();
            matchers.extend(selector.matchers.iter().cloned());
            let points = Selector {
                metric: read.points.clone(),
                matchers,
            };
            self.find_rollup_series(&points, range, limits.max_series, &mut wanted, &execution)?;
        }
        let is_points = |key: &SeriesKey| key.metric == read.points;
        let mut view = self.capture_for_rollup(rule, wanted, is_points, &mut execution)?;
        drop(recording);
        if lacks_points(&view, rule, last_visible) || view.recorded_rounds(rule.number) != rounds {
            return Ok(None);
        }
        // The rollup keeps its values for another time than the points, so this doesn't look at what has expired.
        view.note_unknown_series(&read.name, query.range(), None);
        if late.is_some() {
            let rules = self.shared.rules.get();
            let late = Late::new(&view, rule, &rules, late, self.shared.now().wall);
            for series in view
                .series()
                .iter()
                .filter(|series| is_points(series.key()))
            {
                execution.check()?;
                let periods = late.of(series, &mut execution)?;
                if !periods.is_empty() {
                    let labels = &series.key().labels;
                    execution.hold_memory(series.key().to_string().len() as u64)?;
                    read.late.insert(labels.clone(), periods);
                }
            }
        }
        let result = self.read_view(&view, |reader| {
            execution.read_rollup(query, &read, limits.max_series, reader)
        });
        result.map(Some)
    }

    /// Captures a view of series, each with the timestamps to read. Those of points also have the points that have
    /// expired but are kept for the rollup.
    pub(super) fn capture_for_rollup(
        &self,
        rule: &RollupRule,
        wanted: Vec<(Arc<SeriesKey>, TimeRange)>,
        is_points: impl Fn(&SeriesKey) -> bool,
        execution: &mut Execution,
    ) -> Result<View, QueryError> {
        #[cfg(test)]
        let _ = self.shared.reach(crate::checkpoint::Stage::RollupRead);
        let cutoffs = self.shared.visible();
        let deletions = self.shared.deletions();
        let rules = self.shared.rules.get();
        let visible = wanted.iter().map(|(key, _)| {
            let mut visible = Visible::new(key, &cutoffs, &deletions);
            if is_points(key) {
                visible.start = visible.start.min(kept_for(rule, &rules, key));
            }
            visible
        });
        let visible: Vec<_> = visible.collect();
        let memory = self.shared.read_memory();
        let mut absent = Vec::new();
        let found = wanted
            .into_iter()
            .zip(visible)
            .filter_map(|((key, range), visible)| {
                let Some(id) = memory.index.id(&key) else {
                    absent.push((key, range, (visible.start, visible.end)));
                    return None;
                };
                Some(Found {
                    id,
                    key: memory.index.shared_key(id)?,
                    visible,
                    range,
                })
            });
        let found: Vec<_> = found.collect();
        let view = View::capture(
            &memory,
            found.into_iter(),
            usize::MAX,
            &deletions,
            execution,
        );
        drop(memory);
        let mut view = view?;
        let absent = absent.iter();
        view.note_lost_series(absent.map(|(key, range, visible)| (&**key, *range, *visible)));
        Ok(view)
    }

    /// Adds the series that a selector selects, each with the timestamps to read.
    fn find_rollup_series(
        &self,
        selector: &Selector,
        range: TimeRange,
        max_series: usize,
        found: &mut Vec<(Arc<SeriesKey>, TimeRange)>,
        execution: &Execution,
    ) -> Result<(), QueryError> {
        let patterns = Patterns::compile(selector).map_err(index_error)?;
        let ids = self
            .shared
            .read_memory()
            .index
            .select_without_patterns(selector);
        let mut count = 0;
        for ids in ids.chunks(SERIES_PER_LOCK) {
            execution.check()?;
            let memory = self.shared.read_memory();
            let keys = ids.iter().filter_map(|&id| memory.index.shared_key(id));
            let keys: Vec<_> = keys.collect();
            // Regular expressions can be slow, so they are compared without the lock.
            drop(memory);
            for key in keys.into_iter().filter(|key| patterns.matches(key)) {
                count += 1;
                if count > max_series {
                    return Err(QueryError::SeriesLimit(max_series));
                }
                found.push((key, range));
            }
        }
        Ok(())
    }
}

/// Returns whether a view lacks points of periods after the last one whose values could be seen shortly before. The
/// values of these periods can be seen now, since they are shown before the points go.
pub(super) fn lacks_points(view: &View, rule: &RollupRule, last_visible: i64) -> bool {
    view.place(rule.number).frozen > last_visible.saturating_add(1)
        && rule.times.last_visible() > last_visible
}

/// Returns the first timestamp of the points that a rollup calculates values from, also if they have expired since:
/// they are kept on disk until it has stored those values. So a period after the stored ones has all its points,
/// as when the rollup calculates it.
pub(super) fn kept_for(rule: &RollupRule, rules: &Rules, key: &SeriesKey) -> i64 {
    rule.first_whole_period(rules.of(key).cutoff(rule.created))
}

#[cfg(test)]
mod tests;
