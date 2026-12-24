//! Each rule in `docs/rfcs/0002-query-semantics.md`, with the values worked out by hand.

use nova_query::{Aggregation, Function, Operation, Query, QueryError, TimeRange};
use nova_types::{LabelMatcher, MatchKind, Selector, SeriesKey};

use crate::support::{
    TestChunk, TestSource, aggregation, grouped, key, only_points, pairs, printed, query, run,
    run_with, selector,
};

/// Aggregates the values of one chunk, with and without its statistics, into one value.
fn aggregate_values(function: Function, values: &[f64]) -> f64 {
    let points: Vec<(i64, f64)> = (0..).zip(values.iter().copied()).collect();
    let chunk = TestChunk::new(&points);
    let query = query((0, 100), aggregation(function, None));
    let scanned = only_points(run(&query, &TestSource::single(vec![chunk.clone()])));
    let from_statistics = only_points(run(
        &query,
        &TestSource::single(vec![chunk.with_statistics()]),
    ));
    assert_eq!(printed(&scanned), printed(&from_statistics));
    assert_eq!(scanned[0].0, 0);
    scanned[0].1
}

#[track_caller]
fn assert_same(actual: f64, expected: f64) {
    assert_eq!(printed(&actual), printed(&expected));
}

#[test]
fn newer_chunks_replace_points_of_older_ones() {
    let source = TestSource::single(vec![
        TestChunk::new(&[(1, 1.0), (2, 2.0), (3, 3.0), (5, 5.0)]),
        TestChunk::new(&[(2, 20.0), (4, 40.0)]),
        TestChunk::new(&[(2, 200.0), (5, 500.0)]),
    ]);

    let all = only_points(run(&query((1, 5), Operation::Points), &source));
    let expected = [(1, 1.0), (2, 200.0), (3, 3.0), (4, 40.0), (5, 500.0)];
    assert_eq!(all, expected);

    let last = only_points(run(&query((1, 5), Operation::Last(4)), &source));
    assert_eq!(last, expected[1..]);
}

#[test]
fn ranges_include_both_ends() {
    let source = TestSource::single(vec![TestChunk::new(&[
        (1, 1.0),
        (2, 2.0),
        (3, 3.0),
        (4, 4.0),
    ])]);
    let points = |range, operation| only_points(run(&query(range, operation), &source));

    assert_eq!(points((2, 3), Operation::Points), [(2, 2.0), (3, 3.0)]);
    assert_eq!(points((2, 3), Operation::Last(1)), [(3, 3.0)]);
    assert_eq!(points((2, 3), Operation::Last(9)), [(2, 2.0), (3, 3.0)]);
    assert_eq!(points((4, 4), Operation::Points), [(4, 4.0)]);
}

#[test]
fn series_without_points_in_range_are_left_out() {
    let source = TestSource::new(vec![
        (key(&[("host", "a")]), vec![TestChunk::new(&[(5, 1.0)])]),
        // This chunk spans the range without having a point in it.
        (
            key(&[("host", "b")]),
            vec![TestChunk::new(&[(0, 1.0), (9, 1.0)])],
        ),
        (key(&[("host", "c")]), Vec::new()),
    ]);
    for operation in [
        Operation::Points,
        Operation::Last(2),
        aggregation(Function::Count, None),
        grouped(Function::Count, Some(5), &["host"]),
    ] {
        let result = run(&query((4, 6), operation), &source);
        assert_eq!(result.series.len(), 1);
        assert_eq!(result.series[0].key, key(&[("host", "a")]));
        assert_eq!(result.explain.series_considered, 3);
    }
}

#[test]
fn buckets_are_aligned_to_zero_and_omitted_when_empty() {
    let source = TestSource::single(vec![TestChunk::new(&[
        (-11, 1.0),
        (-10, 2.0),
        (-1, 3.0),
        (0, 4.0),
        (9, 5.0),
        (10, 6.0),
        (45, 7.0),
    ])]);

    let sums = |range| {
        only_points(run(
            &query(range, aggregation(Function::Sum, Some(10))),
            &source,
        ))
    };

    let expected = [(-20, 1.0), (-10, 5.0), (0, 9.0), (10, 6.0), (40, 7.0)];
    assert_eq!(sums((-100, 100)), expected);
    // Bucket timestamps do not depend on the range, even if it starts inside a bucket.
    assert_eq!(sums((-5, 5)), [(-10, 3.0), (0, 4.0)]);
}

#[test]
fn without_buckets_the_result_is_at_the_start_of_the_range() {
    let source = TestSource::single(vec![TestChunk::new(&[(7, 1.0), (8, 2.0)])]);
    let result = run(&query((-3, 100), aggregation(Function::Avg, None)), &source);
    assert_eq!(only_points(result), [(-3, 1.5)]);
}

#[test]
fn buckets_end_at_the_limits_of_the_timeline() {
    // Neither limit is a multiple of 10, so both buckets are cut short.
    let source = TestSource::single(vec![TestChunk::new(&[
        (i64::MIN, 1.0),
        (i64::MIN + 7, 2.0),
        (i64::MIN + 8, 4.0),
        (i64::MAX - 8, 8.0),
        (i64::MAX - 7, 16.0),
        (i64::MAX, 32.0),
    ])]);
    let sums = |width| {
        only_points(run(
            &query(
                (i64::MIN, i64::MAX),
                aggregation(Function::Sum, Some(width)),
            ),
            &source,
        ))
    };

    assert_eq!(
        sums(10),
        [
            (i64::MIN, 3.0),
            (i64::MIN + 8, 4.0),
            (i64::MAX - 17, 8.0),
            (i64::MAX - 7, 48.0),
        ]
    );
    assert_eq!(
        sums(i64::MAX),
        [
            (i64::MIN, 1.0),
            (i64::MIN + 1, 6.0),
            (0, 24.0),
            (i64::MAX, 32.0),
        ]
    );
}

#[test]
fn only_min_and_max_ignore_nan() {
    let values = [3.0, f64::NAN, -2.0];
    assert_same(aggregate_values(Function::Min, &values), -2.0);
    assert_same(aggregate_values(Function::Max, &values), 3.0);
    assert_same(aggregate_values(Function::Count, &values), 3.0);
    assert_same(aggregate_values(Function::Sum, &values), f64::NAN);
    assert_same(aggregate_values(Function::Avg, &values), f64::NAN);
    assert_same(aggregate_values(Function::Rate, &values), f64::NAN);

    let values = [f64::NAN, -f64::NAN];
    assert_same(aggregate_values(Function::Min, &values), f64::NAN);
    assert_same(aggregate_values(Function::Max, &values), f64::NAN);
    assert_same(aggregate_values(Function::Count, &values), 2.0);
}

#[test]
fn infinities_and_zeros_follow_ieee_754() {
    let values = [f64::INFINITY, 1.0, 2.0];
    assert_same(aggregate_values(Function::Min, &values), 1.0);
    assert_same(aggregate_values(Function::Max, &values), f64::INFINITY);
    assert_same(aggregate_values(Function::Sum, &values), f64::INFINITY);
    assert_same(aggregate_values(Function::Avg, &values), f64::INFINITY);

    let values = [f64::INFINITY, f64::NEG_INFINITY];
    assert_same(aggregate_values(Function::Min, &values), f64::NEG_INFINITY);
    assert_same(aggregate_values(Function::Sum, &values), f64::NAN);

    for values in [[0.0, -0.0], [-0.0, 0.0]] {
        assert_same(aggregate_values(Function::Min, &values), -0.0);
        assert_same(aggregate_values(Function::Max, &values), 0.0);
        assert_same(aggregate_values(Function::Sum, &values), 0.0);
    }
}

#[test]
fn sums_compensate_for_rounding_but_can_overflow() {
    let values = [1.0, 1e100, 1.0, -1e100];
    assert_same(aggregate_values(Function::Sum, &values), 2.0);
    assert_same(aggregate_values(Function::Avg, &values), 0.5);
    assert_same(aggregate_values(Function::Sum, &[0.1; 10]), 1.0);

    let values = [f64::MAX, f64::MAX, -f64::MAX];
    assert_same(aggregate_values(Function::Sum, &values), f64::INFINITY);
}

#[test]
fn rates_treat_a_decrease_as_a_restart_from_zero() {
    let source = TestSource::single(vec![TestChunk::new(&[
        (0, 10.0),
        (1_000, 14.0),
        // The counter restarted and has counted 3 since.
        (2_000, 3.0),
        (4_000, 8.0),
    ])]);
    let result = run(
        &query((0, 9_999), aggregation(Function::Rate, None)),
        &source,
    );
    assert_eq!(only_points(result), [(0, 3.0)]);
}

#[test]
fn rates_use_only_points_within_a_bucket() {
    let source = TestSource::single(vec![TestChunk::new(&[
        (0, 0.0),
        (500, 1.0),
        // The increase from 1 to 100 crosses the edge between two buckets.
        (1_000, 100.0),
        (1_250, 101.0),
        // A single point has no rate.
        (2_000, 200.0),
    ])]);
    let rates = |range, width| run(&query(range, aggregation(Function::Rate, width)), &source);

    let result = rates((0, 9_999), Some(1_000));
    assert_eq!(only_points(result.clone()), [(0, 2.0), (1_000, 4.0)]);
    assert_eq!(result.explain.points_returned, 2);
    // Points before the range do not count either.
    assert!(rates((2_000, 9_999), None).series.is_empty());
}

#[test]
fn rates_cover_the_longest_possible_time_span() {
    let source = TestSource::single(vec![TestChunk::new(&[
        (i64::MIN, 0.0),
        (i64::MAX, 2_f64.powi(64)),
    ])]);
    let result = run(
        &query((i64::MIN, i64::MAX), aggregation(Function::Rate, None)),
        &source,
    );
    assert_eq!(only_points(result), [(i64::MIN, 1_000.0)]);
}

#[test]
fn groups_combine_series_by_the_labels_they_have() {
    let chunk = |points: &[(i64, f64)]| vec![TestChunk::new(points)];
    let source = TestSource::new(vec![
        (
            key(&[("host", "c"), ("region", "eu")]),
            chunk(&[(0, 4.0), (1_000, 8.0)]),
        ),
        (
            key(&[("host", "a"), ("region", "eu")]),
            chunk(&[(0, 1.0), (2_000, 3.0)]),
        ),
        (
            key(&[("host", "b"), ("region", "af")]),
            chunk(&[(0, 16.0), (500, 16.0)]),
        ),
        (key(&[("host", "d")]), chunk(&[(5_000, 32.0)])),
    ]);
    let groups = |function, width, labels: &[&str]| -> Vec<_> {
        run(
            &query((0, 9_999), grouped(function, width, labels)),
            &source,
        )
        .series
        .into_iter()
        .map(|series| (series.key, pairs(&series.points)))
        .collect()
    };

    // The group without the label comes first because its key is smallest.
    assert_eq!(
        groups(Function::Sum, None, &["region"]),
        [
            (key(&[]), vec![(0, 32.0)]),
            (key(&[("region", "af")]), vec![(0, 32.0)]),
            (key(&[("region", "eu")]), vec![(0, 16.0)]),
        ]
    );
    // An average weighs every point equally, not every series.
    assert_eq!(
        groups(Function::Avg, Some(5_000), &[]),
        [(key(&[]), vec![(0, 8.0), (5_000, 32.0)])]
    );
    // The rates are 4, 1, and 0, and the last series has none.
    assert_eq!(
        groups(Function::Rate, None, &[]),
        [(key(&[]), vec![(0, 5.0)])]
    );
    assert_eq!(
        groups(Function::Max, None, &["region", "host"])[0],
        (key(&[("host", "a"), ("region", "eu")]), vec![(0, 3.0)])
    );
}

/// Segments can have names that clients can't send yet. Grouping takes some of their labels.
#[test]
fn series_with_longer_names_can_be_grouped() {
    let long = "x".repeat(10_000);
    let stored = |labels: &[(&str, &str)]| SeriesKey::from_stored("requests", labels).unwrap();
    let chunk = || vec![TestChunk::new(&[(1, 2.0)])];
    let source = TestSource::new(vec![
        (stored(&[("a.b", "1"), ("host", &long)]), chunk()),
        (stored(&[("a.b", "2"), ("host", &long)]), chunk()),
        (stored(&[("a.b", "2"), ("host", "two\nlines")]), chunk()),
    ]);
    let query = query((0, 9), grouped(Function::Sum, None, &["host"]));
    let found = run(&query, &source).series.into_iter();
    let found: Vec<_> = found
        .map(|series| (series.key, pairs(&series.points)))
        .collect();
    let expected = [
        (stored(&[("host", "two\nlines")]), vec![(0, 2.0)]),
        (stored(&[("host", &long)]), vec![(0, 4.0)]),
    ];
    assert_eq!(found, expected);
}

#[test]
fn counts_that_do_not_fit_are_an_error() {
    let mut chunk = TestChunk::new(&[(0, 1.0)]).with_statistics();
    (chunk.first_timestamp, chunk.last_timestamp) = (i64::MIN, i64::MAX);
    chunk.count = u64::MAX;
    let source = TestSource::new(vec![
        (key(&[("host", "a")]), vec![chunk.clone()]),
        (key(&[("host", "b")]), vec![chunk]),
    ]);
    let count = |operation| {
        let query = query((i64::MIN, i64::MAX), operation);
        run_with(&query, &source, &nova_query::Limits::default())
    };

    let separate = count(aggregation(Function::Count, None)).unwrap();
    // The nearest number that a value can represent.
    assert_same(separate.series[0].points[0].value, 2_f64.powi(64));
    let error = count(grouped(Function::Count, None, &[])).unwrap_err();
    assert_eq!(error.code(), "COUNT_OVERFLOW");
}

#[test]
fn the_source_decides_which_series_match() {
    let source = TestSource::new(
        ["a", "b"]
            .map(|host| (key(&[("host", host)]), vec![TestChunk::new(&[(1, 1.0)])]))
            .to_vec(),
    );
    let run_matcher = |kind| {
        let matcher = LabelMatcher {
            name: "host".into(),
            kind,
            value: "b".into(),
        };
        let selector = Selector {
            matchers: vec![matcher],
            ..selector()
        };
        let range = TimeRange::new(0, 9).unwrap();
        let query = Query::new(selector, range, Operation::Points).unwrap();
        run_with(&query, &source, &nova_query::Limits::default())
    };

    let result = run_matcher(MatchKind::Equal).unwrap();
    assert_eq!(result.series.len(), 1);
    assert_eq!(result.series[0].key, key(&[("host", "b")]));
    // Errors keep the code and message the source gave them.
    let error = run_matcher(MatchKind::Regex).unwrap_err();
    assert_eq!(error.code(), "UNSUPPORTED");
    assert_eq!(error.to_string(), "only equality is supported");
}

#[test]
fn invalid_queries_are_rejected() {
    let code = |result: Result<Query, QueryError>| result.unwrap_err().code();
    let range = TimeRange::new(0, 0).unwrap();
    let with_operation = |operation| Query::new(selector(), range, operation);
    let with_groups = |labels: &[&str]| with_operation(grouped(Function::Sum, None, labels));

    assert_eq!(TimeRange::new(1, 0).unwrap_err().code(), "INVALID_RANGE");
    assert_eq!(code(with_operation(Operation::Last(0))), "INVALID_LAST");
    for width in [0, -1, i64::MIN] {
        let operation = Operation::Aggregate(Aggregation {
            function: Function::Sum,
            bucket_width: Some(width),
            group_by: None,
        });
        assert_eq!(code(with_operation(operation)), "INVALID_BUCKET");
    }
    // Any text is a name of a label, but not an empty one.
    assert_eq!(code(with_groups(&["host", ""])), "INVALID_GROUPING");
    assert_eq!(code(with_groups(&["a", "b", "a"])), "INVALID_GROUPING");
    assert!(with_groups(&["b", "a"]).is_ok());

    let selector = Selector {
        matchers: vec![LabelMatcher {
            name: String::new(),
            kind: MatchKind::Exists,
            value: String::new(),
        }],
        ..selector()
    };
    assert_eq!(
        code(Query::new(selector, range, Operation::Points)),
        "INVALID_MATCHER"
    );
}
