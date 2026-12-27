//! The file `TIMES`: the first and the last timestamp of each live segment, for when a segment can't be read, and the
//! copy of its index can't either.
//!
//! Nothing needs the file to read what is there. It is replaced after each change of the manifest, but not synchronized,
//! so it can be older than the manifest after a loss of power, or damaged. It is then as if it didn't exist, which is
//! also what earlier builds do with it. The segments that can be read say everything again at the next start.
//!
//! # Which segment an entry is about
//!
//! A start gives new segments numbers above those of all files. If the newest segments are gone by then, that can be a
//! number that was used before. A build that knows this file doesn't do that, since the file has the next number. An
//! earlier build does, and doesn't change the file. So the file also has the generation of the manifest that it was
//! written after, which every change increases. Unless it is the one of the manifest, no entry is trusted for a segment
//! that can't be read.
//!
//! In a backup, which never changes, the generation is that of its manifest too.

use std::{collections::BTreeMap, path::Path};

use crate::{
    Segment, StorageError,
    files::UnpublishedFile,
    format::{self, ByteReader, HEADER_BYTES},
};

/// The name of the file, next to the segments.
pub const FILE_NAME: &str = "TIMES";
const MAGIC: [u8; 4] = *b"NVTM";
/// The newest version that this build writes. See [`crate::WRITTEN_FORMATS`].
pub(crate) const VERSION: u32 = 1;
/// The numbers before the entries: the generation and the next number.
const START_BYTES: usize = 16;
const ENTRY_BYTES: usize = 32;
const CHECKSUM_BYTES: usize = 4;
/// Length of the longest file, which bounds how much memory reading it can use. It has room for as many segments as a
/// manifest.
const MAX_BYTES: usize = HEADER_BYTES + START_BYTES + (1 << 20) * ENTRY_BYTES + CHECKSUM_BYTES;

/// When the points of a segment are, and how many it has.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SegmentTimes {
    /// The first timestamp.
    pub first: i64,
    /// The last timestamp.
    pub last: i64,
    /// The number of points, of which others may replace some.
    pub points: u64,
}

impl SegmentTimes {
    /// Returns what a segment says about itself, or `None` if it has no points.
    pub(crate) fn of(segment: &Segment) -> Option<Self> {
        segment.span().map(|(first, last)| Self {
            first,
            last,
            points: segment.points(),
        })
    }
}

/// What the file says.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Times {
    /// The generation of the manifest that this belongs to.
    pub generation: u64,
    /// No segment has had this number yet, nor a higher one.
    pub next_number: u64,
    /// The live segments by their numbers.
    pub segments: BTreeMap<u64, SegmentTimes>,
}

impl Times {
    /// Reads the file in a directory of segments. Returns `None` if there is none, or this build can't make sense of it.
    pub fn read(directory: &Path) -> Option<Self> {
        let bytes = crate::files::read_whole(&directory.join(FILE_NAME), MAX_BYTES as u64).ok()?;
        Self::decode(&bytes)
    }

    /// Replaces the file, without waiting for the disk.
    pub fn store(&self, directory: &Path) -> Result<(), StorageError> {
        self.create(directory)?.publish_without_sync()
    }

    /// Replaces the file durably, for a backup.
    pub fn store_durably(&self, directory: &Path) -> Result<(), StorageError> {
        self.create(directory)?.publish()
    }

    fn create(&self, directory: &Path) -> Result<UnpublishedFile, StorageError> {
        let mut file = UnpublishedFile::create(directory.join(FILE_NAME))?;
        file.write(&self.encode())?;
        Ok(file)
    }

    fn encode(&self) -> Vec<u8> {
        let entries = self.segments.len() * ENTRY_BYTES;
        let len = HEADER_BYTES + START_BYTES + entries + CHECKSUM_BYTES;
        let mut bytes = Vec::with_capacity(len);
        bytes.extend_from_slice(&format::header(MAGIC, VERSION));
        bytes.extend_from_slice(&self.generation.to_le_bytes());
        bytes.extend_from_slice(&self.next_number.to_le_bytes());
        for (number, times) in &self.segments {
            bytes.extend_from_slice(&number.to_le_bytes());
            bytes.extend_from_slice(&times.first.to_le_bytes());
            bytes.extend_from_slice(&times.last.to_le_bytes());
            bytes.extend_from_slice(&times.points.to_le_bytes());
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
        let mut times = Self {
            generation: reader.u64().ok()?,
            next_number: reader.u64().ok()?,
            segments: BTreeMap::new(),
        };
        // A number that no store gets to is as wrong as a damaged file. It isn't used, and the file is written again.
        if times.next_number > crate::store::MAX_START_NUMBER + 1 {
            return None;
        }
        while !reader.is_empty() {
            let number = reader.u64().ok()?;
            let segment = SegmentTimes {
                first: reader.i64().ok()?,
                last: reader.i64().ok()?,
                points: reader.u64().ok()?,
            };
            let is_new = times.segments.insert(number, segment).is_none();
            if !is_new || segment.first > segment.last || number >= times.next_number {
                return None;
            }
        }
        Some(times)
    }
}

/// Returns when the points of a segment of a backup are, if the backup says so. Every backup says so that a build
/// wrote which knows the file `TIMES`, unless that is damaged.
#[must_use]
pub fn backup_times(backup: &Path, segment: u64) -> Option<SegmentTimes> {
    let times = Times::read(&backup.join(crate::backup::SEGMENTS_DIRECTORY))?;
    times.segments.get(&segment).copied()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn sample() -> Times {
        let times = |first, last, points| SegmentTimes {
            first,
            last,
            points,
        };
        Times {
            generation: 7,
            next_number: 10,
            segments: [
                (2, times(i64::MIN, i64::MAX, 3)),
                (9, times(-5, -5, u64::MAX)),
            ]
            .into(),
        }
    }

    #[test]
    fn what_was_stored_is_read_and_anything_else_counts_as_missing() {
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(Times::read(directory.path()), None);
        for times in [Times::default(), sample()] {
            times.store(directory.path()).unwrap();
            assert_eq!(Times::read(directory.path()), Some(times.clone()));
            times.store_durably(directory.path()).unwrap();
            assert_eq!(Times::read(directory.path()), Some(times));
        }
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);

        let intact = sample().encode();
        for position in 0..intact.len() {
            assert_eq!(Times::decode(&intact[..position]), None, "{position}");
            let mut damaged = intact.clone();
            damaged[position] ^= 1;
            assert_eq!(Times::decode(&damaged), None, "{position}");
        }
        // A later version.
        let later = [&format::header(MAGIC, VERSION + 1), &intact[HEADER_BYTES..]].concat();
        assert_eq!(Times::decode(&later), None);
    }

    #[test]
    fn a_file_that_contradicts_itself_counts_as_missing() {
        let is_read = |change: fn(&mut Times)| {
            let mut times = sample();
            change(&mut times);
            Times::decode(&times.encode()).is_some()
        };
        assert!(is_read(|_| ()));
        assert!(!is_read(|times| times.next_number = 9));
        assert!(!is_read(
            |times| times.segments.get_mut(&9).unwrap().last = -6
        ));
        let mut twice = sample().encode();
        twice.truncate(twice.len() - CHECKSUM_BYTES);
        let entry = twice[twice.len() - ENTRY_BYTES..].to_vec();
        twice.extend(entry);
        let checksum = crc32fast::hash(&twice[HEADER_BYTES..]);
        twice.extend(checksum.to_le_bytes());
        assert_eq!(Times::decode(&twice), None);
    }
}
