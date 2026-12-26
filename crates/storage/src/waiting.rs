//! The file `WAITING`: how long a running server has tried in vain to read each live segment that it can't read.
//!
//! A server gives up such a segment once it has tried for long enough, if its setting says so. Only the hours count in
//! which it ran and tried, so that a server that was off, or a clock that jumps, never makes it give up sooner. The file
//! keeps the count across restarts. If it is missing or damaged, counting begins again, which only makes it give up
//! later. Earlier builds don't know the file and leave it alone.

use std::{collections::BTreeMap, fs::File, io::Read, path::Path};

use crate::{
    StorageError,
    files::UnpublishedFile,
    format::{self, ByteReader, HEADER_BYTES},
};

/// The name of the file, next to the segments.
pub const FILE_NAME: &str = "WAITING";
const MAGIC: [u8; 4] = *b"NVWT";
/// The newest version that this build writes. See [`crate::WRITTEN_FORMATS`].
pub(crate) const VERSION: u32 = 1;
const ENTRY_BYTES: usize = 8 + 4 + 8;
const CHECKSUM_BYTES: usize = 4;
/// Length of the longest file, which bounds how much memory reading it can use. It has room for as many segments as a
/// manifest.
const MAX_BYTES: usize = HEADER_BYTES + (1 << 20) * ENTRY_BYTES + CHECKSUM_BYTES;

/// How long a server has tried to read a segment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Tried {
    /// The hours in which it tried in vain, and which counted.
    pub hours: u32,
    /// When the first of them was, in Unix milliseconds by the system's clock. Only to say since when.
    pub since_ms: i64,
}

/// What the file says: the segments by their numbers.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Waiting {
    pub segments: BTreeMap<u64, Tried>,
}

impl Waiting {
    /// Reads the file in a directory of segments. Returns nothing if there is none, or this build can't make sense of
    /// it, since then the count only begins again.
    #[must_use]
    pub fn read(directory: &Path) -> Self {
        let mut bytes = Vec::new();
        let read = File::open(directory.join(FILE_NAME))
            .and_then(|file| file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes));
        if read.is_err() || bytes.len() > MAX_BYTES {
            return Self::default();
        }
        Self::decode(&bytes).unwrap_or_default()
    }

    /// Replaces the file durably, or removes it if no segment is waited for.
    ///
    /// # Errors
    ///
    /// Returns an error if the file can't be written or removed.
    pub fn store(&self, directory: &Path) -> Result<(), StorageError> {
        let path = directory.join(FILE_NAME);
        if self.segments.is_empty() {
            return match std::fs::remove_file(&path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    Err(StorageError::io(&path, error))
                }
                _ => Ok(()),
            };
        }
        let mut file = UnpublishedFile::create(path)?;
        file.write(&self.encode())?;
        file.publish()
    }

    fn encode(&self) -> Vec<u8> {
        let len = HEADER_BYTES + self.segments.len() * ENTRY_BYTES + CHECKSUM_BYTES;
        let mut bytes = Vec::with_capacity(len);
        bytes.extend_from_slice(&format::header(MAGIC, VERSION));
        for (number, tried) in &self.segments {
            bytes.extend_from_slice(&number.to_le_bytes());
            bytes.extend_from_slice(&tried.hours.to_le_bytes());
            bytes.extend_from_slice(&tried.since_ms.to_le_bytes());
        }
        let checksum = crc32fast::hash(&bytes[HEADER_BYTES..]);
        bytes.extend_from_slice(&checksum.to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let (header, rest) = bytes.split_first_chunk::<HEADER_BYTES>()?;
        format::check_header(Path::new(FILE_NAME), *header, MAGIC, &[VERSION]).ok()?;
        let (body, checksum) = rest.split_last_chunk::<CHECKSUM_BYTES>()?;
        if crc32fast::hash(body) != u32::from_le_bytes(*checksum) {
            return None;
        }
        let mut reader = ByteReader::new(body);
        let mut waiting = Self::default();
        while !reader.is_empty() {
            let number = reader.u64().ok()?;
            let tried = Tried {
                hours: reader.u32().ok()?,
                since_ms: reader.i64().ok()?,
            };
            if waiting.segments.insert(number, tried).is_some() {
                return None;
            }
        }
        Some(waiting)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::{FILE_NAME, Tried, Waiting};

    #[test]
    fn the_count_survives_a_restart_and_damage_only_begins_it_again() {
        let directory = tempdir().unwrap();
        assert_eq!(Waiting::read(directory.path()), Waiting::default());
        let mut waiting = Waiting::default();
        waiting.segments.insert(
            3,
            Tried {
                hours: 17,
                since_ms: 1_700_000_000_000,
            },
        );
        waiting.segments.insert(
            9,
            Tried {
                hours: 1,
                since_ms: -5,
            },
        );
        waiting.store(directory.path()).unwrap();
        assert_eq!(Waiting::read(directory.path()), waiting);

        let path = directory.path().join(FILE_NAME);
        let mut bytes = fs::read(&path).unwrap();
        let last = bytes.len() - 6;
        bytes[last] ^= 1;
        fs::write(&path, &bytes).unwrap();
        assert_eq!(Waiting::read(directory.path()), Waiting::default());
        fs::write(&path, &bytes[..bytes.len() - 1]).unwrap();
        assert_eq!(Waiting::read(directory.path()), Waiting::default());

        Waiting::default().store(directory.path()).unwrap();
        assert!(!path.exists());
        Waiting::default().store(directory.path()).unwrap();
    }
}
