//! Segment files: writing, range reads, and damage.

use std::{fs, path::PathBuf, sync::Arc, thread};

use nova_storage::{
    BlockFault, MAX_BLOCK_POINTS, OpenFiles, Segment, SegmentStore, StorageError, verify_segment,
};
use nova_types::Point;
use proptest::{collection, prelude::*, sample::Index};
use tempfile::{TempDir, tempdir};

use crate::layout::{
    self, Columns, HEADER_BYTES, PLAIN, SMALLEST, assert_holds, bits, key, names, points, sample,
    write_segment,
};

fn segment_file(contents: &[u8]) -> (TempDir, PathBuf) {
    let directory = tempdir().unwrap();
    let path = directory.path().join("sample.seg");
    fs::write(&path, contents).unwrap();
    (directory, path)
}

fn ramp(count: usize) -> Vec<Point> {
    (0..i32::try_from(count).unwrap())
        .map(|step| Point::new(i64::from(step) * 10, f64::from(step)))
        .collect()
}

#[test]
fn long_series_are_split_into_full_blocks() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let exact = ramp(MAX_BLOCK_POINTS);
    let long = ramp(2 * MAX_BLOCK_POINTS + 1);
    let segment = write_segment(
        &mut store,
        &[
            (key("exact", &[]), vec![exact.clone()]),
            (key("long", &[]), vec![long.clone()]),
        ],
    );

    let (first, rest) = long.split_at(MAX_BLOCK_POINTS);
    let (second, third) = rest.split_at(MAX_BLOCK_POINTS);
    assert_holds(
        &segment,
        &[
            (key("exact", &[]), vec![exact]),
            (
                key("long", &[]),
                vec![first.to_vec(), second.to_vec(), third.to_vec()],
            ),
        ],
    );

    let series = segment.get(&key("long", &[])).unwrap();
    let boundary = 4096 * 10;
    let found = series.read_range(boundary - 10, boundary).unwrap();
    assert_eq!(bits(&found), bits(&long[4095..=4096]));
    assert!(segment.get(&key("medium", &[])).is_none());
}

#[test]
fn statistics_describe_blocks_without_reading_them() {
    let (_directory, path) = segment_file(&layout::segment(&sample(), &SMALLEST));
    let segment = Segment::open(path).unwrap();
    let stats: Vec<_> = segment
        .series()
        .flat_map(|series| series.blocks(i64::MIN, i64::MAX))
        .map(|block| {
            let stats = block.stats();
            let bounds = [stats.min, stats.max].map(f64::to_bits);
            (stats.start, stats.end, stats.count, bounds)
        })
        .collect();

    let bounds = |min: f64, max: f64| [min.to_bits(), max.to_bits()];
    let no_numbers = [0x7FF8_0000_0000_0000; 2];
    assert_eq!(
        stats,
        [
            (1000, 3000, 3, bounds(-0.0, 1.5)),
            (4000, 5000, 2, bounds(f64::INFINITY, f64::INFINITY)),
            (-5, -5, 1, no_numbers),
            (i64::MIN, i64::MAX, 2, bounds(-2.5, 1e9)),
        ]
    );
}

#[test]
fn invalid_input_is_rejected_and_leaves_nothing_behind() {
    let [first, second] = ["a", "b"].map(|name| Arc::new(key(name, &[])));
    let one = points(&[(1, 1.0)]);
    let cases = [
        vec![(&second, one.clone()), (&first, one.clone())],
        vec![(&first, one.clone()), (&first, one.clone())],
        vec![(&first, vec![])],
        vec![(&first, points(&[(2, 1.0), (1, 1.0)]))],
        vec![(&first, points(&[(1, 1.0), (1, 2.0)]))],
        // The violation is past the first block, which has already been written by then.
        vec![(&first, [ramp(MAX_BLOCK_POINTS), one.clone()].concat())],
    ];
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();

    for (case, mut series) in cases.into_iter().enumerate() {
        let mut writer = store.create_segment().unwrap();
        let (last, last_points) = series.pop().unwrap();
        for (key, points) in series {
            writer.add_series(key, points).unwrap();
        }
        let error = writer.add_series(last, last_points).unwrap_err();
        assert_eq!(error.code(), "INVALID_INPUT", "case {case}");

        let error = writer.add_series(&second, one.clone()).unwrap_err();
        assert_eq!(error.code(), "INVALID_INPUT", "case {case}");
        assert_eq!(writer.finish().unwrap_err().code(), "INVALID_INPUT");
        assert_eq!(names(directory.path()), ["MANIFEST"], "case {case}");
    }
}

#[test]
fn damage_to_any_byte_is_reported_and_affects_only_its_block() {
    let series = sample();
    let intact = layout::segment(&series, &SMALLEST);
    let blocks = HEADER_BYTES..layout::index_range(&intact).start;
    let (_directory, path) = segment_file(&intact);

    for position in 0..intact.len() {
        for mask in [0x01, 0x80, 0xFF] {
            let mut damaged = intact.clone();
            damaged[position] ^= mask;
            fs::write(&path, &damaged).unwrap();

            if !blocks.contains(&position) {
                let error = Segment::open(&path).unwrap_err();
                assert_eq!(error.code(), "CORRUPT", "byte {position}: {error}");
                assert!(error.to_string().contains("sample.seg"), "{error}");
                assert!(verify_segment(&path).is_err());
                continue;
            }

            let report = verify_segment(&path).unwrap();
            let [damage] = &report.damage[..] else {
                panic!("byte {position}: {:?}", report.damage);
            };
            assert!(damage.bytes.contains(&(position as u64)));
            assert_eq!(damage.fault, BlockFault::Checksum);
            assert_eq!((report.series, report.blocks), (3, 4));

            let segment = Segment::open(&path).unwrap();
            for (key, expected) in &series {
                let found = segment.get(key).unwrap().blocks(i64::MIN, i64::MAX);
                for (block, (found, points)) in found.zip(expected).enumerate() {
                    match found.read() {
                        Ok(found) => assert_eq!(bits(&found), bits(points)),
                        Err(error) => {
                            assert_eq!(error.code(), "CORRUPT");
                            assert_eq!((key, block), (&damage.series, damage.block));
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn verification_continues_past_damage() {
    let mut contents = layout::segment(&sample(), &SMALLEST);
    let last_block_byte = layout::index_range(&contents).start - 1;
    contents[HEADER_BYTES] ^= 1;
    contents[last_block_byte] ^= 1;
    let (_directory, path) = segment_file(&contents);

    let report = verify_segment(&path).unwrap();

    let damaged: Vec<_> = report
        .damage
        .iter()
        .map(|damage| (damage.series.to_string(), damage.block))
        .collect();
    assert_eq!(
        damaged,
        [
            ("cpu.usage".to_owned(), 0),
            (r#"mem.used{host="web-01"}"#.to_owned(), 0)
        ]
    );
    // The intact blocks hold two points and one point.
    assert_eq!((report.series, report.blocks, report.points), (3, 4, 3));
}

#[test]
fn truncated_and_extended_files_are_reported() {
    let intact = layout::segment(&sample(), &SMALLEST);
    let (_directory, path) = segment_file(&intact);
    for len in 0..intact.len() {
        fs::write(&path, &intact[..len]).unwrap();
        let error = Segment::open(&path).unwrap_err();
        assert_eq!(error.code(), "CORRUPT", "length {len}: {error}");
    }
    fs::write(&path, [&intact[..], &[0]].concat()).unwrap();
    assert_eq!(Segment::open(&path).unwrap_err().code(), "CORRUPT");
}

#[test]
fn block_errors_name_the_file_the_series_and_the_block() {
    let intact = layout::segment(&sample(), &PLAIN);
    let (_directory, path) = segment_file(&intact);
    // With plain columns, the first block takes 2 * (1 + 3 * 8) bytes.
    let second_block = HEADER_BYTES + 50;
    let mut damaged = intact;
    damaged[second_block] ^= 1;
    fs::write(&path, damaged).unwrap();

    let segment = Segment::open(&path).unwrap();
    let series = segment.get(&key("cpu.usage", &[])).unwrap();
    assert_eq!(
        series.read_range(0, 9999).unwrap_err().to_string(),
        format!(
            "{} is damaged: block 1 of series cpu.usage at bytes 62..96: checksum mismatch",
            path.display()
        )
    );
}

#[test]
fn blocks_outside_the_range_are_not_read() {
    let mut contents = layout::segment(&sample(), &SMALLEST);
    contents[HEADER_BYTES] ^= 1;
    let (_directory, path) = segment_file(&contents);
    let segment = Segment::open(path).unwrap();
    let series = segment.get(&key("cpu.usage", &[])).unwrap();

    assert_eq!(series.read_range(3001, 9999).unwrap().len(), 2);
    assert!(series.read_range(3001, 3999).unwrap().is_empty());
    assert!(series.read_range(3000, 9999).is_err());
}

#[test]
fn files_kept_open_are_never_mixed_up() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    // More than are kept open at once.
    let segments: Vec<_> = (0..40_i32)
        .map(|number| {
            let points = vec![Point::new(1, f64::from(number)), Point::new(2, 0.5)];
            write_segment(&mut store, &[(key("cpu", &[]), vec![points])])
        })
        .collect();
    let mut files = OpenFiles::default();
    for step in [1, 7, 39] {
        for position in (0..200).map(|index| index * step % segments.len()) {
            let series = segments[position].series().next().unwrap();
            let block = series.blocks(0, 9).next().unwrap();
            let value = f64::from(i32::try_from(position).unwrap());
            let expected = (vec![1, 2], vec![value, 0.5]);
            assert_eq!(block.read_columns(&mut files).unwrap(), expected);
        }
    }
}

#[test]
fn newer_versions_are_refused_by_name() {
    let mut contents = layout::segment(&sample(), &SMALLEST);
    contents[..HEADER_BYTES].copy_from_slice(&layout::header(*b"NVSG", 2));
    let (_directory, path) = segment_file(&contents);
    let error = Segment::open(path).unwrap_err();
    assert!(
        matches!(error, StorageError::UnsupportedVersion { version: 2, .. }),
        "{error}"
    );
}

#[test]
fn intact_checksums_do_not_excuse_an_impossible_index() {
    let (first, second) = (key("a", &[]), key("b", &[]));
    let one = || vec![points(&[(1, 1.0)])];
    let cases = [
        vec![(second, one()), (first.clone(), one())],
        vec![(first.clone(), one()), (first.clone(), one())],
        vec![(first.clone(), vec![])],
        vec![(first.clone(), vec![points(&[(2, 1.0), (1, 1.0)])])],
        vec![(
            first.clone(),
            vec![points(&[(1, 1.0)]), points(&[(1, 1.0)])],
        )],
        vec![(first, vec![ramp(MAX_BLOCK_POINTS + 1)])],
    ];
    for (case, series) in cases.iter().enumerate() {
        let (_directory, path) = segment_file(&layout::segment(series, &PLAIN));
        let error = Segment::open(path).unwrap_err();
        assert_eq!(error.code(), "CORRUPT", "case {case}: {error}");
    }

    let intact = layout::segment(&sample(), &PLAIN);
    let index = layout::index_range(&intact);
    let blocks = &intact[HEADER_BYTES..index.start];
    let gap = layout::assemble(&[blocks, &[0]].concat(), &intact[index]);
    let (_directory, path) = segment_file(&gap);
    assert_eq!(Segment::open(path).unwrap_err().code(), "CORRUPT");
}

#[test]
fn intact_checksums_do_not_excuse_points_that_differ_from_the_index() {
    let fault = |points: &[(i64, f64)], columns: &Columns| {
        let series = [(key("a", &[]), vec![layout::points(points)])];
        let (_directory, path) = segment_file(&layout::segment(&series, columns));
        verify_segment(&path).unwrap().damage[0].fault
    };
    let ordered = [(1, 1.0), (2, 2.0), (3, 3.0)];

    let unordered = [(1, 1.0), (3, 3.0), (2, 2.0), (4, 4.0)];
    assert_eq!(fault(&unordered, &PLAIN), BlockFault::Points);
    let other_values = Columns {
        values: |values| (PLAIN.values)(&vec![1.0; values.len()]),
        ..PLAIN
    };
    assert_eq!(fault(&ordered, &other_values), BlockFault::Points);
    let unknown_codec = Columns {
        timestamps: |_| vec![0xEE],
        ..PLAIN
    };
    assert!(matches!(
        fault(&ordered, &unknown_codec),
        BlockFault::Column(_)
    ));
}

#[test]
fn threads_can_read_one_segment_at_once() {
    let (_directory, path) = segment_file(&layout::segment(&sample(), &SMALLEST));
    let segment = Segment::open(path).unwrap();
    thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..50 {
                    assert_holds(&segment, &sample());
                }
            });
        }
    });
}

#[test]
fn a_timestamp_repeated_across_a_block_boundary_is_rejected() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let mut points = ramp(MAX_BLOCK_POINTS);
    points.push(points[MAX_BLOCK_POINTS - 1].clone());
    let mut writer = store.create_segment().unwrap();
    assert!(matches!(
        writer.add_series(&Arc::new(key("load", &[])), points),
        Err(StorageError::InvalidInput(_))
    ));
}

fn config(cases: u32) -> ProptestConfig {
    ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

/// Points with unique, ascending timestamps and values of any bit pattern.
fn any_points(
    timestamps: impl Strategy<Value = i64>,
    count: std::ops::Range<usize>,
) -> impl Strategy<Value = Vec<Point>> {
    collection::btree_map(timestamps, any::<u64>(), count).prop_map(|points| {
        points
            .into_iter()
            .map(|(timestamp, bits)| Point::new(timestamp, f64::from_bits(bits)))
            .collect()
    })
}

proptest! {
    #![proptest_config(config(128))]

    #[test]
    fn range_reads_agree_with_a_filter(
        points in any_points(-50_i64..50, 1..60),
        block_len in 1_usize..8,
        start in -60_i64..60,
        end in -60_i64..60,
    ) {
        let blocks: Vec<_> = points.chunks(block_len).map(<[Point]>::to_vec).collect();
        let overlapping = blocks
            .iter()
            .filter(|block| {
                block[0].timestamp <= end && block[block.len() - 1].timestamp >= start
            })
            .count();
        let mut series = sample();
        series.insert(2, (key("load", &[]), blocks));
        let (_directory, path) = segment_file(&layout::segment(&series, &SMALLEST));
        let segment = Segment::open(path).unwrap();
        let found = segment.get(&key("load", &[])).unwrap();

        let expected: Vec<_> = points
            .into_iter()
            .filter(|point| (start..=end).contains(&point.timestamp))
            .collect();
        prop_assert_eq!(bits(&found.read_range(start, end).unwrap()), bits(&expected));
        if start <= end {
            prop_assert_eq!(found.blocks(start, end).len(), overlapping);
        }
    }

    #[test]
    fn a_forged_index_never_causes_a_panic(
        random in collection::vec(any::<u8>(), 0..200),
        change in any::<Index>(),
        byte in any::<u8>(),
    ) {
        let intact = layout::segment(&sample(), &PLAIN);
        let range = layout::index_range(&intact);
        let blocks = &intact[HEADER_BYTES..range.start];
        let mut changed = intact[range].to_vec();
        let position = change.index(changed.len());
        changed[position] = byte;

        for index in [random, changed] {
            let (_directory, path) = segment_file(&layout::assemble(blocks, &index));
            // A forger can make up checksums, so this only has to return.
            let _ = verify_segment(&path);
        }
    }
}

proptest! {
    #![proptest_config(config(16))]

    #[test]
    fn written_points_are_read_back_exactly(
        first in any_points(any::<i64>(), 1..200),
        second in any_points(any::<i64>(), 1..200),
    ) {
        let series = [
            (key("a", &[]), vec![first]),
            (key("a", &[("host", "web-01")]), vec![second]),
        ];
        let directory = tempdir().unwrap();
        let mut store = SegmentStore::open(directory.path()).unwrap();
        assert_holds(&write_segment(&mut store, &series), &series);
    }
}
