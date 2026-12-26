//! Marks: how far a log was synchronized.

use std::{
    fs::{self, File, OpenOptions},
    path::Path,
    sync::Arc,
};

use nova_types::{MetricName, Point, SeriesKey};
use tempfile::tempdir;

use crate::{
    FrameLog, HEADER_BYTES, LogEnd, Mark, Previous, RepairOptions, START_BYTES, UnclearStart, Wal,
    WalError, WalFrame,
    frames::{Frame, FrameReader, parse},
    inspect,
    payload::{decode_mark, decode_plain, encode_mark},
    repair,
};

const MARK_FRAME_BYTES: u64 = HEADER_BYTES as u64 + 19;

fn series() -> SeriesKey {
    MetricName::new("cpu").unwrap().into()
}

fn frame(timestamp: i64) -> WalFrame {
    WalFrame::record(&series(), &Point::new(timestamp, 1.5)).unwrap()
}

/// Returns each mark with its position, and the timestamps of all points.
fn read(path: &Path) -> (Vec<(u64, Mark)>, Vec<i64>) {
    let mut reader = FrameReader::new(File::open(path).unwrap());
    let format = reader.begin().unwrap();
    let (mut marks, mut points) = (Vec::new(), Vec::new());
    loop {
        let offset = reader.offset();
        let window = reader.window().unwrap();
        if window.is_empty() {
            return (marks, points);
        }
        let len = match parse(format, window, offset, false) {
            Frame::Complete { len, records } => {
                points.extend(records.iter().map(|record| record.point.timestamp));
                len
            }
            Frame::Mark { len, mark } => {
                marks.push((offset, mark));
                len
            }
            _ => panic!("damage at {offset}"),
        };
        reader.advance(len);
    }
}

fn len(path: &Path) -> u64 {
    fs::metadata(path).unwrap().len()
}

#[test]
fn the_bytes_of_a_mark_are_fixed() {
    let mark = Mark {
        synced: 0x0102_0304_0506_0708,
        time_ms: 1_765_000_000_000,
        is_last: false,
        previous: None,
        follows: None,
    };
    let payload = encode_mark(mark);
    let expected = [
        0xFA, 0xFF, 0x01, 0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, 0x00, 0xB2, 0x32, 0xF2,
        0x9A, 0x01, 0x00, 0x00,
    ];
    assert_eq!(payload, expected);
    assert_eq!(decode_mark(&payload).unwrap(), mark);
    let last = Mark {
        is_last: true,
        ..mark
    };
    assert_eq!(encode_mark(last)[2], 2);
    assert_eq!(decode_mark(&encode_mark(last)).unwrap(), last);
    let after = Mark {
        previous: Some(Previous {
            number: 7,
            salt: 0x0A0B_0C0D,
            len: 0x1122,
        }),
        ..mark
    };
    let payload = encode_mark(after);
    assert_eq!(
        payload[..19],
        [&[0xFA, 0xFF, 0x03][..], &expected[3..]].concat()
    );
    assert_eq!(
        payload[19..],
        [
            7, 0, 0, 0, 0, 0, 0, 0, 0x0D, 0x0C, 0x0B, 0x0A, 0x22, 0x11, 0, 0, 0, 0, 0, 0
        ]
    );
    assert_eq!(decode_mark(&payload).unwrap(), after);
    // The same log named in the start of a new one, before it is durable.
    let follows = Mark {
        previous: None,
        follows: after.previous,
        ..mark
    };
    let payload = encode_mark(follows);
    assert_eq!(payload[2], 4);
    assert_eq!(payload[3..], encode_mark(after)[3..]);
    assert_eq!(decode_mark(&payload).unwrap(), follows);
}

#[test]
fn only_known_marks_of_the_right_length_are_read() {
    let mut payload = encode_mark(Mark {
        synced: 1,
        time_ms: 2,
        is_last: false,
        previous: None,
        follows: None,
    });
    for kind in [5, 255] {
        payload[2] = kind;
        assert!(matches!(
            decode_mark(&payload),
            Err(WalError::UnsupportedRecord)
        ));
    }
    payload[2] = 0;
    assert!(decode_mark(&payload).unwrap_err().is_damage());
    // A mark that names the log before is longer.
    for kind in [3, 4] {
        payload[2] = kind;
        assert!(decode_mark(&payload).unwrap_err().is_damage());
    }
    payload[2] = 1;
    for len in [3, 18] {
        assert!(
            decode_mark(&payload[..len]).unwrap_err().is_damage(),
            "{len}"
        );
    }
    assert!(
        decode_mark(&[&payload[..], &[0]].concat())
            .unwrap_err()
            .is_damage()
    );
    // Earlier versions never wrote one.
    assert!(decode_plain(&payload, false).unwrap_err().is_damage());
    assert!(decode_plain(&payload, true).unwrap_err().is_damage());
}

/// A log that is opened again can have its last mark from long before. The first write after that gets a mark of its
/// own, so that a restore to a moment in between can tell it from what came before.
#[test]
fn the_first_write_after_a_log_is_opened_again_has_a_mark_of_its_own() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("nova.wal");
    let mut wal = Wal::create(&path).unwrap();
    wal.append_frames([&frame(1)]).unwrap();
    wal.mark().unwrap();
    drop(wal);
    let reopened = len(&path);

    let mut wal = Wal::open(&path).unwrap();
    wal.append_frames([&frame(2)]).unwrap();
    wal.append_frames([&frame(3)]).unwrap();
    let (marks, points) = read(&path);
    assert_eq!(points, [1, 2, 3]);
    let offsets: Vec<_> = marks.iter().map(|(offset, _)| *offset).collect();
    assert!(offsets.contains(&reopened), "{offsets:?} {reopened}");
    let first = marks
        .iter()
        .find(|(offset, _)| *offset == reopened)
        .unwrap()
        .1;
    let before = marks
        .iter()
        .rev()
        .find(|(offset, _)| *offset < reopened)
        .unwrap()
        .1;
    assert!(first.time_ms >= before.time_ms);
}

#[test]
fn each_sync_is_noted_once_and_never_ahead_of_itself() {
    // Also once a write follows a mark that came alone: it gets a mark of its own, from just before it, which says the
    // same about the sync.
    let directory = tempdir().unwrap();
    let path = directory.path().join("nova.wal");
    let mut wal = Wal::create(&path).unwrap();
    // The start is durable, so it needs no mark.
    wal.mark().unwrap();
    wal.append_frames([&frame(1)]).unwrap();
    let after_first = len(&path);
    wal.append_frames([&frame(2), &frame(3)]).unwrap();
    let after_second = len(&path);
    wal.write_frames([&frame(4)]).unwrap();
    wal.write_frames([&frame(5)]).unwrap();
    let before_sync = len(&path);
    wal.syncer().sync().unwrap();
    wal.mark().unwrap();
    wal.mark().unwrap();
    let after_mark = len(&path);
    wal.write_frames([&frame(6)]).unwrap();

    let (marks, points) = read(&path);
    assert_eq!(points, [1, 2, 3, 4, 5, 6]);
    let positions: Vec<_> = marks
        .iter()
        .map(|(offset, mark)| (*offset, mark.synced))
        .collect();
    assert_eq!(
        positions,
        [
            (after_first, after_first),
            (after_second, after_second),
            (before_sync, before_sync),
            (after_mark, before_sync),
        ]
    );
    assert!(
        marks
            .iter()
            .all(|(_, mark)| !mark.is_last && mark.time_ms > 1_700_000_000_000)
    );
    let replayed = Wal::replay(&path).unwrap();
    assert_eq!(replayed.len(), 6);
}

#[test]
fn the_last_mark_says_that_the_log_is_complete() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("nova.wal");
    let mut wal = Wal::create(&path).unwrap();
    wal.write_frames([&frame(1)]).unwrap();
    let written = len(&path);
    wal.end().unwrap();
    wal.flush().unwrap();
    let (marks, _) = read(&path);
    assert_eq!(marks.len(), 1);
    let (offset, mark) = marks[0];
    assert!(mark.is_last);
    // Nothing after the start was synchronized when it was written.
    assert_eq!((offset, mark.synced), (written, START_BYTES as u64));

    // If the new log can't be created, the old one goes on.
    wal.append_frames([&frame(2)]).unwrap();
    let (marks, points) = read(&path);
    assert_eq!(points, [1, 2]);
    assert_eq!(marks.len(), 2);
    assert!(!marks[1].1.is_last);
    assert_eq!(marks[1].1.synced, written + MARK_FRAME_BYTES);
}

#[test]
fn a_log_of_an_earlier_version_gets_no_marks() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("nova.wal");
    let plain = [frame(1).0, frame(2).0].concat();
    fs::write(&path, &plain).unwrap();
    let mut wal = Wal::open(&path).unwrap();
    wal.mark().unwrap();
    wal.end().unwrap();
    assert_eq!(fs::read(&path).unwrap(), plain);
}

#[test]
fn a_repaired_log_keeps_the_writes_but_not_the_marks() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("nova.wal");
    let mut wal = Wal::create(&path).unwrap();
    for timestamp in 1..=4 {
        wal.append_frames([&frame(timestamp)]).unwrap();
    }
    drop(wal);
    let (marks, _) = read(&path);
    assert_eq!(marks.len(), 3);
    // Damage to the third write.
    let mut log = fs::read(&path).unwrap();
    let third = marks[1].0 + MARK_FRAME_BYTES;
    log[usize::try_from(third).unwrap() + HEADER_BYTES + 2] ^= 1;
    fs::write(&path, &log).unwrap();

    let report = repair(&path, LogEnd::Open, RepairOptions::default())
        .unwrap()
        .report;
    assert_eq!((report.writes, report.damage.len()), (3, 1));
    let (marks, points) = read(&path);
    assert_eq!((marks.len(), points), (0, vec![1, 2, 4]));
}

#[test]
fn an_empty_log_gets_no_marks() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("nova.wal");
    let mut wal = Wal::create(&path).unwrap();
    wal.flush().unwrap();
    wal.mark().unwrap();
    wal.end().unwrap();
    assert_eq!(len(&path), START_BYTES as u64);
    assert!(!Wal::has_frames(&path).unwrap());
}

/// Makes the writes of a log fail, as on a broken disk.
fn break_writes(wal: &mut Wal, path: &Path) {
    let file = OpenOptions::new().read(true).open(path).unwrap();
    wal.log = FrameLog::new(Arc::new(file));
}

#[test]
fn no_marks_follow_a_failed_write() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("nova.wal");
    let mut wal = Wal::create(&path).unwrap();
    wal.append_frames([&frame(1)]).unwrap();
    let synced = len(&path);
    break_writes(&mut wal, &path);
    wal.write_frames([&frame(2)]).unwrap_err();
    // A mark would need a write, which would fail.
    wal.mark().unwrap();
    wal.end().unwrap();
    assert_eq!(len(&path), synced);
}

#[test]
fn no_marks_follow_a_failed_sync() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("nova.wal");
    let mut wal = Wal::create(&path).unwrap();
    wal.append_frames([&frame(1)]).unwrap();
    // The next sync first removes a write that failed, which fails here.
    break_writes(&mut wal, &path);
    wal.log.rollback_to = Some(START_BYTES as u64);
    wal.flush().unwrap_err();
    wal.mark().unwrap();
    wal.end().unwrap();
    assert_eq!(read(&path).0, []);
}

#[test]
fn a_report_has_the_marks_also_after_damage() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("nova.wal");
    let mut wal = Wal::create(&path).unwrap();
    for timestamp in 1..=3 {
        wal.append_frames([&frame(timestamp)]).unwrap();
    }
    drop(wal);
    let (marks, _) = read(&path);
    let mut log = fs::read(&path).unwrap();
    log[START_BYTES + HEADER_BYTES + 2] ^= 1;
    fs::write(&path, &log).unwrap();
    let report = inspect(&path, LogEnd::Open, UnclearStart::Refuse).unwrap();
    assert_eq!(report.damage.len(), 1);
    assert_eq!(report.marks, marks);
}
