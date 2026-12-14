//! Builds files by hand from the layout in `docs/rfcs/0001-segment-storage.md`, so that tests do
//! not depend on the writer being right. It can also build files the writer refuses to.

use std::{fs, ops::Range, path::Path, sync::Arc};

use nova_compression::{encode_timestamps, encode_values};
use nova_storage::{Segment, SegmentStore};
use nova_types::{LabelSet, MetricName, Point, SeriesKey};

pub const HEADER_BYTES: usize = 12;
const FOOTER_BYTES: usize = 16;

/// How to encode the two columns of a block.
pub struct Columns {
    pub timestamps: fn(&[i64]) -> Vec<u8>,
    pub values: fn(&[f64]) -> Vec<u8>,
}

/// Every point in full after a zero byte. These encodings never change.
pub const PLAIN: Columns = Columns {
    timestamps: |timestamps| plain(timestamps.iter().map(|timestamp| timestamp.to_le_bytes())),
    values: |values| plain(values.iter().map(|value| value.to_bits().to_le_bytes())),
};

/// What the writer uses, which can change whenever a codec is added.
pub const SMALLEST: Columns = Columns {
    timestamps: encode_timestamps,
    values: encode_values,
};

fn plain(column: impl Iterator<Item = [u8; 8]>) -> Vec<u8> {
    [0].into_iter().chain(column.flatten()).collect()
}

/// A series and the points of each of its blocks.
pub type Series = (SeriesKey, Vec<Vec<Point>>);

pub fn key(metric: &str, labels: &[(&str, &str)]) -> SeriesKey {
    SeriesKey::new(
        MetricName::new(metric).unwrap(),
        LabelSet::new(labels.iter().copied()).unwrap(),
    )
}

pub fn points(points: &[(i64, f64)]) -> Vec<Point> {
    points
        .iter()
        .map(|&(timestamp, value)| Point::new(timestamp, value))
        .collect()
}

/// Makes points comparable exactly, including NaN values and the sign of zero.
pub fn bits(points: &[Point]) -> Vec<(i64, u64)> {
    points
        .iter()
        .map(|point| (point.timestamp, point.value.to_bits()))
        .collect()
}

/// A small segment that has several series, several blocks in one series, and unusual values.
pub fn sample() -> Vec<Series> {
    let nan = f64::from_bits(0x7FF8_0000_0000_1234);
    vec![
        (
            key("cpu.usage", &[]),
            vec![
                points(&[(1000, 1.5), (2000, -0.0), (3000, 0.0)]),
                points(&[(4000, nan), (5000, f64::INFINITY)]),
            ],
        ),
        (
            key("cpu.usage", &[("host", "web-01"), ("region", "lagos")]),
            vec![points(&[(-5, nan)])],
        ),
        (
            key("mem.used", &[("host", "web-01")]),
            vec![points(&[(i64::MIN, 1e9), (i64::MAX, -2.5)])],
        ),
    ]
}

/// Builds a segment file.
pub fn segment(series: &[Series], columns: &Columns) -> Vec<u8> {
    segment_with(series, series, columns)
}

/// Builds a segment file whose index describes `series`, while its blocks hold the points of `stored`.
pub fn segment_with(series: &[Series], stored: &[Series], columns: &Columns) -> Vec<u8> {
    let mut stored = stored.iter().flat_map(|(_, blocks)| blocks);
    let mut blocks = Vec::new();
    let mut index = Vec::new();
    for (key, series_blocks) in series {
        text(&mut index, key.metric.as_str());
        index.extend(u16::try_from(key.labels.len()).unwrap().to_le_bytes());
        for (name, value) in key.labels.iter() {
            text(&mut index, name);
            text(&mut index, value);
        }
        index.extend(len(series_blocks.len()));
        for points in series_blocks {
            let timestamps: Vec<_> = points.iter().map(|point| point.timestamp).collect();
            let values: Vec<_> = points.iter().map(|point| point.value).collect();
            let mut numbers = values.clone();
            numbers.retain(|value| !value.is_nan());
            numbers.sort_by(f64::total_cmp);
            let bound = |number: Option<&f64>| {
                number.map_or(0x7FF8_0000_0000_0000, |value| value.to_bits())
            };

            let stored = stored.next().unwrap().iter();
            let (stored_times, stored_values): (Vec<_>, Vec<_>) =
                stored.map(|point| (point.timestamp, point.value)).unzip();
            let timestamps_column = (columns.timestamps)(&stored_times);
            let values_column = (columns.values)(&stored_values);
            let block = [&timestamps_column[..], &values_column].concat();
            index.extend(timestamps[0].to_le_bytes());
            index.extend(timestamps[timestamps.len() - 1].to_le_bytes());
            index.extend(len(points.len()));
            index.extend(bound(numbers.first()).to_le_bytes());
            index.extend(bound(numbers.last()).to_le_bytes());
            index.extend(len(timestamps_column.len()));
            index.extend(len(values_column.len()));
            index.extend(crc32fast::hash(&block).to_le_bytes());
            blocks.extend(block);
        }
    }
    assemble(&blocks, &index)
}

/// Puts a header and a matching footer around blocks and an index.
pub fn assemble(blocks: &[u8], index: &[u8]) -> Vec<u8> {
    let locator = [len(index.len()), crc32fast::hash(index).to_le_bytes()].concat();
    [
        &header(*b"NVSG", 1)[..],
        blocks,
        index,
        &locator,
        &crc32fast::hash(&locator).to_le_bytes(),
        b"NVSF",
    ]
    .concat()
}

/// Builds the manifest file of a database that never had a deletion.
pub fn manifest(generation: u64, first_log: u64, segments: &[u64]) -> Vec<u8> {
    manifest_requiring(0, generation, first_log, segments)
}

/// Builds a manifest file. Version 2 starts with the files that the database needs, one for each bit: 1 for its
/// deletions. It is only written if there are any.
pub fn manifest_requiring(
    files: u32,
    generation: u64,
    first_log: u64,
    segments: &[u64],
) -> Vec<u8> {
    let (version, mut body) = match files {
        0 => (1, Vec::new()),
        _ => (2, files.to_le_bytes().to_vec()),
    };
    body.extend([generation.to_le_bytes(), first_log.to_le_bytes()].concat());
    body.extend(segments.iter().flat_map(|segment| segment.to_le_bytes()));
    let checksum = crc32fast::hash(&body);
    [
        &header(*b"NVMF", version)[..],
        &body,
        &checksum.to_le_bytes(),
    ]
    .concat()
}

pub fn header(magic: [u8; 4], version: u32) -> Vec<u8> {
    let fields = [magic, version.to_le_bytes()].concat();
    [&fields[..], &crc32fast::hash(&fields).to_le_bytes()].concat()
}

/// Returns where the index of a segment file is. The blocks are between the header and it.
pub fn index_range(segment: &[u8]) -> Range<usize> {
    let end = segment.len() - FOOTER_BYTES;
    let index_len = u32::from_le_bytes(segment[end..end + 4].try_into().unwrap());
    end - usize::try_from(index_len).unwrap()..end
}

fn text(index: &mut Vec<u8>, text: &str) {
    index.extend(u16::try_from(text.len()).unwrap().to_le_bytes());
    index.extend(text.as_bytes());
}

fn len(len: usize) -> [u8; 4] {
    u32::try_from(len).unwrap().to_le_bytes()
}

/// Asserts that a segment holds exactly these series and blocks.
pub fn assert_holds(segment: &Segment, expected: &[Series]) {
    assert_eq!(segment.series().len(), expected.len());
    for (series, (key, blocks)) in segment.series().zip(expected) {
        assert_eq!(series.key(), key);
        let found: Vec<_> = series
            .blocks(i64::MIN, i64::MAX)
            .map(|block| bits(&block.read().unwrap()))
            .collect();
        let expected: Vec<_> = blocks.iter().map(|points| bits(points)).collect();
        assert_eq!(found, expected, "{key}");
    }
}

/// Writes one finished segment with the points of these series.
pub fn write_segment(store: &mut SegmentStore, series: &[Series]) -> Segment {
    let mut writer = store.create_segment().unwrap();
    for (key, blocks) in series {
        let key = Arc::new(key.clone());
        writer.add_series(&key, blocks.concat()).unwrap();
    }
    writer.finish().unwrap()
}

/// Returns the names in a directory in ascending order.
pub fn names(directory: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}
