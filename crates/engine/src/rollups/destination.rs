//! Reading the destination of a rule from one series into another, as clients of Redis do with `TS.RANGE`, `TS.GET`,
//! and `TS.MGET`.
//!
//! As in Redis, every period that has ended has its value at once: a period has ended once the source has a point
//! after it, whatever the timestamps of its points and of those of other series are. The values that the rollup hasn't
//! stored yet, or that lack points which came since, are calculated from the source, from the same points that it uses, as
//! a query by the name of a rollup does. With `LATEST`, the period of the newest point of the source has a value too, from
//! the points so far.

use std::sync::Arc;

use nova_query::{
    Aggregation, Cancellation, Execution, Function, Incomplete, Limits, Operation, Query,
    QueryError, QueryResult, Selection, SystemClock, TimeRange, WithPoints,
};
use nova_types::{MetricName, Point, SeriesKey};

use super::{
    RollupFunctions, RollupRule,
    late::{Late, Run, joined},
    read::lacks_points,
};
use crate::Engine;

/// The newest value of a destination, if it has one, and what it may lack.
pub type Newest = (Option<Point>, Vec<Incomplete>);

/// The rules from one series into another that a series is part of, as `TS.INFO` shows them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SeriesRules {
    /// The series whose values this one has.
    pub source: Option<SeriesKey>,
    /// The rules whose source this one is, in the order in which they were made.
    pub destinations: Vec<SeriesRule>,
}

/// A rule from one series into another.
#[derive(Clone, Debug, PartialEq)]
pub struct SeriesRule {
    pub destination: SeriesKey,
    /// The length of a period in milliseconds.
    pub width_ms: i64,
    pub function: Function,
}

impl Engine {
    /// Returns the rules from one series into another that a series is part of.
    #[must_use]
    pub fn rules_of_series(&self, key: &SeriesKey) -> SeriesRules {
        let rules = self.shared.rules.get();
        let mut found = SeriesRules::default();
        for rule in rules.rollups().active() {
            let (Some(source), Some(destination)) = (rule.source(), rule.destination()) else {
                continue;
            };
            if destination == key {
                found.source = Some(source.clone());
            }
            if source == key {
                found.destinations.push(SeriesRule {
                    destination: destination.clone(),
                    width_ms: rule.rollup.width_ms,
                    function: function_of(rule),
                });
            }
        }
        found
    }

    /// Returns how long the points of a series are kept.
    #[must_use]
    pub fn retention_of(&self, key: &SeriesKey) -> nova_types::Retention {
        self.shared.rules.get().of(key)
    }

    /// Returns the metrics with the values of a rollup, given its name, which no series has. Returns nothing for any
    /// other name, also for the destination of a rule from one series into another.
    #[must_use]
    pub fn metrics_of_rollup(&self, name: &str) -> Vec<MetricName> {
        let Ok(name) = MetricName::new(name) else {
            return Vec::new();
        };
        let rules = self.shared.rules.get();
        let rule = rules.rollups().named(&name);
        let metrics = rule.filter(|rule| rule.destination().is_none());
        metrics.map_or_else(Vec::new, |rule| rule.metrics().cloned().collect())
    }

    /// Returns whether a series is the destination of a rule from one series into another.
    #[must_use]
    pub fn is_rule_destination(&self, key: &SeriesKey) -> bool {
        self.destination_rule(key).is_some()
    }

    fn destination_rule(&self, key: &SeriesKey) -> Option<Arc<RollupRule>> {
        let rules = self.shared.rules.get();
        let rule = rules.rollups().output_of(key)?;
        rule.destination().is_some().then(|| Arc::clone(rule))
    }

    /// Runs a query of the destination of a rule from one series into another, over its stored values and those of
    /// the periods that have ended since, which are calculated from the source. With `latest`, the period of the newest
    /// point of the source counts too. Returns `None` if the series isn't such a destination.
    ///
    /// # Errors
    ///
    /// Returns an error if the query can't be answered, as [`Engine::query`] does.
    pub fn query_destination(
        &self,
        destination: &SeriesKey,
        range: TimeRange,
        operation: &Operation,
        latest: bool,
        limits: &Limits,
        cancellation: &Cancellation,
    ) -> Result<Option<QueryResult>, QueryError> {
        let Some(rule) = self.destination_rule(destination) else {
            return Ok(None);
        };
        let selection = Selection::Series(vec![destination.clone()]);
        let query = Query::new(selection, range, operation.clone())?;
        let (mut result, incomplete) = self.read_destination(
            &rule,
            range,
            latest,
            (limits, cancellation),
            |run, source| run.run(&query, source),
        )?;
        result.incomplete.extend(incomplete);
        Ok(Some(result))
    }

    /// Returns the newest value of the destination of a rule, as [`Engine::query_destination`] would find it. Returns
    /// `None` if the series isn't such a destination.
    ///
    /// # Errors
    ///
    /// Returns an error if the series can't be read, as [`Engine::query`] does.
    pub fn latest_of_destination(
        &self,
        destination: &SeriesKey,
        latest: bool,
        limits: &Limits,
        cancellation: &Cancellation,
    ) -> Result<Option<Newest>, QueryError> {
        let Some(rule) = self.destination_rule(destination) else {
            return Ok(None);
        };
        let range = TimeRange::new(i64::MIN, i64::MAX)?;
        let selection = Selection::Series(vec![destination.clone()]);
        let query = Query::new(selection, range, Operation::Last(1))?;
        let (result, mut incomplete) = self.read_destination(
            &rule,
            range,
            latest,
            (limits, cancellation),
            |run, source| run.run(&query, source),
        )?;
        incomplete.extend(result.incomplete);
        let found = result
            .series
            .into_iter()
            .find(|series| series.key == *destination);
        let newest = found.and_then(|series| series.points.last().cloned());
        Ok(Some((newest, incomplete)))
    }

    /// Finds what the destination of a rule has for the periods that start in a range, and answers with a source that has
    /// it: the stored values, which are read chunk by chunk, as those of any series, so that a long history takes no more
    /// memory than elsewhere, and the values that are calculated instead. Those count toward the limits of the answer.
    /// Returns the answer and the periods that couldn't be calculated.
    fn read_destination<T>(
        &self,
        rule: &RollupRule,
        range: TimeRange,
        latest: bool,
        (limits, cancellation): (&Limits, &Cancellation),
        answer: impl FnOnce(
            Execution<'_>,
            &WithPoints<'_, crate::view::Reader<'_>>,
        ) -> Result<T, QueryError>,
    ) -> Result<(T, Vec<Incomplete>), QueryError> {
        let source = rule.source().expect("a rule into one series").clone();
        let destination = rule.destination().expect("a rule into one series");
        let width = rule.rollup.width_ms;
        // Each attempt counts towards the limits from its start, as in [`Engine::query_rollup`].
        let (read, first_new, late, view, mut execution) = loop {
            let read = self.latest(&source, limits, cancellation)?;
            let last_visible = rule.times.last_visible();
            let boundary = boundary(rule);
            let first = rule.first_whole_period(range.start());
            let first = first.max(rule.first_series_period());
            let stored =
                TimeRange::new(range.start(), range.end().min(boundary.saturating_sub(1))).ok();
            let first_new = first.max(boundary);
            let late = stored.filter(|_| self.shared.may_have_late(rule, boundary));
            // Without a point that has not expired, some can still wait for the rollup, and the newest of them is needed.
            let (start, end) = match (&read.latest, late) {
                (None, _) => (first, i64::MAX),
                (Some(_), Some(_)) => (first, range.end()),
                (Some(_), None) => (first_new, range.end()),
            };
            let mut wanted = Vec::new();
            if let Some(range) = stored {
                wanted.push((Arc::new(destination.clone()), range));
            }
            if let Ok(range) = TimeRange::new(start, rule.period_end(end)) {
                wanted.push((Arc::new(source.clone()), range));
            }
            let mut execution = Execution::new(limits, &SystemClock, cancellation);
            let view =
                self.capture_for_rollup(rule, wanted, |key| *key == source, &mut execution)?;
            // Otherwise, points were removed in the meantime that this would have needed.
            if !lacks_points(&view, rule, last_visible) {
                break (read, first_new, late, view, execution);
            }
        };
        let rules = self.shared.rules.get();
        let now = self.shared.now().wall;
        self.read_view(&view, |reader| {
            let newest = match &read.latest {
                Some(point) => Some(point.timestamp),
                None => newest_of(&source, reader, &mut execution)?,
            };
            let late = Late::new(&view, rule, &rules, late, now);
            // As in Redis, a period has ended once the source has a point after it. One whose points are partly gone
            // has too, since its value stays as it is.
            let open = newest.map(|newest| rule.period(newest));
            let open = open.filter(|open| *open >= late.first_known(&source));
            let last = if latest || open.is_none() {
                newest.map(|newest| rule.period(newest))
            } else {
                open.and_then(|open| open.checked_sub(width))
            };

            // Those that have points which the rollup lacks, and all those that it can't have yet.
            let mut runs = Vec::new();
            let mut views = view.series().iter();
            if let Some(series) = views.find(|series| *series.key() == source) {
                let late = late.of(series, &mut execution)?;
                runs.extend(late.iter().map(|run| (run.start(), run.end())));
            }
            runs.push((first_new, rule.period(range.end())));
            let runs = runs.into_iter().filter_map(|(first, until)| {
                let until = until.min(last?);
                (first <= until).then_some((first, until))
            });

            let runs = joined(runs.collect(), width);
            let whole = late.whole(&runs);
            let (mut values, gaps) = calculate(rule, &source, &whole, reader, &mut execution)?;
            // A period that lacks points keeps its stored value, or is left out, as the rollup leaves it out. The
            // answer says that something is missing.
            let mut replaced = late.without(&runs, &gaps);
            values.retain(|point| {
                let run = replaced.partition_point(|(_, last)| *last < point.timestamp);
                replaced
                    .get(run)
                    .is_some_and(|(first, _)| *first <= point.timestamp)
            });
            let mut incomplete = Vec::new();
            for (start, end) in gaps {
                incomplete.push(missing(destination, start, end)?);
            }
            if !latest && let Some(open) = open {
                replaced.push((open, open));
            }
            // If points of the source can't be read, later ones than the newest may be among them. So the periods after
            // the last one here may have values that nobody can calculate.
            let after = last.map_or(i64::MIN, |last| last.saturating_add(width));
            for gap in &read.incomplete {
                let start = rule.period(gap.range.start()).max(after).max(first_new);
                let end = rule.period(gap.range.end()).min(range.end());
                if start <= end {
                    incomplete.push(missing(destination, start, end)?);
                }
            }

            let replaced = joined(replaced, width).into_iter();
            let replaced = replaced.filter_map(|(first, last)| TimeRange::new(first, last).ok());
            let source = WithPoints::new(reader, destination.clone(), &values, replaced.collect());
            Ok((answer(execution, &source)?, incomplete))
        })
    }
}

/// Returns the timestamp of the newest point of a series that a view has, also if it has expired.
fn newest_of(
    series: &SeriesKey,
    reader: &crate::view::Reader<'_>,
    execution: &mut Execution<'_>,
) -> Result<Option<i64>, QueryError> {
    let selection = Selection::Series(vec![series.clone()]);
    let range = TimeRange::new(i64::MIN, i64::MAX)?;
    let query = Query::new(selection, range, Operation::Last(1))?;
    let (found, _) = execution.run_first(&query, &[range], reader)?;
    let found = found.into_iter().find(|found| found.key == *series);
    Ok(found.and_then(|found| Some(found.points.last()?.timestamp)))
}

/// Calculates the values of periods from the points of a source, given the timestamps of each run of them, in order.
/// Returns them with the periods that lack points, of which there can be values too.
fn calculate(
    rule: &RollupRule,
    source: &SeriesKey,
    runs: &[TimeRange],
    reader: &crate::view::Reader<'_>,
    execution: &mut Execution<'_>,
) -> Result<(Vec<Point>, Vec<Run>), QueryError> {
    let (Some(first), Some(last)) = (runs.first(), runs.last()) else {
        return Ok((Vec::new(), Vec::new()));
    };
    let operation = Operation::Aggregate(Aggregation {
        function: function_of(rule),
        bucket_width: Some(rule.rollup.width_ms),
        group_by: None,
    });
    let selection = Selection::Series(vec![source.clone()]);
    let range = TimeRange::new(first.start(), last.end())?;
    let query = Query::new(selection, range, operation)?;
    let (found, incomplete) = execution.run_first(&query, runs, reader)?;
    let gaps = incomplete.iter().filter(|gap| gap.series == *source);
    let gaps = gaps.map(|gap| (rule.period(gap.range.start()), rule.period(gap.range.end())));
    let found = found.into_iter().find(|series| series.key == *source);
    let values = found.map(|series| series.points).unwrap_or_default();
    Ok((values, gaps.collect()))
}

fn missing(destination: &SeriesKey, start: i64, end: i64) -> Result<Incomplete, QueryError> {
    Ok(Incomplete {
        series: destination.clone(),
        range: TimeRange::new(start, end)?,
        points: None,
    })
}

/// Returns the first timestamp after the stored values of a rule. Points of the destination from before the rule are
/// always there, also while it catches up.
pub(super) fn boundary(rule: &RollupRule) -> i64 {
    let last_visible = rule.times.last_visible();
    let last_visible = last_visible.max(rule.first_series_period().saturating_sub(1));
    // Nothing can be seen before a new rollup has caught up.
    if last_visible == i64::MIN {
        i64::MIN
    } else {
        last_visible.saturating_add(1)
    }
}

/// Returns the one function of a rule into one series.
fn function_of(rule: &RollupRule) -> Function {
    let functions = rule.rollup.functions;
    if functions.contains(RollupFunctions::AVG) {
        Function::Avg
    } else if functions.contains(RollupFunctions::MIN) {
        Function::Min
    } else if functions.contains(RollupFunctions::MAX) {
        Function::Max
    } else if functions.contains(RollupFunctions::SUM) {
        Function::Sum
    } else {
        Function::Count
    }
}
