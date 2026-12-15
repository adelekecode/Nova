//! The file of rules that operators set while a database is in use.
//!
//! After the header, it holds for each rule the retention in milliseconds as a `u64`, and the length
//! of the selector as a `u32` followed by its text. A checksum of all rules ends the file. Other kinds
//! of rules can be added with a new version.

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use crate::{
    StorageError,
    files::UnpublishedFile,
    format::{self, ByteReader, HEADER_BYTES},
};

pub const FILE_NAME: &str = "RULES";
const MAGIC: [u8; 4] = *b"NVRL";
const VERSION: u32 = 1;
/// Longest file that is read, which bounds the memory that this can use.
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// How long to keep the points of some series. What the selector means is up to the caller.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoredRule {
    /// Which series the rule is for.
    pub selector: String,
    /// The limit in milliseconds, or zero to keep points forever.
    pub retention_ms: u64,
}

/// Reads the rules in a directory. There are none if the file does not exist.
///
/// # Errors
///
/// Returns an error if the file is damaged, has an unsupported version, or cannot be read. Guessing the
/// rules could delete data.
pub fn load_rules(directory: &Path) -> Result<Vec<StoredRule>, StorageError> {
    let path = rules_path(directory);
    let len = match fs::metadata(&path) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(StorageError::io(&path, error)),
    };
    if len > MAX_FILE_BYTES {
        return Err(StorageError::damaged(&path, "file is too long"));
    }
    let bytes = fs::read(&path).map_err(|error| StorageError::io(&path, error))?;
    decode(&path, &bytes)
}

/// Atomically and durably replaces the rules in a directory.
///
/// # Errors
///
/// Returns an error if the rules are too large or cannot be written. The earlier rules are then still in
/// place, unless only the last step failed. In that case, either may be found after a restart.
pub fn store_rules(directory: &Path, rules: &[StoredRule]) -> Result<(), StorageError> {
    let bytes = encode(rules)
        .filter(|bytes| bytes.len() as u64 <= MAX_FILE_BYTES)
        .ok_or(StorageError::InvalidInput("the rules are too large"))?;
    let mut file = UnpublishedFile::create(rules_path(directory))?;
    file.write(&bytes)?;
    file.publish()
}

/// Returns where the rules of a database are.
#[must_use]
pub fn rules_path(directory: &Path) -> PathBuf {
    directory.join(FILE_NAME)
}

fn encode(rules: &[StoredRule]) -> Option<Vec<u8>> {
    let mut bytes = format::header(MAGIC, VERSION).to_vec();
    for rule in rules {
        bytes.extend_from_slice(&rule.retention_ms.to_le_bytes());
        bytes.extend_from_slice(&u32::try_from(rule.selector.len()).ok()?.to_le_bytes());
        bytes.extend_from_slice(rule.selector.as_bytes());
    }
    let checksum = crc32fast::hash(&bytes[HEADER_BYTES..]);
    bytes.extend_from_slice(&checksum.to_le_bytes());
    Some(bytes)
}

fn decode(path: &Path, bytes: &[u8]) -> Result<Vec<StoredRule>, StorageError> {
    let damaged = |reason| StorageError::damaged(path, reason);
    let (header, rest) = bytes
        .split_first_chunk::<HEADER_BYTES>()
        .ok_or_else(|| damaged("file is too short to hold rules"))?;
    format::check_header(path, *header, MAGIC, &[VERSION])?;
    let (body, checksum) = rest
        .split_last_chunk::<4>()
        .ok_or_else(|| damaged("file is too short to hold rules"))?;
    if crc32fast::hash(body) != u32::from_le_bytes(*checksum) {
        return Err(damaged("checksum mismatch"));
    }
    decode_body(body).map_err(damaged)
}

fn decode_body(body: &[u8]) -> Result<Vec<StoredRule>, &'static str> {
    let mut reader = ByteReader::new(body);
    let mut rules = Vec::new();
    while !reader.is_empty() {
        let retention_ms = reader.u64()?;
        let len = usize::try_from(reader.u32()?).map_err(|_| "a selector is too long")?;
        let selector =
            std::str::from_utf8(reader.bytes(len)?).map_err(|_| "a selector is not text")?;
        rules.push(StoredRule {
            selector: selector.to_owned(),
            retention_ms,
        });
    }
    Ok(rules)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::{FILE_NAME, StoredRule, load_rules, store_rules};
    use crate::StorageError;

    fn rules() -> Vec<StoredRule> {
        [("cpu", 1000), (r#"cpu{host="wéb 1"}"#, 0), ("", u64::MAX)]
            .map(|(selector, retention_ms)| StoredRule {
                selector: selector.to_owned(),
                retention_ms,
            })
            .to_vec()
    }

    #[test]
    fn rules_are_replaced_as_a_whole() {
        let directory = tempdir().unwrap();
        assert_eq!(load_rules(directory.path()).unwrap(), []);
        for rules in [rules(), rules()[..1].to_vec(), Vec::new()] {
            store_rules(directory.path(), &rules).unwrap();
            assert_eq!(load_rules(directory.path()).unwrap(), rules);
        }
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    /// The format is part of the database, so it can't change without a new version.
    #[test]
    fn the_layout_is_fixed() {
        let directory = tempdir().unwrap();
        store_rules(directory.path(), &rules()[..1]).unwrap();
        let bytes = fs::read(directory.path().join(FILE_NAME)).unwrap();
        assert_eq!(&bytes[..8], b"NVRL\x01\0\0\0");
        assert_eq!(&bytes[12..27], b"\xe8\x03\0\0\0\0\0\0\x03\0\0\0cpu");
        assert_eq!(bytes.len(), 31);
    }

    #[test]
    fn any_damage_is_found() {
        let directory = tempdir().unwrap();
        store_rules(directory.path(), &rules()).unwrap();
        let path = directory.path().join(FILE_NAME);
        let intact = fs::read(&path).unwrap();
        for position in 0..intact.len() {
            let mut bytes = intact.clone();
            bytes[position] ^= 1;
            fs::write(&path, &bytes).unwrap();
            let error = load_rules(directory.path()).unwrap_err();
            assert!(matches!(error, StorageError::Damaged { .. }), "{position}");
            fs::write(&path, &intact[..position]).unwrap();
            assert!(load_rules(directory.path()).is_err(), "{position}");
        }
    }
}
