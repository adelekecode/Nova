//! All functions in one pass, and combining their results into longer periods.

use std::{cell::Cell, rc::Rc};

use nova_query::{
    Aggregation, Cancellation, Execution, Function, Limits, Operation, PeriodSummary, Query,
    QueryError, SeriesResult, Summaries, TimeRange,
};
use nova_types::{MetricName, Point, Selector, SeriesKey};
use proptest::{collection::vec, option, prelude::*, sample::select};

use crate::{
    properties::{CENTERS, exact_sum, range, series},
    reference,
    support::{
        TestChunk, TestClock, TestSeries, TestSource, aggregation, printed, query, run, selector,
    },
};

const ALL: (i64, i64) = (i64::MIN, i64::MAX);

fn summarize_with(
    source: &TestSource,
    (start, end): (i64, i64),
    width: i64,
    limits: &Limits,
) -> Result<Summaries, QueryError> {
    let (clock, cancellation) = (TestClock::new(), Cancellation::new());
    let touched = TimeRange::new(start, end).unwrap();
    Execution::new(limits, &clock, &cancellation).summarize(selector(), touched, width, source)
}

fn summarize(source: &TestSource, touched: (i64, i64), width: i64) -> Summaries {
    summarize_with(source, touched, width, &Limits::default()).unwrap()
}

/// Summarizes the points of one series, without labels.
fn periods(points: &[(i64, f64)], touched: (i64, i64), width: i64) -> Vec<PeriodSummary> {
    let source = TestSource::single(vec![TestChunk::new(points)]);
    let mut series = summarize(&source, touched, width).series;
    assert!(series.len() <= 1);
    series.pop().map_or(Vec::new(), |series| series.periods)
}

fn period(start: i64, [min, max, sum]: [f64; 3], count: u64) -> PeriodSummary {
    PeriodSummary {
        start,
        min,
        max,
        sum,
        count,
    }
}

/// The functions whose results are stored.
const STORED: [(&str, Function); 4] = [
    ("min", Function::Min),
    ("max", Function::Max),
    ("sum", Function::Sum),
    ("count", Function::Count),
];

#[expect(clippy::cast_precision_loss, reason = "the counts are small")]
const fn stored_value(period: &PeriodSummary, function: Function) -> f64 {
    match function {
        Function::Min => period.min,
        Function::Max => period.max,
        Function::Sum => period.sum,
        Function::Count => period.count as f64,
        Function::Avg | Function::Rate => unreachable!(),
    }
}

fn stored_metric(name: &str) -> MetricName {
    MetricName::new(format!("requests:{name}")).unwrap()
}

/// Stores summaries as a rollup does: one series for each function, with a point for each period.
fn store(summaries: &Summaries) -> TestSource {
    let series = summaries.series.iter().flat_map(|series| {
        STORED.map(|(name, function)| {
            let points = series.periods.iter();
            let points: Vec<_> = points
                .map(|period| (period.start, stored_value(period, function)))
                .collect();
            let key = SeriesKey::new(stored_metric(name), series.key.labels.clone());
            (key, vec![TestChunk::new(&points).with_statistics()])
        })
    });
    TestSource::new(series.collect())
}

/// Answers a query for longer periods or for groups from stored summaries, with ordinary queries only.
fn combine(
    source: &TestSource,
    (start, end): (i64, i64),
    function: Function,
    width: Option<i64>,
    group_by: Option<&Vec<String>>,
) -> Vec<SeriesResult> {
    let ask = |name, function| {
        let selector = Selector {
            metric: stored_metric(name),
            matchers: Vec::new(),
        };
        let operation = Operation::Aggregate(Aggregation {
            function,
            bucket_width: width,
            group_by: group_by.cloned(),
        });
        let range = TimeRange::new(start, end).unwrap();
        run(&Query::new(selector, range, operation).unwrap(), source).series
    };
    match function {
        Function::Min => ask("min", Function::Min),
        Function::Max => ask("max", Function::Max),
        Function::Sum => ask("sum", Function::Sum),
        Function::Count => ask("count", Function::Sum),
        Function::Avg => {
            let mut sums = ask("sum", Function::Sum);
            let counts = ask("count", Function::Sum);
            assert_eq!(sums.len(), counts.len());
            for (sums, counts) in sums.iter_mut().zip(counts) {
                assert_eq!(sums.key.labels, counts.key.labels);
                assert_eq!(sums.points.len(), counts.points.len());
                for (sum, count) in sums.points.iter_mut().zip(counts.points) {
                    assert_eq!(sum.timestamp, count.timestamp);
                    sum.value /= count.value;
                }
            }
            sums
        }
        Function::Rate => unreachable!(),
    }
}

/// Results without the metric, which a rollup changes.
fn without_metric(series: &[SeriesResult]) -> String {
    let series: Vec<_> = series
        .iter()
        .map(|series| (&series.key.labels, &series.points))
        .collect();
    printed(&series)
}

/// The first and last timestamp of the periods that a range touches.
fn whole((start, end): (i64, i64), width: i64) -> (i64, i64) {
    let clamp =
        |timestamp: i128| i64::try_from(timestamp.clamp(i64::MIN.into(), i64::MAX.into())).unwrap();
    let number = |timestamp: i64| i128::from(timestamp).div_euclid(i128::from(width));
    let width = i128::from(width);
    (
        clamp(number(start) * width),
        clamp((number(end) + 1) * width - 1),
    )
}

#[test]
fn each_period_has_every_function() {
    let points = [(-1, 4.0), (0, 1.5), (3, -2.0), (9, 1.0), (30, 7.0)];
    // Nothing is said about the periods from 10 to 29, which have no points.
    let expected = [
        period(-10, [4.0, 4.0, 4.0], 1),
        period(0, [-2.0, 1.5, 0.5], 3),
        period(30, [7.0, 7.0, 7.0], 1),
    ];
    assert_eq!(periods(&points, ALL, 10), expected);
    assert_eq!(periods(&points, (10, 29), 10), []);
    assert_eq!(periods(&points, (40, 50), 10), []);
}

/// So that a rollup can leave out the periods that miss points.
#[test]
fn points_that_cant_be_read_are_named() {
    let mut source = TestSource::single(vec![
        TestChunk::new(&[(1, 1.0), (12, 1.0)]),
        TestChunk::new(&[(2, 2.0), (35, 2.0)]),
    ]);
    source.lost = vec![(0, 0)];
    let summaries = summarize(&source, ALL, 10);
    let lost = summaries
        .incomplete
        .iter()
        .map(|lost| (lost.range.start(), lost.range.end()));
    assert_eq!(lost.collect::<Vec<_>>(), [(1, 12)]);
    let periods = &summaries.series[0].periods;
    assert_eq!(
        periods
            .iter()
            .map(|period| period.start)
            .collect::<Vec<_>>(),
        [0, 30]
    );
}

/// A summary of a part of a period would later be taken for all of it.
#[test]
fn periods_are_never_cut() {
    let points = [(0, 1.0), (9, 2.0), (10, 4.0), (19, 8.0), (20, 16.0)];
    let first = period(0, [1.0, 2.0, 3.0], 2);
    let second = period(10, [4.0, 8.0, 12.0], 2);
    assert_eq!(periods(&points, (5, 5), 10), [first]);
    assert_eq!(periods(&points, (9, 10), 10), [first, second]);
    assert_eq!(periods(&points, (10, 19), 10), [second]);
}

#[test]
fn the_ends_of_the_timeline_have_periods_too() {
    let (first, last) = (i64::MIN, i64::MAX);
    let points = [(first, 1.0), (first + 1, 2.0), (last, 4.0)];
    // The first and the last period are shorter than the others.
    let expected = [
        period(first, [1.0, 2.0, 3.0], 2),
        period(last - last % 1000, [4.0, 4.0, 4.0], 1),
    ];
    assert_eq!(periods(&points, ALL, 1000), expected);
    assert_eq!(periods(&points, (first, first), 1000), expected[..1]);
    assert_eq!(periods(&points, (last, last), 1000), expected[1..]);

    // With the widest periods there are, the first and the last one only have one timestamp.
    let expected = [
        period(first, [1.0, 1.0, 1.0], 1),
        period(first + 1, [2.0, 2.0, 2.0], 1),
        period(last, [4.0, 4.0, 4.0], 1),
    ];
    assert_eq!(periods(&points, ALL, i64::MAX), expected);
    assert_eq!(periods(&points, (0, last), i64::MAX), expected[2..]);
}

#[test]
fn special_values_follow_the_rules_for_queries() {
    let nan = f64::from_bits(0xFFF8_0000_0000_1234);
    let infinity = f64::INFINITY;
    for (values, [min, max, sum], count) in [
        // NaN counts, and makes the sum NaN. Other values still have a minimum and a maximum.
        (vec![1.0, nan, 3.0], [1.0, 3.0, f64::NAN], 3),
        (vec![nan, nan], [f64::NAN; 3], 2),
        (vec![infinity, 1.0], [1.0, infinity, infinity], 2),
        (
            vec![infinity, -infinity],
            [-infinity, infinity, f64::NAN],
            2,
        ),
        (vec![0.0, -0.0], [-0.0, 0.0, 0.0], 2),
        (vec![1.0, 1e100, 1.0, -1e100], [-1e100, 1e100, 2.0], 4),
    ] {
        let points: Vec<_> = (0..).zip(values).collect();
        let [found] = periods(&points, ALL, 100)[..] else {
            panic!("expected one period")
        };
        assert_eq!(printed(&found), printed(&period(0, [min, max, sum], count)));
        // Every NaN has the same bits, whatever was written, so a rollup stores the same on every platform.
        for value in [found.min, found.max, found.sum] {
            assert!(!value.is_nan() || value.to_bits() == f64::NAN.to_bits());
        }
    }
}

#[test]
fn statistics_replace_reading_a_chunk_of_one_period() {
    let reads = Rc::new(Cell::new(0));
    let chunk = |start| TestChunk::new(&[(start, 1.0), (start + 5, 2.0)]).with_statistics();
    // The last one is in two periods.
    let mut source = TestSource::single(vec![chunk(0), chunk(10), chunk(27)]);
    let counter = Rc::clone(&reads);
    source.on_read = Box::new(move || counter.set(counter.get() + 1));
    let found = summarize(&source, ALL, 10);
    assert_eq!(reads.get(), 1);
    assert_eq!(found.explain.chunks_from_statistics, 2);
    let counts = found.series[0].periods.iter().map(|period| period.count);
    assert_eq!(counts.collect::<Vec<_>>(), [2, 2, 1, 1]);

    // Without a sum, the points are needed.
    for chunk in &mut source.series[0].1 {
        chunk.statistics.as_mut().unwrap().sum = None;
    }
    let again = summarize(&source, ALL, 10);
    assert_eq!(reads.get(), 4);
    assert_eq!(again.series, found.series);
}

#[test]
fn a_width_has_to_be_positive() {
    let source = TestSource::single(vec![TestChunk::new(&[(0, 1.0)])]);
    for width in [0, -1, i64::MIN] {
        let error = summarize_with(&source, ALL, width, &Limits::default()).unwrap_err();
        assert_eq!(error.code(), "INVALID_BUCKET");
    }
}

/// The one case in which a combined sum isn't close to the sum of the points. Once a total is infinite, it
/// stays so, and which totals there are depends on the periods.
#[test]
fn a_total_beyond_the_largest_float_can_depend_on_the_periods() {
    let points = [(0, 1e308), (10, 1e308), (11, -1e308)];
    let source = TestSource::single(vec![TestChunk::new(&points)]);
    let sum = |width| aggregation(Function::Sum, Some(width));
    let direct = run(&query(ALL, sum(100)), &source).series;
    assert_eq!(direct[0].points, [Point::new(0, f64::INFINITY)]);

    let stored = store(&summarize(&source, ALL, 10));
    let combined = combine(&stored, ALL, Function::Sum, Some(100), None);
    assert_eq!(combined[0].points, [Point::new(0, 1e308)]);
}

/// Random data, a range, a width, and how many of these periods are in a longer one.
fn scenario() -> impl Strategy<Value = (Vec<TestSeries>, (i64, i64), i64, i64)> {
    let width = prop_oneof![8 => 1_i64..40, 1 => Just(i64::MAX / 8)];
    let data = select(CENTERS.to_vec()).prop_flat_map(|center| (series(center), range(center)));
    (data, width, 1_i64..8)
        .prop_map(|((series, range), width, times)| (series, range, width, times))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(500))]

    /// One pass has the same results as a query for each function.
    #[test]
    fn one_pass_agrees_with_each_query((series, touched, width, _) in scenario()) {
        let source = TestSource::new(series.clone());
        let found = summarize(&source, touched, width);
        for (_, function) in STORED {
            let direct = query(whole(touched, width), aggregation(function, Some(width)));
            let points = found.series.iter().map(|series| SeriesResult {
                key: series.key.clone(),
                points: series.periods.iter().map(|period| {
                    Point::new(period.start, stored_value(period, function))
                }).collect(),
            });
            let points: Vec<_> = points.collect();
            prop_assert_eq!(printed(&points), printed(&reference::run(&direct, &series)));
            prop_assert_eq!(printed(&points), printed(&run(&direct, &source).series));
        }
    }

    /// Stored results can be combined into longer periods and groups, and give what the points would. That holds
    /// for a range that cuts the longer periods too, as long as it doesn't cut the stored ones.
    #[test]
    fn combining_agrees_with_the_points(
        (series, touched, width, times) in scenario(),
        with_width in any::<bool>(),
        group_by in option::of(select(vec![vec![], vec!["region".to_owned()], vec!["rack".to_owned()]])),
    ) {
        let stored = store(&summarize(&TestSource::new(series.clone()), touched, width));
        let range = whole(touched, width);
        let longer = with_width.then_some(width * times);
        for function in [Function::Min, Function::Max, Function::Sum, Function::Count, Function::Avg] {
            let direct = Operation::Aggregate(Aggregation {
                function,
                bucket_width: longer,
                group_by: group_by.clone(),
            });
            let expected = reference::run(&query(range, direct), &series);
            let combined = combine(&stored, range, function, longer, group_by.as_ref());
            prop_assert_eq!(without_metric(&combined), without_metric(&expected), "{:?}", function);
        }
    }

    /// Each stored sum has been rounded once more, which must not matter, however many there are.
    #[test]
    fn combined_sums_and_averages_are_precise(
        values in vec(-1e6_f64..1e6, 1..200),
        width in 1_i64..20,
        chunk_len in 1_usize..20,
        with_statistics in any::<bool>(),
    ) {
        let points: Vec<(i64, f64)> = (0..).zip(values.iter().copied()).collect();
        let chunks = points.chunks(chunk_len).map(|points| {
            let chunk = TestChunk::new(points);
            if with_statistics { chunk.with_statistics() } else { chunk }
        });
        let stored = store(&summarize(&TestSource::single(chunks.collect()), ALL, width));
        let combined = |function| combine(&stored, ALL, function, None, None)[0].points[0].value;

        let magnitude: f64 = values.iter().map(|value| value.abs()).sum();
        let tolerance = 3.0 * f64::EPSILON * magnitude;
        let count = f64::from(u32::try_from(values.len()).unwrap());
        let exact = exact_sum(&values);
        prop_assert!((combined(Function::Sum) - exact).abs() <= tolerance);
        prop_assert!((combined(Function::Avg) - exact / count).abs() <= tolerance / count + f64::EPSILON * (exact / count).abs());
    }

    /// Nothing is left out because of a limit, and what this reports to have used is what it needs.
    #[test]
    fn limits_apply_as_for_queries((series, touched, width, _) in scenario()) {
        let source = TestSource::new(series);
        let found = summarize(&source, touched, width);
        let used = &found.explain;
        let periods: usize = found.series.iter().map(|series| series.periods.len()).sum();
        prop_assert_eq!(used.points_returned, periods as u64);
        let enough = Limits {
            max_series: source.series.len(),
            max_points_scanned: used.points_scanned,
            max_result_points: used.points_returned,
            max_memory_bytes: used.peak_memory_bytes,
            ..Limits::default()
        };
        let again = summarize_with(&source, touched, width, &enough).unwrap();
        prop_assert_eq!(printed(&again), printed(&found));
        let less = [
            Limits { max_series: enough.max_series.saturating_sub(1), ..enough },
            Limits { max_points_scanned: enough.max_points_scanned.saturating_sub(1), ..enough },
            Limits { max_result_points: enough.max_result_points.saturating_sub(1), ..enough },
            Limits { max_memory_bytes: enough.max_memory_bytes.saturating_sub(1), ..enough },
        ];
        for limits in less {
            prop_assert_eq!(summarize_with(&source, touched, width, &limits).is_ok(), limits == enough);
        }
    }
}
