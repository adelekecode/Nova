//! Answers without the points that can't be read, which say what they lack.

use nova_query::{Function, Incomplete, Operation, TimeRange};

use crate::support::{TestChunk, TestSource, aggregation, key, only_points, query, run};

fn range(start: i64, end: i64) -> TimeRange {
    TimeRange::new(start, end).unwrap()
}

fn incomplete(start: i64, end: i64, points: Option<u64>) -> Incomplete {
    Incomplete {
        series: key(&[]),
        range: range(start, end),
        points,
    }
}

#[test]
fn a_lost_chunk_is_left_out_and_named() {
    let mut source = TestSource::single(vec![
        TestChunk::new(&[(1, 1.0), (3, 1.0)]),
        TestChunk::new(&[(5, 2.0), (6, 2.0), (9, 2.0)]),
    ]);
    source.lost = vec![(0, 1)];
    let result = run(&query((0, 8), Operation::Points), &source);
    assert_eq!(result.explain.chunks_lost, 1);
    // Only the time within the range is missing.
    assert_eq!(result.incomplete, [incomplete(5, 8, Some(3))]);
    assert_eq!(only_points(result), [(1, 1.0), (3, 1.0)]);

    let result = run(&query((0, 50), aggregation(Function::Sum, None)), &source);
    assert_eq!(result.incomplete, [incomplete(5, 9, Some(3))]);
    assert_eq!(only_points(result), [(0, 2.0)]);
    // Not if the query doesn't need it.
    let result = run(&query((0, 3), Operation::Points), &source);
    assert_eq!(
        (result.incomplete, result.explain.chunks_lost),
        (Vec::new(), 0)
    );
}

/// The statistics of a chunk still answer what they can.
#[test]
fn statistics_of_a_lost_chunk_are_still_used() {
    let mut source = TestSource::single(vec![
        TestChunk::new(&[(0, 1.0), (9, 2.0)]).with_statistics(),
    ]);
    source.lost = vec![(0, 0)];
    let result = run(
        &query((0, 50), aggregation(Function::Sum, Some(10))),
        &source,
    );
    assert_eq!(
        (result.explain.chunks_lost, &result.incomplete[..]),
        (0, &[][..])
    );
    assert_eq!(only_points(result), [(0, 3.0)]);
}

/// The newer value of a point is lost with its chunk, so the older one shows, and the answer says so.
#[test]
fn an_older_value_can_show_instead() {
    let mut source = TestSource::single(vec![
        TestChunk::new(&[(5, 1.0)]),
        TestChunk::new(&[(5, 2.0)]),
    ]);
    source.lost = vec![(0, 1)];
    let result = run(&query((0, 10), Operation::Points), &source);
    assert_eq!(result.incomplete, [incomplete(5, 5, Some(1))]);
    assert_eq!(only_points(result), [(5, 1.0)]);
}

#[test]
fn what_a_source_misses_is_named_within_the_range() {
    let mut source = TestSource::single(vec![TestChunk::new(&[(1, 1.0)])]);
    source.missing = vec![vec![
        (range(-5, 4), None),
        (range(20, 30), Some(7)),
        (range(4, 4), Some(1)),
    ]];
    let result = run(&query((0, 10), Operation::Points), &source);
    assert_eq!(
        result.incomplete,
        [incomplete(0, 4, None), incomplete(4, 4, Some(1))]
    );
    assert_eq!(only_points(result), [(1, 1.0)]);
}
