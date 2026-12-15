//! Reading the points of a series one after the other.

use std::{cell::Cell, collections::BTreeMap, rc::Rc, time::Duration};

use nova_query::{Cancellation, Execution, Limits, QueryError, SeriesPoints, TimeRange};
use proptest::{collection::vec, prelude::*, sample::select};

use crate::{
    properties::{CENTERS, hidden_parts, range, series},
    support::{TestChunk, TestClock, TestSource, key, printed},
};

fn time_range(start: i64, end: i64) -> TimeRange {
    TimeRange::new(start, end).unwrap()
}

/// Runs something with a reader of the only series of a source, and returns what it cost as well.
fn read<T>(
    source: &TestSource,
    range: TimeRange,
    limits: &Limits,
    work: impl FnOnce(&mut SeriesPoints<TestSource>, &mut Execution) -> Result<T, QueryError>,
) -> Result<(T, nova_query::Explain), QueryError> {
    let (clock, cancellation) = (TestClock::new(), Cancellation::new());
    let mut execution = Execution::new(limits, &clock, &cancellation);
    let mut points = SeriesPoints::open(source, &source.series[0].0, &0, range, &mut execution)?;
    let result = work(&mut points, &mut execution)?;
    points.close(&mut execution);
    Ok((result, execution.explain().clone()))
}

/// Returns all points that are left.
fn rest(
    points: &mut SeriesPoints<TestSource>,
    execution: &mut Execution,
) -> Result<Vec<(i64, f64)>, QueryError> {
    let mut found = Vec::new();
    while let Some(point) = points.next(execution)? {
        found.push((point.timestamp, point.value));
    }
    Ok(found)
}

#[test]
fn every_point_is_read_even_if_there_are_statistics() {
    let chunks = vec![
        TestChunk::new(&[(0, 1.0), (1, 2.0)]).with_statistics(),
        TestChunk::new(&[(1, 5.0), (3, 6.0)]).with_statistics(),
        TestChunk::new(&[(10, 3.0), (11, 4.0)]).with_statistics(),
    ];
    let source = TestSource::single(chunks);

    let (points, explain) = read(&source, time_range(1, 10), &Limits::default(), rest).unwrap();

    assert_eq!(points, [(1, 5.0), (3, 6.0), (10, 3.0)]);
    assert_eq!(explain.chunks_read, 3);
    assert_eq!(explain.chunks_from_statistics, 0);
}

#[test]
fn values_are_returned_as_they_were_written() {
    // What Prometheus writes when a series ends. It is a NaN, and only its bits tell which one.
    let marker = f64::from_bits(0x7ff0_0000_0000_0002);
    let source = TestSource::single(vec![TestChunk::new(&[(0, marker), (1, f64::NAN)])]);

    let (points, _) = read(&source, time_range(0, 1), &Limits::default(), rest).unwrap();

    let bits: Vec<u64> = points.iter().map(|(_, value)| value.to_bits()).collect();
    assert_eq!(bits, [marker.to_bits(), f64::NAN.to_bits()]);
}

/// Ten chunks of ten points each, with one point for every millisecond.
fn hundred_points() -> TestSource {
    let chunk = |start: i32| {
        let points = (start..start + 10).map(|time| (i64::from(time), f64::from(time)));
        TestChunk::new(&points.collect::<Vec<_>>())
    };
    TestSource::single((0..10).map(|number| chunk(number * 10)).collect())
}

#[test]
fn chunks_that_are_skipped_are_not_read() {
    let source = hundred_points();
    let (found, explain) = read(
        &source,
        time_range(0, 99),
        &Limits::default(),
        |points, execution| {
            let mut found = vec![points.next(execution)?.unwrap().timestamp];
            for timestamp in [5, 3, 20, 59, 60] {
                points.skip_to(timestamp, execution);
                found.push(points.next(execution)?.unwrap().timestamp);
            }
            points.skip_to(100, execution);
            assert_eq!(points.next(execution)?, None);
            Ok(found)
        },
    )
    .unwrap();

    // Going back does nothing.
    assert_eq!(found, [0, 5, 6, 20, 59, 60]);
    // The chunks that start at 0, 20, 50, and 60.
    assert_eq!(explain.chunks_read, 4);
    assert_eq!(explain.chunks_pruned, 6);
    assert_eq!(explain.points_scanned, 40);
}

#[test]
fn skipping_frees_memory() {
    let source = hundred_points();
    let limits = Limits {
        // Enough for the descriptions and two chunks.
        max_memory_bytes: 10 * 200 + 2 * 10 * 16,
        ..Limits::default()
    };
    let (clock, cancellation) = (TestClock::new(), Cancellation::new());
    let mut execution = Execution::new(&limits, &clock, &cancellation);
    for _ in 0..50 {
        let key = &source.series[0].0;
        let mut points =
            SeriesPoints::open(&source, key, &0, time_range(0, 99), &mut execution).unwrap();
        for timestamp in [0, 15, 35, 99] {
            points.skip_to(timestamp, &mut execution);
            let point = points.next(&mut execution).unwrap();
            assert_eq!(point.unwrap().timestamp, timestamp);
        }
        points.close(&mut execution);
    }
    // Everything was given back.
    execution.hold_memory(limits.max_memory_bytes).unwrap();
    assert!(execution.hold_memory(1).is_err());
    execution.release_memory(limits.max_memory_bytes);
    execution.hold_memory(1).unwrap();
}

#[test]
fn limits_apply() {
    let source = hundred_points();
    let limits = Limits {
        max_points_scanned: 99,
        ..Limits::default()
    };
    let error = read(&source, time_range(0, 99), &limits, rest).unwrap_err();
    assert_eq!(error.code(), "SCAN_LIMIT");
    // Skipping one chunk is enough.
    let skipping = |points: &mut SeriesPoints<TestSource>, execution: &mut Execution| {
        points.skip_to(10, execution);
        rest(points, execution)
    };
    let (points, _) = read(&source, time_range(0, 99), &limits, skipping).unwrap();
    assert_eq!(points.len(), 90);
}

#[test]
fn damage_is_an_error_with_the_name_of_the_series() {
    let mut source = hundred_points();
    source.series[0].1[5].values.pop();
    let error = read(&source, time_range(0, 99), &Limits::default(), rest).unwrap_err();
    assert!(matches!(error, QueryError::Corrupt { series, .. } if series == key(&[])));
}

#[test]
fn work_outside_of_reading_is_limited_too() {
    let limits = Limits {
        max_result_points: 10,
        timeout: Duration::from_secs(10),
        ..Limits::default()
    };
    let (clock, cancellation) = (TestClock::new(), Cancellation::new());
    let mut execution = Execution::new(&limits, &clock, &cancellation);

    execution.return_points(6).unwrap();
    assert_eq!(
        execution.return_points(5).unwrap_err().code(),
        "RESULT_LIMIT"
    );
    execution.return_points(4).unwrap();
    assert_eq!(execution.explain().points_returned, 10);

    clock.advance(Duration::from_secs(10));
    // The time is only looked at after enough values.
    execution.work(4095).unwrap();
    assert_eq!(execution.work(1).unwrap_err().code(), "DEADLINE_EXCEEDED");
    assert_eq!(
        execution.work(1_000_000).unwrap_err().code(),
        "DEADLINE_EXCEEDED"
    );
}

#[test]
fn nothing_is_read_before_it_is_needed() {
    let mut source = hundred_points();
    let reads = Rc::new(Cell::new(0));
    let counter = Rc::clone(&reads);
    source.on_read = Box::new(move || counter.set(counter.get() + 1));
    let range = time_range(0, 99);
    read(&source, range, &Limits::default(), |points, execution| {
        assert_eq!(reads.get(), 0);
        for _ in 0..10 {
            points.next(execution)?;
        }
        assert_eq!(reads.get(), 1);
        Ok(())
    })
    .unwrap();
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(500))]

    /// Reading with random skips gives the points that a list of all of them has, whatever the chunks look
    /// like and whatever is hidden.
    #[test]
    fn points_match_a_complete_list(
        (series, (start, end)) in select(CENTERS.to_vec()).prop_flat_map(|center| (series(center), range(center))),
        parts in vec(vec(hidden_parts(), 7), 6),
        // How many points to read, and how far to skip from there.
        moves in vec((0_usize..4, -5_i64..30), 0..10),
    ) {
        let range = time_range(start, end);
        let limits = Limits::default();
        let (clock, cancellation) = (TestClock::new(), Cancellation::new());
        let mut source = TestSource::new(series);
        source.hidden = source.series.iter().zip(&parts).map(|((_, chunks), parts)| {
            chunks.iter().zip(parts).map(|(chunk, parts)| {
                let at = |offset| chunk.first_timestamp.saturating_add(offset);
                parts.iter().map(|&(start, end)| time_range(at(start), at(end))).collect()
            }).collect()
        }).collect();

        for (number, (key, chunks)) in source.series.iter().enumerate() {
            let mut all = BTreeMap::new();
            for (chunk, hidden) in chunks.iter().zip(&source.hidden[number]) {
                for (&timestamp, &value) in chunk.timestamps.iter().zip(&chunk.values) {
                    if !hidden.iter().any(|part| part.contains(timestamp)) && range.contains(timestamp) {
                        all.insert(timestamp, value);
                    }
                }
            }
            let mut expected = all.into_iter().peekable();
            let mut execution = Execution::new(&limits, &clock, &cancellation);
            let mut points = SeriesPoints::open(&source, key, &number, range, &mut execution).unwrap();
            let mut position = start;
            for &(count, distance) in moves.iter().chain([&(usize::MAX, 0)]) {
                for _ in 0..count {
                    let point = points.next(&mut execution).unwrap();
                    let point = point.map(|point| (point.timestamp, point.value));
                    prop_assert_eq!(printed(&point), printed(&expected.next()));
                    let Some((timestamp, _)) = point else { break };
                    position = timestamp;
                }
                let target = position.saturating_add(distance);
                points.skip_to(target, &mut execution);
                while expected.next_if(|&(timestamp, _)| timestamp < target).is_some() {}
            }
            points.close(&mut execution);

            let explain = execution.explain();
            prop_assert_eq!(explain.chunks_read + explain.chunks_pruned, chunks.len() as u64);
            execution.hold_memory(limits.max_memory_bytes).unwrap();
        }
    }
}
