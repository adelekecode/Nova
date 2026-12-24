//! Builds files by hand from the layouts in `docs/rfcs/0001-segment-storage.md` and
//! `docs/rfcs/0014-segment-format-2.md`, so that tests do not depend on the writer being right. It can also
//! build files the writer refuses to.

use std::{collections::BTreeSet, fs, ops::Range, path::Path, sync::Arc};

use nova_compression::{compress_block, encode_timestamps, encode_values};
use nova_storage::{Segment, SegmentStore};
use nova_types::{LabelSet, MetricName, Point, SeriesKey, Sum};

/// Every version of segments that can be read. The last one is what the writer uses.
pub const VERSIONS: [u32; 2] = [1, 2];
pub const NEWEST: u32 = 2;

/// The header that all files have, which is all of it for manifests and segments of version 1.
pub const HEADER_BYTES: usize = 12;
pub const HEADER_2_BYTES: usize = 88;
const FOOTER_BYTES: usize = 16;
/// How many blocks a page of an index of version 2 describes, and the length of a page's row in the directory.
const PAGE_BLOCKS: usize = 512;
const ROW_BYTES: usize = 32;

/// How to encode the two columns of a block, and the parts and pages of an index of version 2.
pub struct Columns {
    pub timestamps: fn(&[i64]) -> Vec<u8>,
    pub values: fn(&[f64]) -> Vec<u8>,
    pub part: fn(&[u8]) -> Vec<u8>,
}

/// Every point in full after a zero byte. These encodings never change.
pub const PLAIN: Columns = Columns {
    timestamps: |timestamps| plain(timestamps.iter().map(|timestamp| timestamp.to_le_bytes())),
    values: |values| plain(values.iter().map(|value| value.to_bits().to_le_bytes())),
    part: |part| [&[0][..], &len(part.len()), part].concat(),
};

/// What the writer uses, which can change whenever a codec is added.
pub const SMALLEST: Columns = Columns {
    timestamps: encode_timestamps,
    values: encode_values,
    part: compress_block,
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

/// Returns a key that only the index of version 2 can have. Nothing writes such keys yet.
pub fn stored_key(metric: &str, labels: &[(&str, &str)]) -> SeriesKey {
    SeriesKey::from_stored(metric, labels).unwrap()
}

/// Builds a segment of version 2 with one point, whose series has these names even if that isn't allowed.
pub fn segment_of_names(metric: &str, labels: &[(&str, &str)]) -> Vec<u8> {
    let names = labels.iter().flat_map(|(name, value)| [*name, *value]);
    let names: Vec<_> = [metric].into_iter().chain(names).collect();
    let strings: Vec<_> = BTreeSet::from_iter(&names).into_iter().copied().collect();
    let position = |text: &&str| varint(strings.binary_search(text).unwrap());
    let mut row = position(&metric);
    row.extend(varint(labels.len()));
    row.extend(names[1..].iter().flat_map(position));
    row.extend(varint(1));

    let segment = segment(2, &[(key("m", &[]), vec![points(&[(1, 1.0)])])], &PLAIN);
    let strings: Vec<_> = strings.iter().map(|text| string_row(text)).collect();
    let segment = with_section(&segment, 0, &parts(&strings, &PLAIN));
    with_section(&segment, 1, &parts(&[row], &PLAIN))
}

/// Makes points comparable exactly, including NaN values and the sign of zero.
pub fn bits(points: &[Point]) -> Vec<(i64, u64)> {
    points
        .iter()
        .map(|point| (point.timestamp, point.value.to_bits()))
        .collect()
}

/// The value that Prometheus sends when a series ends, which is the only one that sums leave out.
pub const STALE_MARKER: f64 = f64::from_bits(0x7FF0_0000_0000_0002);

fn is_marker(point: &Point) -> bool {
    point.value.to_bits() == STALE_MARKER.to_bits()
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

/// The timestamps and the values of a block, as they are in the file.
pub type EncodedBlock = [Vec<u8>; 2];

/// Builds a segment file of a version.
pub fn segment(version: u32, series: &[Series], columns: &Columns) -> Vec<u8> {
    segment_with(version, series, &encode_blocks(series, columns), columns)
}

/// Encodes every block in file order.
pub fn encode_blocks(series: &[Series], columns: &Columns) -> Vec<EncodedBlock> {
    let blocks = series.iter().flat_map(|(_, blocks)| blocks);
    let encode = |points: &Vec<Point>| {
        let (timestamps, values) = split(points);
        [(columns.timestamps)(&timestamps), (columns.values)(&values)]
    };
    blocks.map(encode).collect()
}

fn split(points: &[Point]) -> (Vec<i64>, Vec<f64>) {
    let columns = points.iter().map(|point| (point.timestamp, point.value));
    columns.unzip()
}

/// Builds a segment file whose index describes `series`, whatever is in the blocks.
pub fn segment_with(
    version: u32,
    series: &[Series],
    blocks: &[EncodedBlock],
    columns: &Columns,
) -> Vec<u8> {
    match version {
        1 => segment_1(series, blocks),
        2 => segment_2(series, blocks, columns),
        _ => panic!("there is no version {version}"),
    }
}

/// The smallest and the largest number in a block.
fn bounds(points: &[Point]) -> [f64; 2] {
    let mut numbers: Vec<_> = points.iter().map(|point| point.value).collect();
    numbers.retain(|value| !value.is_nan());
    numbers.sort_by(f64::total_cmp);
    let no_number = f64::from_bits(0x7FF8_0000_0000_0000);
    [numbers.first(), numbers.last()].map(|number| *number.unwrap_or(&no_number))
}

fn segment_1(series: &[Series], blocks: &[EncodedBlock]) -> Vec<u8> {
    let mut index = Vec::new();
    let mut encoded = blocks.iter();
    for (key, series_blocks) in series {
        text(&mut index, key.metric.as_str());
        index.extend(u16::try_from(key.labels.len()).unwrap().to_le_bytes());
        for (name, value) in key.labels.iter() {
            text(&mut index, name);
            text(&mut index, value);
        }
        index.extend(len(series_blocks.len()));
        for (points, columns) in series_blocks.iter().zip(&mut encoded) {
            index.extend(points[0].timestamp.to_le_bytes());
            index.extend(points[points.len() - 1].timestamp.to_le_bytes());
            index.extend(len(points.len()));
            index.extend(bounds(points).map(f64::to_le_bytes).concat());
            index.extend(len(columns[0].len()));
            index.extend(len(columns[1].len()));
            index.extend(crc32fast::hash(&columns.concat()).to_le_bytes());
        }
    }
    let mut segment = [&header(*b"NVSG", 1)[..], &blocks.concat().concat(), &index].concat();
    segment.extend(len(index.len()));
    segment.extend([0; 8]);
    segment.extend(b"NVSF");
    reseal(&mut segment);
    segment
}

fn segment_2(series: &[Series], blocks: &[EncodedBlock], columns: &Columns) -> Vec<u8> {
    let mut strings = BTreeSet::new();
    for (key, _) in series {
        strings.insert(key.metric.as_str());
        strings.extend(key.labels.iter().flat_map(|(name, value)| [name, value]));
    }
    let strings: Vec<_> = strings.into_iter().collect();
    let position = |text: &str| varint(strings.binary_search(&text).unwrap());

    let string_rows = strings.iter().map(|text| string_row(text));
    let series_rows = series.iter().map(|(key, blocks)| {
        let mut row = position(key.metric.as_str());
        row.extend(varint(key.labels.len()));
        for (name, value) in key.labels.iter() {
            row.extend([position(name), position(value)].concat());
        }
        row.extend(varint(blocks.len()));
        row
    });
    let points: Vec<_> = series.iter().flat_map(|(_, blocks)| blocks).collect();
    let mut directory = Vec::new();
    let mut pages = Vec::new();
    let mut offset = HEADER_2_BYTES;
    for (points, blocks) in points.chunks(PAGE_BLOCKS).zip(blocks.chunks(PAGE_BLOCKS)) {
        let page = (columns.part)(&page(points, blocks, columns));
        directory.extend(len(page.len()));
        directory.extend([0; 4]);
        directory.extend((offset as u64).to_le_bytes());
        let (start, end) = span(points).unwrap();
        directory.extend([start, end].map(i64::to_le_bytes).concat());
        offset += blocks.concat().concat().len();
        pages.extend(page);
    }
    let sections = [
        parts(&string_rows.collect::<Vec<_>>(), columns),
        parts(&series_rows.collect::<Vec<_>>(), columns),
        directory,
        pages,
    ];

    let blocks = blocks.concat().concat();
    let blocks_end = HEADER_2_BYTES + blocks.len();
    let (start, end) = span(&points).unwrap_or_default();
    let count: usize = points.iter().map(|points| points.len()).sum();

    let mut segment = header(*b"NVSG", 2);
    segment.extend(((blocks_end + sections.concat().len()) as u64).to_le_bytes());
    segment.extend((blocks_end as u64).to_le_bytes());
    for section in &sections[..3] {
        segment.extend(len(section.len()));
        segment.extend([0; 4]);
    }
    segment.extend((count as u64).to_le_bytes());
    segment.extend(start.to_le_bytes());
    segment.extend(end.to_le_bytes());
    segment.extend(len(series.len()));
    segment.extend(len(points.len()));
    segment.extend([0; 4]);
    assert_eq!(segment.len(), HEADER_2_BYTES);
    segment.extend(blocks);
    segment.extend(sections.concat());
    reseal(&mut segment);
    segment
}

fn string_row(text: &str) -> Vec<u8> {
    [&varint(text.len()), text.as_bytes()].concat()
}

/// The earliest and the latest timestamp in some blocks.
fn span(blocks: &[&Vec<Point>]) -> Option<(i64, i64)> {
    let starts = blocks.iter().map(|points| points[0].timestamp);
    let ends = blocks
        .iter()
        .map(|points| points[points.len() - 1].timestamp);
    starts.min().zip(ends.max())
}

/// Describes the blocks of one page.
fn page(points: &[&Vec<Point>], blocks: &[EncodedBlock], columns: &Columns) -> Vec<u8> {
    let last = |points: &[Point]| points[points.len() - 1].clone();
    let sum = |points: &[Point]| {
        let mut sum = Sum::default();
        let values = points.iter().filter(|point| !is_marker(point));
        sum.extend(values.map(|point| point.value));
        sum.value()
    };
    let number = |len: usize| i64::try_from(len).unwrap();
    let markers = |points: &[Point]| points.iter().filter(|point| is_marker(point)).count();
    let integers: [Vec<i64>; 6] = [
        points.iter().map(|points| points[0].timestamp).collect(),
        points
            .iter()
            .map(|points| last(points).timestamp.wrapping_sub(points[0].timestamp))
            .collect(),
        points.iter().map(|points| number(points.len())).collect(),
        points
            .iter()
            .map(|points| number(markers(points)))
            .collect(),
        blocks.iter().map(|block| number(block[0].len())).collect(),
        blocks.iter().map(|block| number(block[1].len())).collect(),
    ];
    let values: [Vec<f64>; 4] = [
        points.iter().map(|points| bounds(points)[0]).collect(),
        points.iter().map(|points| bounds(points)[1]).collect(),
        points.iter().map(|points| sum(points)).collect(),
        points.iter().map(|points| last(points).value).collect(),
    ];
    let mut page = Vec::new();
    let integers = integers.iter().map(|column| (columns.timestamps)(column));
    for column in integers.chain(values.iter().map(|column| (columns.values)(column))) {
        page.extend(varint(column.len()));
        page.extend(column);
    }
    for column in 0..2 {
        let checksums = blocks.iter().map(|block| crc32fast::hash(&block[column]));
        page.extend(checksums.flat_map(u32::to_le_bytes));
    }
    page
}

/// Puts rows into parts of at most 1 MiB, without dividing any.
fn parts(rows: &[Vec<u8>], columns: &Columns) -> Vec<u8> {
    let mut parts = vec![Vec::new()];
    for row in rows {
        if parts[parts.len() - 1].len() + row.len() > 1 << 20 {
            parts.push(Vec::new());
        }
        parts.last_mut().unwrap().extend(row);
    }
    parts.retain(|part| !part.is_empty());
    let stored = parts.iter().map(|part| (columns.part)(part));
    stored
        .flat_map(|part| [&len(part.len())[..], &part].concat())
        .collect()
}

/// Corrects the checksums of an index that was changed, and those of a header of version 2. The lengths
/// have to be right.
pub fn reseal(segment: &mut [u8]) {
    let index = index_range(segment);
    if version(segment) == 1 {
        let checksum = crc32fast::hash(&segment[index.clone()]);
        segment[index.end + 4..index.end + 8].copy_from_slice(&checksum.to_le_bytes());
        let checksum = crc32fast::hash(&segment[index.end..index.end + 8]);
        segment[index.end + 8..index.end + 12].copy_from_slice(&checksum.to_le_bytes());
        return;
    }
    let sections = sections(segment);
    let mut start = sections[3].start;
    for row in directory_rows(segment) {
        let end = start + field_u32(segment, row.start);
        // A row that was changed can describe more than there is.
        if let Some(page) = segment.get(start..end) {
            let checksum = crc32fast::hash(page);
            segment[row.start + 4..][..4].copy_from_slice(&checksum.to_le_bytes());
        }
        start = end;
    }
    for (number, section) in sections.into_iter().take(3).enumerate() {
        let checksum = crc32fast::hash(&segment[section]);
        segment[32 + 8 * number..][..4].copy_from_slice(&checksum.to_le_bytes());
    }
    reseal_header(segment);
}

/// Corrects the checksum of a header of version 2.
pub fn reseal_header(segment: &mut [u8]) {
    let checksum = crc32fast::hash(&segment[..HEADER_2_BYTES - 4]);
    segment[HEADER_2_BYTES - 4..HEADER_2_BYTES].copy_from_slice(&checksum.to_le_bytes());
}

/// Where the fields of a header of version 2 are that version 1 doesn't have.
pub const HEADER_FIELDS: Range<usize> = HEADER_BYTES..HEADER_2_BYTES - 4;

/// Returns where the rows of the directory of version 2 are.
pub fn directory_rows(segment: &[u8]) -> Vec<Range<usize>> {
    let directory = sections(segment)[2].clone();
    let starts = directory.clone().step_by(ROW_BYTES);
    let rows = starts.map(|start| start..start + ROW_BYTES);
    rows.filter(|row| row.end <= directory.end).collect()
}

/// Returns where the sections of the index are. Version 1 has one. The last one of version 2 has the pages that
/// the directory describes.
pub fn sections(segment: &[u8]) -> Vec<Range<usize>> {
    let index = index_range(segment);
    if version(segment) == 1 {
        return vec![index];
    }
    let mut end = index.start;
    let mut next = |number: usize| {
        let start = end;
        end += field_u32(segment, 28 + 8 * number);
        start..end
    };
    let mut sections: Vec<_> = (0..3).map(&mut next).collect();
    sections.push(end..segment.len());
    sections
}

/// Returns a file with other bytes in the place of a section, and otherwise correct. If these are the pages,
/// the last one gets the rest of them.
pub fn with_section(segment: &[u8], number: usize, contents: &[u8]) -> Vec<u8> {
    let section = sections(segment)[number].clone();
    let footer = segment.len() - FOOTER_BYTES;
    let mut changed = [&segment[..section.start], contents, &segment[section.end..]].concat();
    if version(segment) == 1 {
        let footer = footer - section.len() + contents.len();
        changed[footer..footer + 4].copy_from_slice(&len(contents.len()));
    } else {
        if number < 3 {
            changed[28 + 8 * number..][..4].copy_from_slice(&len(contents.len()));
        } else if let Some((last, others)) = directory_rows(segment).split_last() {
            let others = others.iter().map(|row| field_u32(segment, row.start));
            let rest = contents.len().saturating_sub(others.sum());
            changed[last.start..][..4].copy_from_slice(&len(rest));
        }
        let file_bytes = changed.len() as u64;
        changed[12..20].copy_from_slice(&file_bytes.to_le_bytes());
    }
    reseal(&mut changed);
    changed
}

/// Returns a file with one more byte between the blocks and the index, which doesn't mention it.
pub fn with_gap(segment: &[u8]) -> Vec<u8> {
    let (blocks, index) = segment.split_at(index_range(segment).start);
    let mut changed = [blocks, &[0], index].concat();
    if version(segment) == 2 {
        let file_bytes = changed.len() as u64;
        changed[12..20].copy_from_slice(&file_bytes.to_le_bytes());
        changed[20..28].copy_from_slice(&(blocks.len() as u64 + 1).to_le_bytes());
        reseal(&mut changed);
    }
    changed
}

fn version(segment: &[u8]) -> usize {
    field_u32(segment, 4)
}

fn field_u32(bytes: &[u8], offset: usize) -> usize {
    let field = bytes[offset..].first_chunk().unwrap();
    u32::from_le_bytes(*field) as usize
}

/// Seven bits for each byte, the lowest first, and the high bit set on all but the last.
fn varint(mut number: usize) -> Vec<u8> {
    let mut encoded = Vec::new();
    while number >= 128 {
        encoded.push(u8::try_from(number % 128).unwrap() + 128);
        number /= 128;
    }
    encoded.push(u8::try_from(number).unwrap());
    encoded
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
    manifest_with_rollups(files, generation, first_log, segments, &[])
}

/// The number of a rollup, with how many segments it is done, its complete time, and its frozen time.
pub type Rollup = (u64, u64, i64, i64);

/// Builds a manifest file. Version 3 also has the number of segments, and ends with the rollups. It is only written
/// if there are any.
pub fn manifest_with_rollups(
    files: u32,
    generation: u64,
    first_log: u64,
    segments: &[u64],
    rollups: &[Rollup],
) -> Vec<u8> {
    let (version, mut body) = match (files, rollups) {
        (0, []) => (1, Vec::new()),
        (_, []) => (2, files.to_le_bytes().to_vec()),
        _ => (3, files.to_le_bytes().to_vec()),
    };
    body.extend([generation.to_le_bytes(), first_log.to_le_bytes()].concat());
    if version == 3 {
        body.extend((segments.len() as u64).to_le_bytes());
    }
    body.extend(segments.iter().flat_map(|segment| segment.to_le_bytes()));
    for (number, done, complete, frozen) in rollups {
        body.extend([number, done].map(|field| field.to_le_bytes()).concat());
        body.extend([complete, frozen].map(|field| field.to_le_bytes()).concat());
    }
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

/// Returns where the index of a segment file is, which is between the blocks and what follows.
pub fn index_range(segment: &[u8]) -> Range<usize> {
    if version(segment) == 2 {
        // Files in tests are short enough for half of the field.
        return field_u32(segment, 20)..segment.len();
    }
    let end = segment.len() - FOOTER_BYTES;
    end - field_u32(segment, end)..end
}

/// Returns where the blocks of a segment file are.
pub fn blocks_range(segment: &[u8]) -> Range<usize> {
    let header = if version(segment) == 1 {
        HEADER_BYTES
    } else {
        HEADER_2_BYTES
    };
    header..index_range(segment).start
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
/// Returns the names in a directory, without the second copy of the manifest. The tests of copies check that.
pub fn names(directory: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != "MANIFEST.2" && name != "TIMES")
        .collect();
    names.sort();
    names
}
