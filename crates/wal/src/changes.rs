//! Reading the changes of a log for replication (RFC 0021): its position, and the payload of each write in order.

use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

use crate::{
    HEADER_BYTES, LogPosition, WalError,
    format::{Format, START_BYTES},
    frames::{Frame, FrameReader, parse},
    payload,
};

/// One thing that a log holds for replication.
#[derive(Debug, Eq, PartialEq)]
pub enum Change<'a> {
    /// Where the log begins in the stream. Only its first frame can be this.
    Position(LogPosition),
    /// The payload of a write, which counts as one change.
    Write(&'a [u8]),
}

impl<'a> Change<'a> {
    /// Returns what a command holds, or `None` if it is something else, or one that this version can't read.
    #[must_use]
    pub fn command(&self) -> Option<&'a [u8]> {
        let Self::Write(payload) = *self else {
            return None;
        };
        payload::is_command(payload)
            .then(|| payload::decode_command(payload).ok())
            .flatten()
    }
}

/// Passes what a salted log holds between the offsets `from` and `until` to `each`, in order, with the offset after it.
/// Marks are left out, because each server writes its own. `each` returns `false` to stop early.
///
/// `from` is where a frame begins, or 0 for the beginning. `until` is how much of the log is durable: a frame that goes
/// past it is left for later, as one that is still being written.
///
/// Returns the offset after the last frame that was passed, or `from`.
///
/// # Errors
///
/// Returns an error if the log can't be read, is a plain one, or has a damaged frame or one of a newer version.
pub fn read_changes(
    path: impl AsRef<Path>,
    from: u64,
    until: u64,
    mut each: impl FnMut(u64, Change<'_>) -> bool,
) -> Result<u64, WalError> {
    let mut file = crate::sync::open_regular(File::options().read(true), path)?;
    let format = FrameReader::new(&file).begin()?;
    if format == Format::Plain {
        return Err(WalError::Corrupt("a plain log has no positions"));
    }
    let from = from.max(START_BYTES as u64);
    if until <= from {
        return Ok(from);
    }
    file.seek(SeekFrom::Start(from))?;
    let mut reader = FrameReader::resume(file.take(until - from), format, from);
    loop {
        let offset = reader.offset();
        let window = reader.window()?;
        if window.is_empty() {
            return Ok(offset);
        }
        let (len, change) = match parse(format, window, offset, false) {
            Frame::Complete { len, .. } | Frame::Command { len, .. } => {
                (len, Some(Change::Write(&window[HEADER_BYTES..len])))
            }
            Frame::Position { len, position } => (len, Some(Change::Position(position))),
            Frame::Mark { len, .. } => (len, None),
            Frame::Unfinished => return Ok(offset),
            Frame::Unknown { .. } => return Err(WalError::UnsupportedRecord),
            Frame::Damaged { error, .. } => return Err(error),
        };
        let after = offset + len as u64;
        if let Some(change) = change
            && !each(after, change)
        {
            return Ok(after);
        }
        reader.advance(len);
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use nova_types::{Point, SeriesKey};

    use super::{Change, read_changes};
    use crate::{
        Intact, LogEnd, LogPosition, UnclearStart, Wal, WalFrame, WalRecord, read_for_start,
    };

    fn position() -> LogPosition {
        LogPosition {
            stream: [7; 16],
            term_number: 3,
            term_id: [9; 16],
            position: 41,
        }
    }

    fn write(timestamp: i64) -> WalFrame {
        WalFrame::record(
            &"cpu".parse::<SeriesKey>().unwrap(),
            &Point::new(timestamp, 1.0),
        )
        .unwrap()
    }

    #[test]
    fn a_log_gives_its_position_and_each_write_in_order_without_marks() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("log.wal");
        let mut wal = Wal::create_at(&path, Some(&position()), None).unwrap();
        assert_eq!(Wal::read_position(&path).unwrap(), Some(position()));
        let frames = [write(1), write(2), write(3)];
        wal.append_frames(&frames[..2]).unwrap();
        // The next append begins with a mark.
        wal.write_frames(&frames[2..]).unwrap();
        wal.flush().unwrap();
        wal.mark().unwrap();

        let mut seen = Vec::new();
        let end = read_changes(&path, 0, wal.bytes(), |after, change| {
            seen.push((after, format!("{change:?}")));
            true
        })
        .unwrap();
        assert_eq!(end, wal.bytes());
        assert_eq!(seen.len(), 4);
        assert_eq!(seen[0].1, format!("{:?}", Change::Position(position())));
        for (frame, (_, change)) in frames.iter().zip(&seen[1..]) {
            assert_eq!(*change, format!("{:?}", Change::Write(frame.payload())));
        }

        // Reading on from any of them gives the rest, and a frame that isn't durable yet waits.
        let (after_first, _) = seen[1];
        let mut rest = 0;
        let until = seen[2].0 + 5;
        let end = read_changes(&path, after_first, until, |_, _| {
            rest += 1;
            true
        })
        .unwrap();
        assert_eq!((rest, end), (1, seen[2].0));

        // Nothing durable after `from` gives nothing, and `each` can stop early.
        let nothing = read_changes(&path, after_first, after_first, |_, _| unreachable!());
        assert_eq!(nothing.unwrap(), after_first);
        let mut taken = 0;
        let end = read_changes(&path, 0, wal.bytes(), |_, _| {
            taken += 1;
            taken < 2
        })
        .unwrap();
        assert_eq!((taken, end), (2, seen[1].0));
    }

    #[test]
    fn payloads_make_the_same_frames_again() {
        let frame = WalFrame::batch(&[
            WalRecord {
                series: "cpu{host=\"a\"}".parse::<SeriesKey>().unwrap(),
                point: Point::new(1, 2.0),
            },
            WalRecord {
                series: "mem".parse::<SeriesKey>().unwrap(),
                point: Point::new(3, 4.0),
            },
        ])
        .unwrap();
        assert_eq!(WalFrame::from_payload(frame.payload()).unwrap(), frame);
        assert!(WalFrame::from_payload(&[0xFA, 0xFF, 1]).is_err());
        assert!(WalFrame::from_payload(&[]).is_err());
    }

    #[test]
    fn a_log_without_a_position_says_so() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("log.wal");
        let mut wal = Wal::create(&path).unwrap();
        assert_eq!(Wal::read_position(&path).unwrap(), None);
        wal.append_frames([&write(1)]).unwrap();
        assert_eq!(Wal::read_position(&path).unwrap(), None);
    }

    #[test]
    fn a_log_with_a_position_replays_and_repairs_as_before() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("log.wal");
        let mut wal = Wal::create_at(&path, Some(&position()), None).unwrap();
        wal.append_frames(&[write(1), write(2)]).unwrap();
        drop(wal);
        let timestamps = |path| -> Vec<i64> {
            Wal::replay(path)
                .unwrap()
                .iter()
                .map(|record| record.point.timestamp)
                .collect()
        };
        assert_eq!(timestamps(&path), [1, 2]);

        // A damaged position is damage like any other, and repair keeps the writes after it.
        let mut bytes = std::fs::read(&path).unwrap();
        let start = crate::format::START_BYTES + crate::HEADER_BYTES;
        bytes[start + 10] ^= 1;
        std::fs::write(&path, &bytes).unwrap();
        assert!(Wal::read_position(&path).unwrap_err().is_damage());
        assert!(read_changes(&path, 0, bytes.len() as u64, |_, _| true).is_err());
        assert!(Wal::replay(&path).unwrap_err().is_damage());
        let repaired =
            crate::repair(&path, crate::LogEnd::Open, crate::RepairOptions::default()).unwrap();
        assert_eq!(repaired.report.writes, 2);
        assert_eq!(timestamps(&path), [1, 2]);
    }

    #[test]
    fn commands_are_changes_that_replay_skips_and_the_last_one_is_found() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("log.wal");
        let mut wal = Wal::create_at(&path, Some(&position()), None).unwrap();
        assert_eq!(Wal::last_command(&path).unwrap(), None);
        let command = WalFrame::with_command(b"delete cpu").unwrap();
        assert_eq!(command.command(), Some(&b"delete cpu"[..]));
        assert_eq!(write(1).command(), None);
        assert_eq!(WalFrame::from_payload(command.payload()).unwrap(), command);
        wal.append_frames(&[write(1), command.clone()]).unwrap();
        wal.flush().unwrap();
        // A mark after it doesn't count, and neither does an unfinished frame.
        wal.mark().unwrap();
        assert_eq!(
            Wal::last_command(&path).unwrap(),
            Some(b"delete cpu".to_vec())
        );
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend_from_slice(&write(9).0[..10]);
        let unfinished = directory.path().join("unfinished.wal");
        std::fs::write(&unfinished, &bytes).unwrap();
        assert_eq!(
            Wal::last_command(&unfinished).unwrap(),
            Some(b"delete cpu".to_vec())
        );

        let mut changes = Vec::new();
        read_changes(&path, 0, wal.bytes(), |_, change| {
            changes.push(format!("{change:?}"));
            true
        })
        .unwrap();
        assert_eq!(changes.len(), 3);
        assert_eq!(
            changes[2],
            format!("{:?}", Change::Write(command.payload()))
        );
        // Only the points come back at a start: the engine carried the command out already.
        let replayed = Wal::replay(&path).unwrap();
        assert_eq!(replayed.len(), 1);
        // But reading the log for a start says what else is in it, in the same order, and where each frame begins.
        let mut found = Vec::new();
        read_for_start(&path, LogEnd::Open, UnclearStart::Refuse, |intact| {
            found.push(match intact {
                Intact::Position(at) => format!("{:?}", Change::Position(at)),
                Intact::Write(write) => format!("{} points", write.records.len()),
                Intact::Command { offset, command } => {
                    let frame = WalFrame::with_command(&command).unwrap();
                    let mut there = Vec::new();
                    read_changes(&path, offset, u64::MAX, |_, change| {
                        there.push(format!("{change:?}"));
                        true
                    })
                    .unwrap();
                    assert_eq!(there, [format!("{:?}", Change::Write(frame.payload()))]);
                    there.remove(0)
                }
            });
        })
        .unwrap();
        assert_eq!(found, [&changes[0], "1 points", &changes[2]]);

        // Those that belong together are found together.
        let more = [
            "delete mem",
            "delete disk",
            "keep cpu",
            "delete a",
            "delete b",
        ];
        let with_more = directory.path().join("more.wal");
        std::fs::copy(&path, &with_more).unwrap();
        let mut other = Wal::open(&with_more).unwrap();
        for (index, command) in more.into_iter().enumerate() {
            let frame = WalFrame::with_command(command.as_bytes()).unwrap();
            other.append_frames([&frame]).unwrap();
            let is_deletion = |command: &[u8]| command.starts_with(b"delete");
            let last = Wal::last_commands(&with_more, |before, after| {
                is_deletion(before) && is_deletion(after)
            });
            let expected: &[&str] = match index {
                0 => &["delete cpu", "delete mem"],
                1 => &["delete cpu", "delete mem", "delete disk"],
                2 => &["keep cpu"],
                3 => &["delete a"],
                _ => &["delete a", "delete b"],
            };
            let expected: Vec<_> = expected.iter().map(|text| text.as_bytes()).collect();
            assert_eq!(last.unwrap(), expected);
            let last = Wal::last_command(&with_more).unwrap();
            assert_eq!(last.as_deref(), Some(command.as_bytes()));
        }

        // A write after it means that the command is not the last change.
        wal.append_frames([&write(2)]).unwrap();
        assert_eq!(Wal::last_command(&path).unwrap(), None);
        drop(wal);
        // A repaired log has no commands: their effects are elsewhere.
        let repaired =
            crate::repair(&path, crate::LogEnd::Open, crate::RepairOptions::default()).unwrap();
        assert_eq!(repaired.report.writes, 2);
        // A plain log has none.
        let plain = directory.path().join("plain.wal");
        std::fs::write(&plain, write(1).0).unwrap();
        assert_eq!(Wal::last_command(&plain).unwrap(), None);
    }

    #[test]
    fn a_command_has_to_be_valid() {
        assert!(WalFrame::with_command(&[]).is_err());
        assert!(WalFrame::with_command(&vec![1; crate::MAX_PAYLOAD_BYTES as usize]).is_err());
        let payload = crate::payload::encode_command(b"x");
        // Only a newer version knows another one, and 0 is never written.
        for (version, is_newer) in [(2, true), (0, false)] {
            let mut changed = payload.clone();
            changed[2] = version;
            let error = WalFrame::from_payload(&changed).unwrap_err();
            assert_eq!(
                matches!(error, crate::WalError::UnsupportedRecord),
                is_newer
            );
        }
        assert!(WalFrame::from_payload(&payload[..3]).is_err());
        assert!(WalFrame::from_payload(&payload[..2]).is_err());
        // It isn't a batch of points, and a plain log never has it.
        assert!(crate::payload::decode(&payload).is_err());
        assert!(crate::payload::decode_plain(&payload, false).is_err());
        assert!(!crate::payload::is_newer(&payload));

        // In a log, an unknown version stops readers without damage, and version 0 is damage.
        let directory = tempdir().unwrap();
        for (version, is_newer) in [(2, true), (0, false)] {
            let path = directory.path().join(format!("{version}.wal"));
            let salt = 0x1234_5678;
            let mut changed = payload.clone();
            changed[2] = version;
            let mut bytes = crate::format::encode_start(salt);
            let len = u32::try_from(changed.len()).unwrap();
            bytes.extend_from_slice(
                &crate::format::Format::Salted(salt).header(len, crc32fast::hash(&changed)),
            );
            bytes.extend_from_slice(&changed);
            std::fs::write(&path, bytes).unwrap();
            let error = Wal::last_command(&path).unwrap_err();
            assert_eq!(
                matches!(error, crate::WalError::UnsupportedRecord),
                is_newer
            );
            assert_eq!(error.is_damage(), !is_newer);
        }
    }

    #[test]
    fn a_log_that_holds_only_its_position_is_created_again() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("log.wal");
        drop(Wal::create_at(&path, Some(&position()), None).unwrap());
        let next = LogPosition {
            position: 42,
            ..position()
        };
        let mut wal = Wal::create_at(&path, Some(&next), None).unwrap();
        assert_eq!(Wal::read_position(&path).unwrap(), Some(next));
        let only_position = std::fs::read(&path).unwrap();
        wal.append_frames(&[write(1)]).unwrap();
        wal.flush().unwrap();
        drop(wal);

        // A write after the position, or a position that is cut off or damaged, is kept.
        let written = std::fs::read(&path).unwrap();
        let mut damaged = only_position.clone();
        *damaged.last_mut().unwrap() ^= 1;
        for log in [
            &written[..],
            &only_position[..only_position.len() - 1],
            &damaged,
        ] {
            std::fs::write(&path, log).unwrap();
            let Err(crate::WalError::Io(error)) = Wal::create_at(&path, Some(&position()), None)
            else {
                panic!("a log with {} bytes was replaced", log.len());
            };
            assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
            assert_eq!(std::fs::read(&path).unwrap(), log);
        }
    }

    /// A salted log whose first frame is a position with another version byte, and `extra` bytes after it.
    fn log_with_position_version(path: &std::path::Path, version: u8, extra: usize) {
        let salt = 0x1234_5678;
        let mut payload = crate::payload::encode_position(&position());
        payload[2] = version;
        payload.resize(payload.len() + extra, 0);
        let mut bytes = crate::format::encode_start(salt);
        let len = u32::try_from(payload.len()).unwrap();
        bytes.extend_from_slice(
            &crate::format::Format::Salted(salt).header(len, crc32fast::hash(&payload)),
        );
        bytes.extend_from_slice(&payload);
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn a_plain_log_has_no_position_and_no_changes() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("log.wal");
        std::fs::write(&path, write(1).0).unwrap();
        assert_eq!(Wal::read_position(&path).unwrap(), None);
        assert!(matches!(
            read_changes(&path, 0, 1 << 20, |_, _| true),
            Err(crate::WalError::Corrupt(_))
        ));
    }

    #[test]
    fn a_position_of_a_newer_version_stops_the_changes_without_damage() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("log.wal");
        log_with_position_version(&path, 2, 0);
        assert_eq!(Wal::read_position(&path).unwrap(), None);
        assert!(matches!(
            read_changes(&path, 0, 1 << 20, |_, _| true),
            Err(crate::WalError::UnsupportedRecord)
        ));
    }

    #[test]
    fn a_position_with_version_zero_or_a_wrong_length_is_damage() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("log.wal");
        for (version, extra) in [(0, 0), (1, 3)] {
            log_with_position_version(&path, version, extra);
            assert!(Wal::read_position(&path).unwrap_err().is_damage());
            assert!(
                read_changes(&path, 0, 1 << 20, |_, _| true)
                    .unwrap_err()
                    .is_damage()
            );
        }
    }

    #[test]
    fn a_payload_that_is_too_large_is_refused() {
        let payload = vec![0; crate::MAX_PAYLOAD_BYTES as usize + 1];
        assert!(matches!(
            WalFrame::from_payload(&payload),
            Err(crate::WalError::Corrupt(_))
        ));
    }

    #[test]
    fn a_newer_kind_of_position_is_not_damage() {
        let mut payload = crate::payload::encode_position(&position());
        payload[2] = 2;
        assert!(matches!(
            crate::payload::decode_position(&payload),
            Err(crate::WalError::UnsupportedRecord)
        ));
        assert!(crate::payload::decode(&payload).is_err());
    }
}
