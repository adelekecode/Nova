//! Random logs: whatever is written is read back, and damage costs only the writes it hits.

use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::Write,
    ops::Range,
    path::Path,
};

use nova_types::{LabelSet, MetricName, Point, SeriesKey};
use nova_wal::{
    LogEnd, RepairOptions, UnclearStart, Wal, WalError, WalFrame, WalRecord, inspect, repair,
};
use proptest::{
    collection::{btree_map, vec},
    prelude::*,
    sample::Index,
};
use tempfile::tempdir;

/// The start of a salted log, before its first frame.
const START_BYTES: usize = 4108;
/// A mark that says how far the log is durable.
const MARK_BYTES: usize = 31;

const METRIC: &str = "[a-zA-Z0-9_.:-]{1,12}";
const LABEL_NAME: &str = "[a-zA-Z_][a-zA-Z0-9_]{0,8}";
/// One to eight characters of any language, but no control characters.
const LABEL_VALUE: &str = "\\PC{1,8}";

fn series() -> impl Strategy<Value = SeriesKey> {
    let metric = prop_oneof![
        9 => METRIC.boxed(),
        // The longest of earlier builds.
        1 => Just("m".repeat(255)).boxed(),
    ];
    let value = prop_oneof![
        9 => LABEL_VALUE.boxed(),
        1 => Just("v".repeat(255)).boxed(),
    ];
    let labels = prop_oneof![
        Just(BTreeMap::new()).boxed(),
        btree_map(LABEL_NAME, value, 1..4).boxed(),
    ];
    (metric, labels).prop_map(|(metric, labels)| {
        SeriesKey::new(
            MetricName::new(metric).unwrap(),
            LabelSet::new(labels).unwrap(),
        )
    })
}

/// Points of any series, with any timestamp and any bits as their value.
fn record() -> impl Strategy<Value = WalRecord> {
    (series(), any::<i64>(), any::<u64>()).prop_map(|(series, timestamp, bits)| WalRecord {
        series,
        point: Point::new(timestamp, f64::from_bits(bits)),
    })
}

/// The records of one frame, which is recovered completely or not at all.
fn write() -> impl Strategy<Value = Vec<WalRecord>> {
    prop_oneof![vec(record(), 1), vec(record(), 2..6)]
}

fn frame(records: &[WalRecord]) -> WalFrame {
    match records {
        [record] => WalFrame::record(&record.series, &record.point).unwrap(),
        records => WalFrame::batch(records).unwrap(),
    }
}

/// Creates a log of either format without writes, and returns its length. The bytes are from RFC 0003.
fn create_log(path: &Path, salt: Option<u32>) -> usize {
    let mut log = Vec::<u8>::new();
    if let Some(salt) = salt {
        let mut copy = [&[0xFB, 0xFF, 2, 0][..], &salt.to_le_bytes()].concat();
        copy.extend(crc32fast::hash(&copy).to_le_bytes());
        let payload = [&copy[..], &[0; 4072], &copy].concat();
        log.extend(b"NVW1\0\x10\0\0");
        log.extend(crc32fast::hash(&payload).to_le_bytes());
        log.extend(payload);
    }
    fs::write(path, &log).unwrap();
    log.len()
}

/// Returns frames as earlier versions of Nova wrote them. Both formats have the same payloads.
fn plain(frames: &[WalFrame]) -> Vec<u8> {
    let directory = tempdir().unwrap();
    let path = directory.path().join("nova.wal");
    Wal::create(&path).unwrap().write_frames(frames).unwrap();
    let log = fs::read(&path).unwrap();
    let mut rest = &log[log.len() - frames.iter().map(WalFrame::size).sum::<usize>()..];
    let mut plain = Vec::new();
    for frame in frames {
        let (bytes, after) = rest.split_at(frame.size());
        // The checksum over the header makes room for magic bytes.
        plain.extend([b"NVW1", &bytes[..8], &bytes[12..]].concat());
        rest = after;
    }
    plain
}

fn file_len(path: &Path) -> usize {
    usize::try_from(fs::metadata(path).unwrap().len()).unwrap()
}

/// Adds one frame for each write to a log, and returns where in the file each of them is.
fn write_log(path: &Path, salt: Option<u32>, writes: &[Vec<WalRecord>]) -> Vec<Range<usize>> {
    let before = file_len(path);
    let frames: Vec<_> = writes.iter().map(|records| frame(records)).collect();
    if salt.is_some() {
        Wal::open(path).unwrap().append_frames(&frames).unwrap();
    } else {
        let mut log = OpenOptions::new().append(true).open(path).unwrap();
        log.write_all(&plain(&frames)).unwrap();
    }
    let mut end = file_len(path) - frames.iter().map(WalFrame::size).sum::<usize>();
    // The first write after a log with writes is opened again has a mark in front of it, and nothing else is added.
    let has_mark = salt.is_some() && before > START_BYTES && !frames.is_empty();
    assert_eq!(end - before, if has_mark { MARK_BYTES } else { 0 });
    let ranges = frames.iter().map(|frame| {
        let start = end;
        end += frame.size();
        start..end
    });
    ranges.collect()
}

/// Makes records comparable exactly, including NaN values and the sign of zero.
fn exact<'a>(records: impl IntoIterator<Item = &'a WalRecord>) -> Vec<(SeriesKey, i64, u64)> {
    let records = records.into_iter().map(|record| {
        let WalRecord { series, point } = record;
        (series.clone(), point.timestamp, point.value.to_bits())
    });
    records.collect()
}

fn replay(path: &Path, end: LogEnd) -> Result<Vec<WalRecord>, WalError> {
    let mut records = Vec::new();
    Wal::replay_each(path, end, |record| records.push(record))?;
    Ok(records)
}

proptest! {
    // Every append is synchronized, which takes several milliseconds on some systems.
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn writes_are_replayed_exactly_and_in_order(
        salt in any::<Option<u32>>(),
        appends in vec(vec(write(), 0..4), 1..5),
    ) {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        let mut len = create_log(&path, salt);
        for writes in &appends {
            // Opening the log again each time must not disturb what is already there.
            len = write_log(&path, salt, writes).last().map_or(len, |range| range.end);
        }

        let writes = appends.concat();
        for end in [LogEnd::Open, LogEnd::Closed] {
            prop_assert_eq!(exact(&replay(&path, end).unwrap()), exact(writes.iter().flatten()));
            let report = inspect(&path, end, UnclearStart::Refuse).unwrap();
            prop_assert_eq!(report.len, len as u64);
            prop_assert_eq!(report.writes, writes.len() as u64);
            prop_assert_eq!(report.points, writes.concat().len() as u64);
            prop_assert!(report.damage.is_empty() && report.unfinished.is_none());
        }
        prop_assert_eq!(fs::metadata(&path).unwrap().len(), len as u64);
    }

    #[test]
    fn an_interrupted_append_loses_only_unfinished_writes(
        salt in any::<Option<u32>>(),
        writes in vec(write(), 1..6),
        cut in any::<Index>(),
        later in write(),
    ) {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        let start = create_log(&path, salt);
        let ranges = write_log(&path, salt, &writes);
        let cut = start + cut.index(ranges[ranges.len() - 1].end - start + 1);
        let complete = ranges.iter().filter(|range| range.end <= cut).count();
        let complete_len = ranges[..complete].last().map_or(start, |range| range.end);
        // Nova doesn't guess what a longer log is if it only has a part of one write.
        prop_assume!(salt.is_some() || complete > 0 || cut < 4108);
        let log = fs::read(&path).unwrap()[..cut].to_vec();
        fs::write(&path, &log).unwrap();

        // After a closed log, the same cut means that acknowledged writes were lost.
        let closed = replay(&path, LogEnd::Closed);
        prop_assert_eq!(closed.is_ok(), cut == complete_len);
        prop_assert_eq!(&fs::read(&path).unwrap(), &log);

        let unfinished = inspect(&path, LogEnd::Open, UnclearStart::Refuse).unwrap().unfinished;
        let expected = (cut > complete_len).then_some(complete_len as u64..cut as u64);
        prop_assert_eq!(unfinished, expected);
        let mut expected = exact(writes[..complete].iter().flatten());
        prop_assert_eq!(exact(&replay(&path, LogEnd::Open).unwrap()), &expected[..]);
        prop_assert_eq!(fs::metadata(&path).unwrap().len(), complete_len as u64);

        write_log(&path, salt, std::slice::from_ref(&later));
        expected.extend(exact(&later));
        prop_assert_eq!(exact(&replay(&path, LogEnd::Closed).unwrap()), expected);
    }

    #[test]
    fn repair_loses_only_the_writes_that_are_damaged(
        salt in any::<Option<u32>>(),
        writes in vec(write(), 1..8),
        damage in vec((any::<Index>(), any::<Index>(), 1_u8..), 1..4),
    ) {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        create_log(&path, salt);
        let ranges = write_log(&path, salt, &writes);
        let mut log = fs::read(&path).unwrap();
        // One changed byte per write is always noticed. More could cancel each other out.
        let damage: BTreeMap<_, _> = damage
            .into_iter()
            .map(|(write, byte, mask)| (write.index(writes.len()), (byte, mask)))
            .collect();
        for (&write, (byte, mask)) in &damage {
            log[ranges[write].start + byte.index(ranges[write].len())] ^= mask;
        }
        fs::write(&path, &log).unwrap();

        prop_assert!(replay(&path, LogEnd::Open).unwrap_err().is_damage());
        prop_assert_eq!(&fs::read(&path).unwrap(), &log);

        // In a rare case, the damage makes the first write look like a start.
        let options = RepairOptions {
            unclear: UnclearStart::AssumeEarlierFormat,
            ..RepairOptions::default()
        };
        let repaired = repair(&path, LogEnd::Open, options).unwrap();
        prop_assert_eq!(&fs::read(repaired.backup.unwrap()).unwrap(), &log);
        // Damaged writes that follow each other are reported as one range.
        let mut expected: Vec<Range<u64>> = Vec::new();
        for range in damage.keys().map(|&write| &ranges[write]) {
            let (start, end) = (range.start as u64, range.end as u64);
            match expected.last_mut() {
                Some(last) if last.end == start => last.end = end,
                _ => expected.push(start..end),
            }
        }
        let found: Vec<_> = repaired.report.damage.into_iter().map(|range| range.bytes).collect();
        prop_assert_eq!(found, expected);
        let intact = writes.iter().enumerate().filter(|(write, _)| !damage.contains_key(write));
        let intact = exact(intact.flat_map(|(_, records)| records));
        prop_assert_eq!(exact(&replay(&path, LogEnd::Closed).unwrap()), intact);
    }
}
