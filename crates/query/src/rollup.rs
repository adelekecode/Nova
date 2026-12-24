//! Reading a rollup by its name, from the values that it keeps for each period and from the points of the periods that
//! it doesn't have yet.
//!
//! `docs/rfcs/0019-rollups.md` describes what this means. Each function is combined from the stored values as a query
//! over the points combines its chunks: the smallest minimum, the largest maximum, the sum of the sums, and the sum of
//! the counts. An average is the sum of the sums divided by the sum of the counts.

use std::collections::{BTreeMap, btree_map::Entry};

use nova_types::{LabelSet, MetricName, Point, SeriesKey, Sum};

use crate::{
    Aggregation, Function, Operation, Query, QueryError, QueryResult, Selection, SeriesResult,
    Source, TimeRange,
    aggregate::{Needs, Summary},
    budget::Budget,
    execute::{Parts, ROW_BYTES, add_series_with, find, group_key, key_bytes},
};

/// The functions that a rollup can keep, with their names.
const KEPT: [(Function, &str); 4] = [
    (Function::Min, "MIN"),
    (Function::Max, "MAX"),
    (Function::Sum, "SUM"),
    (Function::Count, "COUNT"),
];

/// What a query by the name of a rollup reads.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RollupRead {
    /// The name, which is also the metric of the results.
    pub name: MetricName,
    /// The length of a period in milliseconds. Periods are aligned to timestamp zero.
    pub width: i64,
    /// Periods that start before this are read from the stored values, except for the `late` ones, and all others from
    /// the points.
    pub boundary: i64,
    /// Periods before the boundary whose stored values lack some points, for the labels of each series that has any: the
    /// starts of the first and the last one of each run, in order and without overlaps. They are calculated from the
    /// points.
    pub late: BTreeMap<LabelSet, Vec<TimeRange>>,
    /// The metric of the points.
    pub points: MetricName,
    /// The metric of the stored values of each function that the query needs.
    pub values: Vec<(Function, MetricName)>,
}

impl RollupRead {
    /// Returns the functions whose stored values a query needs, in the order `MIN`, `MAX`, `SUM`, `COUNT`.
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::NotInRollup`] if the query doesn't ask for a function that can be calculated from what
    /// the rollup keeps, and [`QueryError::RollupBucket`] if its buckets don't consist of whole periods.
    pub fn needs(
        name: &str,
        width: i64,
        kept: &[Function],
        operation: &Operation,
    ) -> Result<Vec<Function>, QueryError> {
        let names = |functions: &[Function]| {
            let names = KEPT
                .iter()
                .filter(|(function, _)| functions.contains(function));
            let names: Vec<_> = names.map(|(_, name)| *name).collect();
            names.join(", ")
        };
        let mut usable = names(kept);
        if [Function::Sum, Function::Count]
            .iter()
            .all(|function| kept.contains(function))
        {
            usable.push_str(", AVG");
        }
        let refuse = |reason: String| {
            Err(QueryError::NotInRollup(format!(
                "{reason}. `{name}` keeps {} for each period, so a query of it can ask for {usable} with EVERY",
                names(kept)
            )))
        };
        let Operation::Aggregate(aggregation) = operation else {
            return refuse("a rollup has no points".to_owned());
        };
        let needed: &[Function] = match aggregation.function {
            Function::Rate => {
                return refuse("a rate can't be calculated from what is kept".to_owned());
            }
            Function::Avg => &[Function::Sum, Function::Count],
            Function::Min => &[Function::Min],
            Function::Max => &[Function::Max],
            Function::Sum => &[Function::Sum],
            Function::Count => &[Function::Count],
        };
        if let Some(missing) = needed.iter().find(|function| !kept.contains(function)) {
            return refuse(format!("{} isn't kept", names(&[*missing])));
        }
        if let Some(every) = aggregation.bucket_width
            && every % width != 0
        {
            return Err(QueryError::RollupBucket {
                name: name.to_owned(),
                width,
            });
        }
        Ok(needed.to_vec())
    }

    /// Returns the timestamps of the stored values that a query over a range reads, and those of the points from which
    /// it calculates the later periods. A period counts if it starts in the range, and then as a whole, so the points
    /// can go on after the range.
    #[must_use]
    pub fn ranges(&self, range: TimeRange) -> (Option<TimeRange>, Option<TimeRange>) {
        let offset = range.start().rem_euclid(self.width);
        let first = if offset == 0 {
            Some(range.start())
        } else {
            range.start().checked_add(self.width - offset)
        };
        let Some(first) = first.filter(|first| *first <= range.end()) else {
            return (None, None);
        };
        let stored = if self.boundary > first {
            TimeRange::new(first, range.end().min(self.boundary - 1)).ok()
        } else {
            None
        };
        let start = first.max(self.boundary);
        // The last period ends after the range.
        let end_offset = range.end().rem_euclid(self.width);
        let end = range.end().saturating_add(self.width - 1 - end_offset);
        let calculated = if start <= range.end() {
            TimeRange::new(start, end).ok()
        } else {
            None
        };
        (stored, calculated)
    }
}

/// Which part of a rollup a series has.
#[derive(Clone, Copy)]
enum Part {
    Points,
    Values(Function),
}

/// Runs a query by the name of a rollup, whose selection lists the series of the points and of the values. The
/// operation must be one that [`RollupRead::needs`] accepted.
pub fn read_rollup<S: Source>(
    query: &Query,
    read: &RollupRead,
    max_series: usize,
    source: &S,
    limits: &crate::Limits,
    mut budget: Budget,
) -> Result<QueryResult, QueryError> {
    let Operation::Aggregate(aggregation) = query.operation() else {
        unreachable!("RollupRead::needs refuses everything else")
    };
    let found = find(query, source, limits, &mut budget)?;
    let sources = by_source(found.iter().map(|(key, _)| key), read);
    if sources.len() > max_series {
        return Err(QueryError::SeriesLimit(max_series));
    }
    let (stored, calculated) = read.ranges(query.range());
    let nothing_late = Vec::new();
    let mut groups: BTreeMap<SeriesKey, BTreeMap<i64, Summary>> = BTreeMap::new();
    for (labels, parts) in sources {
        let mut late = read.late.get(&labels).unwrap_or(&nothing_late).clone();
        let key = SeriesKey::new(read.name.clone(), labels);
        let rows = match groups.entry(group_key(&key, aggregation.group_by.as_deref())) {
            Entry::Occupied(group) => group.into_mut(),
            Entry::Vacant(group) => {
                budget.hold_memory(key_bytes(group.key()))?;
                group.insert(BTreeMap::new())
            }
        };
        let reading = Reading {
            query,
            aggregation,
            source,
            found: &found,
        };
        let (points, values): (Vec<_>, Vec<_>) = parts
            .into_iter()
            .partition(|(part, _)| matches!(part, Part::Points));
        if let Some(range) = calculated {
            for &(part, position) in &points {
                reading.add(part, position, &[range], rows, &mut budget)?;
            }
        }
        let Some(stored) = stored else {
            continue;
        };
        late = within(late, stored);
        if !late.is_empty() {
            let own = reading.calculate(&points, &mut late, read.width, &mut budget)?;
            merge(rows, own, &mut budget)?;
        }
        let ranges = without(stored, late.clone());
        // An average needs the sum and the count of the same periods. If those of one can't all be read, the
        // others of the same time are left out too: the answer says that it lacks them, but its number is right.
        let mut own = BTreeMap::new();
        let reported = budget.incomplete.len();
        for &(part, position) in &values {
            reading.add(part, position, &ranges, &mut own, &mut budget)?;
        }
        if aggregation.function == Function::Avg && budget.incomplete.len() > reported {
            let gaps: Vec<_> = budget.incomplete[reported..]
                .iter()
                .map(|gap| gap.range)
                .chain(late)
                .collect();
            let ranges = without(stored, gaps);
            forget(&mut own, &mut budget);
            let said = budget.incomplete.len();
            for &(part, position) in &values {
                reading.add(part, position, &ranges, &mut own, &mut budget)?;
            }
            // What is missing was said in the first pass.
            budget.incomplete.truncate(said);
        }
        merge(rows, own, &mut budget)?;
    }
    let function = aggregation.function;
    let series = groups.into_iter().filter(|(_, rows)| !rows.is_empty());
    let series = series.map(|(key, rows)| SeriesResult {
        key,
        points: rows
            .into_iter()
            .map(|(timestamp, summary)| Point::new(timestamp, summary.value(function)))
            .collect(),
    });
    Ok(QueryResult {
        series: series.collect(),
        explain: budget.explain,
        incomplete: budget.incomplete,
    })
}

/// Returns the series of the points and of the values, by the labels of the series that they come from.
fn by_source<'k>(
    keys: impl Iterator<Item = &'k SeriesKey>,
    read: &RollupRead,
) -> BTreeMap<LabelSet, Vec<(Part, usize)>> {
    let mut sources: BTreeMap<LabelSet, Vec<(Part, usize)>> = BTreeMap::new();
    for (position, key) in keys.enumerate() {
        let part = if key.metric == read.points {
            Part::Points
        } else {
            let mut values = read.values.iter();
            match values.find(|(_, metric)| *metric == key.metric) {
                Some((function, _)) => Part::Values(*function),
                None => continue,
            }
        };
        sources
            .entry(key.labels.clone())
            .or_default()
            .push((part, position));
    }
    sources
}

/// What a query by name reads its parts with.
struct Reading<'a, S: Source> {
    query: &'a Query,
    aggregation: &'a Aggregation,
    source: &'a S,
    found: &'a [(SeriesKey, S::Series)],
}

impl<S: Source> Reading<'_, S> {
    /// Calculates periods from the points, by the starts of the first and the last one of each run. Those whose points
    /// can't all be read are taken out of the runs, since their stored values have more points than what is left.
    fn calculate(
        &self,
        points: &[(Part, usize)],
        late: &mut Vec<TimeRange>,
        width: i64,
        budget: &mut Budget,
    ) -> Result<BTreeMap<i64, Summary>, QueryError> {
        let whole = |late: &[TimeRange]| -> Vec<_> {
            let ends = |run: &TimeRange| run.end().saturating_add(width - 1);
            let runs = late.iter();
            runs.filter_map(|run| TimeRange::new(run.start(), ends(run)).ok())
                .collect()
        };
        let mut rows = BTreeMap::new();
        let reported = budget.incomplete.len();
        for &(part, position) in points {
            self.add(part, position, &whole(late), &mut rows, budget)?;
        }
        if budget.incomplete.len() == reported {
            return Ok(rows);
        }
        let period = |time: i64| time.saturating_sub(time.rem_euclid(width));
        let gaps = budget.incomplete[reported..].iter();
        let gaps = gaps.filter_map(|gap| {
            let end = period(gap.range.end()).saturating_add(width - 1);
            TimeRange::new(period(gap.range.start()), end).ok()
        });
        let gaps: Vec<_> = gaps.collect();
        let runs = late.iter();
        let runs = runs.flat_map(|&run| without(run, gaps.clone()));
        *late = runs
            .filter_map(|run| TimeRange::new(run.start(), period(run.end())).ok())
            .collect();
        forget(&mut rows, budget);
        let said = budget.incomplete.len();
        for &(part, position) in points {
            self.add(part, position, &whole(late), &mut rows, budget)?;
        }
        budget.incomplete.truncate(said);
        Ok(rows)
    }

    /// Adds what one part has in some ranges, which are in ascending order and don't overlap, to rows.
    fn add(
        &self,
        part: Part,
        position: usize,
        ranges: &[TimeRange],
        rows: &mut BTreeMap<i64, Summary>,
        budget: &mut Budget,
    ) -> Result<(), QueryError> {
        let (function, convert): (_, fn(Summary) -> Summary) = match part {
            Part::Points => (self.aggregation.function, |summary| summary),
            Part::Values(Function::Min) => (Function::Min, only_min),
            Part::Values(Function::Max) => (Function::Max, only_max),
            Part::Values(Function::Sum) => (Function::Sum, only_sum),
            Part::Values(_) => (Function::Sum, counted),
        };
        let aggregation = Aggregation {
            function,
            bucket_width: self.aggregation.bucket_width,
            group_by: None,
        };
        for &range in ranges {
            let operation = Operation::Aggregate(aggregation.clone());
            let part_query = Query::new(Selection::Series(Vec::new()), range, operation)?;
            let parts = Parts {
                start: Some(self.query.range().start()),
                convert,
            };
            add_series_with(
                &part_query,
                &aggregation,
                Needs::of(function),
                parts,
                self.source,
                &self.found[position],
                rows,
                budget,
            )?;
        }
        Ok(())
    }
}

/// Leaves out rows, which counted towards the limits.
fn forget(rows: &mut BTreeMap<i64, Summary>, budget: &mut Budget) {
    let count = rows.len() as u64;
    budget.explain.points_returned -= count;
    budget.release_memory(count * ROW_BYTES);
    rows.clear();
}

/// Adds rows, which counted towards the limits already, to those of a group.
fn merge(
    rows: &mut BTreeMap<i64, Summary>,
    own: BTreeMap<i64, Summary>,
    budget: &mut Budget,
) -> Result<(), QueryError> {
    for (timestamp, summary) in own {
        match rows.entry(timestamp) {
            Entry::Occupied(mut row) => {
                row.get_mut().merge(&summary)?;
                budget.explain.points_returned -= 1;
                budget.release_memory(ROW_BYTES);
            }
            Entry::Vacant(row) => {
                row.insert(summary);
            }
        }
    }
    Ok(())
}

/// Returns the parts of some ranges that lie in another one.
fn within(ranges: Vec<TimeRange>, range: TimeRange) -> Vec<TimeRange> {
    let parts = ranges.into_iter().filter_map(|part| {
        TimeRange::new(part.start().max(range.start()), part.end().min(range.end())).ok()
    });
    parts.collect()
}

/// Returns what is left of a range without some others.
fn without(range: TimeRange, mut gaps: Vec<TimeRange>) -> Vec<TimeRange> {
    gaps.sort_by_key(|gap| gap.start());
    let mut left = Vec::new();
    let mut start = Some(range.start());
    for gap in gaps {
        let Some(from) = start else {
            break;
        };
        if gap.start() > from {
            left.extend(TimeRange::new(from, (gap.start() - 1).min(range.end())).ok());
        }
        start = gap.end().checked_add(1).map(|after| from.max(after));
    }
    if let Some(from) = start.filter(|from| *from <= range.end()) {
        left.extend(TimeRange::new(from, range.end()).ok());
    }
    left
}

/// What stored minimums add to a row. They don't say how many points there were.
fn only_min(summary: Summary) -> Summary {
    Summary {
        count: 0,
        max: f64::NAN,
        sum: Sum::default(),
        ..summary
    }
}

fn only_max(summary: Summary) -> Summary {
    Summary {
        count: 0,
        min: f64::NAN,
        sum: Sum::default(),
        ..summary
    }
}

fn only_sum(summary: Summary) -> Summary {
    Summary {
        count: 0,
        min: f64::NAN,
        max: f64::NAN,
        ..summary
    }
}

/// What stored counts add to a row: their sum is the number of points.
fn counted(summary: Summary) -> Summary {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "counts are whole numbers below 2^53, and their sums are exact"
    )]
    let count = summary.sum.value() as u64;
    Summary {
        count,
        min: f64::NAN,
        max: f64::NAN,
        sum: Sum::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(boundary: i64) -> RollupRead {
        RollupRead {
            name: MetricName::new("cpu:1m").unwrap(),
            width: 60,
            boundary,
            late: BTreeMap::new(),
            points: MetricName::new("cpu").unwrap(),
            values: Vec::new(),
        }
    }

    fn range(start: i64, end: i64) -> TimeRange {
        TimeRange::new(start, end).unwrap()
    }

    #[test]
    fn periods_count_if_they_start_in_the_range_and_then_as_a_whole() {
        let cases = [
            (180, (30, 299), Some((60, 179)), Some((180, 299))),
            (180, (30, 250), Some((60, 179)), Some((180, 299))),
            (180, (60, 120), Some((60, 120)), None),
            (i64::MIN, (30, 250), None, Some((60, 299))),
            (60, (60, 60), None, Some((60, 119))),
            (180, (61, 100), None, None),
            (
                180,
                (i64::MIN, i64::MAX),
                Some((i64::MIN + 8, 179)),
                Some((180, i64::MAX)),
            ),
        ];
        for (boundary, (start, end), stored, calculated) in cases {
            let pair = |range: Option<TimeRange>| range.map(|range| (range.start(), range.end()));
            let (found_stored, found_calculated) = read(boundary).ranges(range(start, end));
            assert_eq!(
                (pair(found_stored), pair(found_calculated)),
                (stored, calculated),
                "{boundary} {start} {end}"
            );
        }
    }

    #[test]
    fn gaps_are_cut_out_of_a_range() {
        let cut = |gaps: &[(i64, i64)]| {
            let gaps = gaps.iter().map(|&(start, end)| range(start, end)).collect();
            let left = without(range(0, 100), gaps);
            left.iter()
                .map(|range| (range.start(), range.end()))
                .collect::<Vec<_>>()
        };
        assert_eq!(cut(&[]), [(0, 100)]);
        assert_eq!(cut(&[(60, 60), (10, 20)]), [(0, 9), (21, 59), (61, 100)]);
        assert_eq!(cut(&[(-5, 0), (100, 200)]), [(1, 99)]);
        assert_eq!(cut(&[(i64::MIN, 50), (40, i64::MAX)]), []);
    }

    #[test]
    fn only_what_is_kept_can_be_asked_for() {
        let aggregate = |function, bucket_width| {
            Operation::Aggregate(Aggregation {
                function,
                bucket_width,
                group_by: None,
            })
        };
        let all = [Function::Min, Function::Max, Function::Sum, Function::Count];
        let needs =
            |kept: &[Function], operation| RollupRead::needs("cpu:1m", 60, kept, &operation);
        assert_eq!(
            needs(&all, aggregate(Function::Avg, Some(120))).unwrap(),
            [Function::Sum, Function::Count]
        );
        assert_eq!(
            needs(&all, aggregate(Function::Max, None)).unwrap(),
            [Function::Max]
        );
        let code = |kept: &[Function], operation| needs(kept, operation).unwrap_err().code();
        assert_eq!(
            code(&all, aggregate(Function::Max, Some(90))),
            "INVALID_BUCKET"
        );
        assert_eq!(code(&all, aggregate(Function::Rate, None)), "NOT_IN_ROLLUP");
        assert_eq!(code(&all, Operation::Points), "NOT_IN_ROLLUP");
        assert_eq!(
            code(&[Function::Sum], aggregate(Function::Avg, None)),
            "NOT_IN_ROLLUP"
        );
        let message = needs(&[Function::Min, Function::Sum], Operation::First(1))
            .unwrap_err()
            .to_string();
        assert_eq!(
            message,
            "a rollup has no points. `cpu:1m` keeps MIN, SUM for each period, so a query of it can ask for MIN, SUM with \
             EVERY"
        );
    }
}
