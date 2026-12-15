use std::{
    fs,
    ops::Range,
    path::{Path, PathBuf},
};

use nova_types::{Point, SeriesKey};
use tempfile::{TempDir, tempdir};

use super::{Format, START_BYTES, Start, encode_start, recognize};
use crate::{
    LogEnd, LogRepair, LogStart, RepairOptions, UnclearStart, UnknownRecords, Wal, WalError,
    WalFrame, WalRecord, inspect, repair,
};

const SALT: u32 = 0x0102_0304;
const SALTED: Format = Format::Salted(SALT);
const DROP: RepairOptions = RepairOptions {
    unknown: UnknownRecords::Drop,
    unclear: UnclearStart::Refuse,
};
const EARLIER: RepairOptions = RepairOptions {
    unknown: UnknownRecords::Refuse,
    unclear: UnclearStart::AssumeEarlierFormat,
};
const CURRENT: RepairOptions = RepairOptions {
    unknown: UnknownRecords::Refuse,
    unclear: UnclearStart::AssumeCurrentFormat,
};
/// Positions in the start that stand for all others: in each field, at the borders, and between the copies.
const IN_START: [usize; 12] = [0, 4, 8, 12, 14, 16, 23, 24, 2000, 4095, 4096, 4107];

/// Where the first copy of the salt is.
const COPY_AT: Range<usize> = 12..24;

// Nova's code made none of these bytes.
const START_HEADER: [u8; 12] = [
    0x4E, 0x56, 0x57, 0x31, 0x00, 0x10, 0x00, 0x00, 0xF5, 0x96, 0x27, 0xFE,
];
const COPY: [u8; 12] = [
    0xFB, 0xFF, 0x02, 0x00, 0x04, 0x03, 0x02, 0x01, 0x54, 0x47, 0xC8, 0xD0,
];
const COPY_OF_VERSION_3: [u8; 12] = [
    0xFB, 0xFF, 0x03, 0x00, 0x04, 0x03, 0x02, 0x01, 0xF1, 0x94, 0x94, 0x1B,
];
const SINGLE_POINT: &[u8] = b"\x15\0\0\0\xC2\x6A\xC1\x2C\x6D\x9E\x4E\xED\
    \x03\0cpu\x64\0\0\0\0\0\0\0\0\0\0\0\0\0\xF8\x3F";
const BATCH: &[u8] = b"\x2E\0\0\0\x88\x26\x0D\x53\x54\xE9\x35\x1F\
    \xFF\xFF\x02\0\
    \x03\0cpu\x64\0\0\0\0\0\0\0\0\0\0\0\0\0\xF8\x3F\
    \x03\0mem\xFF\xFF\xFF\xFF\xFF\xFF\xFF\xFF\0\0\0\0\0\0\0\x80";
const BATCH_WITH_LABELS: &[u8] = b"\x25\0\0\0\x3A\x4A\x97\x21\xD7\x33\x4C\x81\
    \xFE\xFF\x01\0\
    \x03\0cpu\x02\x01a\x011\x04host\x01x\x64\0\0\0\0\0\0\0\0\0\0\0\0\0\xF8\x3F";
const BATCH_WITH_LONG_LABELS: &[u8] = b"\x2A\0\0\0\x8A\x84\x15\x0E\x3B\x13\x4B\x7C\
    \xFC\xFF\x01\0\
    \x03\0cpu\x02\0\x01\0a\x01\x001\x04\0host\x01\0x\x64\0\0\0\0\0\0\0\0\0\0\0\0\0\xF8\x3F";

fn start_with(copy: &[u8; 12]) -> Vec<u8> {
    [&START_HEADER[..], copy, &[0; 4072], copy].concat()
}

fn framed(format: Format, payload: &[u8]) -> Vec<u8> {
    let len = u32::try_from(payload.len()).unwrap();
    let header = format.header(len, crc32fast::hash(payload));
    [&header[..], payload].concat()
}

/// Returns the payload of a write with one point.
fn point(timestamp: i64) -> Vec<u8> {
    let series: SeriesKey = "cpu".parse().unwrap();
    let frame = WalFrame::record(&series, &Point::new(timestamp, 1.5)).unwrap();
    frame.0[12..].to_vec()
}

fn points(format: Format, timestamps: &[i64]) -> Vec<u8> {
    let frames = timestamps.iter().map(|&time| framed(format, &point(time)));
    frames.flatten().collect()
}

fn salted_log(timestamps: &[i64]) -> Vec<u8> {
    [encode_start(SALT), points(SALTED, timestamps)].concat()
}

fn log_file(contents: &[u8]) -> (TempDir, PathBuf) {
    let directory = tempdir().unwrap();
    let path = directory.path().join("nova.wal");
    fs::write(&path, contents).unwrap();
    (directory, path)
}

fn timestamps(path: &Path) -> Vec<i64> {
    let records = Wal::replay(path).unwrap();
    records
        .iter()
        .map(|record| record.point.timestamp)
        .collect()
}

fn repair_log(log: &[u8], options: RepairOptions) -> (LogRepair, Vec<i64>) {
    let (_directory, path) = log_file(log);
    let repaired = repair(&path, LogEnd::Open, options).unwrap();
    if let Some(backup) = &repaired.backup {
        assert_eq!(fs::read(backup).unwrap(), log);
    }
    (repaired, timestamps(&path))
}

/// Checks that neither a start nor a repair changes the log, and returns the error of the repair.
fn refuse(log: &[u8], options: RepairOptions) -> WalError {
    let (directory, path) = log_file(log);
    assert!(Wal::replay(&path).is_err());
    let error = repair(&path, LogEnd::Open, options).unwrap_err();
    assert_eq!(fs::read(&path).unwrap(), log);
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    error
}

#[test]
fn the_bytes_of_a_salted_log_are_fixed() {
    assert_eq!(encode_start(SALT), start_with(&COPY));
    let (_directory, path) = log_file(&start_with(&COPY));
    let record = |series: &str, timestamp, value| WalRecord {
        series: series.parse().unwrap(),
        point: Point::new(timestamp, value),
    };
    let single = record("cpu", 100, 1.5);
    let batch = [single.clone(), record("mem", -1, -0.0)];
    let labeled = record(r#"cpu{a="1",host="x"}"#, 100, 1.5);

    // Without a sync in between, so that no marks are among them.
    let mut wal = Wal::open(&path).unwrap();
    let frames = [
        WalFrame::record(&single.series, &single.point).unwrap(),
        WalFrame::batch(&batch).unwrap(),
        WalFrame::record(&labeled.series, &labeled.point).unwrap(),
    ];
    wal.write_frames(&frames).unwrap();
    let written = [
        &start_with(&COPY)[..],
        SINGLE_POINT,
        BATCH,
        BATCH_WITH_LABELS,
    ]
    .concat();
    assert_eq!(fs::read(&path).unwrap(), written);

    // Nova only writes this kind if a label needs it, but reads it with any.
    fs::write(&path, [&written[..], BATCH_WITH_LONG_LABELS].concat()).unwrap();
    let [first, second] = batch;
    let expected = [single, first, second, labeled.clone(), labeled];
    assert_eq!(Wal::replay(&path).unwrap(), expected);
}

#[test]
fn a_write_can_have_32_kib_in_a_salted_log_only() {
    let record = [&b"\x03\0cpu"[..], &[0; 16]].concat();
    let batch = |count: u16| {
        let records = record.repeat(count.into());
        [b"\xFF\xFF", &count.to_le_bytes()[..], &records].concat()
    };
    let (largest, too_large) = (batch(1560), batch(1561));
    assert!(largest.len() <= 32 * 1024 && too_large.len() > 32 * 1024);
    for (format, payload, is_valid) in [
        (SALTED, &largest, true),
        (SALTED, &too_large, false),
        (Format::Plain, &largest, false),
    ] {
        let start = match format {
            Format::Plain => Vec::new(),
            Format::Salted(salt) => encode_start(salt),
        };
        // The first write shows which kind of log it is.
        let (before, after) = (points(format, &[3]), points(format, &[7]));
        let log = [start, before, framed(format, payload), after].concat();
        let (_directory, path) = log_file(&log);
        assert_eq!(Wal::replay(&path).is_ok(), is_valid);
        assert_eq!(fs::read(&path).unwrap(), log);
        let expected = 2 + if is_valid { 1560 } else { 0 };
        assert_eq!(repair_log(&log, DROP).1.len(), expected);
    }
}

#[test]
fn one_damaged_byte_in_the_start_costs_no_write() {
    let log = salted_log(&[1, 2, 3]);
    for byte in 0..START_BYTES {
        // With the first copy, nothing is left that proves which kind of log it is.
        let expected = if COPY_AT.contains(&byte) {
            Start::Unclear(Some(SALT))
        } else {
            Start::Damaged(Some(SALT))
        };
        for mask in [0x01, 0xFF] {
            let mut damaged = log.clone();
            damaged[byte] ^= mask;
            assert_eq!(recognize(&damaged), expected, "byte {byte}");
        }
    }
    for byte in IN_START {
        let mut damaged = log.clone();
        damaged[byte] ^= 0x01;
        let (_directory, path) = log_file(&damaged);
        assert!(Wal::replay(&path).unwrap_err().is_damage());
        assert!(Wal::open(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), damaged);

        let options = if COPY_AT.contains(&byte) {
            CURRENT
        } else {
            RepairOptions::default()
        };
        let (repaired, kept) = repair_log(&damaged, options);
        assert_eq!(kept, [1, 2, 3], "byte {byte}");
        let [range] = &repaired.report.damage[..] else {
            panic!("byte {byte}: {:?}", repaired.report);
        };
        assert_eq!(range.bytes, 0..START_BYTES as u64);
    }
}

#[test]
fn damage_costs_only_the_write_it_hits() {
    let log = salted_log(&[1, 2, 3]);
    let len = (log.len() - START_BYTES) / 3;
    for hit in 0..3 {
        let write = START_BYTES + hit * len..START_BYTES + (hit + 1) * len;
        for byte in write.clone() {
            let mut damaged = log.clone();
            damaged[byte] ^= 0x01;
            let (_directory, path) = log_file(&damaged);
            assert!(Wal::replay(&path).unwrap_err().is_damage(), "byte {byte}");
            assert_eq!(fs::read(&path).unwrap(), damaged);

            let (repaired, kept) = repair_log(&damaged, RepairOptions::default());
            let mut expected = vec![1, 2, 3];
            expected.remove(hit);
            assert_eq!(kept, expected, "byte {byte}");
            let [range] = &repaired.report.damage[..] else {
                panic!("byte {byte}: {:?}", repaired.report);
            };
            assert_eq!(range.bytes, write.start as u64..write.end as u64);
        }
    }
}

#[test]
fn one_intact_copy_of_the_salt_is_enough() {
    for value in [0x00, 0xAA] {
        let log = salted_log(&[1, 2, 3]);
        let mut second_damaged = log.clone();
        second_damaged[4096..START_BYTES].fill(value);
        let (_, kept) = repair_log(&second_damaged, RepairOptions::default());
        assert_eq!(kept, [1, 2, 3]);

        // The second one alone doesn't show which kind of log it is.
        let mut first_damaged = log;
        first_damaged[..4096].fill(value);
        assert_eq!(recognize(&first_damaged), Start::Unclear(Some(SALT)));
        for options in [RepairOptions::default(), DROP] {
            let error = refuse(&first_damaged, options);
            assert!(matches!(error, WalError::UnclearStart));
        }
        assert_eq!(repair_log(&first_damaged, CURRENT).1, [1, 2, 3]);
    }
}

#[test]
fn a_start_reads_an_unclear_log_as_salted_if_that_finds_writes() {
    let mut log = salted_log(&[1, 2, 3]);
    log[COPY_AT].fill(0xAA);
    assert_eq!(recognize(&log), Start::Unclear(Some(SALT)));
    let (_directory, path) = log_file(&log);
    let report = inspect(&path, LogEnd::Open, UnclearStart::Either).unwrap();
    assert_eq!((report.start, report.writes), (LogStart::Unclear, 3));
    // Without writes in it, it's read in the earlier format, which finds none either.
    let mut log = salted_log(&[]);
    log[COPY_AT].fill(0xAA);
    let (_directory, path) = log_file(&log);
    let report = inspect(&path, LogEnd::Open, UnclearStart::Either).unwrap();
    assert_eq!((report.start, report.writes), (LogStart::Unclear, 0));
}

#[test]
fn without_the_salt_nothing_changes() {
    for value in [0x00, 0xAA] {
        for bytes in [
            0..START_BYTES,
            4..START_BYTES,
            12..START_BYTES,
            14..START_BYTES,
            0..4097,
        ] {
            let mut log = salted_log(&[1, 2, 3]);
            log[bytes].fill(value);
            assert_eq!(recognize(&log), Start::Unclear(None));
            let (_directory, path) = log_file(&log);
            let report = |unclear| {
                let report = inspect(&path, LogEnd::Open, unclear).unwrap();
                assert_eq!((report.len, report.writes), (log.len() as u64, 0));
                report.start
            };
            assert_eq!(report(UnclearStart::Refuse), LogStart::Unclear);
            assert_eq!(report(UnclearStart::AssumeCurrentFormat), LogStart::Lost);
            for options in [RepairOptions::default(), DROP] {
                assert!(matches!(refuse(&log, options), WalError::UnclearStart));
            }
            assert!(matches!(refuse(&log, CURRENT), WalError::LostStart));
        }
    }
    // The two copies are intact, but differ.
    let mut log = salted_log(&[1, 2, 3]);
    let other = encode_start(!SALT);
    log[4096..START_BYTES].copy_from_slice(&other[4096..]);
    assert_eq!(recognize(&log), Start::Damaged(None));
    for options in [RepairOptions::default(), EARLIER, CURRENT] {
        assert!(matches!(refuse(&log, options), WalError::LostStart));
    }
}

/// Returns a plain frame with 195 points. The time and the value of the last one have `bytes` at position 4,096.
fn plain_write_with(bytes: &[u8; 12]) -> Vec<u8> {
    let count: u16 = 195;
    let mut payload = [b"\xFF\xFF", &count.to_le_bytes()[..]].concat();
    for index in 0..count {
        payload.extend_from_slice(b"\x03\0cpu");
        if index + 1 < count {
            payload.extend_from_slice(&[0; 16]);
        } else {
            payload.push(0);
            assert_eq!(payload.len() + 12, 4096);
            payload.extend_from_slice(bytes);
            payload.extend_from_slice(&[0; 3]);
        }
    }
    framed(Format::Plain, &payload)
}

#[test]
fn a_plain_log_is_never_taken_for_a_salted_one() {
    let first = plain_write_with(&COPY);
    let log = [first.clone(), points(Format::Plain, &[7, 8])].concat();
    assert_eq!(recognize(&log), Start::Plain);
    let mut damaged = log.clone();
    for byte in 0..first.len() {
        damaged[byte] ^= 0x01;
        let start = recognize(&damaged);
        let is_unclear = matches!(start, Start::Unclear(_));
        assert!(is_unclear, "byte {byte}: {start:?}");
        damaged[byte] ^= 0x01;
    }
    for byte in [0, 4, 8, 12, 14, 4095, 4096, first.len() - 1] {
        damaged[byte] ^= 0x01;
        let error = refuse(&damaged, RepairOptions::default());
        assert!(matches!(error, WalError::UnclearStart), "byte {byte}");
        assert_eq!(repair_log(&damaged, EARLIER).1, [7, 8], "byte {byte}");
        damaged[byte] ^= 0x01;
    }

    // The same if its first write has more of the other format than the rest of the log has writes.
    let contents = [&[1; 4084][..], &COPY, &points(SALTED, &[666; 100])].concat();
    let first = framed(Format::Plain, &contents);
    let mut log = [first, points(Format::Plain, &[7, 8])].concat();
    log[20] ^= 0x01;
    assert_eq!(recognize(&log), Start::Unclear(Some(SALT)));
    refuse(&log, RepairOptions::default());
    assert_eq!(repair_log(&log, EARLIER).1, [7, 8]);
}

/// A batch of 194 points whose frame has the same header as the start of every salted log.
fn plain_write_with_the_header_of_a_start() -> Vec<u8> {
    let mut payload = b"\xFF\xFF\xC2\0".to_vec();
    for _ in 0..193 {
        payload.extend_from_slice(b"\x03\0cpu");
        payload.extend_from_slice(&[0; 16]);
    }
    payload.extend_from_slice(b"\x15\0ccccccccccccccccccccc");
    payload.extend_from_slice(&[0; 8]);
    payload.extend_from_slice(b"\x7C\xCC\xD6\x8F\0\0\0\0");
    let frame = framed(Format::Plain, &payload);
    assert_eq!(frame[..12], START_HEADER);
    frame
}

#[test]
fn the_header_of_a_start_proves_nothing() {
    let first = plain_write_with_the_header_of_a_start();
    let log = [first.clone(), points(Format::Plain, &[7, 8])].concat();
    let (_directory, path) = log_file(&log);
    assert_eq!(timestamps(&path).len(), 196);
    for byte in [12, 13, 14, 2000, first.len() - 1] {
        let mut damaged = log.clone();
        damaged[byte] ^= 0x01;
        let error = refuse(&damaged, RepairOptions::default());
        assert!(matches!(error, WalError::UnclearStart), "byte {byte}");
        assert_eq!(repair_log(&damaged, EARLIER).1, [7, 8], "byte {byte}");
    }
    let (_directory, path) = log_file(&first[..first.len() - 1]);
    assert!(timestamps(&path).is_empty());
}

/// Batches in a plain log begin with `FF FF` or `FE FF`, and a start with `FB FF`.
#[test]
fn a_damaged_batch_in_a_plain_log_is_not_taken_for_a_start() {
    for (count, kind) in [(2, 0xFF_u8), (2, 0xFE), (300, 0xFF)] {
        let labels: &[u8] = if kind == 0xFE { &[0] } else { &[] };
        let point = [&b"\x03\0cpu"[..], labels, &[0; 16]].concat();
        let count = u16::to_le_bytes(count);
        let records = point.repeat(u16::from_le_bytes(count).into());
        let batch = framed(
            Format::Plain,
            &[&[kind, 0xFF][..], &count, &records].concat(),
        );
        let log = [batch, points(Format::Plain, &[7, 8])].concat();
        let (_directory, path) = log_file(&log);
        assert!(
            timestamps(&path).ends_with(&[7, 8]),
            "nothing is damaged yet"
        );

        let mut damaged = log;
        damaged[12] = 0xFB;
        let error = refuse(&damaged, RepairOptions::default());
        assert!(matches!(error, WalError::UnclearStart));
        assert_eq!(repair_log(&damaged, EARLIER).1, [7, 8]);
    }
}

#[test]
fn a_first_write_that_was_cut_off_is_only_removed_from_a_short_log() {
    let first = plain_write_with(&[0; 12]);
    for cut in [1, 12, 2000, START_BYTES - 1] {
        let (_directory, path) = log_file(&first[..cut]);
        assert!(timestamps(&path).is_empty());
        assert_eq!(fs::metadata(&path).unwrap().len(), 0, "cut at {cut}");
    }
    // A longer one can also be a salted log with a damaged start.
    let mut salted = salted_log(&[1, 2, 3]);
    salted[4..START_BYTES].fill(0xAA);
    salted[4..8].copy_from_slice(&5000_u32.to_le_bytes());
    let copy_at_end = plain_write_with(&COPY);
    for log in [&first[..START_BYTES], &copy_at_end[..4109], &salted] {
        assert!(matches!(recognize(log), Start::Unclear(_)));
        let error = refuse(log, RepairOptions::default());
        assert!(matches!(error, WalError::UnclearStart));
        // The server can start after that.
        let (repaired, kept) = repair_log(log, EARLIER);
        assert!(repaired.backup.is_some() && kept.is_empty());
    }
}

#[test]
fn a_log_whose_format_is_unclear_is_only_repaired_on_request() {
    // The first write has the same length as the start of a salted log.
    let unknown = [&b"\x03\0cpu"[..], &[1; 4091]].concat();
    let first = framed(Format::Plain, &unknown);
    let mut log = [first, points(Format::Plain, &[7, 8])].concat();
    log[100] ^= 0x01;
    assert_eq!(recognize(&log), Start::Unclear(None));
    let error = refuse(&log, RepairOptions::default());
    assert!(matches!(error, WalError::UnclearStart));

    let (repaired, kept) = repair_log(&log, EARLIER);
    assert_eq!(kept, [7, 8]);
    assert_eq!(repaired.report.start, LogStart::Unclear);
    // The option changes nothing about a log whose format is clear.
    assert!(repair_log(&salted_log(&[1]), EARLIER).0.backup.is_none());
}

#[test]
fn a_salted_log_that_was_cut_in_its_start_is_never_taken_for_an_unfinished_write() {
    let log = salted_log(&[1]);
    for cut in 14..START_BYTES {
        let start = recognize(&log[..cut]);
        let expected = if cut < 24 {
            Start::Unclear(None)
        } else {
            Start::Damaged(Some(SALT))
        };
        assert_eq!(start, expected, "cut at {cut}");
    }
    for cut in [14, 23, 24, 3000, 4107] {
        let (_directory, path) = log_file(&log[..cut]);
        assert!(Wal::replay(&path).unwrap_err().is_damage());
        assert_eq!(fs::read(&path).unwrap(), log[..cut]);
        assert!(Wal::has_frames(&path).unwrap());

        let repaired = repair(&path, LogEnd::Open, CURRENT).unwrap();
        assert_eq!(fs::read(repaired.backup.unwrap()).unwrap(), log[..cut]);
        assert!(!Wal::has_frames(&path).unwrap());
        assert!(timestamps(&path).is_empty());
    }
}

#[test]
fn an_unfinished_write_is_only_removed_from_an_open_log() {
    let log = salted_log(&[1, 2]);
    let intact = START_BYTES + (log.len() - START_BYTES) / 2;
    for cut in intact + 1..log.len() {
        let (_directory, path) = log_file(&log[..cut]);
        let closed = Wal::replay_each(&path, LogEnd::Closed, |_| ());
        assert!(closed.unwrap_err().is_damage());
        let report = inspect(&path, LogEnd::Closed, UnclearStart::Refuse).unwrap();
        let [range] = &report.damage[..] else {
            panic!("cut at {cut}: {report:?}");
        };
        assert_eq!(range.bytes, intact as u64..cut as u64);

        let report = inspect(&path, LogEnd::Open, UnclearStart::Refuse).unwrap();
        assert_eq!(report.unfinished, Some(intact as u64..cut as u64));
        assert_eq!(timestamps(&path), [1], "cut at {cut}");
        assert_eq!(fs::read(&path).unwrap(), log[..intact]);
    }
}

/// What a write has can look like another one.
#[test]
fn damage_never_adds_a_write() {
    for (format, is_the_same) in [
        (Format::Plain, false),
        (Format::Salted(!SALT), false),
        // To show that the test would find one.
        (SALTED, true),
    ] {
        let inner = framed(format, &point(666));
        let outer = framed(SALTED, &[b"\x00\xFF", &inner[..]].concat());
        let intact = salted_log(&[1]);
        let end = points(SALTED, &[2]);
        let log = [&intact[..], &outer, &end].concat();
        assert_eq!(repair_log(&log, DROP).1, [1, 2]);

        for byte in 0..outer.len() {
            let mut damaged = log.clone();
            damaged[intact.len() + byte] ^= 0x01;
            let mut expected = vec![1, 2];
            if is_the_same && byte < 12 {
                expected.insert(1, 666);
            }
            let (_, kept) = repair_log(&damaged, RepairOptions::default());
            assert_eq!(kept, expected, "byte {byte}, {format:?}");
        }
        for cut in 1..outer.len() {
            let (_, kept) = repair_log(&[&intact[..], &outer[..cut]].concat(), DROP);
            assert_eq!(kept, [1], "cut at {cut}, {format:?}");
        }
    }
}

#[test]
fn records_from_a_newer_version_are_only_dropped_on_request() {
    let newer = framed(SALTED, b"\x00\xFFsomething new");
    for (before, damaged) in [
        (salted_log(&[1]), 0),
        ([&salted_log(&[1])[..], b"damage"].concat(), 1),
    ] {
        let log = [&before[..], &newer, &points(SALTED, &[2])].concat();
        assert!(matches!(
            refuse(&log, RepairOptions::default()),
            WalError::UnsupportedRecord
        ));
        let (repaired, kept) = repair_log(&log, DROP);
        assert_eq!(kept, [1, 2]);
        let start = before.len() as u64;
        let [unknown] = &repaired.report.unknown[..] else {
            panic!("{:?}", repaired.report);
        };
        assert_eq!(*unknown, start..start + newer.len() as u64);
        assert_eq!(repaired.report.damage.len(), damaged);
    }
}

#[test]
fn only_kinds_that_a_format_has_can_be_unknown() {
    let refuse_unknown = RepairOptions::default();
    // Newer versions never write to a plain log.
    let plain = points(Format::Plain, &[1]);
    for payload in [
        &b"\xFC\xFF\x01\0"[..],
        b"\xFB\xFF",
        b"\xFD\xFF",
        b"\x00\xFF",
    ] {
        let log = [&plain[..], &framed(Format::Plain, payload), &plain].concat();
        assert_eq!(repair_log(&log, refuse_unknown).1, [1, 1]);
        let (_directory, path) = log_file(&log);
        assert!(Wal::replay(&path).unwrap_err().is_damage());
    }
    // Unless it wrote the whole log, in a format that doesn't exist yet.
    let log = [framed(Format::Plain, b"\x00\xFF"), plain.clone()].concat();
    assert!(matches!(refuse(&log, DROP), WalError::UnsupportedRecord));
    // These only belong at the beginning of a plain log.
    for payload in [b"\xFB\xFF", b"\xFD\xFF"] {
        let log = [
            salted_log(&[1]),
            framed(SALTED, payload),
            points(SALTED, &[2]),
        ]
        .concat();
        assert_eq!(repair_log(&log, refuse_unknown).1, [1, 2]);
    }
}

#[test]
fn a_log_of_a_newer_version_is_left_alone() {
    let log = [start_with(&COPY_OF_VERSION_3), points(SALTED, &[1])].concat();
    let mut damaged = log.clone();
    damaged[4100] ^= 0x01;
    for log in [&log, &damaged] {
        for options in [DROP, EARLIER, CURRENT] {
            let error = refuse(log, options);
            assert!(matches!(error, WalError::UnsupportedRecord));
        }
    }
    let mut damaged = log;
    damaged[20] ^= 0x01;
    assert!(matches!(refuse(&damaged, DROP), WalError::UnclearStart));
    assert!(matches!(refuse(&damaged, CURRENT), WalError::LostStart));
}

#[test]
fn every_repaired_log_has_its_own_salt() {
    let damaged = [points(Format::Plain, &[1]), b"damage".to_vec()].concat();
    let salts: Vec<_> = (0..2)
        .map(|_| {
            let (_directory, path) = log_file(&damaged);
            repair(&path, LogEnd::Closed, RepairOptions::default()).unwrap();
            Wal::open(&path)
                .unwrap()
                .append(&"cpu".parse().unwrap(), &Point::new(2, 1.5))
                .unwrap();
            assert_eq!(timestamps(&path), [1, 2]);
            match recognize(&fs::read(&path).unwrap()) {
                Start::Salted(salt) => salt,
                start => panic!("{start:?}"),
            }
        })
        .collect();
    assert_ne!(salts[0], salts[1]);
}

#[test]
fn only_an_empty_log_or_an_intact_start_has_no_frames() {
    let start = encode_start(SALT);
    let mut damaged = start.clone();
    damaged[2000] ^= 0x01;
    for (log, expected) in [
        (Vec::new(), false),
        (start.clone(), false),
        ([&start[..], b"x"].concat(), true),
        (salted_log(&[1]), true),
        (damaged, true),
        (start_with(&COPY_OF_VERSION_3), true),
        // As long as a start.
        (framed(Format::Plain, &[0; 4096]), true),
        (b"x".to_vec(), true),
    ] {
        let (_directory, path) = log_file(&log);
        assert_eq!(Wal::has_frames(&path).unwrap(), expected, "{}", log.len());
    }
}

#[test]
fn only_a_log_without_writes_is_replaced() {
    let start = encode_start(SALT);
    let mut damaged = start.clone();
    damaged[2000] ^= 0x01;
    let padded = [points(Format::Plain, &[1]), vec![0; 4075]].concat();
    assert_eq!(padded.len(), START_BYTES);
    for (log, is_replaced) in [
        (Vec::new(), true),
        (start.clone(), true),
        (points(Format::Plain, &[1]), false),
        (padded, false),
        (framed(Format::Plain, &[0; 4096]), false),
        (salted_log(&[1]), false),
        (damaged, false),
        (start_with(&COPY_OF_VERSION_3), false),
        (start[..100].to_vec(), false),
    ] {
        let (directory, path) = log_file(&log);
        let result = Wal::create(&path);
        let found = fs::read(&path).unwrap();
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
        if is_replaced {
            let wal = result.unwrap();
            assert!(wal.takes_writes());
            assert_eq!(wal.file_bytes().unwrap(), START_BYTES as u64);
            assert_ne!(found, start, "every log needs its own salt");
            assert!(!Wal::has_frames(&path).unwrap());
        } else {
            let Err(WalError::Io(error)) = result else {
                panic!("a log with {} bytes was replaced", log.len());
            };
            assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
            assert_eq!(found, log);
        }
    }
}

#[test]
fn creating_a_log_can_be_repeated_after_it_failed() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("nova.wal");
    let unfinished = directory.path().join("nova.wal.new");
    // It can't be written there, so the log never gets its name.
    fs::create_dir(&unfinished).unwrap();
    assert!(Wal::create(&path).is_err());
    assert!(!path.exists());
    fs::remove_dir(&unfinished).unwrap();

    // What a crash can leave is longer than a start here, and none of it may stay.
    fs::write(&unfinished, vec![b'x'; 2 * START_BYTES]).unwrap();
    let mut wal = Wal::create(&path).unwrap();
    wal.append(&"cpu".parse().unwrap(), &Point::new(1, 1.5))
        .unwrap();
    assert_eq!(timestamps(&path), [1]);
    assert!(!unfinished.exists());
}

#[test]
fn nothing_is_added_to_a_plain_log() {
    let series: SeriesKey = "cpu".parse().unwrap();
    for written in [&[][..], &[1, 2]] {
        let log = points(Format::Plain, written);
        let (_directory, path) = log_file(&log);
        let mut wal = Wal::open(&path).unwrap();
        assert!(!wal.takes_writes());
        assert!(wal.append(&series, &Point::new(3, 1.5)).is_err());
        assert_eq!(fs::read(&path).unwrap(), log);
        assert_eq!(timestamps(&path), written);
    }
}

/// The link is in a temporary directory, so that nothing can happen to the device.
#[cfg(unix)]
#[test]
fn a_log_must_be_a_regular_file() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("nova.wal");
    std::os::unix::fs::symlink("/dev/null", &path).unwrap();
    assert!(Wal::open(&path).is_err());
    assert!(Wal::create(&path).is_err());
}
