//! A segment must return exactly the points that its index describes, or say which are damaged. So must its copy in a
//! backup, whatever happened to the file meanwhile.

#![no_main]

use std::{
    fs,
    ops::Range,
    path::Path,
    sync::{Arc, LazyLock},
};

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
    BackupFile, BlockFault, BlockStats, MAX_BLOCK_POINTS, Segment, SegmentReport, SegmentSeries,
    SegmentStore, StorageError, copy_segment, verify_segment,
};
use nova_types::{
    LabelSet, MAX_STORED_LABELS, MAX_STORED_SERIES_BYTES, Point, STORED_LABEL_BYTES, SeriesKey, Sum,
};
use tempfile::TempDir;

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
/// How many series of an input can have that many. The file is opened for each block, so with 90 of them, one input took
/// 9 seconds.
const MOST_WITH_MANY: usize = 2;

/// Has a segment that is copied, and the backup with the copy.
static COPIES: LazyLock<TempDir> = LazyLock::new(|| {
    let directory = tempfile::tempdir().expect("create a temporary directory");
    fs::create_dir(directory.path().join("segments")).expect("create the directory for copies");
    directory
});

fuzz_target!(|input: &[u8]| {
    // From the end, so that everything else in an input keeps its meaning.
    let (input, accident) = input.split_last_chunk().unwrap_or((input, &[0; 4]));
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
            check_copy(&segment, *accident, start);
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
    let mut with_many = 0;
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
            // The rest was never written in version 1, up to the limits that readers have.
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
        let blocks = if choices == MANY_BLOCKS && with_many < MOST_WITH_MANY {
            with_many += 1;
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

/// Returns the file after something happened to it.
fn damage(segment: &[u8], [kind, low, high, byte]: [u8; 4]) -> Vec<u8> {
    let mut damaged = segment.to_vec();
    let position = segment.len() * usize::from(u16::from_le_bytes([low, high])) / 0x1_0000;
    match kind % 4 {
        0 => {}
        // One byte, because a checksum always finds that.
        1 => damaged[position] ^= byte,
        2 => damaged.truncate(position),
        _ => damaged.extend(vec![byte; 1 + position]),
    }
    damaged
}

/// A block as its index describes it, with the bits of all numbers, and what reading it gives.
#[derive(Debug, PartialEq)]
struct Described {
    /// Which series it is. Names can be long, and one series can have many blocks.
    series: usize,
    bytes: Range<u64>,
    times: (i64, i64),
    counts: (u32, Option<u32>),
    numbers: [Option<u64>; 4],
    points: Result<Vec<(i64, u64)>, BlockFault>,
}

fn describe(segment: &Segment) -> Vec<Described> {
    let blocks = segment.series().enumerate().flat_map(|(number, series)| {
        let blocks = series.blocks(i64::MIN, i64::MAX);
        let blocks: Vec<_> = blocks
            .map(|block| {
                let stats = block.stats();
                let numbers = [Some(stats.min), Some(stats.max), stats.sum, stats.last];
                Described {
                    series: number,
                    bytes: block.file_range(),
                    times: (stats.start, stats.end),
                    counts: (stats.count, stats.markers),
                    numbers: numbers.map(|number| number.map(f64::to_bits)),
                    points: match block.read() {
                        Ok(points) => Ok(bits(&points)),
                        Err(StorageError::DamagedBlock(damage)) => Err(damage.fault),
                        Err(error) => panic!("{error}"),
                    },
                }
            })
            .collect();
        blocks
    });
    blocks.collect()
}

/// A copy must have every block that is still intact and the index that was read before, and must count the others.
fn check_copy(intact: &[u8], accident: [u8; 4], keep_from: i64) {
    let number = 7;
    let path = COPIES.path().join(format!("{number:020}.seg"));
    fs::write(&path, intact).expect("write the segment");
    let segment = Segment::open(&path).expect("it could be opened before");
    let series: Vec<_> = segment
        .series()
        .map(|series| series.key().clone())
        .collect();
    let mut expected = describe(&segment);

    let damaged = damage(intact, accident);
    fs::write(&path, &damaged).expect("damage the segment");
    // Nothing else can go wrong here, so a copy always succeeds.
    let copied = copy_segment(&segment, COPIES.path(), |_| keep_from, |_| true);
    let copied = copied.expect("copy the segment").expect("it goes on");
    let file = BackupFile::Segment(number);
    let copy = contents(&file.path(COPIES.path()));
    assert_eq!(contents(&path), damaged);
    assert_eq!(copied.entry.file, file);
    assert_eq!(copied.entry.bytes, copy.len() as u64);
    assert_eq!(copied.entry.checksum, crc32fast::hash(&copy));

    // What the disk can't read is zero, and everything before and after the blocks is intact.
    let ranges: Vec<_> = expected.iter().map(|block| range(&block.bytes)).collect();
    let mut damaged_blocks = 0;
    for (block, bytes) in expected.iter_mut().zip(&ranges) {
        let found = damaged.get(bytes.clone());
        let zeros = vec![0; bytes.len()];
        assert_eq!(&copy[bytes.clone()], found.unwrap_or(&zeros));
        // The input can also have changed a checksum in the index.
        let is_intact =
            found == Some(&intact[bytes.clone()]) && block.points != Err(BlockFault::Checksum);
        damaged_blocks += u32::from(!is_intact && block.times.1 >= keep_from);
        if copy[bytes.clone()] != intact[bytes.clone()] {
            block.points = Err(BlockFault::Checksum);
        }
    }
    assert_eq!(copied.entry.damaged_blocks, damaged_blocks);
    let outside = |file: &[u8]| {
        let start = ranges.first().map_or(0, |first| first.start);
        let end = ranges.last().map_or(0, |last| last.end);
        (file.len() == intact.len()).then(|| [&file[..start], &file[end..]].concat())
    };
    let is_usable = outside(&damaged) == outside(intact);
    assert_eq!(copied.is_original_usable, is_usable);
    if is_usable {
        assert!(copy == damaged);
    }

    let opened = Segment::open(file.path(COPIES.path())).expect("the copy has an intact index");
    assert!(
        opened
            .series()
            .map(|series| series.key().clone())
            .eq(series)
    );
    assert_eq!(describe(&opened), expected);
}

fn range(bytes: &Range<u64>) -> Range<usize> {
    let position = |position: u64| usize::try_from(position).expect("the file is short");
    position(bytes.start)..position(bytes.end)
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
