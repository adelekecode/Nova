//! The checksum of the last change of the newest log that was deleted (RFC 0021).
//!
//! A replica that joins sends the checksum of its last change, and the primary compares it with its own. That shows two
//! servers that made different changes at the same position, which nothing else tells. The logs have it, except for the
//! change right before the oldest log: a replica that has exactly that one can go on from the logs, and a quiet server
//! can have no other. So its checksum is noted in a file of its own before the log goes.

use std::{
    collections::HashMap,
    fs,
    io::{self, Write as _},
    path::Path,
    sync::{Mutex, MutexGuard, PoisonError},
};

use nova_storage::{Change, Wal, WalError, on_disk, read_changes, read_whole, sync};

pub const FILE_NAME: &str = "LAST_CHANGE";
const MAGIC: &[u8; 8] = b"NOVALAST";
/// The magic bytes, the stream, the position, the checksum of the change, and that of everything before it.
const FILE_BYTES: usize = 8 + 16 + 8 + 4 + 4;

/// The last change of the newest log that was deleted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LastChange {
    /// The stream that the position belongs to.
    pub stream: [u8; 16],
    /// How many changes the stream has up to this one.
    pub position: u64,
    /// The CRC-32 of its payload.
    pub checksum: u32,
}

impl LastChange {
    /// Returns what was noted. A note that is missing, damaged or can't be read says nothing.
    pub fn read(directory: &Path) -> Option<Self> {
        Self::decode(&read_whole(&directory.join(FILE_NAME), FILE_BYTES as u64).ok()?)
    }

    /// Replaces the note, which is durable afterwards. A crash leaves the old one or the new one.
    pub fn write(&self, directory: &Path) -> io::Result<()> {
        let new = directory.join(format!("{FILE_NAME}.new"));
        let mut file = sync::create_replacing(&new)?;
        file.write_all(&self.encode())?;
        sync::file(&file)?;
        drop(file);
        fs::rename(&new, directory.join(FILE_NAME))?;
        sync::directory(directory)
    }

    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(FILE_BYTES);
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&self.stream);
        bytes.extend_from_slice(&self.position.to_le_bytes());
        bytes.extend_from_slice(&self.checksum.to_le_bytes());
        bytes.extend_from_slice(&crc32fast::hash(&bytes).to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let bytes: &[u8; FILE_BYTES] = bytes.try_into().ok()?;
        let (contents, checksum) = bytes.split_last_chunk()?;
        let rest = contents.strip_prefix(MAGIC)?;
        let (stream, rest) = rest.split_first_chunk()?;
        let (position, rest) = rest.split_first_chunk()?;
        let found = Self {
            stream: *stream,
            position: u64::from_le_bytes(*position),
            checksum: u32::from_le_bytes(rest.try_into().ok()?),
        };
        (crc32fast::hash(contents) == u32::from_le_bytes(*checksum)).then_some(found)
    }
}

/// Where the last change of a log is, so that nobody has to read the whole log for it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Place {
    /// Where the last frames begin that were added together.
    pub offset: u64,
    /// How many changes they are.
    pub changes: u64,
}

/// Where the last changes of the logs are that this engine closed.
#[derive(Debug, Default)]
pub struct ClosedLogs {
    /// By the numbers of the logs. Writes wait for it, so nothing uses the disk while it is locked.
    places: Mutex<HashMap<u64, (Place, u64)>>,
    /// Held by whoever deletes logs.
    turn: Mutex<()>,
}

impl ClosedLogs {
    /// Notes a log that gets no more changes, and the position after its last one.
    pub fn add(&self, number: u64, place: Place, position: u64) {
        self.lock().insert(number, (place, position));
    }

    fn get(&self, number: u64) -> Option<(Place, u64)> {
        self.lock().get(&number).copied()
    }

    /// Forgets the logs up to `number`, which are gone.
    pub fn forget(&self, number: u64) {
        self.lock().retain(|&log, _| log > number);
    }

    /// Waits until nobody else deletes logs, and keeps others from it until the guard goes.
    pub fn wait_for_turn(&self) -> MutexGuard<'_, ()> {
        self.turn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<u64, (Place, u64)>> {
        self.places.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Returns the last change of the log `number` at `path`, or `None` if it has none, or isn't one of a stream.
///
/// Reads only the end of a log that this engine closed, since logs can go when the disk is busy or short of space. One
/// from before the last start is read as a whole.
pub fn find(path: &Path, number: u64, closed: &ClosedLogs) -> Result<Option<LastChange>, WalError> {
    let Some(start) = on_disk(|| Wal::read_position(path))? else {
        return Ok(None);
    };
    let known = closed.get(number);
    let (mut changes, mut checksum) = (0, 0);
    let from = known.map_or(0, |(place, _)| place.offset);
    read_changes(path, from, u64::MAX, |_, change| {
        if let Change::Write(payload) = change {
            changes += 1;
            checksum = crc32fast::hash(payload);
        }
        true
    })?;
    let position = match known {
        Some((place, position)) if place.changes == changes => position,
        Some(_) => return Err(WalError::Corrupt("the last changes of a log are missing")),
        None if changes == 0 => return Ok(None),
        None => start.position + changes,
    };
    Ok(Some(LastChange {
        stream: start.stream,
        position,
        checksum,
    }))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::{FILE_BYTES, FILE_NAME, LastChange};

    #[test]
    fn a_note_is_read_as_it_was_written_and_a_damaged_one_says_nothing() {
        let directory = tempdir().unwrap();
        assert_eq!(LastChange::read(directory.path()), None);
        let mut last = LastChange {
            stream: *b"0123456789abcdef",
            position: 0x0102_0304_0506_0708,
            checksum: 0x0a0b_0c0d,
        };
        last.write(directory.path()).unwrap();
        assert_eq!(LastChange::read(directory.path()), Some(last));
        last.position += 1;
        last.write(directory.path()).unwrap();
        assert_eq!(LastChange::read(directory.path()), Some(last));

        let path = directory.path().join(FILE_NAME);
        let bytes = fs::read(&path).unwrap();
        assert_eq!(bytes.len(), FILE_BYTES);
        for index in 0..bytes.len() {
            let mut damaged = bytes.clone();
            damaged[index] ^= 1;
            fs::write(&path, &damaged).unwrap();
            assert_eq!(LastChange::read(directory.path()), None, "byte {index}");
            fs::write(&path, &bytes[..index]).unwrap();
            assert_eq!(LastChange::read(directory.path()), None, "{index} bytes");
        }
        fs::write(&path, [&bytes[..], b"0"].concat()).unwrap();
        assert_eq!(LastChange::read(directory.path()), None);
    }

    /// Neither a crash nor anything else that left something under the name of the new note keeps it from being written,
    /// and what a link of that name leads to stays as it is.
    #[cfg(unix)]
    #[test]
    fn a_note_replaces_what_was_left_under_its_name() {
        let directory = tempdir().unwrap();
        let other = directory.path().join("other");
        fs::write(&other, "kept").unwrap();
        let new = directory.path().join(format!("{FILE_NAME}.new"));
        std::os::unix::fs::symlink(&other, &new).unwrap();
        let last = LastChange {
            stream: [7; 16],
            position: 9,
            checksum: 11,
        };
        last.write(directory.path()).unwrap();
        assert_eq!(LastChange::read(directory.path()), Some(last));
        assert_eq!(fs::read(&other).unwrap(), b"kept");

        // Something that isn't a regular file says nothing.
        fs::remove_file(directory.path().join(FILE_NAME)).unwrap();
        fs::create_dir(directory.path().join(FILE_NAME)).unwrap();
        assert_eq!(LastChange::read(directory.path()), None);
    }
}
