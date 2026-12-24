//! The file of deletions that were accepted, but whose points may not be gone from every file yet.
//!
//! After the header, it holds for each deletion, oldest first:
//!
//! - the first log and the number of the first segment that it doesn't apply to, as `u64`s
//! - when it was accepted, and the first and the last deleted timestamp, as `i64`s
//! - a byte that is 0 if it names one series, and 1 if it has a selector
//! - the length of that text as a `u32`, followed by the text
//!
//! Version 2 is only used if a deletion is also for values of rollups. Each deletion is then followed by the number of
//! rollups as a `u32`, and for each of them by its name, its functions, the first and the last deleted timestamp of its
//! values as `i64`s, and a byte that says which periods have to be calculated again: 1 for the first, 2 for the last, and
//! 3 for both, with 4 added if the rollup is into one series, whose key is then the name. `docs/rfcs/0019-rollups.md`
//! describes this list.
//!
//! A checksum of all deletions ends the file. `docs/rfcs/0013-deleting-points.md` describes how they are used.

use std::path::{Path, PathBuf};

use crate::{
    StorageError, copies,
    format::{self, ByteReader, HEADER_BYTES},
    rollups::{DeletedValues, Unreadable},
};

pub const FILE_NAME: &str = "DELETIONS";
const MAGIC: [u8; 4] = *b"NVDL";
const VERSION: u32 = 1;
/// Builds that only know the first version would show deleted values, so they must not open it.
const VERSION_WITH_ROLLUPS: u32 = 2;
/// The newest version that this build writes. See [`crate::WRITTEN_FORMATS`].
pub(crate) const NEWEST_VERSION: u32 = VERSION_WITH_ROLLUPS;
/// Longest file that is read, which bounds the memory that this can use.
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Points that must not be visible anymore. What the selector means is up to the caller.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoredDeletion {
    /// The first log with writes that are newer than the deletion. It applies to all logs before that one.
    pub first_log: u64,
    /// The number of the first segment that was written without the deleted points. The deletion applies to
    /// all segments with lower numbers. See [`crate::SegmentStore::next_segment`].
    pub first_segment: u64,
    /// When the deletion was accepted, in Unix milliseconds.
    pub time: i64,
    /// The first deleted timestamp.
    pub start: i64,
    /// The last deleted timestamp, which is not before the first one.
    pub end: i64,
    /// Whose points are deleted.
    pub target: StoredTarget,
    /// The values of rollups that are deleted with them.
    pub rollups: Vec<DeletedValues>,
}

/// Whose points a deletion is for, as text.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StoredTarget {
    /// Exactly one series.
    Series(String),
    /// Every series that satisfies a selector.
    Matching(String),
}

/// Returns where the deletions of a data directory are stored.
#[must_use]
pub fn deletions_path(directory: &Path) -> PathBuf {
    directory.join(FILE_NAME)
}

/// Reads the deletions in a directory from the first intact copy, without changing anything, or returns `None` if
/// neither copy exists.
///
/// # Errors
///
/// Returns an error if no copy is intact, either has an unsupported version, or they cannot be read. Without them,
/// deleted points would be visible again.
pub fn load_deletions(directory: &Path) -> Result<Option<Vec<StoredDeletion>>, StorageError> {
    Ok(read(directory)?.value)
}

/// Both copies are replaced in turn, so if they differ, the first is newer.
pub(crate) fn read(directory: &Path) -> Result<copies::Copies<Vec<StoredDeletion>>, StorageError> {
    copies::read(
        &deletions_path(directory),
        MAX_FILE_BYTES,
        decode,
        |_, _| false,
    )
}

/// Atomically and durably replaces the deletions in a directory, the first copy and then the second.
///
/// # Errors
///
/// Returns an error if the deletions are too large or cannot be written. The earlier ones are then still in
/// place, unless only the last step failed. In that case, either may be found after a restart.
pub fn store_deletions(directory: &Path, deletions: &[StoredDeletion]) -> Result<(), StorageError> {
    let bytes = encode(deletions)
        .filter(|bytes| bytes.len() as u64 <= MAX_FILE_BYTES)
        .ok_or(StorageError::InvalidInput("the deletions are too large"))?;
    copies::publish(&deletions_path(directory), &bytes)
}

fn encode(deletions: &[StoredDeletion]) -> Option<Vec<u8>> {
    let has_rollups = deletions
        .iter()
        .any(|deletion| !deletion.rollups.is_empty());
    let mut bytes = if has_rollups {
        format::header(MAGIC, VERSION_WITH_ROLLUPS).to_vec()
    } else {
        // Every build that knows deletions can read this.
        format::header(MAGIC, VERSION).to_vec()
    };
    for deletion in deletions {
        bytes.extend_from_slice(&deletion.first_log.to_le_bytes());
        bytes.extend_from_slice(&deletion.first_segment.to_le_bytes());
        bytes.extend_from_slice(&deletion.time.to_le_bytes());
        bytes.extend_from_slice(&deletion.start.to_le_bytes());
        bytes.extend_from_slice(&deletion.end.to_le_bytes());
        let (kind, text) = match &deletion.target {
            StoredTarget::Series(text) => (0, text),
            StoredTarget::Matching(text) => (1, text),
        };
        bytes.push(kind);
        bytes.extend_from_slice(&u32::try_from(text.len()).ok()?.to_le_bytes());
        bytes.extend_from_slice(text.as_bytes());
        if has_rollups {
            bytes.extend_from_slice(&u32::try_from(deletion.rollups.len()).ok()?.to_le_bytes());
            for values in &deletion.rollups {
                values.encode(&mut bytes)?;
            }
        }
    }
    let checksum = crc32fast::hash(&bytes[HEADER_BYTES..]);
    bytes.extend_from_slice(&checksum.to_le_bytes());
    Some(bytes)
}

fn decode(path: &Path, bytes: &[u8]) -> Result<Vec<StoredDeletion>, StorageError> {
    let damaged = |reason| StorageError::damaged(path, reason);
    let (header, rest) = bytes
        .split_first_chunk::<HEADER_BYTES>()
        .ok_or_else(|| damaged("file is too short to hold deletions"))?;
    let version = format::check_header(path, *header, MAGIC, &[VERSION, VERSION_WITH_ROLLUPS])?;
    let has_rollups = version == VERSION_WITH_ROLLUPS;
    let (body, checksum) = rest
        .split_last_chunk::<4>()
        .ok_or_else(|| damaged("file is too short to hold deletions"))?;
    if crc32fast::hash(body) != u32::from_le_bytes(*checksum) {
        return Err(damaged("checksum mismatch"));
    }
    decode_body(body, has_rollups).map_err(|error| error.in_file(path, version))
}

fn decode_body(body: &[u8], has_rollups: bool) -> Result<Vec<StoredDeletion>, Unreadable> {
    let mut reader = ByteReader::new(body);
    let mut deletions: Vec<StoredDeletion> = Vec::new();
    while !reader.is_empty() {
        let first_log = reader.u64()?;
        let first_segment = reader.u64()?;
        let time = reader.i64()?;
        let (start, end) = (reader.i64()?, reader.i64()?);
        let [kind] = reader.array()?;
        let len = usize::try_from(reader.u32()?).map_err(|_| "a selector is too long")?;
        let text = std::str::from_utf8(reader.bytes(len)?).map_err(|_| "a selector is not text")?;
        if start > end {
            return Err(Unreadable::Damaged("a deletion ends before it starts"));
        }
        if let Some(last) = deletions.last()
            && (last.first_log > first_log || last.first_segment > first_segment)
        {
            return Err(Unreadable::Damaged("the deletions are out of order"));
        }
        let mut rollups = Vec::new();
        if has_rollups {
            // Nothing is reserved for this number, because it isn't trusted.
            for _ in 0..reader.u32()? {
                rollups.push(DeletedValues::decode(&mut reader)?);
            }
        }
        deletions.push(StoredDeletion {
            first_log,
            first_segment,
            time,
            start,
            end,
            target: match kind {
                0 => StoredTarget::Series(text.to_owned()),
                1 => StoredTarget::Matching(text.to_owned()),
                _ => return Err(Unreadable::Damaged("a deletion is of an unknown kind")),
            },
            rollups,
        });
    }
    if has_rollups && deletions.iter().all(|deletion| deletion.rollups.is_empty()) {
        return Err(Unreadable::Damaged("version 2 holds nothing that needs it"));
    }
    Ok(deletions)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::{
        HEADER_BYTES, StoredDeletion, StoredTarget, deletions_path, load_deletions, read,
        store_deletions,
    };
    use crate::{DeletedValues, RollupFunctions, RollupOutput, StorageError, copies::second};

    fn deletions() -> Vec<StoredDeletion> {
        vec![
            StoredDeletion {
                first_log: 2,
                first_segment: 3,
                time: 4,
                start: -5,
                end: 6,
                target: StoredTarget::Series("cpu".into()),
                rollups: Vec::new(),
            },
            StoredDeletion {
                first_log: 2,
                first_segment: 9,
                time: -1,
                start: i64::MIN,
                end: i64::MAX,
                target: StoredTarget::Matching(r#"cpu{host="wéb 1"}"#.into()),
                rollups: Vec::new(),
            },
        ]
    }

    /// Both are for values of rollups too, the second one for two of them.
    fn with_rollups() -> Vec<StoredDeletion> {
        let values = |name: &str, start, end| DeletedValues {
            name: name.to_owned(),
            functions: RollupFunctions::MAX,
            start,
            end,
            recalculate_first: start == 0,
            recalculate_last: end == 9,
            output: if name.contains('{') {
                RollupOutput::Series
            } else {
                RollupOutput::Named
            },
        };
        let mut deletions = deletions();
        deletions[0].rollups = vec![values("é", -1, 9)];
        deletions[1].rollups = vec![values("", 0, 0), values("cpu:1m", 0, 9)];
        deletions[1]
            .rollups
            .push(values("cpu_avg{host=\"a\"}", 3, 9));
        deletions
    }

    #[test]
    fn deletions_are_replaced_as_a_whole() {
        let directory = tempdir().unwrap();
        assert_eq!(load_deletions(directory.path()).unwrap(), None);
        for deletions in [
            deletions(),
            deletions()[..1].to_vec(),
            with_rollups(),
            [&with_rollups()[..1], &deletions()[1..]].concat(),
            Vec::new(),
        ] {
            store_deletions(directory.path(), &deletions).unwrap();
            assert_eq!(load_deletions(directory.path()).unwrap(), Some(deletions));
        }
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
    }

    /// The format is part of the database, so it can't change without a new version.
    #[test]
    fn the_layout_is_fixed() {
        let directory = tempdir().unwrap();
        store_deletions(directory.path(), &deletions()[..1]).unwrap();
        let path = deletions_path(directory.path());
        let bytes = fs::read(&path).unwrap();
        assert_eq!(fs::read(second(&path)).unwrap(), bytes);
        assert_eq!(&bytes[..8], b"NVDL\x01\0\0\0");
        let numbers = [2, 3, 4, -5, 6_i64].map(i64::to_le_bytes).concat();
        assert_eq!(&bytes[12..52], numbers);
        assert_eq!(&bytes[52..60], b"\0\x03\0\0\0cpu");
        assert_eq!(bytes.len(), 64);
        store_deletions(directory.path(), &deletions()[1..]).unwrap();
        assert_eq!(fs::read(deletions_path(directory.path())).unwrap()[52], 1);

        store_deletions(directory.path(), &with_rollups()[..1]).unwrap();
        let bytes = fs::read(deletions_path(directory.path())).unwrap();
        assert_eq!(&bytes[..8], b"NVDL\x02\0\0\0");
        assert_eq!(&bytes[52..64], b"\0\x03\0\0\0cpu\x01\0\0\0");
        assert_eq!(&bytes[64..74], "\x02\0\0\0é\x02\0\0\0".as_bytes());
        assert_eq!(&bytes[74..90], [-1, 9_i64].map(i64::to_le_bytes).concat());
        assert_eq!(bytes[90], 2);
        assert_eq!(bytes.len(), 95);
    }

    #[test]
    fn values_that_newer_builds_delete_are_not_ignored() {
        let directory = tempdir().unwrap();
        let path = deletions_path(directory.path());
        store_deletions(directory.path(), &with_rollups()[..1]).unwrap();
        let intact = fs::read(&path).unwrap();
        for (position, value, code) in [
            (70, 32, "UNSUPPORTED_VERSION"),
            (70, 0, "CORRUPT"),
            (90, 8, "UNSUPPORTED_VERSION"),
            (89, 0x80, "CORRUPT"),
            (60, 0, "CORRUPT"),
        ] {
            let mut bytes = intact.clone();
            bytes[position] = value;
            let end = bytes.len() - 4;
            let checksum = crc32fast::hash(&bytes[HEADER_BYTES..end]);
            bytes[end..].copy_from_slice(&checksum.to_le_bytes());
            // Otherwise the intact second copy would be read.
            for path in [path.clone(), second(&path)] {
                fs::write(path, &bytes).unwrap();
            }
            let error = load_deletions(directory.path()).unwrap_err();
            assert_eq!(error.code(), code, "{position}");
        }
    }

    #[test]
    fn any_damage_is_found_and_the_other_copy_used() {
        let directory = tempdir().unwrap();
        store_deletions(directory.path(), &with_rollups()).unwrap();
        let path = deletions_path(directory.path());
        let intact = fs::read(&path).unwrap();
        for position in 0..intact.len() {
            let mut bytes = intact.clone();
            bytes[position] ^= 1;
            for damaged in [&bytes[..], &intact[..position]] {
                fs::write(&path, damaged).unwrap();
                let found = load_deletions(directory.path()).unwrap();
                assert_eq!(found, Some(with_rollups()), "{position}");
                fs::write(second(&path), damaged).unwrap();
                let error = load_deletions(directory.path()).unwrap_err();
                assert!(matches!(error, StorageError::Damaged { .. }), "{position}");
                fs::write(second(&path), &intact).unwrap();
            }
        }
        fs::write(&path, &intact).unwrap();
        let (found, healed) = read(directory.path()).unwrap().heal(directory.path(), &[]);
        assert_eq!((found.unwrap(), healed.len()), (with_rollups(), 0));
    }

    /// Such a file has intact checksums, so a program wrote it. What it means can't be known.
    #[test]
    fn deletions_that_make_no_sense_are_refused() {
        let directory = tempdir().unwrap();
        let change = |change: &dyn Fn(&mut Vec<StoredDeletion>)| {
            let mut deletions = deletions();
            change(&mut deletions);
            store_deletions(directory.path(), &deletions).unwrap();
            load_deletions(directory.path()).is_err()
        };
        assert!(!change(&|_| ()));
        assert!(change(&|deletions| deletions.reverse()));
        assert!(change(&|deletions| deletions[0].first_log = 3));
        assert!(change(&|deletions| deletions[0].start = 7));
        assert!(!change(&|deletions| deletions[0].start = 6));
    }
}
