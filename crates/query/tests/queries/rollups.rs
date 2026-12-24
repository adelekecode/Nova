//! Queries by the name of a rollup, which read stored values of some periods and points of the others.

use nova_query::{
    Cancellation, Execution, Function, Limits, Query, RollupRead, Selection, TimeRange,
};
use nova_types::{LabelSet, MetricName, SeriesKey};

use crate::support::{TestChunk, TestClock, TestSource, aggregation, only_points};

fn metric(name: &str) -> MetricName {
    MetricName::new(name).unwrap()
}

fn key(name: &str) -> SeriesKey {
    SeriesKey::new(metric(name), LabelSet::default())
}

/// One chunk for each value, so that each period can be lost on its own.
fn values(name: &str, values: &[(i64, f64)]) -> (SeriesKey, Vec<TestChunk>) {
    let chunks = values.iter().map(|value| TestChunk::new(&[*value]));
    (key(name), chunks.collect())
}

/// Periods of a minute, stored before 180, with sums and counts, and points after.
fn source() -> TestSource {
    let mut source = TestSource::new(vec![
        (key("cpu"), vec![TestChunk::new(&[(180, 1.0), (190, 3.0)])]),
        values("cpu:1m:sum", &[(0, 10.0), (60, 20.0), (120, 30.0)]),
        values("cpu:1m:count", &[(0, 2.0), (60, 4.0), (120, 6.0)]),
    ]);
    source.finds_all = true;
    source
}

fn average(source: &TestSource, every: Option<i64>) -> nova_query::QueryResult {
    let read = RollupRead {
        name: metric("cpu:1m"),
        width: 60,
        boundary: 180,
        points: metric("cpu"),
        values: vec![
            (Function::Sum, metric("cpu:1m:sum")),
            (Function::Count, metric("cpu:1m:count")),
        ],
    };
    let selector = "cpu:1m".parse().unwrap();
    let range = TimeRange::new(0, 239).unwrap();
    let query = Query::new(
        Selection::Matching(selector),
        range,
        aggregation(Function::Avg, every),
    )
    .unwrap();
    let (limits, clock, cancellation) = (Limits::default(), TestClock::new(), Cancellation::new());
    let execution = Execution::new(&limits, &clock, &cancellation);
    execution.read_rollup(&query, &read, 100, source).unwrap()
}

#[test]
fn an_average_only_uses_periods_whose_sum_and_count_were_both_read() {
    let whole = average(&source(), None);
    assert!(whole.incomplete.is_empty());
    assert_eq!(only_points(whole), [(0, 64.0 / 14.0)]);
    // The count of the second minute is lost, and then its sum: either way, the minute is left out as a whole.
    for lost in [(2, 1), (1, 1)] {
        let mut source = source();
        source.lost = vec![lost];
        let result = average(&source, None);
        let [missing] = &result.incomplete[..] else {
            panic!("{lost:?}: {:?}", result.incomplete);
        };
        assert_eq!(
            (missing.range.start(), missing.range.end()),
            (60, 60),
            "{lost:?}"
        );
        assert_eq!(only_points(result), [(0, 44.0 / 10.0)], "{lost:?}");
        let by_minute = average(&source, Some(60));
        assert_eq!(
            only_points(by_minute),
            [(0, 5.0), (120, 5.0), (180, 2.0)],
            "{lost:?}"
        );
    }
}

/// A rollup read adds up chunks stored as runs to the same bits as their points, in what it reads of the stored
/// values and of the points.
#[test]
fn rollups_give_the_same_results_from_runs() {
    let repeated = |value: f64, times: std::ops::Range<i64>, every: i64| -> Vec<(i64, f64)> {
        times
            .step_by(usize::try_from(every).unwrap())
            .map(|time| (time, value))
            .collect()
    };
    let make = |runs: bool| {
        let mut source = TestSource::new(vec![
            (
                key("cpu"),
                vec![TestChunk::new(&repeated(0.1, 180..240, 2))],
            ),
            (
                key("cpu:1m:sum"),
                vec![TestChunk::new(&repeated(0.3, 0..180, 60))],
            ),
            (
                key("cpu:1m:count"),
                vec![TestChunk::new(&repeated(3.0, 0..180, 60))],
            ),
            (
                key("cpu:1m:min"),
                vec![TestChunk::new(&repeated(0.1, 0..180, 60))],
            ),
            (
                key("cpu:1m:max"),
                vec![TestChunk::new(&repeated(0.1, 0..180, 60))],
            ),
        ]);
        source.finds_all = true;
        source.runs = runs;
        source
    };
    let read = RollupRead {
        name: metric("cpu:1m"),
        width: 60,
        boundary: 180,
        points: metric("cpu"),
        values: [Function::Sum, Function::Count, Function::Min, Function::Max]
            .map(|function| {
                let name = format!("cpu:1m:{}", format!("{function:?}").to_lowercase());
                (function, metric(&name))
            })
            .to_vec(),
    };
    let (without, with) = (make(false), make(true));
    let functions = [
        Function::Sum,
        Function::Avg,
        Function::Count,
        Function::Min,
        Function::Max,
    ];
    for function in functions {
        for every in [None, Some(60), Some(120)] {
            let query = Query::new(
                Selection::Matching("cpu:1m".parse().unwrap()),
                TimeRange::new(0, 239).unwrap(),
                aggregation(function, every),
            )
            .unwrap();
            let (limits, clock, cancellation) =
                (Limits::default(), TestClock::new(), Cancellation::new());
            let [points, runs] = [&without, &with].map(|source| {
                let execution = Execution::new(&limits, &clock, &cancellation);
                let result = execution.read_rollup(&query, &read, 100, source).unwrap();
                format!("{:?}", result.series)
            });
            assert_eq!(runs, points, "{function:?} every {every:?}");
        }
    }
}
