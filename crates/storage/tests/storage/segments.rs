//! Segment files: writing, range reads, and damage.

use std::{fs, path::PathBuf, sync::Arc, thread};

use nova_compression::{TimestampCodec, ValueCodec};
use nova_storage::{
    BlockFault, BlockPoints, MAX_BLOCK_POINTS, OpenFiles, Segment, SegmentStore, StorageError,
    verify_segment,
};
use nova_types::{MAX_STORED_LABELS, MAX_STORED_SERIES_BYTES, Point, STORED_LABEL_BYTES};
use proptest::{collection, prelude::*, sample::Index};
use tempfile::{TempDir, tempdir};

use crate::layout::{
    self, Columns, HEADER_BYTES, HEADER_FIELDS, NEWEST, PLAIN, SMALLEST, STALE_MARKER, VERSIONS,
    assert_holds, bits, key, names, points, sample, stored_key, write_segment,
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
    for version in VERSIONS {
        let (_directory, path) = segment_file(&layout::segment(version, &sample(), &SMALLEST));
        let segment = Segment::open(path).unwrap();
        let stats: Vec<_> = segment
            .series()
            .flat_map(|series| series.blocks(i64::MIN, i64::MAX))
            .map(|block| {
                let stats = block.stats();
                let bounds = [stats.min, stats.max].map(f64::to_bits);
                let more = [stats.sum, stats.last].map(|value| value.map(f64::to_bits));
                (stats.start, stats.end, stats.count, bounds, more)
            })
            .collect();

        let bounds = |min: f64, max: f64| [min.to_bits(), max.to_bits()];
        let nan = 0x7FF8_0000_0000_0000;
        let more = |sum: u64, last: u64| [sum, last].map(|bits| (version > 1).then_some(bits));
        assert_eq!(
            stats,
            [
                (1000, 3000, 3, bounds(-0.0, 1.5), more(1.5_f64.to_bits(), 0)),
                (
                    4000,
                    5000,
                    2,
                    bounds(f64::INFINITY, f64::INFINITY),
                    more(nan, f64::INFINITY.to_bits())
                ),
                // The last value keeps the bits of its NaN.
                (-5, -5, 1, [nan; 2], more(nan, 0x7FF8_0000_0000_1234)),
                (
                    i64::MIN,
                    i64::MAX,
                    2,
                    bounds(-2.5, 1e9),
                    more(999_999_997.5_f64.to_bits(), (-2.5_f64).to_bits())
                ),
            ]
        );
    }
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
    for version in VERSIONS {
        let series = sample();
        let intact = layout::segment(version, &series, &SMALLEST);
        let blocks = layout::blocks_range(&intact);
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
                // One pair of columns for all blocks, whose lengths differ.
                let (mut files, mut columns) = (OpenFiles::default(), (Vec::new(), Vec::new()));
                for (key, expected) in &series {
                    let found = segment.get(key).unwrap().blocks(i64::MIN, i64::MAX);
                    for (block, (found, points)) in found.zip(expected).enumerate() {
                        let into =
                            found.read_columns_into(&mut files, std::mem::take(&mut columns));
                        match found.read() {
                            Ok(found) => {
                                assert_eq!(bits(&found), bits(points));
                                columns = into.unwrap();
                                let read: Vec<_> = columns
                                    .0
                                    .iter()
                                    .zip(&columns.1)
                                    .map(|(time, value)| Point::new(*time, *value))
                                    .collect();
                                assert_eq!(bits(&read), bits(points));
                            }
                            Err(error) => {
                                assert_eq!(error.code(), "CORRUPT");
                                assert_eq!((key, block), (&damage.series, damage.block));
                                assert_eq!(into.unwrap_err().code(), "CORRUPT");
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn verification_continues_past_damage() {
    for version in VERSIONS {
        let mut contents = layout::segment(version, &sample(), &SMALLEST);
        let blocks = layout::blocks_range(&contents);
        contents[blocks.start] ^= 1;
        contents[blocks.end - 1] ^= 1;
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
}

#[test]
fn truncated_and_extended_files_are_reported() {
    for version in VERSIONS {
        let intact = layout::segment(version, &sample(), &SMALLEST);
        let (_directory, path) = segment_file(&intact);
        for len in 0..intact.len() {
            fs::write(&path, &intact[..len]).unwrap();
            let error = Segment::open(&path).unwrap_err();
            assert_eq!(error.code(), "CORRUPT", "length {len}: {error}");
        }
        fs::write(&path, [&intact[..], &[0]].concat()).unwrap();
        assert_eq!(Segment::open(&path).unwrap_err().code(), "CORRUPT");
    }
}

#[test]
fn block_errors_name_the_file_the_series_and_the_block() {
    let intact = layout::segment(NEWEST, &sample(), &PLAIN);
    let (_directory, path) = segment_file(&intact);
    // With plain columns, the first block takes 2 * (1 + 3 * 8) bytes.
    let second_block = layout::blocks_range(&intact).start + 50;
    let mut damaged = intact;
    damaged[second_block] ^= 1;
    fs::write(&path, damaged).unwrap();

    let segment = Segment::open(&path).unwrap();
    let series = segment.get(&key("cpu.usage", &[])).unwrap();
    assert_eq!(
        series.read_range(0, 9999).unwrap_err().to_string(),
        format!(
            "{} is damaged: block 1 of series cpu.usage at bytes 138..172: checksum mismatch",
            path.display()
        )
    );
}

#[test]
fn blocks_outside_the_range_are_not_read() {
    for version in VERSIONS {
        let mut contents = layout::segment(version, &sample(), &SMALLEST);
        let first = layout::blocks_range(&contents).start;
        contents[first] ^= 1;
        let (_directory, path) = segment_file(&contents);
        let segment = Segment::open(path).unwrap();
        let series = segment.get(&key("cpu.usage", &[])).unwrap();

        assert_eq!(series.read_range(3001, 9999).unwrap().len(), 2);
        assert!(series.read_range(3001, 3999).unwrap().is_empty());
        assert!(series.read_range(3000, 9999).is_err());
    }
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

/// Points at regular intervals with values that repeat, as a gauge that rarely changes has them.
fn steady() -> Vec<Point> {
    let values = [
        (1.5, 1000),
        (f64::NAN, 500),
        (-0.0, 500),
        (STALE_MARKER, 10),
        (7.0, 2000),
    ];
    let values = values
        .into_iter()
        .flat_map(|(value, len)| std::iter::repeat_n(value, len));
    // The interval changes once.
    let timestamps = (0..3000)
        .map(|at| 1_000 + at * 10)
        .chain((0..).map(|at| 50_000 + at * 15));
    timestamps
        .zip(values)
        .map(|(timestamp, value)| Point::new(timestamp, value))
        .collect()
}

/// A block whose columns both store runs is read as runs, which hold exactly its points. Others are read as columns.
#[test]
fn blocks_of_runs_are_read_as_runs() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let steady = steady();
    let segment = write_segment(
        &mut store,
        &[
            (key("ramp", &[]), vec![ramp(100)]),
            (key("steady", &[]), vec![steady.clone()]),
        ],
    );
    let mut files = OpenFiles::default();
    let series = segment.get(&key("steady", &[])).unwrap();
    let mut read = Vec::new();
    for block in series.blocks(i64::MIN, i64::MAX) {
        let BlockPoints::Runs(timestamps, values) = block.read_points(&mut files).unwrap() else {
            panic!("a steady block is read as columns");
        };
        // The first point, and the first after the interval changes, are runs of their own.
        assert!(
            timestamps.len() <= 4 && values.len() <= 5,
            "{timestamps:?} {values:?}"
        );
        let timestamps = timestamps
            .iter()
            .flat_map(|run| (0..i64::from(run.len)).map(move |at| run.first + at * run.step));
        let values = values
            .iter()
            .flat_map(|run| std::iter::repeat_n(run.value, run.len as usize));
        let points: Vec<_> = timestamps
            .zip(values)
            .map(|(timestamp, value)| Point::new(timestamp, value))
            .collect();
        let (columns, column_values) = block.read_columns(&mut files).unwrap();
        assert_eq!(points.len(), columns.len());
        let expected: Vec<_> = columns
            .into_iter()
            .zip(column_values)
            .map(|(timestamp, value)| Point::new(timestamp, value))
            .collect();
        assert_eq!(bits(&points), bits(&expected));
        read.extend(points);
    }
    assert_eq!(bits(&read), bits(&steady));

    let series = segment.get(&key("ramp", &[])).unwrap();
    let block = series.blocks(i64::MIN, i64::MAX).next().unwrap();
    let expected = block.read_columns(&mut files).unwrap();
    assert_eq!(
        block.read_points(&mut files).unwrap(),
        BlockPoints::Columns(expected)
    );
}

/// Runs are checked against the index like columns.
#[test]
fn runs_that_differ_from_the_index_are_found() {
    let described = layout::points(&[(10, 1.0), (20, 1.0), (30, 1.0), (40, 2.0)]);
    let other_last = layout::points(&[(10, 1.0), (20, 1.0), (30, 1.0), (40, 3.0)]);
    let other_bounds = layout::points(&[(10, 0.5), (20, 0.5), (30, 1.0), (40, 2.0)]);
    let other_end = layout::points(&[(10, 1.0), (20, 1.0), (30, 1.0), (50, 2.0)]);
    for (stored, is_damaged) in [
        (described.clone(), false),
        (other_last, true),
        (other_bounds, true),
        (other_end, true),
    ] {
        let [described, stored] =
            [described.clone(), stored].map(|points| [(key("a", &[]), vec![points])]);
        let runs = Columns {
            timestamps: |timestamps| TimestampCodec::DeltaRuns.encode(timestamps),
            values: |values| ValueCodec::Runs.encode(values),
            part: SMALLEST.part,
        };
        let blocks = layout::encode_blocks(&stored, &runs);
        let contents = layout::segment_with(2, &described, &blocks, &runs);
        let (_directory, path) = segment_file(&contents);
        let segment = Segment::open(&path).unwrap();
        let series = segment.series().next().unwrap();
        let block = series.blocks(0, 99).next().unwrap();
        let read = block.read_points(&mut OpenFiles::default());
        assert_eq!(read.is_err(), is_damaged, "{read:?}");
        if !is_damaged {
            assert!(matches!(read, Ok(BlockPoints::Runs(..))), "{read:?}");
        }
    }
}

#[test]
fn newer_versions_are_refused_by_name() {
    let mut contents = layout::segment(NEWEST, &sample(), &SMALLEST);
    contents[..HEADER_BYTES].copy_from_slice(&layout::header(*b"NVSG", NEWEST + 1));
    let (_directory, path) = segment_file(&contents);
    let error = Segment::open(path).unwrap_err();
    assert!(
        matches!(error, StorageError::UnsupportedVersion { version, .. } if version == NEWEST + 1),
        "{error}"
    );
}

#[test]
fn intact_checksums_do_not_excuse_an_impossible_index() {
    for version in VERSIONS {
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
            let (_directory, path) = segment_file(&layout::segment(version, series, &PLAIN));
            let error = Segment::open(path).unwrap_err();
            assert_eq!(error.code(), "CORRUPT", "case {case}: {error}");
        }

        let gap = layout::with_gap(&layout::segment(version, &sample(), &PLAIN));
        let (_directory, path) = segment_file(&gap);
        assert_eq!(Segment::open(path).unwrap_err().code(), "CORRUPT");
    }
}

#[test]
fn intact_checksums_do_not_excuse_points_that_differ_from_the_index() {
    let ordered = [(1, 1.0), (2, 2.0), (3, 3.0)];
    let unordered = [(1, 1.0), (3, 3.0), (2, 2.0), (4, 4.0)];
    for version in VERSIONS {
        // The points that the index describes, and those in the block.
        let fault = |described: &[(i64, f64)], stored: &[(i64, f64)], columns: &Columns| {
            let [described, stored] =
                [described, stored].map(|points| [(key("a", &[]), vec![layout::points(points)])]);
            let blocks = layout::encode_blocks(&stored, columns);
            let contents = layout::segment_with(version, &described, &blocks, &PLAIN);
            let (_directory, path) = segment_file(&contents);
            verify_segment(&path).unwrap().damage[0].fault
        };
        assert_eq!(fault(&unordered, &unordered, &PLAIN), BlockFault::Points);
        for other in [
            [(0, 1.0), (2, 2.0), (3, 3.0)],
            [(1, 1.0), (2, 2.0), (4, 3.0)],
            [(1, 0.0), (2, 2.0), (3, 3.0)],
            [(1, 1.0), (2, 2.0), (3, 4.0)],
        ] {
            assert_eq!(fault(&ordered, &other, &PLAIN), BlockFault::Points);
        }
        let unknown_codec = Columns {
            timestamps: |_| vec![0xEE],
            ..PLAIN
        };
        assert!(matches!(
            fault(&ordered, &ordered, &unknown_codec),
            BlockFault::Column(_)
        ));
    }
}

/// Markers count as points, but only they are left out of the sum.
#[test]
fn stale_markers_are_counted_and_left_out_of_the_sum() {
    let nan = f64::from_bits(0x7FF8_0000_0000_0000);
    // NaN values whose bits are close to those of a marker.
    let close = [
        0x7FF0_0000_0000_0001,
        0x7FF8_0000_0000_0002,
        0xFFF0_0000_0000_0002,
    ];
    let [first, second, third] = close.map(f64::from_bits);
    let blocks: [(&[f64], u32, f64, [f64; 2]); 6] = [
        (&[1.0, STALE_MARKER, 2.5], 1, 3.5, [1.0, 2.5]),
        (&[1.0, 2.5, STALE_MARKER], 1, 3.5, [1.0, 2.5]),
        (&[STALE_MARKER, STALE_MARKER], 2, 0.0, [nan; 2]),
        (&[4.0, first, second, third], 0, nan, [4.0; 2]),
        (&[STALE_MARKER, nan, 4.0], 1, nan, [4.0; 2]),
        (&[1.0, 2.5], 0, 3.5, [1.0, 2.5]),
    ];
    let mut time = 0;
    let points = blocks.map(|(values, ..)| {
        let points = values.iter().map(|value| {
            time += 1;
            Point::new(time, *value)
        });
        points.collect::<Vec<_>>()
    });
    let series = [(key("a", &[]), points.to_vec())];
    for columns in [PLAIN, SMALLEST] {
        let (_directory, path) = segment_file(&layout::segment(2, &series, &columns));
        assert!(verify_segment(&path).unwrap().damage.is_empty());
        let segment = Segment::open(path).unwrap();
        assert_holds(&segment, &series);
        let found = segment.series().next().unwrap();
        for (block, (values, markers, sum, bounds)) in found.blocks(0, 99).zip(blocks) {
            let stats = block.stats();
            assert_eq!(stats.count as usize, values.len());
            assert_eq!(stats.markers, Some(markers));
            let [last, found_sum] = [stats.last, stats.sum].map(|value| value.unwrap().to_bits());
            assert_eq!(found_sum, sum.to_bits(), "{values:?}");
            assert_eq!(last, values[values.len() - 1].to_bits());
            assert_eq!(
                [stats.min, stats.max].map(f64::to_bits),
                bounds.map(f64::to_bits)
            );
        }
    }
}

/// A wrong number of markers is found whenever the block is read, also for a query.
#[test]
fn a_wrong_number_of_markers_is_found() {
    let nan = f64::from_bits(0x7FF8_0000_0000_0000);
    for values in [[STALE_MARKER, nan], [nan, STALE_MARKER]] {
        // Nothing but the number of markers and the sum differs.
        let [described, stored] = values.map(|value| {
            let points = layout::points(&[(1, 1.0), (2, value), (3, 2.0)]);
            [(key("a", &[]), vec![points])]
        });
        let blocks = layout::encode_blocks(&stored, &PLAIN);
        for version in VERSIONS {
            let contents = layout::segment_with(version, &described, &blocks, &PLAIN);
            let (_directory, path) = segment_file(&contents);
            let segment = Segment::open(&path).unwrap();
            let series = segment.series().next().unwrap();
            let block = series.blocks(0, 9).next().unwrap();
            let read = block.read_columns(&mut OpenFiles::default());
            assert_eq!(read.is_err(), version > 1);
        }
    }
}

/// Only a newer index says what the sum and the last value are, so only there they can be wrong.
#[test]
fn a_wrong_sum_or_last_value_is_found() {
    let described = [(1, 1.0), (2, 2.0), (3, 3.0), (4, 1.5)];
    let other_sum = [(1, 1.0), (2, 2.5), (3, 3.0), (4, 1.5)];
    let other_last = [(1, 1.0), (2, 1.5), (3, 3.0), (4, 2.0)];
    for (stored, is_found_by_queries) in [(other_sum, false), (other_last, true)] {
        let [described, stored] =
            [described, stored].map(|points| [(key("a", &[]), vec![layout::points(&points)])]);
        let blocks = layout::encode_blocks(&stored, &PLAIN);
        for version in VERSIONS {
            let contents = layout::segment_with(version, &described, &blocks, &PLAIN);
            let (_directory, path) = segment_file(&contents);
            let is_known = version > 1;
            let report = verify_segment(&path).unwrap();
            assert_eq!(report.damage.len(), usize::from(is_known));

            // Reading for a query leaves the sum out, to save time.
            let segment = Segment::open(&path).unwrap();
            let series = segment.series().next().unwrap();
            let block = series.blocks(0, 9).next().unwrap();
            let read = block.read_columns(&mut OpenFiles::default());
            assert_eq!(read.is_err(), is_known && is_found_by_queries);
        }
    }
}

/// Each number in a header of version 2 is checked, even if its checksum was made up to match.
#[test]
fn a_header_has_to_describe_the_rest() {
    let intact = layout::segment(2, &sample(), &SMALLEST);
    for position in HEADER_FIELDS {
        let mut changed = intact.clone();
        changed[position] ^= 1;
        layout::reseal_header(&mut changed);
        let (_directory, path) = segment_file(&changed);
        let error = Segment::open(path).unwrap_err();
        assert_eq!(error.code(), "CORRUPT", "byte {position}: {error}");
    }
}

/// Rules of the index that nothing else depends on, so a reader has to check them by themselves.
#[test]
fn a_made_up_index_has_to_follow_every_rule() {
    let intact = layout::segment(2, &sample(), &PLAIN);
    let opens = |contents: &[u8]| {
        let (_directory, path) = segment_file(contents);
        match Segment::open(path) {
            Ok(_) => true,
            Err(error) => {
                assert_eq!(error.code(), "CORRUPT", "{error}");
                false
            }
        }
    };
    let part = |rows: &[u8]| {
        let part = (PLAIN.part)(rows);
        let len = u32::try_from(part.len()).unwrap().to_le_bytes();
        [&len[..], &part].concat()
    };
    let strings = |names: &[&str]| -> Vec<u8> {
        let row = |name: &&str| [&[u8::try_from(name.len()).unwrap()], name.as_bytes()].concat();
        names.iter().flat_map(row).collect()
    };
    let with_strings = |section: &[u8]| layout::with_section(&intact, 0, section);

    let names = ["cpu.usage", "host", "lagos", "mem.used", "region", "web-01"];
    assert_eq!(with_strings(&part(&strings(&names))), intact);
    // Each name is used once, but in the wrong order.
    let unordered = ["cpu.usage", "host", "web-01", "mem.used", "region", "lagos"];
    assert!(!opens(&with_strings(&part(&strings(&unordered)))));
    // Names that no series uses are allowed, as long as they are in order.
    let more: Vec<_> = (0..130_000).map(|number| format!("x{number:07}")).collect();
    let more: Vec<_> = more.iter().map(String::as_str).collect();
    let (names, more) = (strings(&names), strings(&more));
    let (half, rest) = more.split_at(more.len() / 18 * 9);
    let in_parts = [part(&names), part(half), part(rest)].concat();
    assert!(opens(&with_strings(&in_parts)));
    let too_long = [part(&names), part(&more)].concat();
    assert!(!opens(&with_strings(&too_long)));
    let empty = [part(&names), part(&[])].concat();
    assert!(!opens(&with_strings(&empty)));

    // One of the four blocks belongs to no series.
    let rows = [0, 0, 2, 0, 2, 1, 5, 4, 2, 1, 3, 1, 1, 5, 1];
    assert_eq!(layout::with_section(&intact, 1, &part(&rows)), intact);
    let mut fewer = rows;
    fewer[2] = 1;
    assert!(!opens(&layout::with_section(&intact, 1, &part(&fewer))));
    // No more series are read than the header announces, so it doesn't matter that this one is invalid.
    let more = [&rows[..], &[99]].concat();
    let (_directory, path) = segment_file(&layout::with_section(&intact, 1, &part(&more)));
    let error = Segment::open(path).unwrap_err().to_string();
    assert!(error.contains("header does not match the index"), "{error}");

    // Every series has a block, so this is refused before any name is read.
    let mut more_series = intact.clone();
    // The header has the number of series at 76.
    assert_eq!(more_series[76..80], [3, 0, 0, 0]);
    more_series[76] = 5;
    layout::reseal(&mut more_series);
    let error = open_error(&more_series).unwrap();
    assert!(error.contains("more series than blocks"), "{error}");

    // The fourth column has the number of markers of each block, and the first block has 3 points. Each
    // column is a length, a zero, and 8 bytes for each of 4 blocks.
    let first_markers = layout::sections(&intact)[3].start + 5 + 3 * 34 + 2;
    for (markers, is_possible) in [(3, true), (4, false)] {
        let mut changed = intact.clone();
        assert_eq!(changed[first_markers..first_markers + 8], [0; 8]);
        changed[first_markers] = markers;
        layout::reseal(&mut changed);
        assert_eq!(opens(&changed), is_possible);
    }

    // Blocks without any bytes would let a short file describe any number of them.
    let mut blocks = layout::encode_blocks(&sample(), &PLAIN);
    assert!(opens(&layout::segment_with(2, &sample(), &blocks, &PLAIN)));
    blocks[1][1].clear();
    assert!(!opens(&layout::segment_with(2, &sample(), &blocks, &PLAIN)));
}

/// Returns why a file can't be opened, or `None` if it can.
fn open_error(contents: &[u8]) -> Option<String> {
    let (_directory, path) = segment_file(contents);
    let error = Segment::open(path).err()?;
    assert_eq!(error.code(), "CORRUPT", "{error}");
    Some(error.to_string())
}

/// A file with three pages, of which the last describes one block.
fn three_pages() -> Vec<u8> {
    let blocks = (0..1025).map(|time| points(&[(time, 1.5)]));
    let series = [(key("a", &[]), blocks.collect::<Vec<_>>())];
    let contents = layout::segment(2, &series, &PLAIN);
    assert_eq!(layout::directory_rows(&contents).len(), 3);
    assert_eq!(open_error(&contents), None);
    contents
}

/// Everything in a row is compared with its page, even if all checksums were made up to match.
#[test]
fn a_directory_has_to_describe_every_page() {
    let intact = three_pages();
    let rows = layout::directory_rows(&intact);
    for row in &rows {
        // The checksum is in bytes 4 to 7, and made up below.
        for position in (0..4).chain(8..32) {
            let mut changed = intact.clone();
            changed[row.start + position] ^= 1;
            layout::reseal(&mut changed);
            assert!(open_error(&changed).is_some(), "byte {position}, {row:?}");
        }
    }

    // Nothing but the checksum of the page depends on its last byte.
    let mut damaged = intact.clone();
    *damaged.last_mut().unwrap() ^= 1;
    assert!(open_error(&damaged).unwrap().contains("checksum"));
    layout::reseal(&mut damaged);
    assert_eq!(open_error(&damaged), None);

    // The number of rows follows from the number of blocks.
    let [first, second, third] = [0, 1, 2].map(|row| &intact[rows[row].clone()]);
    for rows in [
        [first, second].concat(),
        [first, second, third, third].concat(),
        [first, second, third, &[0]].concat(),
        Vec::new(),
    ] {
        let changed = layout::with_section(&intact, 2, &rows);
        let error = open_error(&changed).unwrap();
        assert!(error.contains("number of blocks"), "{error}");
    }
}

#[test]
fn pages_have_to_be_in_order_and_fill_the_file() {
    let intact = three_pages();
    let rows = layout::directory_rows(&intact);
    // Both full pages have the same length.
    let pages = &intact[layout::sections(&intact)[3].clone()];
    let len = u32::from_le_bytes(*intact[rows[0].clone()].first_chunk().unwrap());
    let (first, rest) = pages.split_at(len as usize);
    let (second, last) = rest.split_at(len as usize);

    // Two pages change places with their rows.
    let swapped = layout::with_section(&intact, 3, &[second, first, last].concat());
    let in_order = [1, 0, 2].map(|row| &intact[rows[row].clone()]);
    let mut swapped = layout::with_section(&swapped, 2, &in_order.concat());
    let error = open_error(&swapped).unwrap();
    assert!(error.contains("directory does not match"), "{error}");
    // Each describes the blocks of the other one now, so the blocks of the series are out of order.
    for row in &rows[..2] {
        let offset = row.start + 8..row.start + 16;
        swapped[offset.clone()].copy_from_slice(&intact[offset]);
    }
    layout::reseal(&mut swapped);
    assert!(open_error(&swapped).is_some());

    // The directory alone shows that a page starts after the next one, before any page is unpacked.
    let mut unordered = intact.clone();
    for (row, other) in [(1, 2), (2, 1)] {
        let offset = |row: usize| rows[row].start + 8..rows[row].start + 16;
        unordered[offset(row)].copy_from_slice(&intact[offset(other)]);
    }
    layout::reseal(&mut unordered);
    let error = open_error(&unordered).unwrap();
    assert!(error.contains("directory does not match"), "{error}");

    // A plain page has five bytes before its columns. Nothing may follow them.
    let longer = (PLAIN.part)(&[&last[5..], &[0]].concat());
    let longer = layout::with_section(&intact, 3, &[first, second, &longer].concat());
    let error = open_error(&longer).unwrap();
    assert!(error.contains("too long"), "{error}");

    // The first block has to follow the header, even if everything else agrees that it starts later.
    let mut gap = intact.clone();
    gap.insert(layout::HEADER_2_BYTES, 0);
    let offsets = rows.iter().map(|row| row.start + 1 + 8);
    // The header has the length of the file at 12 and the end of the blocks at 20.
    for offset in offsets.chain([12, 20]) {
        let number = u64::from_le_bytes(*gap[offset..].first_chunk().unwrap()) + 1;
        gap[offset..offset + 8].copy_from_slice(&number.to_le_bytes());
    }
    layout::reseal(&mut gap);
    let error = open_error(&gap).unwrap();
    assert!(error.contains("directory does not match"), "{error}");

    // Nothing may follow the last page either.
    let mut longer = [&intact[..], &[0]].concat();
    let file_bytes = longer.len() as u64;
    longer[12..20].copy_from_slice(&file_bytes.to_le_bytes());
    layout::reseal_header(&mut longer);
    let error = open_error(&longer).unwrap();
    assert!(error.contains("length of the file"), "{error}");
}

/// Names can be long, and labels any text.
#[test]
fn names_can_be_as_long_as_every_reader_accepts() {
    let text = "x".repeat(MAX_STORED_SERIES_BYTES + 1);
    let names: Vec<_> = (0..=MAX_STORED_LABELS).map(|n| format!("{n:04}")).collect();
    let many: Vec<_> = names.iter().map(|name| (name.as_str(), "v")).collect();
    let long = |len| [("n", &text[..len])];
    let room = MAX_STORED_SERIES_BYTES - "m".len() - "n".len() - STORED_LABEL_BYTES;
    let (longest, too_long) = (long(room), long(room + 1));

    for (metric, labels) in [
        ("m", &longest[..]),
        ("m", &many[1..]),
        (&text[1..], &[]),
        ("m", &[("service.name", "two\nlines\0"), ("é", "\u{85}")]),
    ] {
        let contents = layout::segment_of_names(metric, labels);
        let series = [(
            stored_key(metric, labels),
            vec![layout::points(&[(1, 1.0)])],
        )];
        assert_eq!(contents, layout::segment(2, &series, &PLAIN));
        let (_directory, path) = segment_file(&contents);
        let segment = Segment::open(&path).unwrap();
        assert_holds(&segment, &series);
        assert!(segment.get(&series[0].0).is_some());
        assert!(verify_segment(&path).unwrap().damage.is_empty());

        // Nothing ever wrote such a name in version 1, whose files are read by the same rule.
        let (_directory, path) = segment_file(&layout::segment(1, &series, &PLAIN));
        assert_holds(&Segment::open(path).unwrap(), &series);
    }

    for (metric, labels, reason) in [
        ("m", &too_long[..], "the names of a series are too long"),
        ("mm", &longest, "the names of a series are too long"),
        ("m", &many, "a series has too many labels"),
        (&text, &[], "a name is too long"),
        ("a b", &[], "invalid metric name"),
        ("", &[], "invalid metric name"),
        ("m", &[("n", "")], "invalid labels"),
        ("m", &[("", "v")], "invalid labels"),
        ("m", &[("n", "a"), ("n", "b")], "invalid labels"),
    ] {
        let (_directory, path) = segment_file(&layout::segment_of_names(metric, labels));
        for error in [
            Segment::open(&path).unwrap_err(),
            verify_segment(&path).unwrap_err(),
        ] {
            assert_eq!(error.code(), "CORRUPT");
            assert!(error.to_string().contains(reason), "{reason}: {error}");
        }
    }
}

#[test]
fn a_segment_without_series_is_never_written() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let error = store.create_segment().unwrap().finish().unwrap_err();
    assert_eq!(error.code(), "INVALID_INPUT");
    assert_eq!(names(directory.path()), ["MANIFEST"]);

    let (_directory, path) = segment_file(&layout::segment(2, &[], &PLAIN));
    assert_eq!(Segment::open(path).unwrap_err().code(), "CORRUPT");
    // Version 1 allowed it.
    let (_directory, path) = segment_file(&layout::segment(1, &[], &PLAIN));
    assert_eq!(Segment::open(path).unwrap().span(), None);
}

#[test]
fn threads_can_read_one_segment_at_once() {
    let (_directory, path) = segment_file(&layout::segment(NEWEST, &sample(), &SMALLEST));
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
        let (_directory, path) = segment_file(&layout::segment(NEWEST, &series, &SMALLEST));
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
        section in any::<Index>(),
        change in any::<Index>(),
        byte in any::<u8>(),
    ) {
        for version in VERSIONS {
            let intact = layout::segment(version, &sample(), &PLAIN);
            let sections = layout::sections(&intact);
            let section = section.index(sections.len());
            let mut changed = intact[sections[section].clone()].to_vec();
            let position = change.index(changed.len());
            changed[position] = byte;

            // As random bytes are hardly ever a part of an index, one of them is made up too.
            let page = (PLAIN.part)(&random);
            let len = u32::try_from(page.len()).unwrap().to_le_bytes();
            let part = [&len[..], &page].concat();
            for contents in [&random, &changed, &part, &page] {
                let (_directory, path) =
                    segment_file(&layout::with_section(&intact, section, contents));
                // A forger can make up checksums, so this only has to return.
                let _ = verify_segment(&path);
            }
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
