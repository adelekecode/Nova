//! When chunks are pruned or answered from their statistics.

use nova_query::{Explain, Function, Operation, Statistics};
use nova_types::STALE_MARKER;

use crate::support::{TestChunk, TestSource, aggregation, only_points, query, run};

const FUNCTIONS: [Function; 5] = [
    Function::Min,
    Function::Max,
    Function::Sum,
    Function::Count,
    Function::Avg,
];

/// Creates a chunk with statistics that give themselves away when they are used.
fn marked_chunk(points: &[(i64, f64)]) -> TestChunk {
    TestChunk {
        statistics: Some(Statistics {
            min: -1000.0,
            max: 1000.0,
            sum: Some(1000.0),
            first_value: Some(1000.0),
            last_value: Some(1000.0),
            ends: Some(0),
        }),
        ..TestChunk::new(points)
    }
}

fn chunk_counts(explain: &Explain) -> [u64; 3] {
    [
        explain.chunks_read,
        explain.chunks_pruned,
        explain.chunks_from_statistics,
    ]
}

#[test]
fn statistics_answer_whole_chunks_within_a_bucket() {
    let source = TestSource::single(vec![
        marked_chunk(&[(0, 1.0), (9, 1.0)]),
        marked_chunk(&[(10, 1.0), (19, 1.0)]),
        marked_chunk(&[(100, 1.0)]),
    ]);
    for (function, value) in [
        (Function::Min, -1000.0),
        (Function::Max, 1000.0),
        (Function::Sum, 1000.0),
        (Function::Count, 2.0),
        (Function::Avg, 500.0),
    ] {
        let result = run(&query((0, 50), aggregation(function, Some(10))), &source);
        assert_eq!(chunk_counts(&result.explain), [0, 1, 2]);
        assert_eq!(result.explain.points_scanned, 0);
        assert_eq!(only_points(result), [(0, value), (10, value)]);
    }
}

#[test]
fn statistics_are_combined_with_points() {
    let source = TestSource::single(vec![
        TestChunk::new(&[(0, 1.0), (1, 2.0)]),
        TestChunk::new(&[(2, 4.0), (3, 8.0)]).with_statistics(),
        TestChunk::new(&[(4, 16.0), (5, 32.0)]),
    ]);
    for (function, value) in [
        (Function::Min, 1.0),
        (Function::Max, 32.0),
        (Function::Sum, 63.0),
        (Function::Count, 6.0),
        (Function::Avg, 10.5),
    ] {
        let result = run(&query((0, 9), aggregation(function, None)), &source);
        assert_eq!(chunk_counts(&result.explain), [2, 0, 1]);
        assert_eq!(only_points(result), [(0, value)]);
    }
}

#[test]
fn statistics_are_not_used_where_chunks_overlap() {
    let overlaps = [
        // The second chunk overwrites a point of the first.
        [vec![(0, 5.0), (4, 5.0)], vec![(4, 7.0), (8, 7.0)]],
        // The chunks only share a time span, in either order.
        [vec![(0, 5.0), (4, 5.0)], vec![(2, 7.0)]],
        [vec![(2, 5.0)], vec![(0, 7.0), (4, 7.0)]],
    ];
    for chunks in overlaps {
        let source = TestSource::single(chunks.iter().map(|points| marked_chunk(points)).collect());
        for function in FUNCTIONS {
            let result = run(&query((0, 9), aggregation(function, None)), &source);
            assert_eq!(chunk_counts(&result.explain), [2, 0, 0]);
            let [(0, value)] = only_points(result)[..] else {
                panic!("expected one point");
            };
            assert!(value.abs() < 100.0, "{function:?} used statistics: {value}");
        }
    }
}

#[test]
fn one_wide_chunk_prevents_using_statistics_of_all_it_spans() {
    let source = TestSource::single(vec![
        marked_chunk(&[(1, 1.0), (2, 1.0)]),
        marked_chunk(&[(3, 1.0), (4, 1.0)]),
        marked_chunk(&[(6, 1.0), (7, 1.0)]),
        TestChunk::new(&[(0, 1.0), (5, 1.0)]),
    ]);
    let result = run(&query((0, 9), aggregation(Function::Sum, None)), &source);
    assert_eq!(chunk_counts(&result.explain), [3, 0, 1]);
    assert_eq!(only_points(result), [(0, 1006.0)]);
}

#[test]
fn statistics_are_not_used_for_parts_of_chunks() {
    let source = TestSource::single(vec![marked_chunk(&[(8, 1.0), (9, 2.0), (10, 4.0)])]);
    for (range, width, expected) in [
        ((0, 9), None, vec![(0, 3.0)]),
        ((9, 20), None, vec![(9, 6.0)]),
        ((0, 20), Some(10), vec![(0, 3.0), (10, 4.0)]),
    ] {
        let result = run(&query(range, aggregation(Function::Sum, width)), &source);
        assert_eq!(chunk_counts(&result.explain), [1, 0, 0]);
        // The whole chunk had to be read.
        assert_eq!(result.explain.points_scanned, 3);
        assert_eq!(only_points(result), expected);
    }
}

#[test]
fn chunks_are_read_for_values_their_statistics_lack() {
    let mut chunk = marked_chunk(&[(0, 1.0), (1, 2.0)]);
    let statistics = chunk.statistics.as_mut().unwrap();
    (statistics.sum, statistics.last_value) = (None, None);
    let source = TestSource::single(vec![chunk]);

    for (operation, counts, expected) in [
        (aggregation(Function::Max, None), [0, 0, 1], (0, 1000.0)),
        (aggregation(Function::Count, None), [0, 0, 1], (0, 2.0)),
        (aggregation(Function::Sum, None), [1, 0, 0], (0, 3.0)),
        (aggregation(Function::Avg, None), [1, 0, 0], (0, 1.5)),
        (Operation::Last(1), [1, 0, 0], (1, 2.0)),
    ] {
        let result = run(&query((0, 9), operation), &source);
        assert_eq!(chunk_counts(&result.explain), counts);
        assert_eq!(only_points(result), [expected]);
    }
}

#[test]
fn rates_and_points_are_not_answered_from_statistics() {
    let source = TestSource::single(vec![marked_chunk(&[(0, 1.0), (1_000, 2.0)])]);
    let rate = run(
        &query((0, 9_999), aggregation(Function::Rate, None)),
        &source,
    );
    assert_eq!(chunk_counts(&rate.explain), [1, 0, 0]);
    assert_eq!(only_points(rate), [(0, 1.0)]);
    for operation in [Operation::Points, Operation::Last(2)] {
        let points = run(&query((0, 9_999), operation), &source);
        assert_eq!(only_points(points), [(0, 1.0), (1_000, 2.0)]);
    }
}

#[test]
fn the_last_points_are_found_without_reading_older_chunks() {
    let source = TestSource::single(vec![
        marked_chunk(&[(5, 5.0), (6, 6.0)]),
        marked_chunk(&[(1, 1.0), (2, 2.0)]),
        marked_chunk(&[(3, 3.0), (4, 4.0)]),
    ]);
    let last = |count, end| run(&query((0, end), Operation::Last(count)), &source);

    let three = last(3, 9);
    assert_eq!(chunk_counts(&three.explain), [2, 1, 0]);
    assert_eq!(only_points(three), [(4, 4.0), (5, 5.0), (6, 6.0)]);

    // The newest point is part of the statistics, unless the range ends before it.
    let one = last(1, 9);
    assert_eq!(chunk_counts(&one.explain), [0, 2, 1]);
    assert_eq!(only_points(one), [(6, 1000.0)]);
    let cut = last(1, 5);
    assert_eq!(chunk_counts(&cut.explain), [1, 2, 0]);
    assert_eq!(only_points(cut), [(5, 5.0)]);
}

#[test]
fn chunks_are_read_if_nobody_knows_whether_a_series_ended_there() {
    let end = f64::from_bits(STALE_MARKER);
    let source = |points: &[(i64, f64)]| {
        let mut chunk = TestChunk::new(points).with_statistics();
        chunk.statistics.as_mut().unwrap().ends = None;
        TestSource::single(vec![chunk])
    };
    let numbers = source(&[(0, 1.0), (1, end), (2, 3.0)]);
    for (function, counts, expected) in [
        (Function::Min, [0, 0, 1], 1.0),
        (Function::Max, [0, 0, 1], 3.0),
        (Function::Sum, [1, 0, 0], 4.0),
        (Function::Count, [1, 0, 0], 2.0),
        (Function::Avg, [1, 0, 0], 2.0),
    ] {
        let result = run(&query((0, 9), aggregation(function, None)), &numbers);
        assert_eq!(chunk_counts(&result.explain), counts, "{function:?}");
        assert_eq!(only_points(result), [(0, expected)], "{function:?}");
    }
    // Without any number, there could be nothing that counts.
    for (value, expected) in [(end, 0), (f64::NAN, 1)] {
        let source = source(&[(0, value)]);
        for function in FUNCTIONS {
            let result = run(&query((0, 9), aggregation(function, None)), &source);
            assert_eq!(chunk_counts(&result.explain), [1, 0, 0]);
            assert_eq!(result.series.len(), expected, "{function:?}");
        }
    }
}

#[test]
fn chunks_that_only_say_that_a_series_ended_need_not_be_read() {
    let end = f64::from_bits(STALE_MARKER);
    let source = TestSource::single(vec![
        TestChunk::new(&[(0, 1.0), (1, 2.0)]).with_statistics(),
        TestChunk::new(&[(2, 4.0), (3, end)]).with_statistics(),
        TestChunk::new(&[(4, end), (5, end)]).with_statistics(),
    ]);
    for (function, value) in [
        (Function::Min, 1.0),
        (Function::Max, 4.0),
        (Function::Sum, 7.0),
        (Function::Count, 3.0),
        (Function::Avg, 7.0 / 3.0),
    ] {
        let result = run(&query((0, 9), aggregation(function, None)), &source);
        assert_eq!(chunk_counts(&result.explain), [0, 0, 3]);
        assert_eq!(only_points(result), [(0, value)], "{function:?}");
    }
    // Nothing is left of the last bucket.
    let counts = run(
        &query((0, 9), aggregation(Function::Count, Some(4))),
        &source,
    );
    assert_eq!(only_points(counts), [(0, 3.0)]);
    let last = run(&query((0, 9), Operation::Last(1)), &source);
    assert_eq!(only_points(last), [(2, 4.0)]);
}

#[test]
fn explain_output_is_readable() {
    let source = TestSource::single(vec![
        TestChunk::new(&[(0, 1.0), (1, 1.0)]).with_statistics(),
        TestChunk::new(&[(5, 1.0), (6, 1.0), (7, 1.0)]),
        TestChunk::new(&[(50, 1.0)]),
    ]);
    let mut explain = run(&query((0, 9), aggregation(Function::Sum, None)), &source).explain;
    // The estimate depends on the sizes of internal types.
    assert!(explain.peak_memory_bytes > 0);
    explain.peak_memory_bytes = 640;

    assert_eq!(
        explain.to_string(),
        "series considered: 1\n\
         chunks read: 1\n\
         chunks pruned: 1\n\
         chunks answered from statistics: 1\n\
         points scanned: 3\n\
         points returned: 1\n\
         estimated peak memory: 640 bytes"
    );
}
