//! Offline inspection and repair of damaged logs.

use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, ErrorKind, Write},
    ops::Range,
    path::{Path, PathBuf},
};

use crate::{
    DAMAGED_START, HEADER_BYTES, LogEnd, LogPosition, Mark, UNFINISHED_IN_CLOSED_LOG, Wal,
    WalError, WalRecord,
    format::{Format, START_BYTES, Start, encode_start, field, random_salt, recognize},
    frames::{Frame, FrameReader, parse},
    payload, sync,
};

/// The length of a mark in a log, with its header.
const MARK_FRAME_BYTES: u64 = (HEADER_BYTES + payload::MARK_BYTES) as u64;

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
    /// Byte positions of the records that only a newer version can read, in order.
    pub unknown: Vec<Range<u64>>,
    /// Whether the start of the log says how to read the rest.
    pub start: LogStart,
    /// The intact marks with their positions, in order. They say how far the log was synchronized.
    pub marks: Vec<(u64, Mark)>,
    /// Whether it is a log with a checksum over each header. Only such logs have marks.
    pub is_salted: bool,
}

impl LogReport {
    /// Returns where the first part begins that isn't an intact frame, if there is one.
    #[must_use]
    pub fn first_damage(&self) -> Option<u64> {
        let damage = self.damage.iter().map(|damage| damage.bytes.start);
        damage
            .chain(self.unfinished.as_ref().map(|bytes| bytes.start))
            .min()
    }

    /// Returns the position before which everything was synchronized, as far as the log can tell. Its marks say so,
    /// also those after damage, and the start of a log with marks was synchronized before the log got its name.
    #[must_use]
    pub fn known(&self) -> u64 {
        let start = if self.is_salted {
            START_BYTES as u64
        } else {
            0
        };
        let marks = self.marks.iter().map(|(_, mark)| mark.synced);
        marks.fold(start, u64::max)
    }

    /// Returns whether the log ends with a mark that says it is complete. Nova writes one before a new log replaces
    /// it.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.marks.last().is_some_and(|&(offset, mark)| {
            mark.is_last && offset + MARK_FRAME_BYTES == self.len && self.first_damage().is_none()
        })
    }
}

/// Something intact in a log, as [`read_for_start`] passes it on.
#[derive(Debug)]
pub enum Intact<'a> {
    Write(IntactWrite<'a>),
    /// What a command holds, and where its frame begins.
    Command {
        offset: u64,
        command: Vec<u8>,
    },
    /// Where the log begins in the stream of replication.
    Position(LogPosition),
}

/// An intact write.
#[derive(Debug)]
pub struct IntactWrite<'a> {
    /// Where its frame begins.
    pub offset: u64,
    /// Whether a part that isn't intact comes before it.
    pub is_after_damage: bool,
    pub records: Vec<WalRecord>,
    bytes: &'a [u8],
}

/// Whether the start of a log says how to read the rest.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LogStart {
    /// It does. If only a part of it is damaged, that is in [`LogReport::damage`].
    #[default]
    Known,
    /// It is so damaged that the log can have either format. The report says what the log has in the one that was assumed,
    /// and nothing if none was.
    Unclear,
    /// What is needed to read the log is damaged in both places, so nothing can be read.
    Lost,
}

/// What a repair may do that can be wrong.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RepairOptions {
    /// What happens to records that this version doesn't know.
    pub unknown: UnknownRecords,
    /// What happens to a log with [`LogStart::Unclear`].
    pub unclear: UnclearStart,
}

/// What a repair does with a log whose format is unclear.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum UnclearStart {
    /// The repair fails, and changes nothing.
    #[default]
    Refuse,
    /// It reads the log in the format that earlier versions wrote. If the log has the other one, the result is wrong.
    AssumeEarlierFormat,
    /// It reads the log as a salted one. If the log has the other format, the result is wrong.
    AssumeCurrentFormat,
    /// It reads the log as a salted one if the second copy of the salt is intact and makes intact writes of it, and
    /// otherwise in the earlier format. A header that matches its salted checksum is never there by chance.
    Either,
}

/// What a repair does with records that this version doesn't know.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum UnknownRecords {
    /// The repair fails if there are any, and changes nothing.
    #[default]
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
/// Returns an error if the log cannot be read, if its contents were moved, or if its start is from a newer version.
/// Damage and records from a newer version are part of the report, not an error.
pub fn inspect(path: &Path, end: LogEnd, unclear: UnclearStart) -> Result<LogReport, WalError> {
    Ok(examine(path, end, unclear, |_| Ok(()))?.1)
}

/// Reads a log at a start, without changing it, and passes everything intact but marks to `apply`, in order. Then reports
/// what is in it.
///
/// # Errors
///
/// Returns the same errors as [`inspect`].
pub fn read_for_start(
    path: &Path,
    end: LogEnd,
    unclear: UnclearStart,
    mut apply: impl FnMut(Intact<'_>),
) -> Result<LogReport, WalError> {
    let report = examine(path, end, unclear, |intact| {
        apply(intact);
        Ok(())
    });
    Ok(report?.1)
}

/// Rewrites a damaged log with only its intact writes, keeping the original next to it.
///
/// The repaired log is checked before it replaces the original in one step, so an interrupted or
/// failed repair leaves the original in place. Nothing else may use the log in the meantime.
///
/// # Errors
///
/// Returns [`WalError::UnsupportedRecord`] if the log has records from a newer version that must not be dropped,
/// [`WalError::UnclearStart`] if its format is unclear and must not be assumed, [`WalError::LostStart`] if nothing in it
/// can be read, or another error if the log cannot be read, or the repaired log cannot be written.
pub fn repair(path: &Path, end: LogEnd, options: RepairOptions) -> Result<LogRepair, WalError> {
    let (reading, report) = examine(path, end, options.unclear, |_| Ok(()))?;
    match report.start {
        LogStart::Lost => return Err(WalError::LostStart),
        LogStart::Unclear if options.unclear == UnclearStart::Refuse => {
            return Err(WalError::UnclearStart);
        }
        LogStart::Known | LogStart::Unclear => {}
    }
    if !report.unknown.is_empty() && options.unknown == UnknownRecords::Refuse {
        return Err(WalError::UnsupportedRecord);
    }
    // A start that is unclear always has to be replaced, or the server would keep refusing the log.
    let is_intact = report.damage.is_empty() && report.unknown.is_empty();
    if is_intact && report.start == LogStart::Known {
        return Ok(LogRepair {
            report,
            backup: None,
        });
    }

    let repaired = with_suffix(path, ".repairing");
    let result = write_intact_writes(path, end, reading, &repaired, &report)
        .and_then(|()| Ok(replace_log(path, &repaired)?));
    if result.is_err() {
        let _ = fs::remove_file(&repaired);
    }
    Ok(LogRepair {
        report,
        backup: Some(result?),
    })
}

/// How to read a log.
#[derive(Clone, Copy)]
struct Reading {
    format: Format,
    has_damaged_start: bool,
}

/// Finds out how to read a log, and what is in it.
fn examine(
    path: &Path,
    end: LogEnd,
    unclear: UnclearStart,
    keep: impl FnMut(Intact<'_>) -> io::Result<()>,
) -> Result<(Reading, LogReport), WalError> {
    // Only a regular file: a pipe with a log's name would make this wait.
    let file = sync::open_regular(File::options().read(true), path)?;
    let len = file.metadata()?.len();
    let start = recognize(FrameReader::new(file).window()?);
    let is_unclear = matches!(start, Start::Unclear(_));
    let (salt, has_damaged_start) = match (start, unclear) {
        (Start::Newer, _) => return Err(WalError::UnsupportedRecord),
        (Start::Plain, _)
        | (Start::Unclear(_), UnclearStart::AssumeEarlierFormat)
        | (Start::Unclear(None), UnclearStart::Either) => (None, false),
        (Start::Unclear(Some(salt)), UnclearStart::Either) => {
            let salted = Reading {
                format: Format::Salted(salt),
                has_damaged_start: true,
            };
            if scan(path, end, salted, |_| Ok(()))?.writes > 0 {
                (Some(salt), true)
            } else {
                (None, false)
            }
        }
        (Start::Salted(salt), _) => (Some(salt), false),
        (Start::Damaged(Some(salt)), _)
        | (Start::Unclear(Some(salt)), UnclearStart::AssumeCurrentFormat) => (Some(salt), true),
        // Any salt will do if nothing follows.
        (Start::Damaged(None), _) | (Start::Unclear(None), UnclearStart::AssumeCurrentFormat)
            if len <= START_BYTES as u64 =>
        {
            (Some(0), true)
        }
        (Start::Damaged(None) | Start::Unclear(_), _) => {
            let is_lost = !is_unclear || unclear == UnclearStart::AssumeCurrentFormat;
            let report = LogReport {
                len,
                damage: vec![DamagedRange {
                    bytes: 0..len,
                    error: DAMAGED_START,
                }],
                start: if is_lost {
                    LogStart::Lost
                } else {
                    LogStart::Unclear
                },
                ..LogReport::default()
            };
            let reading = Reading {
                format: Format::Plain,
                has_damaged_start: true,
            };
            return Ok((reading, report));
        }
    };
    let reading = Reading {
        format: salt.map_or(Format::Plain, Format::Salted),
        has_damaged_start,
    };
    let mut report = scan(path, end, reading, keep)?;
    if is_unclear {
        report.start = LogStart::Unclear;
    }
    Ok((reading, report))
}

/// Reads a whole log, passing the intact frames but marks to `keep`.
fn scan(
    path: &Path,
    end: LogEnd,
    reading: Reading,
    mut keep: impl FnMut(Intact<'_>) -> io::Result<()>,
) -> Result<LogReport, WalError> {
    let format = reading.format;
    let mut reader = FrameReader::new(sync::open_regular(File::options().read(true), path)?);
    let mut report = LogReport {
        is_salted: matches!(format, Format::Salted(_)),
        ..LogReport::default()
    };
    if let Format::Salted(salt) = format {
        reader.skip_start(salt)?;
    }
    let mut damage = reading.has_damaged_start.then(|| DamagedRange {
        bytes: 0..reader.offset(),
        error: DAMAGED_START,
    });

    loop {
        let offset = reader.offset();
        let window = reader.window()?;
        if window.is_empty() {
            break;
        }
        let remaining = window.len();
        let (skipped, error) = match parse(format, window, offset, damage.is_some()) {
            Frame::Complete { len, records } => {
                report.damage.extend(damage.take());
                report.writes += 1;
                report.points += records.len() as u64;
                keep(Intact::Write(IntactWrite {
                    offset,
                    is_after_damage: !report.damage.is_empty(),
                    records,
                    bytes: &window[..len],
                }))?;
                (len, None)
            }
            // Inside a damaged range, stray bytes can look like the start of a frame.
            Frame::Unfinished if damage.is_none() && end == LogEnd::Open => {
                report.unfinished = Some(offset..offset + remaining as u64);
                report.len = offset + remaining as u64;
                return Ok(report);
            }
            Frame::Unfinished => {
                // Only the header of a salted log says for sure that the rest belongs to this frame.
                let skipped = match format {
                    Format::Plain => 1,
                    Format::Salted(_) => remaining,
                };
                (skipped, Some(UNFINISHED_IN_CLOSED_LOG))
            }
            // A repaired log has other positions, so its marks would be wrong there.
            Frame::Mark { len, mark } => {
                report.damage.extend(damage.take());
                report.marks.push((offset, mark));
                (len, None)
            }
            // A repaired log can lack writes, so it can't say where it is in the stream. Replicas then get a copy. The
            // effects of commands are in other files already.
            Frame::Position { len, position } => {
                report.damage.extend(damage.take());
                keep(Intact::Position(position))?;
                (len, None)
            }
            Frame::Command { len, command } => {
                report.damage.extend(damage.take());
                keep(Intact::Command { offset, command })?;
                (len, None)
            }
            Frame::Unknown { len } => {
                report.damage.extend(damage.take());
                report.unknown.push(offset..offset + len as u64);
                (len, None)
            }
            Frame::Damaged { error, .. } if !error.is_damage() => return Err(error),
            Frame::Damaged { len, error } => (len, Some(error)),
        };
        reader.advance(skipped);
        if let Some(error) = error {
            let damage = damage.get_or_insert(DamagedRange {
                bytes: offset..offset,
                error,
            });
            damage.bytes.end = reader.offset();
        }
    }

    report.damage.extend(damage);
    report.len = reader.offset();
    Ok(report)
}

/// Writes a salted log with the intact writes of a log of any format.
fn write_intact_writes(
    path: &Path,
    end: LogEnd,
    reading: Reading,
    repaired: &Path,
    expected: &LogReport,
) -> Result<(), WalError> {
    let salt = random_salt()?;
    let mut output = BufWriter::new(crate::sync::create_replacing(repaired)?);
    output.write_all(&encode_start(salt))?;
    // Both formats have the same fields, at other positions.
    let position = match reading.format {
        Format::Plain => 4,
        Format::Salted(_) => 0,
    };
    scan(path, end, reading, |intact| {
        let Intact::Write(write) = intact else {
            return Ok(());
        };
        let frame = write.bytes;
        let [len, checksum] = [position, position + 4].map(|position| field(frame, position));
        output.write_all(&Format::Salted(salt).header(len, checksum))?;
        output.write_all(&frame[HEADER_BYTES..])
    })?;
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
    let mut input = sync::open_regular(File::options().read(true), from)?;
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

    use super::{
        RepairOptions, UnclearStart, copy_new, examine, inspect, repair as repair_with,
        write_intact_writes,
    };
    use crate::{LogEnd, Wal, WalError, WalFrame, WalRecord, repair::LogRepair};

    fn repair(path: &Path, end: LogEnd) -> Result<LogRepair, WalError> {
        repair_with(path, end, RepairOptions::default())
    }

    /// A pipe with a log's name gives an error at once, when a log is checked, repaired or read for its changes.
    #[cfg(unix)]
    #[test]
    fn a_pipe_in_place_of_a_log_is_not_waited_for() {
        let directory = tempdir().unwrap();
        let pipe = directory.path().join("00000000000000000001.wal");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&pipe)
                .status()
                .unwrap()
                .success()
        );
        inspect(&pipe, LogEnd::Open, UnclearStart::Either).unwrap_err();
        repair(&pipe, LogEnd::Open).unwrap_err();
        crate::read_changes(&pipe, 0, u64::MAX, |_, _| true).unwrap_err();
        crate::read_moments(&pipe, |_, _| true).unwrap_err();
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

        let report = inspect(&path, LogEnd::Open, UnclearStart::Refuse).unwrap();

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
    /// A repair that can't finish leaves the log as it was, and nothing next to it.
    #[cfg(all(feature = "watch-sync", unix))]
    #[test]
    fn a_repair_that_fails_leaves_the_log_and_nothing_else() {
        use crate::no_space::{Fault, NoSpace};

        let mut contents = single(1).0;
        let damaged_at = contents.len() - 1;
        contents.extend(single(2).0);
        contents[damaged_at] ^= 1;
        let (directory, path) = log_file(&contents);
        let before = fs::read(&path).unwrap();
        let (no_space, _watch) = NoSpace::watch(directory.path(), Fault::From(0));

        let error = repair(&path, LogEnd::Open).unwrap_err();
        assert!(matches!(error, WalError::Io(_)), "{error}");
        assert!(no_space.count() >= 1);
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);

        no_space.make_room();
        repair(&path, LogEnd::Open).unwrap();
        assert_eq!(timestamps(&path), [2]);
    }

    /// The rewritten log is read again before it replaces the original, and must have as many points as were found.
    #[test]
    fn a_rewritten_log_that_lacks_points_is_not_used() {
        let mut contents = single(1).0;
        contents.extend(single(2).0);
        let (directory, path) = log_file(&contents);
        let (reading, mut report) =
            examine(&path, LogEnd::Open, UnclearStart::Refuse, |_| Ok(())).unwrap();
        assert_eq!(report.points, 2);
        let repaired = directory.path().join("repaired");
        write_intact_writes(&path, LogEnd::Open, reading, &repaired, &report).unwrap();
        assert_eq!(timestamps(&repaired), [1, 2]);

        report.points += 1;
        let error =
            write_intact_writes(&path, LogEnd::Open, reading, &repaired, &report).unwrap_err();
        assert!(matches!(error, WalError::Corrupt(_)), "{error}");
    }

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
    fn values_that_look_like_frames_do_not_prevent_a_repair() {
        let intact = single(7).0;
        for payload in [*b"\xFD\xFF", *b"\xFC\xFF", *b"\x00\xFF"] {
            let (batch, _) = batch_with_frame_inside(payload);
            let (_directory, path) = log_file(&[&intact[..], &batch, &intact].concat());
            assert_eq!(timestamps(&path).len(), 4, "nothing is damaged yet");

            let mut log = [&intact[..], &batch, &intact].concat();
            log[intact.len() + batch.len() - 1] ^= 1;
            fs::write(&path, &log).unwrap();
            assert!(Wal::replay(&path).unwrap_err().is_damage());
            repair(&path, LogEnd::Open).unwrap();
            assert_eq!(timestamps(&path), [7, 7]);
        }
    }

    #[test]
    fn an_unfinished_write_is_removed_even_if_a_value_looks_like_the_marker() {
        let (batch, marker) = batch_with_frame_inside(*b"\xFD\xFF");
        let intact = single(7).0;
        for before in [&b""[..], &intact] {
            let log = [before, &batch[..batch.len() - 5]].concat();
            let (_directory, path) = log_file(&log);
            assert!(
                inspect(&path, LogEnd::Open, UnclearStart::Refuse)
                    .unwrap()
                    .unfinished
                    .is_some()
            );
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
        assert_eq!(timestamps(&path), [1]);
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
