//! Offline inspection and repair of damaged logs.

use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, ErrorKind, Write},
    ops::Range,
    path::{Path, PathBuf},
};

use crate::{
    LogEnd, UNFINISHED_IN_CLOSED_LOG, Wal, WalError,
    frames::{Frame, FrameReader, parse},
    sync,
};

/// What a log contains, and which parts of it are unreadable.
#[derive(Debug, Default)]
pub struct LogReport {
    /// Log length in bytes.
    pub len: u64,
    /// Intact writes, counting a batch as one.
    pub writes: u64,
    /// Points in the intact writes, counting repeated writes to one timestamp separately.
    pub points: u64,
    /// Unreadable parts, in order.
    pub damage: Vec<DamagedRange>,
    /// A write that was still in progress when the log ended. Startup removes it, and it was never
    /// acknowledged.
    pub unfinished: Option<Range<u64>>,
    /// What only a newer version can read, or seems to, in order.
    pub unknown: Vec<UnknownRecord>,
}

/// Bytes that match their checksum, but hold a kind of record that this version doesn't know.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnknownRecord {
    /// Byte positions in the log.
    pub bytes: Range<u64>,
    /// Whether this is inside a damaged part. It can then also be a part of a damaged write that only looks like a
    /// record.
    pub is_in_damage: bool,
}

/// What a repair does with records that this version doesn't know.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnknownRecords {
    /// The repair fails if there are any, and changes nothing.
    Refuse,
    /// They are missing from the repaired log, like damaged parts.
    Drop,
}

/// A part of a log that holds no intact frames.
#[derive(Debug)]
pub struct DamagedRange {
    /// Byte positions in the log.
    pub bytes: Range<u64>,
    /// What is wrong at the start of the range.
    pub error: WalError,
}

/// A repaired log.
#[derive(Debug)]
pub struct LogRepair {
    /// What the log contained before the repair.
    pub report: LogReport,
    /// Where the original log was kept, or `None` if there was nothing to drop and it was left alone.
    pub backup: Option<PathBuf>,
}

/// Examines a log without changing it.
///
/// # Errors
///
/// Returns an error if the log cannot be read, or if its contents were moved. Damage and records from a newer version
/// are part of the report, not an error.
pub fn inspect(path: &Path, end: LogEnd) -> Result<LogReport, WalError> {
    scan(path, end, |_| Ok(()))
}

/// Rewrites a damaged log with only its intact frames, keeping the original next to it.
///
/// The repaired log is checked before it replaces the original in one step, so an interrupted or
/// failed repair leaves the original in place. Nothing else may use the log in the meantime.
///
/// # Errors
///
/// Returns [`WalError::UnsupportedRecord`] if the log has records from a newer version that must not be dropped, or
/// another error if the log cannot be read, or the repaired log cannot be written.
pub fn repair(path: &Path, end: LogEnd, unknown: UnknownRecords) -> Result<LogRepair, WalError> {
    let report = inspect(path, end)?;
    if !report.unknown.is_empty() && unknown == UnknownRecords::Refuse {
        return Err(WalError::UnsupportedRecord);
    }
    if report.damage.is_empty() && report.unknown.is_empty() {
        return Ok(LogRepair {
            report,
            backup: None,
        });
    }

    let repaired = with_suffix(path, ".repairing");
    let result = write_intact_frames(path, end, &repaired, &report)
        .and_then(|()| Ok(replace_log(path, &repaired)?));
    if result.is_err() {
        let _ = fs::remove_file(&repaired);
    }
    Ok(LogRepair {
        report,
        backup: Some(result?),
    })
}

/// Reads a whole log, passing the bytes of each intact frame to `keep`.
fn scan(
    path: &Path,
    end: LogEnd,
    mut keep: impl FnMut(&[u8]) -> io::Result<()>,
) -> Result<LogReport, WalError> {
    let mut reader = FrameReader::new(File::open(path)?);
    let mut report = LogReport::default();
    let mut damage: Option<DamagedRange> = None;

    loop {
        let offset = reader.offset();
        let window = reader.window()?;
        if window.is_empty() {
            break;
        }
        let remaining = window.len() as u64;
        let skipped = match parse(window, offset) {
            Frame::Complete { len, records } => {
                keep(&window[..len])?;
                report.damage.extend(damage.take());
                report.writes += 1;
                report.points += records.len() as u64;
                len
            }
            // Inside a damaged range, stray bytes can look like the start of a frame.
            Frame::Unfinished if damage.is_none() && end == LogEnd::Open => {
                report.unfinished = Some(offset..offset + remaining);
                report.len = offset + remaining;
                return Ok(report);
            }
            Frame::Unfinished => {
                damage.get_or_insert(DamagedRange {
                    bytes: offset..offset,
                    error: UNFINISHED_IN_CLOSED_LOG,
                });
                1
            }
            Frame::Unknown { len } => {
                let is_in_damage = damage.is_some();
                report.unknown.push(UnknownRecord {
                    bytes: offset..offset + len as u64,
                    is_in_damage,
                });
                // Inside damage, the length may be wrong, and intact writes could follow earlier.
                if is_in_damage { 1 } else { len }
            }
            Frame::Damaged(error) if !error.is_damage() => return Err(error),
            Frame::Damaged(error) => {
                damage.get_or_insert(DamagedRange {
                    bytes: offset..offset,
                    error,
                });
                1
            }
        };
        if let Some(damage) = &mut damage {
            damage.bytes.end = offset + 1;
        }
        reader.advance(skipped);
    }

    report.damage.extend(damage);
    report.len = reader.offset();
    Ok(report)
}

fn write_intact_frames(
    path: &Path,
    end: LogEnd,
    repaired: &Path,
    expected: &LogReport,
) -> Result<(), WalError> {
    let mut output = BufWriter::new(File::create(repaired)?);
    scan(path, end, |frame| output.write_all(frame))?;
    let output = output
        .into_inner()
        .map_err(io::IntoInnerError::into_error)?;
    sync::file(&output)?;

    if Wal::replay(repaired)?.len() as u64 != expected.points {
        return Err(WalError::Corrupt(
            "repaired log does not match the original",
        ));
    }
    Ok(())
}

/// Keeps the original under a new name, then puts the repaired log in its place.
fn replace_log(path: &Path, repaired: &Path) -> io::Result<PathBuf> {
    let backup = keep_original(path)?;
    sync::parent(path)?;
    replace_file(path, repaired)?;
    Ok(backup)
}

/// Gives the original log a second name that is not in use yet, copying it only where the
/// filesystem doesn't support that.
fn keep_original(path: &Path) -> io::Result<PathBuf> {
    let mut number = 1;
    loop {
        let backup = with_suffix(path, &format!(".damaged-{number}"));
        let kept = match fs::hard_link(path, &backup) {
            Err(error) if error.kind() != ErrorKind::AlreadyExists => copy_new(path, &backup),
            result => result,
        };
        match kept {
            Ok(()) => return Ok(backup),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => number += 1,
            Err(error) => return Err(error),
        }
    }
}

/// Copies a file without ever replacing an existing one.
fn copy_new(from: &Path, to: &Path) -> io::Result<()> {
    let mut input = File::open(from)?;
    let mut output = OpenOptions::new().write(true).create_new(true).open(to)?;
    let copied = io::copy(&mut input, &mut output).and_then(|_| sync::file(&output));
    if copied.is_err() {
        let _ = fs::remove_file(to);
    }
    copied
}

/// Puts a synchronized file in the place of another in one durable step.
pub fn replace_file(path: &Path, replacement: &Path) -> io::Result<()> {
    fs::rename(replacement, path)?;
    sync::parent(path)
}

pub fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(suffix);
    name.into()
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::{Path, PathBuf},
    };

    use nova_types::{MetricName, Point};
    use tempfile::{TempDir, tempdir};

    use super::{UnknownRecords, copy_new, inspect, repair as repair_with};
    use crate::{LogEnd, Wal, WalError, WalFrame, WalRecord, repair::LogRepair};

    fn repair(path: &Path, end: LogEnd) -> Result<LogRepair, WalError> {
        repair_with(path, end, UnknownRecords::Refuse)
    }

    fn record(timestamp: i64) -> WalRecord {
        WalRecord {
            series: MetricName::new("cpu.usage").unwrap().into(),
            point: Point::new(timestamp, 1.5),
        }
    }

    fn batch(timestamps: std::ops::Range<i64>) -> WalFrame {
        WalFrame::batch(&timestamps.map(record).collect::<Vec<_>>()).unwrap()
    }

    fn single(timestamp: i64) -> WalFrame {
        let record = record(timestamp);
        WalFrame::record(&record.series, &record.point).unwrap()
    }

    fn log_file(contents: &[u8]) -> (TempDir, PathBuf) {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        fs::write(&path, contents).unwrap();
        (directory, path)
    }

    fn timestamps(path: &Path) -> Vec<i64> {
        Wal::replay(path)
            .unwrap()
            .iter()
            .map(|record| record.point.timestamp)
            .collect()
    }

    #[test]
    fn damage_anywhere_costs_only_the_frame_it_hits() {
        let frames = [single(1), batch(2..5), single(5), batch(6..8), single(8)];
        let contents = [vec![1], vec![2, 3, 4], vec![5], vec![6, 7], vec![8]];
        let log: Vec<u8> = frames.iter().flat_map(|frame| frame.0.clone()).collect();

        let mut start = 0;
        for (hit, frame) in frames.iter().enumerate() {
            let expected: Vec<i64> = contents
                .iter()
                .enumerate()
                .filter(|(index, _)| *index != hit)
                .flat_map(|(_, timestamps)| timestamps.clone())
                .collect();
            for byte in start..start + frame.0.len() {
                let mut damaged = log.clone();
                damaged[byte] ^= 0xFF;
                let (_directory, path) = log_file(&damaged);

                let repair = repair(&path, LogEnd::Open).unwrap();

                assert_eq!(timestamps(&path), expected, "byte {byte}");
                let [range] = &repair.report.damage[..] else {
                    panic!("byte {byte}: {:?}", repair.report.damage);
                };
                let frame_bytes = start as u64..(start + frame.0.len()) as u64;
                assert_eq!(range.bytes, frame_bytes, "byte {byte}");
                assert_eq!(fs::read(repair.backup.unwrap()).unwrap(), damaged);
            }
            start += frame.0.len();
        }
    }

    #[test]
    fn writes_after_a_partial_append_are_recovered() {
        let interrupted = batch(10..47).0;
        // Every cut through the header and first records, then a sample of the rest.
        for cut in (1..60).chain((60..interrupted.len()).step_by(41)) {
            let log = [
                &single(1).0,
                &interrupted[..cut],
                &single(2).0,
                &batch(3..6).0,
            ]
            .concat();
            let (_directory, path) = log_file(&log);

            let repair = repair(&path, LogEnd::Open).unwrap();

            assert!(repair.backup.is_some(), "cut at {cut}");
            assert_eq!(timestamps(&path), vec![1, 2, 3, 4, 5], "cut at {cut}");
        }
    }

    #[test]
    fn inspection_reports_damage_without_changing_the_log() {
        let first = single(1).0;
        let log = [&first[..], b"garbage", &batch(2..5).0].concat();
        let (directory, path) = log_file(&log);

        let report = inspect(&path, LogEnd::Open).unwrap();

        assert_eq!((report.writes, report.points), (2, 4));
        assert_eq!(report.len, log.len() as u64);
        assert_eq!(report.damage.len(), 1);
        let start = first.len() as u64;
        assert_eq!(report.damage[0].bytes, start..start + 7);
        assert_eq!(fs::read(&path).unwrap(), log);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn undamaged_logs_are_left_alone() {
        let intact = [single(1).0, batch(2..5).0].concat();
        let unfinished = [&intact[..], &single(9).0[..20]].concat();
        for (log, tail) in [(&intact, None), (&unfinished, Some(20))] {
            let (directory, path) = log_file(log);

            let repair = repair(&path, LogEnd::Open).unwrap();

            assert!(repair.backup.is_none());
            let unfinished = repair
                .report
                .unfinished
                .map(|range| range.end - range.start);
            assert_eq!(unfinished, tail);
            assert_eq!(&fs::read(&path).unwrap(), log);
            assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn logs_longer_than_the_read_buffer_are_scanned_completely() {
        let mut log = Vec::new();
        let mut damaged_at = 0;
        for start in 0..200 {
            if start == 100 {
                damaged_at = log.len();
            }
            log.extend(batch(start * 37..(start + 1) * 37).0);
        }
        log[damaged_at + 50] ^= 1;
        let (_directory, path) = log_file(&log);

        let report = repair(&path, LogEnd::Open).unwrap().report;

        assert_eq!(report.writes, 199);
        assert_eq!(report.len, log.len() as u64);
        assert_eq!(timestamps(&path).len(), 199 * 37);
    }

    #[test]
    fn every_repair_keeps_its_own_backup() {
        let (_directory, path) = log_file(b"first damaged log");
        let first = repair(&path, LogEnd::Open).unwrap().backup.unwrap();
        fs::write(&path, b"second damaged log").unwrap();
        let second = repair(&path, LogEnd::Open).unwrap().backup.unwrap();

        assert_eq!(fs::read(first).unwrap(), b"first damaged log");
        assert_eq!(fs::read(&second).unwrap(), b"second damaged log");
        assert!(copy_new(&path, &second).is_err());
        assert_eq!(fs::read(second).unwrap(), b"second damaged log");
    }

    /// This is how the original is kept on a file system without hard links.
    #[test]
    fn a_copy_is_complete_or_does_not_exist() {
        let (directory, path) = log_file(b"damaged log");
        let copy = directory.path().join("copy");
        copy_new(&path, &copy).unwrap();
        assert_eq!(fs::read(&copy).unwrap(), b"damaged log");

        let missing = directory.path().join("missing");
        let copy = directory.path().join("copy of nothing");
        assert!(copy_new(&missing, &copy).is_err());
        assert!(!copy.exists());
    }

    fn framed(payload: &[u8]) -> Vec<u8> {
        WalFrame::new(payload).unwrap().0
    }

    /// Returns a batch with a point whose timestamp and value are the bytes of a whole frame.
    fn batch_with_frame_inside(payload: [u8; 2]) -> (Vec<u8>, Vec<u8>) {
        let inner = framed(&payload);
        let mut bytes = [0; 16];
        bytes[..inner.len()].copy_from_slice(&inner);
        let (timestamp, value) = bytes.split_at(8);
        let point = Point::new(
            i64::from_le_bytes(timestamp.try_into().unwrap()),
            f64::from_le_bytes(value.try_into().unwrap()),
        );
        let first = WalRecord { point, ..record(0) };
        (WalFrame::batch(&[first, record(1)]).unwrap().0, inner)
    }

    #[test]
    fn records_from_a_newer_version_are_only_dropped_on_request() {
        let newer = framed(b"\x00\xFFsomething new");
        let intact = single(1).0;
        let cut = &intact[..intact.len() - 1];

        for (log, start, is_in_damage, writes) in [
            ([&intact[..], &newer].concat(), intact.len(), false, 1),
            (
                [&intact[..], &newer, &intact].concat(),
                intact.len(),
                false,
                2,
            ),
            // After damage, and after a frame that was cut short.
            ([&b"damage"[..], &newer, &intact].concat(), 6, true, 1),
            ([cut, &newer].concat(), cut.len(), true, 0),
        ] {
            let (directory, path) = log_file(&log);
            let report = inspect(&path, LogEnd::Open).unwrap();
            let start = start as u64;
            let [unknown] = &report.unknown[..] else {
                panic!("{report:?}");
            };
            assert_eq!(unknown.bytes, start..start + newer.len() as u64);
            assert_eq!(unknown.is_in_damage, is_in_damage);
            assert_eq!(
                (report.writes, report.damage.len()),
                (writes, is_in_damage.into())
            );
            let refused = repair(&path, LogEnd::Open).unwrap_err();
            assert!(matches!(refused, WalError::UnsupportedRecord));
            assert!(Wal::replay(&path).is_err());
            assert_eq!(fs::read(&path).unwrap(), log);
            assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);

            let repaired = repair_with(&path, LogEnd::Open, UnknownRecords::Drop).unwrap();
            assert_eq!(fs::read(repaired.backup.unwrap()).unwrap(), log);
            assert_eq!(timestamps(&path), vec![1; usize::try_from(writes).unwrap()]);
        }
    }

    #[test]
    fn values_that_look_like_frames_do_not_prevent_a_repair() {
        let intact = single(7).0;
        for (payload, is_unknown) in [(*b"\xFD\xFF", false), (*b"\x00\xFF", true)] {
            let (batch, _) = batch_with_frame_inside(payload);
            let (_directory, path) = log_file(&[&intact[..], &batch, &intact].concat());
            assert_eq!(timestamps(&path).len(), 4, "nothing is damaged yet");

            let mut log = [&intact[..], &batch, &intact].concat();
            log[intact.len() + batch.len() - 1] ^= 1;
            fs::write(&path, &log).unwrap();
            assert!(Wal::replay(&path).unwrap_err().is_damage());
            assert_eq!(repair(&path, LogEnd::Open).is_err(), is_unknown);
            if is_unknown {
                repair_with(&path, LogEnd::Open, UnknownRecords::Drop).unwrap();
            }
            assert_eq!(timestamps(&path), [7, 7]);
        }
    }

    #[test]
    fn writes_inside_an_unknown_record_only_count_in_a_damaged_part() {
        let intact = single(1).0;
        let newer = framed(&[b"\x00\xFF", &intact[..]].concat());
        // The length that seems to belong to the record can't be trusted there.
        for (before, expected) in [(&b"damage"[..], 2), (&intact[..], 2)] {
            let (_directory, path) = log_file(&[before, &newer, &intact].concat());
            repair_with(&path, LogEnd::Open, UnknownRecords::Drop).unwrap();
            assert_eq!(timestamps(&path).len(), expected);
        }
    }

    #[test]
    fn an_unfinished_write_is_removed_even_if_a_value_looks_like_the_marker() {
        let (batch, marker) = batch_with_frame_inside(*b"\xFD\xFF");
        let intact = single(7).0;
        for before in [&b""[..], &intact] {
            let log = [before, &batch[..batch.len() - 5]].concat();
            let (_directory, path) = log_file(&log);
            assert!(inspect(&path, LogEnd::Open).unwrap().unfinished.is_some());
            Wal::replay(&path).unwrap();
            assert_eq!(fs::read(&path).unwrap(), before);
        }
        // Nova never writes it after something else.
        let (_directory, path) = log_file(&[&intact[..], &marker, &intact].concat());
        assert!(Wal::replay(&path).unwrap_err().is_damage());
        repair(&path, LogEnd::Open).unwrap();
        assert_eq!(timestamps(&path), [7, 7]);
    }

    #[test]
    fn a_closed_log_must_not_end_with_an_unfinished_write() {
        let intact = single(1).0;
        let log = [&intact[..], &intact[..intact.len() - 1]].concat();
        let (_directory, path) = log_file(&log);
        let replayed = Wal::replay_each(&path, LogEnd::Closed, |_| ());
        assert!(replayed.unwrap_err().is_damage());
        assert_eq!(fs::read(&path).unwrap(), log);

        let report = repair(&path, LogEnd::Closed).unwrap().report;
        assert_eq!((report.writes, report.damage.len()), (1, 1));
        assert!(report.unfinished.is_none());
        assert_eq!(fs::read(&path).unwrap(), intact);
        Wal::replay_each(&path, LogEnd::Closed, |_| ()).unwrap();
    }

    #[test]
    fn a_moved_log_is_neither_replayed_nor_repaired() {
        let (directory, path) = log_file(&single(1).0);
        assert!(!Wal::is_moved(&path).unwrap());
        for _ in 0..2 {
            Wal::mark_moved(&path).unwrap();
            assert!(Wal::is_moved(&path).unwrap());
            assert!(matches!(Wal::replay(&path), Err(WalError::Moved)));
            for end in [LogEnd::Open, LogEnd::Closed] {
                assert!(matches!(repair(&path, end), Err(WalError::Moved)));
            }
        }
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }
}
