//! A segment must return exactly the points that its index describes, or say which are damaged.

#![no_main]

use std::{path::Path, sync::Arc};

use libfuzzer_sys::fuzz_target;
use nova_compression::{TimestampCodec, ValueCodec};
use nova_fuzz::{
    Edits, Input, contents,
    layout::{
        self, Columns, HEADER_FIELDS, PLAIN, SMALLEST, STALE_MARKER, Series, VERSIONS, bits, key,
        stored_key,
    },
    write_file,
};
use nova_storage::{
    BlockFault, BlockStats, MAX_BLOCK_POINTS, Segment, SegmentReport, SegmentSeries, SegmentStore,
    StorageError, verify_segment,
};
use nova_types::{
    LabelSet, MAX_STORED_LABELS, MAX_STORED_SERIES_BYTES, Point, STORED_LABEL_BYTES, SeriesKey, Sum,
};

const COLUMNS: [Columns; 5] = [
    PLAIN,
    Columns {
        timestamps: |timestamps| TimestampCodec::Delta.encode(timestamps),
        values: |values| ValueCodec::Xor.encode(values),
        ..SMALLEST
    },
    Columns {
        timestamps: |timestamps| TimestampCodec::DeltaOfDelta.encode(timestamps),
        values: |values| ValueCodec::Runs.encode(values),
        ..SMALLEST
    },
    Columns {
        timestamps: |timestamps| TimestampCodec::DeltaRuns.encode(timestamps),
        values: |values| ValueCodec::Xor.encode(values),
        ..SMALLEST
    },
    Columns {
        timestamps: |timestamps| TimestampCodec::DeltaRuns.encode(timestamps),
        values: |values| ValueCodec::Decimal.encode(values),
        ..SMALLEST
    },
];

/// The byte that stands for a series with many blocks.
const MANY_BLOCKS: u8 = 0x8E;

fuzz_target!(|input: &[u8]| {
    let mut input = Input(input);
    let choice = usize::from(input.byte());
    let columns = &COLUMNS[choice % COLUMNS.len()];
    let version = VERSIONS[choice / 64 % VERSIONS.len()];
    let edits = [input.edits(), input.edits(), input.edits()];
    let mut range = [input.byte(), input.byte()].map(|byte| i64::from(byte.cast_signed()) * 4);
    // The engine and the query layer refuse ranges that end before they start.
    range.sort_unstable();
    let [start, end] = range;
    let series = series(&mut input);
    let (segment, is_changed) = encode(version, &series, columns, &edits);
    let path = write_file("sample.seg", &segment);

    // Only version 1 can have no series.
    let is_valid = has_valid_index(&series)
        && match version {
            1 => series.iter().all(|(key, _)| is_accepted_today(key)),
            _ => !series.is_empty(),
        };
    match Segment::open(&path) {
        Ok(opened) => {
            assert!(is_changed || is_valid, "{series:?}");
            assert_eq!(opened.file_bytes(), segment.len() as u64);
            let report = check(&opened, start, end);
            if !is_changed {
                // The index can't tell that points within a block are out of order. Reading does.
                let blocks = series.iter().flat_map(|(_, blocks)| blocks);
                let unordered = blocks.filter(|points| !is_ascending(points)).count();
                assert_eq!(report.damage.len(), unordered);
                assert!(
                    report
                        .damage
                        .iter()
                        .all(|damage| damage.fault == BlockFault::Points)
                );
                if unordered == 0 {
                    layout::assert_holds(&opened, &series);
                }
            }
            check_merge(&path, opened, &report, start);
        }
        Err(error) => {
            assert!(is_changed || !is_valid, "{error}");
            assert_eq!(error.code(), "CORRUPT");
            assert!(verify_segment(&path).is_err());
        }
    }
    assert_eq!(contents(&path), segment);
});

/// Takes series from the input. Some lists break a rule, such as the order of keys or timestamps.
fn series(input: &mut Input) -> Vec<Series> {
    let mut series = Vec::new();
    let mut name = 0_u16;
    while !input.is_empty() {
        let choices = input.byte();
        // Mostly the next name, and sometimes the same one again.
        name += u16::from(choices % 16 != 15);
        let metric = format!("m{:05}", name / 8);
        let key = match name % 8 {
            0 => key(&metric, &[]),
            1 => key(&metric, &[("host", "a")]),
            2 => key(&metric, &[("host", "a"), ("region", "são")]),
            3 => key(&metric, &[("host", "b")]),
            // The rest only fits into version 2, up to the limits that it has.
            4 => stored_key(&metric, &[("host", "b\n")]),
            5 => stored_key(&metric, &[("service.name", "\0"), ("é", "\u{85}")]),
            6 => {
                let room = MAX_STORED_SERIES_BYTES - metric.len() - "t".len() - STORED_LABEL_BYTES;
                stored_key(&metric, &[("t", &"x".repeat(room))])
            }
            _ => {
                let names: Vec<_> = (0..MAX_STORED_LABELS).map(|n| format!("u{n:03}")).collect();
                let labels: Vec<_> = names.iter().map(|name| (name.as_str(), "v")).collect();
                stored_key(&metric, &labels)
            }
        };
        let mut timestamp = i64::from(input.byte().cast_signed());
        let blocks = if choices == MANY_BLOCKS {
            // Enough for two pages of the index, which would hardly ever happen otherwise.
            let times = (0..600).map(|step| timestamp.wrapping_add(step));
            times.map(|time| vec![Point::new(time, 1.5)]).collect()
        } else {
            let blocks = (0..(choices >> 4) % 4).map(|_| block(input, &mut timestamp));
            blocks.collect()
        };
        series.push((key, blocks));
    }
    series
}

/// Takes the points of a block from the input, and moves `timestamp` past them.
fn block(input: &mut Input, timestamp: &mut i64) -> Vec<Point> {
    let count = 1 + input.byte() % 16;
    let points = (0..count).map(|_| {
        let value = match input.byte() {
            0xFF => f64::from_bits(input.number()),
            0x80 => STALE_MARKER,
            small => f64::from(small.cast_signed()) / 4.0,
        };
        let point = Point::new(*timestamp, value);
        *timestamp = match input.byte() {
            0xFF => input.number().cast_signed(),
            step => timestamp.wrapping_add(step.into()),
        };
        point
    });
    points.collect()
}

/// Returns whether a reader has to accept the index of these series.
fn has_valid_index(series: &[Series]) -> bool {
    series.is_sorted_by(|(earlier, _), (later, _)| earlier < later)
        && series.iter().all(|(_, blocks)| {
            let span = |points: &[Point]| (points[0].timestamp, points[points.len() - 1].timestamp);
            let spans: Vec<_> = blocks.iter().map(|points| span(points)).collect();
            !spans.is_empty()
                && spans.iter().all(|(start, end)| start <= end)
                && spans.is_sorted_by(|(_, end), (start, _)| end < start)
        })
}

/// Returns whether clients can send a key, which version 1 depends on.
fn is_accepted_today(key: &SeriesKey) -> bool {
    LabelSet::new(key.labels.iter()).is_ok()
}

fn is_ascending(points: &[Point]) -> bool {
    points.is_sorted_by(|earlier, later| earlier.timestamp < later.timestamp)
}

/// Encodes a segment with correct checksums for whatever the edits to its blocks, its index, and its
/// header leave. Returns whether they changed anything.
fn encode(
    version: u32,
    series: &[Series],
    columns: &Columns,
    [block_edits, index_edits, header_edits]: &[Edits; 3],
) -> (Vec<u8>, bool) {
    let mut blocks = layout::encode_blocks(series, columns);
    let mut bytes = blocks.concat().concat();
    let mut is_changed = block_edits.apply(&mut bytes);
    let mut rest = &bytes[..];
    for column in blocks.iter_mut().flatten() {
        let (changed, others) = rest.split_at(column.len());
        column.copy_from_slice(changed);
        rest = others;
    }
    let mut segment = layout::segment_with(version, series, &blocks, columns);
    for section in layout::sections(&segment) {
        is_changed |= index_edits.apply(&mut segment[section]);
    }
    layout::reseal(&mut segment);
    if version > 1 {
        is_changed |= header_edits.apply(&mut segment[HEADER_FIELDS]);
        layout::reseal_header(&mut segment);
    }
    (segment, is_changed)
}

/// Compares every way to read a segment with each other.
fn check(segment: &Segment, start: i64, end: i64) -> SegmentReport {
    let report = verify_segment(segment.path()).expect("the index is intact");
    assert!(
        segment
            .series()
            .is_sorted_by(|earlier, later| earlier.key() < later.key())
    );
    let (mut points, mut intact, mut blocks) = (0, 0, 0);
    let mut damage = report.damage.iter();
    for series in segment.series() {
        let found = segment.get(series.key()).expect("the series is listed");
        assert_eq!(found.key(), series.key());
        let mut last_end = None;
        for (position, block) in series.blocks(i64::MIN, i64::MAX).enumerate() {
            let stats = block.stats();
            assert!(stats.start <= stats.end && last_end.is_none_or(|last| last < stats.start));
            last_end = Some(stats.end);
            points += u64::from(stats.count);
            blocks += 1;
            match block.read() {
                Ok(points) => {
                    check_stats(&points, &stats);
                    intact += points.len() as u64;
                }
                Err(StorageError::DamagedBlock(found)) => {
                    assert_eq!((&found.series, found.block), (series.key(), position));
                    let reported = damage.next().expect("the damage is reported");
                    assert_eq!(
                        (&found.bytes, found.fault),
                        (&reported.bytes, reported.fault)
                    );
                }
                Err(error) => panic!("{error}"),
            }
        }
        check_range(&series, start, end);
    }
    assert!(damage.next().is_none());
    assert_eq!(segment.points(), points);
    let expected = (segment.series().len() as u64, blocks, intact);
    assert_eq!((report.series, report.blocks, report.points), expected);
    report
}

/// The points of a block must be what its statistics say, since queries rely on those alone.
fn check_stats(points: &[Point], stats: &BlockStats) {
    assert!(points.len() <= MAX_BLOCK_POINTS && is_ascending(points));
    assert_eq!(points.len(), stats.count as usize);
    assert_eq!(points[0].timestamp, stats.start);
    assert_eq!(points[points.len() - 1].timestamp, stats.end);
    let mut numbers: Vec<_> = points.iter().map(|point| point.value).collect();
    numbers.retain(|value| !value.is_nan());
    numbers.sort_by(f64::total_cmp);
    let bound = |number: Option<&f64>| number.map(|value| value.to_bits());
    let expected = match (bound(numbers.first()), bound(numbers.last())) {
        (Some(min), Some(max)) => (min, max),
        _ => (0x7FF8_0000_0000_0000, 0x7FF8_0000_0000_0000),
    };
    assert_eq!((stats.min.to_bits(), stats.max.to_bits()), expected);

    let is_marker = |point: &&Point| point.value.to_bits() == STALE_MARKER.to_bits();
    let markers = points.iter().filter(is_marker).count();
    let is_count = |found: u32| found as usize == markers;
    assert!(stats.markers.is_none_or(is_count));
    let mut sum = Sum::default();
    let values = points.iter().filter(|point| !is_marker(point));
    sum.extend(values.map(|point| point.value));
    let is_sum = |found: f64| found.to_bits() == sum.value().to_bits();
    let is_last = |found: f64| found.to_bits() == points[points.len() - 1].value.to_bits();
    assert!(stats.sum.is_none_or(is_sum) && stats.last.is_none_or(is_last));
}

/// Reading a range must give the same points as reading the whole blocks and leaving out the rest.
fn check_range(series: &SegmentSeries, start: i64, end: i64) {
    let blocks: Vec<_> = series
        .blocks(i64::MIN, i64::MAX)
        .filter(|block| block.stats().start <= end && block.stats().end >= start)
        .collect();
    assert_eq!(series.blocks(start, end).len(), blocks.len());
    let points: Result<Vec<_>, _> = blocks.iter().map(|block| block.read()).collect();
    match (series.read_range(start, end), points) {
        (Ok(found), Ok(points)) => {
            let mut points = points.concat();
            points.retain(|point| (start..=end).contains(&point.timestamp));
            assert_eq!(bits(&found), bits(&points));
        }
        (Err(found), Err(expected)) => assert_eq!(found.to_string(), expected.to_string()),
        (found, expected) => panic!("{found:?} instead of {expected:?}"),
    }
}

/// Merging a segment with itself must keep every point from a time on, and must not hide damage to them.
fn check_merge(path: &Path, segment: Segment, report: &SegmentReport, start: i64) {
    let directory = path.parent().expect("a file has a directory");
    let mut store = SegmentStore::open(directory).expect("the store is new");
    let segment = Arc::new(segment);
    let mut merge = store
        .start_merge(&[Arc::clone(&segment), Arc::clone(&segment)])
        .expect("start to merge");
    let merged = loop {
        match merge.step(|_| start) {
            Ok(true) => {}
            Ok(false) => break merge.finish().expect("finish merging"),
            Err(error) => {
                assert!(matches!(error, StorageError::DamagedBlock(_)), "{error}");
                assert!(!report.damage.is_empty());
                return;
            }
        }
    };
    // Blocks that are left out aren't read, so they can be damaged.
    let read = |series: SegmentSeries, start| {
        let points = series.read_range(start, i64::MAX);
        let points = points.expect("no block that is kept is damaged");
        (series.key().clone(), bits(&points))
    };
    let mut expected: Vec<_> = segment.series().map(|series| read(series, start)).collect();
    expected.retain(|(_, points)| !points.is_empty());
    let found = merged.iter().flat_map(Segment::series);
    let found: Vec<_> = found.map(|series| read(series, i64::MIN)).collect();
    assert_eq!(found, expected);
}
