//! Reading the destination of a rule from one series into another, as clients of Redis do with `TS.RANGE`, `TS.GET`,
//! and `TS.MGET`.
//!
//! As in Redis, every period that has ended has its value at once: a period has ended once the source has a point
//! after it. The values that the rollup hasn't stored yet are calculated from the source, from the same points that it
//! uses, as a query by the name of a rollup does. With `LATEST`, the period of the newest point of the source has a value
//! too, from the points so far.

use std::sync::Arc;

use nova_query::{
    Aggregation, Cancellation, Execution, Function, Incomplete, Limits, Operation, Query,
    QueryError, QueryResult, Selection, SystemClock, TimeRange, WithPoints,
};
use nova_types::{MetricName, Point, SeriesKey};

use super::{RollupFunctions, RollupRule};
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
        let boundary = boundary(&rule);
        let stored =
            TimeRange::new(range.start(), range.end().min(boundary.saturating_sub(1))).ok();
        let first = rule.first_whole_period(range.start());
        let selection = Selection::Series(vec![destination.clone()]);
        let query = Query::new(selection, range, operation.clone())?;
        let (mut result, incomplete) = self.read_destination(
            &rule,
            stored,
            |last| TimeRange::new(first.max(boundary), range.end().min(last)).ok(),
            latest,
            (limits, cancellation),
            |source| Execution::new(limits, &SystemClock, cancellation).run(&query, source),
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
        let boundary = boundary(&rule);
        let stored = TimeRange::new(i64::MIN, boundary.saturating_sub(1)).ok();
        let selection = Selection::Series(vec![destination.clone()]);
        let query = Query::new(
            selection,
            TimeRange::new(i64::MIN, i64::MAX)?,
            Operation::Last(1),
        )?;
        let (result, mut incomplete) = self.read_destination(
            &rule,
            stored,
            |last| TimeRange::new(boundary, last).ok(),
            latest,
            (limits, cancellation),
            |source| Execution::new(limits, &SystemClock, cancellation).run(&query, source),
        )?;
        incomplete.extend(result.incomplete);
        let found = result
            .series
            .into_iter()
            .find(|series| series.key == *destination);
        let newest = found.and_then(|series| series.points.last().cloned());
        Ok(Some((newest, incomplete)))
    }

    /// Calculates the values of the periods that start in the range that `calculated` returns, given the start of the
    /// last period that has a value, and answers with a source that has them after the stored values in `stored`. Those
    /// are read chunk by chunk, as those of any series, so a long history takes no more memory than elsewhere. Returns
    /// the answer and the periods that couldn't be calculated.
    fn read_destination<T>(
        &self,
        rule: &RollupRule,
        stored: Option<TimeRange>,
        calculated: impl Fn(i64) -> Option<TimeRange>,
        latest: bool,
        (limits, cancellation): (&Limits, &Cancellation),
        answer: impl FnOnce(&WithPoints<'_, crate::view::Reader<'_>>) -> Result<T, QueryError>,
    ) -> Result<(T, Vec<Incomplete>), QueryError> {
        let source = rule.source().expect("a rule into one series").clone();
        let destination = rule.destination().expect("a rule into one series");
        let width = rule.rollup.width_ms;
        let read = self.latest(&source, limits, cancellation)?;
        let newest = read.latest;
        // As in Redis, a period has ended once the source has a point after it.
        let last = newest.and_then(|point| {
            let period = rule.period(point.timestamp);
            if latest {
                Some(period)
            } else {
                period.checked_sub(width)
            }
        });
        let calculated = |last| {
            let range = calculated(last)?;
            let start = range.start().max(rule.first_series_period());
            TimeRange::new(start, range.end()).ok()
        };
        // If points of the source can't be read, later ones than the newest may be among them. So the periods after the
        // last one here may have values that nobody can calculate.
        let after = last.map_or(i64::MIN, |last| last.saturating_add(width));
        let unknown = read.incomplete.iter().filter_map(|gap| {
            let wanted = calculated(i64::MAX)?;
            let start = rule.period(gap.range.start()).max(after);
            let end = rule.period(gap.range.end());
            Some(Incomplete {
                series: destination.clone(),
                range: TimeRange::new(start.max(wanted.start()), end.min(wanted.end())).ok()?,
                points: None,
            })
        });
        let unknown: Vec<_> = unknown.collect();
        let calculated = last.and_then(calculated);
        let mut wanted = Vec::new();
        if let Some(range) = stored {
            wanted.push((Arc::new(destination.clone()), range));
        }
        if let Some(range) = calculated {
            let points = TimeRange::new(range.start(), range.end().saturating_add(width - 1))?;
            wanted.push((Arc::new(source.clone()), points));
        }
        let mut execution = Execution::new(limits, &SystemClock, cancellation);
        let view = self.capture_for_rollup(rule, wanted, |key| *key == source, &mut execution)?;
        self.read_view(&view, |reader| {
            let (mut values, mut incomplete) = (Vec::new(), unknown);
            if let Some(range) = calculated {
                let operation = Operation::Aggregate(Aggregation {
                    function: function_of(rule),
                    bucket_width: Some(width),
                    group_by: None,
                });
                let points = TimeRange::new(range.start(), range.end().saturating_add(width - 1))?;
                let selection = Selection::Series(vec![source.clone()]);
                let query = Query::new(selection, points, operation)?;
                let result =
                    Execution::new(limits, &SystemClock, cancellation).run(&query, reader)?;
                // A period that lacks points is left out, as the rollup leaves it out, and said to be missing.
                let gaps: Vec<_> = result
                    .incomplete
                    .iter()
                    .filter(|gap| gap.series == source)
                    .map(|gap| (rule.period(gap.range.start()), rule.period(gap.range.end())))
                    .collect();
                let found = result
                    .series
                    .into_iter()
                    .find(|series| series.key == source);
                values = found
                    .map(|series| series.points)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|point| range.contains(point.timestamp))
                    .filter(|point| {
                        let mut gaps = gaps.iter();
                        !gaps.any(|(start, end)| (*start..=*end).contains(&point.timestamp))
                    })
                    .collect();
                for (start, end) in gaps {
                    incomplete.push(Incomplete {
                        series: destination.clone(),
                        range: TimeRange::new(start, end)?,
                        points: None,
                    });
                }
            }
            let source = WithPoints::new(reader, destination.clone(), &values);
            Ok((answer(&source)?, incomplete))
        })
    }
}

/// Returns the first timestamp after the stored values of a rule. Points of the destination from before the rule are
/// always there, also while it catches up.
fn boundary(rule: &RollupRule) -> i64 {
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
