//! Reading a log for a restore to a chosen moment (RFC 0020, part 3): where it begins, its writes, and its marks with
//! their times, each with the offset where it begins.

use std::{
    fs::File,
    io::{Seek, SeekFrom},
    path::Path,
};

use crate::{
    LogPosition, Mark, WalError,
    format::{Format, START_BYTES},
    frames::{Frame, FrameReader, parse},
};

/// One thing that a salted log holds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Moment {
    /// Where the log begins in the stream. Only its first frame can be this.
    Position(LogPosition),
    /// A write or a command, which counts as one change.
    Write,
    /// How far the log was synchronized, and when.
    Mark(Mark),
}

/// Where a log ends.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MomentsEnd {
    /// After its last complete frame, also if one was being written when the process ended, as a start finds it.
    Intact(u64),
    /// At damage: what follows can't be read.
    Damaged(u64),
}

/// Passes what a salted log holds to `each`, in order, with the offset where it begins. `each` returns `false` to stop
/// early, which ends it there as [`MomentsEnd::Intact`].
///
/// # Errors
///
/// Returns an error if the log can't be read, is a plain one, or has a frame of a newer version.
pub fn read_moments(
    path: impl AsRef<Path>,
    mut each: impl FnMut(u64, Moment) -> bool,
) -> Result<MomentsEnd, WalError> {
    let mut file = crate::sync::open_regular(File::options().read(true), path)?;
    let format = FrameReader::new(&file).begin()?;
    if format == Format::Plain {
        return Err(WalError::Corrupt("a plain log has no positions"));
    }
    let start = START_BYTES as u64;
    file.seek(SeekFrom::Start(start))?;
    let mut reader = FrameReader::resume(file, format, start);
    loop {
        let offset = reader.offset();
        let window = reader.window()?;
        if window.is_empty() {
            return Ok(MomentsEnd::Intact(offset));
        }
        let (len, moment) = match parse(format, window, offset, false) {
            Frame::Complete { len, .. } | Frame::Command { len, .. } => (len, Moment::Write),
            Frame::Position { len, position } => (len, Moment::Position(position)),
            Frame::Mark { len, mark } => (len, Moment::Mark(mark)),
            Frame::Unfinished => return Ok(MomentsEnd::Intact(offset)),
            Frame::Unknown { .. } => return Err(WalError::UnsupportedRecord),
            Frame::Damaged { .. } => return Ok(MomentsEnd::Damaged(offset)),
        };
        if !each(offset, moment) {
            return Ok(MomentsEnd::Intact(offset));
        }
        reader.advance(len);
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use nova_types::{Point, SeriesKey};
    use tempfile::tempdir;

    use super::{Moment, MomentsEnd, read_moments};
    use crate::{LogPosition, Wal, WalError, WalFrame, format::Format};

    const POSITION: LogPosition = LogPosition {
        stream: [7; 16],
        term_number: 3,
        term_id: [9; 16],
        position: 41,
    };

    fn write(timestamp: i64) -> WalFrame {
        WalFrame::record(
            &"cpu".parse::<SeriesKey>().unwrap(),
            &Point::new(timestamp, 1.0),
        )
        .unwrap()
    }

    fn moments(path: &Path) -> (Vec<(u64, Moment)>, MomentsEnd) {
        let mut seen = Vec::new();
        let end = read_moments(path, |offset, moment| {
            seen.push((offset, moment));
            true
        })
        .unwrap();
        (seen, end)
    }

    #[test]
    fn a_log_gives_its_position_writes_and_marks_in_order() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("log.wal");
        let mut wal = Wal::create_at(&path, Some(&POSITION), None).unwrap();
        wal.append_frames(&[write(1), write(2)]).unwrap();
        // The next append begins with a mark.
        wal.append_frames(&[write(3)]).unwrap();
        let length = wal.bytes();
        drop(wal);
        let (seen, end) = moments(&path);
        assert_eq!(end, MomentsEnd::Intact(length));
        assert_eq!(seen[0].1, Moment::Position(POSITION));
        let writes = seen.iter().filter(|(_, moment)| *moment == Moment::Write);
        assert_eq!(writes.count(), 3);
        let marks: Vec<_> = seen
            .iter()
            .filter_map(|(_, moment)| match moment {
                Moment::Mark(mark) => Some(mark.time_ms),
                _ => None,
            })
            .collect();
        assert!(
            !marks.is_empty() && marks.iter().all(|time| *time > 0),
            "{seen:?}"
        );
        assert!(seen.windows(2).all(|pair| pair[0].0 < pair[1].0));

        // It stops early where `each` says, in front of that frame.
        let mut taken = 0;
        let end = read_moments(&path, |_, _| {
            taken += 1;
            taken < 2
        })
        .unwrap();
        assert_eq!(end, MomentsEnd::Intact(seen[1].0));

        // A frame cut short is the end, as at a start, and damage is told apart.
        let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(length - 3).unwrap();
        drop(file);
        let last = seen.last().unwrap().0;
        assert_eq!(
            moments(&path),
            (seen[..seen.len() - 1].to_vec(), MomentsEnd::Intact(last))
        );
        let mut bytes = fs::read(&path).unwrap();
        bytes[usize::try_from(seen[1].0).unwrap() + 9] ^= 1;
        fs::write(&path, bytes).unwrap();
        assert_eq!(
            moments(&path),
            (seen[..1].to_vec(), MomentsEnd::Damaged(seen[1].0))
        );
    }

    #[test]
    fn a_log_without_a_position_has_only_writes_and_marks() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("log.wal");
        let mut wal = Wal::create(&path).unwrap();
        wal.append_frames([&write(1)]).unwrap();
        drop(wal);
        let (seen, _) = moments(&path);
        assert!(
            seen.iter()
                .all(|(_, moment)| !matches!(moment, Moment::Position(_)))
        );
        assert!(read_moments(directory.path().join("none"), |_, _| true).is_err());

        // A plain log has no positions, and a frame of a newer version stops it without damage.
        let plain = directory.path().join("plain.wal");
        fs::write(&plain, write(1).0).unwrap();
        let error = read_moments(&plain, |_, _| true).unwrap_err();
        assert!(matches!(error, WalError::Corrupt(_)), "{error}");
        let mut payload = crate::payload::encode_command(b"x");
        payload[2] = 2;
        let salt = 0x1234_5678;
        let mut bytes = crate::format::encode_start(salt);
        let len = u32::try_from(payload.len()).unwrap();
        bytes.extend_from_slice(&Format::Salted(salt).header(len, crc32fast::hash(&payload)));
        bytes.extend_from_slice(&payload);
        let newer = directory.path().join("newer.wal");
        fs::write(&newer, bytes).unwrap();
        let error = read_moments(&newer, |_, _| true).unwrap_err();
        assert!(matches!(error, WalError::UnsupportedRecord), "{error}");
    }
}
