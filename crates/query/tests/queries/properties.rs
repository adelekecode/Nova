//! Random queries over random data, compared with the reference executor.

use nova_query::{Aggregation, Explain, Function, Limits, Operation, SeriesResult, TimeRange};
use nova_types::STALE_MARKER;
use proptest::{
    collection::{btree_map, vec},
    option,
    prelude::*,
    sample::select,
};

use crate::{
    reference,
    support::{TestChunk, TestSeries, TestSource, key, query, run, run_with},
};

/// Data is placed around one of these, so that buckets and ranges near the limits are covered.
pub const CENTERS: [i64; 3] = [0, i64::MIN + 100, i64::MAX - 100];

/// Values whose sums are exact in any order, so that results can be compared exactly.
fn value() -> impl Strategy<Value = f64> {
    prop_oneof![
        40 => (-400_i32..400).prop_map(|quarters| f64::from(quarters) / 4.0),
        1 => select(vec![f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.0]),
        3 => Just(f64::from_bits(STALE_MARKER)),
    ]
}

/// A short chunk, so that some chunks overlap and others do not.
fn chunk(center: i64) -> impl Strategy<Value = TestChunk> {
    (
        -60_i64..50,
        btree_map(0_i64..10, value(), 1..8),
        any::<bool>(),
    )
        .prop_map(move |(start, points, with_statistics)| {
            let points: Vec<(i64, f64)> = points
                .into_iter()
                .map(|(offset, value)| (center + start + offset, value))
                .collect();
            let chunk = TestChunk::new(&points);
            if with_statistics {
                chunk.with_statistics()
            } else {
                chunk
            }
        })
}

/// Up to five series, each with its own host and some with a region.
pub fn series(center: i64) -> impl Strategy<Value = Vec<TestSeries>> {
    let region = select(vec![None, Some("af"), Some("eu")]);
    vec((region, vec(chunk(center), 0..7)), 0..6).prop_map(|series| {
        (0..)
            .zip(series)
            .map(|(number, (region, chunks))| {
                let host = format!("host-{number}");
                let labels: Vec<(&str, &str)> = [("host", host.as_str())]
                    .into_iter()
                    .chain(region.map(|region| ("region", region)))
                    .collect();
                (key(&labels), chunks)
            })
            .collect()
    })
}

fn operation() -> impl Strategy<Value = Operation> {
    let function = select(vec![
        Function::Min,
        Function::Max,
        Function::Sum,
        Function::Count,
        Function::Avg,
        Function::Rate,
    ]);
    let width = prop_oneof![8 => 1_i64..40, 1 => select(vec![i64::MAX - 50, i64::MAX])];
    let labels = select(vec![
        vec![],
        vec!["region".to_owned()],
        vec!["region".to_owned(), "host".to_owned()],
        vec!["rack".to_owned()],
    ]);
    let aggregate = (function, option::of(width), option::of(labels)).prop_map(
        |(function, bucket_width, group_by)| {
            Operation::Aggregate(Aggregation {
                function,
                bucket_width,
                group_by,
            })
        },
    );
    prop_oneof![
        1 => Just(Operation::Points),
        1 => (1_usize..12).prop_map(Operation::First),
        1 => (1_usize..12).prop_map(Operation::Last),
        4 => aggregate,
    ]
}

pub fn range(center: i64) -> impl Strategy<Value = (i64, i64)> {
    prop_oneof![
        4 => (-70_i64..70, -70_i64..70)
            .prop_map(move |(a, b)| (center + a.min(b), center + a.max(b))),
        1 => Just((i64::MIN, i64::MAX)),
    ]
}

fn scenario() -> impl Strategy<Value = (Vec<TestSeries>, (i64, i64), Operation)> {
    select(CENTERS.to_vec()).prop_flat_map(|center| (series(center), range(center), operation()))
}

/// Values that repeat, including some whose sums need rounding.
fn repeated_value() -> impl Strategy<Value = f64> {
    prop_oneof![
        8 => (-8_i32..8).prop_map(|quarters| f64::from(quarters) / 4.0),
        4 => select(vec![0.1, 0.3, 1e-300, 7e15, 1e300, 9_007_199_254_740_991.0]),
        1 => select(vec![f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.0, 0.0]),
        1 => Just(f64::from_bits(STALE_MARKER)),
    ]
}

/// A chunk with runs of repeated values, at regular intervals with some jumps between them.
fn chunk_of_runs(center: i64) -> impl Strategy<Value = TestChunk> {
    let intervals = vec((1_i64..4, 1_usize..12), 1..5);
    let values = vec((repeated_value(), 1_usize..15), 1..6);
    (-60_i64..40, intervals, values, any::<bool>()).prop_map(
        move |(start, intervals, values, with_statistics)| {
            let mut timestamps = vec![center + start];
            for (step, len) in intervals {
                for _ in 0..len {
                    timestamps.push(timestamps[timestamps.len() - 1] + step);
                }
            }
            let values: Vec<f64> = values
                .into_iter()
                .flat_map(|(value, len)| std::iter::repeat_n(value, len))
                .cycle()
                .take(timestamps.len())
                .collect();
            let points: Vec<(i64, f64)> = timestamps.into_iter().zip(values).collect();
            let chunk = TestChunk::new(&points);
            if with_statistics {
                chunk.with_statistics()
            } else {
                chunk
            }
        },
    )
}

/// Series whose chunks rarely overlap, so that most are read as runs.
fn series_of_runs(center: i64) -> impl Strategy<Value = Vec<TestSeries>> {
    vec(vec(chunk_of_runs(center), 0..4), 1..4).prop_map(|series| {
        (0..)
            .zip(series)
            .map(|(number, mut chunks)| {
                // Places most chunks one after the other.
                let mut end = None;
                for chunk in &mut chunks {
                    if let Some(end) = end
                        && chunk.first_timestamp <= end
                        && chunk.count % 3 != 0
                    {
                        let shift = end - chunk.first_timestamp + 1;
                        chunk
                            .timestamps
                            .iter_mut()
                            .for_each(|timestamp| *timestamp += shift);
                        chunk.first_timestamp += shift;
                        chunk.last_timestamp += shift;
                    }
                    end = Some(end.unwrap_or(i64::MIN).max(chunk.last_timestamp));
                }
                let host = format!("host-{number}");
                (key(&[("host", host.as_str())]), chunks)
            })
            .collect()
    })
}

/// Returns whether results are equal, allowing for the rounding that rates cannot avoid.
fn equivalent(actual: &[SeriesResult], expected: &[SeriesResult]) -> bool {
    actual.len() == expected.len()
        && actual.iter().zip(expected).all(|(actual, expected)| {
            actual.key == expected.key
                && actual.points.len() == expected.points.len()
                && actual
                    .points
                    .iter()
                    .zip(&expected.points)
                    .all(|(a, b)| a.timestamp == b.timestamp && close(a.value, b.value))
        })
}

fn close(a: f64, b: f64) -> bool {
    let identical = a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan());
    // Rates in these tests are below 10 million, and can cancel each other out.
    identical || (a - b).abs() <= 1e-6
}

fn is_rate(operation: &Operation) -> bool {
    matches!(operation, Operation::Aggregate(aggregation) if aggregation.function == Function::Rate)
}

/// Ranges to hide, relative to the start of a chunk. They are in order and don't overlap.
pub fn hidden_parts() -> impl Strategy<Value = Vec<(i64, i64)>> {
    let ranges = select(vec![
        vec![(-5, 1)],
        vec![(1, 1), (3, 5)],
        vec![(4, 20)],
        vec![(0, 2), (3, 12)],
        vec![(2, 2), (6, 6), (8, 9)],
    ]);
    prop_oneof![1 => Just(Vec::new()), 1 => ranges]
}

/// Each chunk whose points are visited goes back to the source afterwards, so that the next can be read into its
/// memory.
#[test]
fn columns_go_back_to_the_source() {
    let chunks = [(0, 9), (10, 19), (20, 29)].map(|(first, last)| {
        let points: Vec<(i64, f64)> = (first..=last).map(|time| (time, 1.5)).collect();
        TestChunk::new(&points)
    });
    let source = TestSource::new(vec![(key(&[("host", "a")]), Vec::from(chunks))]);
    let sum = Operation::Aggregate(Aggregation {
        function: Function::Sum,
        bucket_width: Some(4),
        group_by: None,
    });
    for operation in [Operation::Points, sum, Operation::Last(25)] {
        source.recycled.set(0);
        let result = run(&query((0, 29), operation.clone()), &source);
        assert_eq!(
            (result.explain.chunks_read, source.recycled.get()),
            (3, 3),
            "{operation:?}"
        );
    }
}

/// Groups with many buckets, whose results are kept aside and put into the group at once, give the results of the
/// reference, also with series that come after them in the same group.
#[test]
fn many_buckets_match_the_reference() {
    let series = |host: &str, name: &str, times: std::ops::Range<i64>, every: usize| {
        let points: Vec<(i64, f64)> = times
            .step_by(every)
            .map(|time| (time, f64::from(u8::try_from(time % 7).unwrap()) * 0.25))
            .collect();
        let chunks = points.chunks(700).map(TestChunk::new).collect();
        (key(&[("host", host), ("name", name)]), chunks)
    };
    let all: Vec<TestSeries> = vec![
        series("a", "long", 0..3000, 1),
        series("a", "short", 500..900, 3),
        series("a", "late", 2500..4000, 2),
        series("b", "few", 0..400, 1),
        series("c", "just over", 0..1040, 2),
    ];
    let source = TestSource::new(all.clone());
    for function in [
        Function::Sum,
        Function::Avg,
        Function::Count,
        Function::Min,
        Function::Max,
    ] {
        for (bucket_width, group_by) in [
            (Some(1), None),
            (Some(2), Some(vec!["host".to_string()])),
            (Some(5), Some(Vec::new())),
            (None, Some(vec!["host".to_string()])),
        ] {
            let operation = Operation::Aggregate(Aggregation {
                function,
                bucket_width,
                group_by,
            });
            let query = query((0, 4100), operation.clone());
            let result = run(&query, &source);
            let expected = reference::run(&query, &all);
            assert_eq!(
                format!("{:?}", result.series),
                format!("{expected:?}"),
                "{operation:?}"
            );
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(500))]

    #[test]
    fn results_match_the_reference((series, range, operation) in scenario()) {
        let query = query(range, operation.clone());
        let expected = reference::run(&query, &series);
        let chunks: usize = series.iter().map(|(_, chunks)| chunks.len()).sum();

        let source = TestSource::new(series);
        let result = run(&query, &source);

        if is_rate(&operation) {
            prop_assert!(
                equivalent(&result.series, &expected),
                "{:?} is not close to {:?}", result.series, expected
            );
        } else {
            prop_assert_eq!(format!("{:?}", result.series), format!("{expected:?}"));
        }
        let explain = result.explain;
        prop_assert_eq!(
            explain.chunks_read + explain.chunks_pruned + explain.chunks_from_statistics,
            chunks as u64
        );
        // Columns go back to the source at most once.
        prop_assert!(source.recycled.get() <= explain.chunks_read);
        let points: usize = expected.iter().map(|series| series.points.len()).sum();
        prop_assert_eq!(explain.points_returned, points as u64);
    }

    /// Adding up chunks as runs, without unpacking them, gives exactly the result of adding up their points, also in
    /// the last digits.
    #[test]
    fn runs_give_the_same_results(
        (series, range, operation) in select(vec![0, i64::MIN + 200, i64::MAX - 400])
            .prop_flat_map(|center| {
                // Only aggregations add up points.
                let aggregation = operation()
                    .prop_filter("an aggregation", |operation| matches!(operation, Operation::Aggregate(_)));
                (series_of_runs(center), range(center), aggregation)
            }),
        hidden in hidden_parts(),
    ) {
        let query = query(range, operation.clone());
        let expected = reference::run(&query, &series);
        // The reference adds one value after the other without compensation, which only gives the same last digits
        // where no sum rounds. Those digits are compared with the result of adding up the points instead.
        let is_exact = series.iter().flat_map(|(_, chunks)| chunks).flat_map(|chunk| &chunk.values).all(|value| {
            !value.is_finite() || (value * 4.0).fract() == 0.0 && value.abs() <= 2.0
        });
        let mut source = TestSource::new(series.clone());
        let mut with_runs = TestSource::new(series);
        with_runs.runs = true;
        if !hidden.is_empty() {
            // Chunks with hidden points are read as points.
            let parts = |chunks: &Vec<TestChunk>| -> Vec<Vec<TimeRange>> {
                chunks
                    .iter()
                    .map(|chunk| {
                        hidden
                            .iter()
                            .map(|&(from, to)| {
                                let start = chunk.first_timestamp.saturating_add(from);
                                TimeRange::new(start, chunk.first_timestamp.saturating_add(to)).unwrap()
                            })
                            .collect()
                    })
                    .collect()
            };
            source.hidden = source.series.iter().map(|(_, chunks)| parts(chunks)).collect();
            with_runs.hidden = source.hidden.clone();
        }

        let points = run(&query, &source);
        let runs = run(&query, &with_runs);

        prop_assert_eq!(format!("{:?}", runs.series), format!("{:?}", points.series));
        // Runs of values that change at each point take more memory than the points, though a segment doesn't store
        // those as runs. Everything else that a query reports is the same.
        if hidden.is_empty() && is_exact {
            if is_rate(&operation) {
                prop_assert!(
                    equivalent(&runs.series, &expected),
                    "{:?} is not close to {:?}", runs.series, expected
                );
            } else {
                prop_assert_eq!(format!("{:?}", runs.series), format!("{expected:?}"));
            }
        }
        let explain = Explain { peak_memory_bytes: 0, ..runs.explain };
        prop_assert_eq!(explain, Explain { peak_memory_bytes: 0, ..points.explain });
    }

    /// Hiding the start of a series, or parts of chunks, gives the result that removing the points would,
    /// with and without statistics.
    #[test]
    fn hidden_points_do_not_count(
        (mut series, range, operation) in scenario(),
        hidden in vec(0.0..1.0, 6),
        parts in vec(vec(hidden_parts(), 7), 6),
    ) {
        // The end of the range stays visible, as it does for sources that leave out other series.
        let width = range.1.abs_diff(range.0).min(200);
        #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::cast_precision_loss)]
        let visible_from: Vec<_> = hidden
            .iter()
            .map(|share| range.1.saturating_sub_unsigned((share * width as f64) as u64))
            .collect();
        let query = query(range, operation.clone());
        let mut source = TestSource::new(series.clone());
        source.visible_from.clone_from(&visible_from);
        let place = |(_, chunks): &TestSeries, parts: &Vec<Vec<(i64, i64)>>| -> Vec<Vec<TimeRange>> {
            let place = |(chunk, parts): (&TestChunk, &Vec<(i64, i64)>)| {
                let at = |offset| chunk.first_timestamp.saturating_add(offset);
                let ranges = parts.iter().map(|&(start, end)| TimeRange::new(at(start), at(end)));
                ranges.collect::<Result<_, _>>().unwrap()
            };
            chunks.iter().zip(parts).map(place).collect()
        };
        source.hidden = series.iter().zip(&parts).map(|(series, parts)| place(series, parts)).collect();
        let parts = source.hidden.clone();
        let result = run(&query, &source);

        for (((_, chunks), start), parts) in series.iter_mut().zip(visible_from).zip(parts) {
            let mut parts = parts.into_iter();
            chunks.retain_mut(|chunk| {
                let parts = parts.next().unwrap();
                let is_hidden = |timestamp| parts.iter().any(|part| part.contains(timestamp));
                let points = chunk.timestamps.iter().copied().zip(chunk.values.iter().copied());
                let left: Vec<_> = points.filter(|(timestamp, _)| *timestamp >= start && !is_hidden(*timestamp)).collect();
                if !left.is_empty() {
                    *chunk = TestChunk::new(&left);
                }
                !left.is_empty()
            });
        }
        let expected = reference::run(&query, &series);
        if is_rate(&operation) {
            prop_assert!(
                equivalent(&result.series, &expected),
                "{:?} is not close to {:?}", result.series, expected
            );
        } else {
            prop_assert_eq!(format!("{:?}", result.series), format!("{expected:?}"));
        }
    }

    /// What a query reports to have used is exactly what it needs, and with any less it fails
    /// rather than returning less.
    #[test]
    fn limits_never_shorten_a_result((series, range, operation) in scenario()) {
        let query = query(range, operation);
        let source = TestSource::new(series);
        let result = run(&query, &source);
        let used = &result.explain;
        let enough = Limits {
            max_series: source.series.len(),
            max_points_scanned: used.points_scanned,
            max_result_points: used.points_returned,
            max_memory_bytes: used.peak_memory_bytes,
            ..Limits::default()
        };

        let limited = run_with(&query, &source, &enough).unwrap();
        prop_assert_eq!(format!("{limited:?}"), format!("{result:?}"));

        let less = [
            ("SERIES_LIMIT", Limits {
                max_series: enough.max_series.saturating_sub(1),
                ..enough
            }),
            ("SCAN_LIMIT", Limits {
                max_points_scanned: enough.max_points_scanned.saturating_sub(1),
                ..enough
            }),
            ("RESULT_LIMIT", Limits {
                max_result_points: enough.max_result_points.saturating_sub(1),
                ..enough
            }),
            ("MEMORY_LIMIT", Limits {
                max_memory_bytes: enough.max_memory_bytes.saturating_sub(1),
                ..enough
            }),
        ];
        for (code, limits) in less {
            // A query that needed nothing cannot be given less.
            if limits != enough {
                prop_assert_eq!(run_with(&query, &source, &limits).unwrap_err().code(), code);
            }
        }
    }

    /// Statistics and overlaps change the order of additions, which must not lose precision.
    #[test]
    fn sums_are_precise_for_any_layout(
        values in vec(-1e6_f64..1e6, 1..60),
        chunk_len in 1_usize..20,
        with_statistics in any::<bool>(),
    ) {
        let points: Vec<(i64, f64)> = (0..).zip(values.iter().copied()).collect();
        let chunks = points
            .chunks(chunk_len)
            .map(|points| {
                let chunk = TestChunk::new(points);
                if with_statistics { chunk.with_statistics() } else { chunk }
            })
            .collect();
        let sum = Operation::Aggregate(Aggregation {
            function: Function::Sum,
            bucket_width: None,
            group_by: None,
        });

        let result = run(&query((0, 99), sum), &TestSource::single(chunks));

        // Rounding each chunk's sum once, and then the total, is all the error there may be.
        let magnitude: f64 = values.iter().map(|value| value.abs()).sum();
        let difference = result.series[0].points[0].value - exact_sum(&values);
        prop_assert!(difference.abs() <= 2.0 * f64::EPSILON * magnitude);
    }
}

/// Adds multiples of 2^-80 as integers. Rounding the values to those changes them far less than
/// the tolerance of the test.
pub fn exact_sum(values: &[f64]) -> f64 {
    let scale = 2_f64.powi(80);
    #[expect(clippy::cast_possible_truncation, reason = "values are at most 1e6")]
    let sum: i128 = values.iter().map(|value| (value * scale) as i128).sum();
    #[expect(clippy::cast_precision_loss, reason = "only the result is rounded")]
    let sum = sum as f64;
    sum / scale
}
