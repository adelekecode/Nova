//! Computing several functions at once, for values that are stored and combined later.
//!
//! `docs/rfcs/0019-rollups.md` describes what they are for.

use std::collections::BTreeMap;

use nova_types::SeriesKey;

use crate::{
    Aggregation, Explain, Function, Incomplete, Limits, Operation, Query, QueryError, Selection,
    Source, TimeRange,
    aggregate::Needs,
    bucket::Bucket,
    budget::Budget,
    execute::{add_series, find, key_bytes},
};

/// The summaries of several series.
#[derive(Clone, Debug, PartialEq)]
pub struct Summaries {
    /// Series with at least one point, in ascending order of their keys.
    pub series: Vec<SeriesSummaries>,
    /// What this did and what it cost.
    pub explain: Explain,
    /// Points that couldn't be read, so that the periods that have them are missing some.
    pub incomplete: Vec<Incomplete>,
}

/// The summaries of one series.
#[derive(Clone, Debug, PartialEq)]
pub struct SeriesSummaries {
    pub key: SeriesKey,
    /// Periods with at least one point, in ascending order.
    pub periods: Vec<PeriodSummary>,
}

/// What each function returns for one period.
///
/// Several of them can be combined into a longer period: the smallest `min`, the largest `max`, and the
/// sums of `sum` and `count`. The average is the sum of the sums divided by the sum of the counts. An
/// average of averages would be wrong, so there is none here.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PeriodSummary {
    /// The timestamp at which the period starts.
    pub start: i64,
    pub min: f64,
    pub max: f64,
    pub sum: f64,
    pub count: u64,
}

/// Returns a query that reads whole periods, and what all functions need.
pub fn whole_periods(
    selection: Selection,
    touched: TimeRange,
    width: i64,
) -> Result<Query, QueryError> {
    // An average plans chunk statistics only where they have the sum and the count, and the smallest and
    // largest values are always there. `summarize` keeps all of them as it adds points.
    let operation = Operation::Aggregate(Aggregation {
        function: Function::Avg,
        bucket_width: Some(width),
        group_by: None,
    });
    // This also refuses a width without buckets.
    let query = Query::new(selection, touched, operation)?;
    let period = |timestamp| Bucket::containing(timestamp, Some(width), touched);
    let range = TimeRange::new(period(touched.start()).start, period(touched.end()).end)?;
    Query::new(query.selection().clone(), range, query.operation().clone())
}

/// Runs a query that [`whole_periods`] returned.
pub fn summarize<S: Source>(
    query: &Query,
    source: &S,
    limits: &Limits,
    mut budget: Budget,
) -> Result<Summaries, QueryError> {
    let Operation::Aggregate(aggregation) = query.operation() else {
        unreachable!("the query is always an aggregation")
    };
    let found = find(query, source, limits, &mut budget)?;
    let mut results = Vec::new();
    for series in &found {
        let mut rows = BTreeMap::new();
        add_series(
            query,
            aggregation,
            Needs::ALL,
            source,
            series,
            &mut rows,
            &mut budget,
        )?;
        if rows.is_empty() {
            continue;
        }
        budget.hold_memory(key_bytes(&series.0))?;
        budget.hold_memory((rows.len() * size_of::<PeriodSummary>()) as u64)?;
        let periods = rows.into_iter().map(|(start, summary)| PeriodSummary {
            start,
            min: summary.value(Function::Min),
            max: summary.value(Function::Max),
            sum: summary.value(Function::Sum),
            count: summary.count,
        });
        results.push(SeriesSummaries {
            key: series.0.clone(),
            periods: periods.collect(),
        });
    }
    let (explain, incomplete) = budget.answer();
    Ok(Summaries {
        series: results,
        explain,
        incomplete,
    })
}
