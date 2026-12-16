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
};

/// One thing that a log holds for replication.
#[derive(Debug, Eq, PartialEq)]
pub enum Change<'a> {
    /// Where the log begins in the stream. Only its first frame can be this.
    Position(LogPosition),
    /// The payload of a write, which counts as one change.
    Write(&'a [u8]),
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
    let mut file = File::open(path)?;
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
            Frame::Complete { len, .. } => (len, Some(Change::Write(&window[HEADER_BYTES..len]))),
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
    use crate::{LogPosition, Wal, WalFrame, WalRecord};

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
        let mut wal = Wal::create_at(&path, Some(&position())).unwrap();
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
        let mut wal = Wal::create_at(&path, Some(&position())).unwrap();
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
