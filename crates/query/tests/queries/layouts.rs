//! Chunks that touch, overlap by one point, or lie inside each other. Calculations look at many points at once, up to
//! where the next chunk begins, so these are the places where they can go wrong. So are the notes that a series
//! ended, which split the points that are looked at together.

use std::collections::BTreeMap;

use nova_query::{Function, Operation};
use nova_types::{STALE_MARKER, Sum, is_stale_marker};
use proptest::{collection::vec, option, prelude::*, sample::select};

use crate::{
    reference,
    support::{TestChunk, TestSource, aggregation, key, only_points, query, run},
};

/// Where a chunk is, compared with the one before it. Later chunks replace what earlier ones have at the same time.
#[derive(Clone, Copy, Debug)]
enum Place {
    Apart,
    /// It begins one millisecond after the other ends.
    Touching,
    /// It begins with the last timestamp of the other.
    OnePoint,
    Inside,
    Around,
    SameTimes,
}

const PLACES: [Place; 6] = [
    Place::Apart,
    Place::Touching,
    Place::OnePoint,
    Place::Inside,
    Place::Around,
    Place::SameTimes,
];

/// Returns the timestamps of a chunk, with `count` points unless its place needs another number.
fn timestamps(before: &[i64], place: Place, offset: i64, step: i64, count: i64) -> Vec<i64> {
    let (first, last) = (before[0], before[before.len() - 1]);
    let from = |start| (0..count).map(move |number| start + number * step);
    match place {
        Place::Apart => from(last + 2 + offset).collect(),
        Place::Touching => from(last + 1).collect(),
        Place::OnePoint => from(last).collect(),
        Place::Inside => {
            let start = first + offset % (last - first + 1);
            from(start).filter(|time| *time <= last).collect()
        }
        Place::Around => {
            let start = first - 1 - offset;
            (0..=(last + step - start) / step)
                .map(|number| start + number * step)
                .collect()
        }
        Place::SameTimes => before.to_vec(),
    }
}

/// Chunks long enough that several steps are needed to find where the next one begins.
fn chunks() -> impl Strategy<Value = Vec<TestChunk>> {
    let value = prop_oneof![
        30 => -1e6_f64..1e6,
        3 => select(vec![1e15, -1e15, 0.1, -0.0]),
        1 => Just(f64::NAN),
        2 => Just(f64::from_bits(STALE_MARKER)),
    ];
    let chunk = (
        select(PLACES.to_vec()),
        0_i64..40,
        1_i64..4,
        1_i64..70,
        vec(value, 1..20),
    );
    vec(chunk, 1..7).prop_map(|chunks| {
        let mut before = vec![0];
        let mut found = Vec::new();
        for (number, (place, offset, step, count, values)) in chunks.into_iter().enumerate() {
            before = timestamps(&before, place, offset, step, count);
            // Every chunk has other values, so that it shows from which one a point is.
            let values = values.iter().cycle();
            #[expect(clippy::cast_precision_loss, reason = "there are few chunks")]
            let values = values.map(|value| {
                // Arithmetic could change the bits of the note that a series ended.
                if is_stale_marker(*value) {
                    *value
                } else {
                    value + number as f64
                }
            });
            let points: Vec<_> = before.iter().copied().zip(values).collect();
            found.push(TestChunk::new(&points));
        }
        found
    })
}

/// Returns what is left once later chunks have replaced points of earlier ones.
fn merged(chunks: &[TestChunk], (start, end): (i64, i64)) -> Vec<(i64, f64)> {
    let points = chunks
        .iter()
        .flat_map(|chunk| chunk.timestamps.iter().copied().zip(chunk.values.clone()));
    let points: BTreeMap<_, _> = points.collect();
    let is_in_range = |(time, _): &(i64, f64)| (start..=end).contains(time);
    points.into_iter().filter(is_in_range).collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1_000))]

    /// The last digit counts too, so it matters that points are added in the order of their timestamps.
    #[test]
    fn the_layout_of_chunks_never_changes_a_result(
        chunks in chunks(),
        width in option::of(1_i64..150),
        range in prop_oneof![
            1 => Just((i64::MIN, i64::MAX)),
            1 => (-50_i64..200, 0_i64..300).prop_map(|(start, length)| (start, start + length)),
        ],
    ) {
        let points = merged(&chunks, range);
        let source = TestSource::single(chunks.clone());
        let series = [(key(&[]), chunks)];
        let functions = [
            Function::Min,
            Function::Max,
            Function::Sum,
            Function::Count,
            Function::Avg,
            Function::Rate,
        ];
        for function in functions {
            let query = query(range, aggregation(function, width));
            let result = run(&query, &source);
            let in_one_chunk = if points.is_empty() {
                Vec::new()
            } else {
                run(&query, &TestSource::single(vec![TestChunk::new(&points)])).series
            };
            prop_assert_eq!(format!("{:?}", result.series), format!("{in_one_chunk:?}"));
            // The reference adds without a correction, so its sums can have other last digits.
            if matches!(function, Function::Min | Function::Max | Function::Count) {
                let expected = reference::run(&query, &series);
                prop_assert_eq!(format!("{:?}", result.series), format!("{expected:?}"));
            }
        }

        // Nova's own functions leave out the notes that a series ended.
        let points: Vec<_> = points.into_iter().filter(|(_, value)| !is_stale_marker(*value)).collect();
        if !points.is_empty() {
            let mut sums: BTreeMap<i64, Sum> = BTreeMap::new();
            for &(time, value) in &points {
                let start = width.map_or(range.0, |width| time - time.rem_euclid(width));
                sums.entry(start).or_default().merge(Sum::of(value));
            }
            let expected: Vec<_> = sums.into_iter().map(|(start, sum)| (start, sum.value())).collect();
            let result = run(&query(range, aggregation(Function::Sum, width)), &source);
            prop_assert_eq!(format!("{:?}", only_points(result)), format!("{expected:?}"));
            let result = run(&query(range, Operation::Points), &source);
            prop_assert_eq!(format!("{:?}", only_points(result)), format!("{points:?}"));
        }
    }
}

/// One example of each place, where it is easy to see what has to come out.
#[test]
fn each_place_has_the_right_points() {
    let ones: Vec<_> = (0..100).map(|time| (time, 1.0)).collect();
    for (name, second, expected) in [
        ("apart", (150..160).collect(), 110),
        ("touching", (100..110).collect(), 110),
        ("one point", (99..109).collect(), 109),
        ("inside", (40..50).collect(), 100),
        ("inside, with gaps", (40..50).step_by(3).collect(), 100),
        ("around", (-10..110).collect(), 120),
        ("around, with gaps", vec![-1, 100], 102),
        ("the same", (0..100).collect::<Vec<i64>>(), 100),
    ] {
        let twos: Vec<_> = second.iter().map(|time| (*time, 1_000.0)).collect();
        let chunks = vec![TestChunk::new(&ones), TestChunk::new(&twos)];
        let source = TestSource::single(chunks);
        let ask = |function| {
            let result = run(
                &query((i64::MIN, i64::MAX), aggregation(function, None)),
                &source,
            );
            only_points(result)
        };
        let replaced = f64::from(100 + i32::try_from(second.len()).unwrap() - expected);
        assert_eq!(
            ask(Function::Count),
            [(i64::MIN, f64::from(expected))],
            "{name}"
        );
        // What both have counts with the value of the second.
        let sum = 1_000.0 * f64::from(i32::try_from(second.len()).unwrap()) + 100.0 - replaced;
        assert_eq!(ask(Function::Sum), [(i64::MIN, sum)], "{name}");
    }
}
