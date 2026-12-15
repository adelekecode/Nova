//! The file of rules that operators set while a database is in use.
//!
//! After the header, version 1 holds for each rule the retention in milliseconds as a `u64`, and the length
//! of the selector as a `u32` followed by its text. A checksum of all rules ends the file.
//!
//! Version 2 is only used if there is something that the first one can't hold. The header is followed by a `u64`, which
//! is zero, and each entry starts with its kind: 1 for a rule as above, and 3 for the default limit in milliseconds as
//! a `u64`, which comes last. `docs/rfcs/0019-rollups.md` describes the others.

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
const VERSION_WITH_KINDS: u32 = 2;
const LIMIT: u8 = 1;
const DEFAULT_LIMIT: u8 = 3;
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

/// Everything in the file of rules.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StoredRules {
    /// The limits for some series.
    pub limits: Vec<StoredRule>,
    /// The limit of all others in milliseconds, or zero to keep points forever. It is only known here if the database
    /// was restored from a backup.
    pub default_ms: Option<u64>,
}

impl From<Vec<StoredRule>> for StoredRules {
    fn from(limits: Vec<StoredRule>) -> Self {
        Self {
            limits,
            default_ms: None,
        }
    }
}

/// Reads the rules in a directory. There are none if the file does not exist.
///
/// # Errors
///
/// Returns an error if the file is damaged, has an unsupported version, or cannot be read. Guessing the
/// rules could delete data.
pub fn load_rules(directory: &Path) -> Result<StoredRules, StorageError> {
    let path = rules_path(directory);
    let len = match fs::metadata(&path) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(StoredRules::default());
        }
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
pub fn store_rules(directory: &Path, rules: &StoredRules) -> Result<(), StorageError> {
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

fn encode(rules: &StoredRules) -> Option<Vec<u8>> {
    let has_kinds = rules.default_ms.is_some();
    let mut bytes = if has_kinds {
        let header = format::header(MAGIC, VERSION_WITH_KINDS);
        [&header[..], &0_u64.to_le_bytes()].concat()
    } else {
        // Every build can read this.
        format::header(MAGIC, VERSION).to_vec()
    };
    for rule in &rules.limits {
        if has_kinds {
            bytes.push(LIMIT);
        }
        bytes.extend_from_slice(&rule.retention_ms.to_le_bytes());
        bytes.extend_from_slice(&u32::try_from(rule.selector.len()).ok()?.to_le_bytes());
        bytes.extend_from_slice(rule.selector.as_bytes());
    }
    if let Some(default_ms) = rules.default_ms {
        bytes.push(DEFAULT_LIMIT);
        bytes.extend_from_slice(&default_ms.to_le_bytes());
    }
    let checksum = crc32fast::hash(&bytes[HEADER_BYTES..]);
    bytes.extend_from_slice(&checksum.to_le_bytes());
    Some(bytes)
}

fn decode(path: &Path, bytes: &[u8]) -> Result<StoredRules, StorageError> {
    let damaged = |reason| StorageError::damaged(path, reason);
    let (header, rest) = bytes
        .split_first_chunk::<HEADER_BYTES>()
        .ok_or_else(|| damaged("file is too short to hold rules"))?;
    let has_kinds = header[4..8] == VERSION_WITH_KINDS.to_le_bytes();
    let version = if has_kinds {
        VERSION_WITH_KINDS
    } else {
        VERSION
    };
    format::check_header(path, *header, MAGIC, &[version])?;
    let (body, checksum) = rest
        .split_last_chunk::<4>()
        .ok_or_else(|| damaged("file is too short to hold rules"))?;
    if crc32fast::hash(body) != u32::from_le_bytes(*checksum) {
        return Err(damaged("checksum mismatch"));
    }
    let mut reader = ByteReader::new(body);
    let rules = if has_kinds {
        decode_kinds(&mut reader)
    } else {
        decode_limits(&mut reader).map(|limits| Some(limits.into()))
    };
    // Whoever guessed what the rest means could delete data.
    rules
        .map_err(damaged)?
        .ok_or_else(|| StorageError::UnsupportedVersion {
            path: path.to_owned(),
            version,
        })
}

fn decode_limits(reader: &mut ByteReader<'_>) -> Result<Vec<StoredRule>, &'static str> {
    let mut rules = Vec::new();
    while !reader.is_empty() {
        rules.push(decode_limit(reader)?);
    }
    Ok(rules)
}

/// Returns `None` if there is something that only newer builds know.
fn decode_kinds(reader: &mut ByteReader<'_>) -> Result<Option<StoredRules>, &'static str> {
    let mut rules = StoredRules::default();
    if reader.u64()? != 0 {
        return Ok(None);
    }
    while !reader.is_empty() {
        match reader.bytes(1)? {
            [LIMIT] => rules.limits.push(decode_limit(reader)?),
            [DEFAULT_LIMIT] => {
                rules.default_ms = Some(reader.u64()?);
                if !reader.is_empty() {
                    return Err("the default limit is not the last entry");
                }
            }
            _ => return Ok(None),
        }
    }
    if rules.default_ms.is_none() {
        return Err("version 2 holds nothing that needs it");
    }
    Ok(Some(rules))
}

fn decode_limit(reader: &mut ByteReader<'_>) -> Result<StoredRule, &'static str> {
    let retention_ms = reader.u64()?;
    let len = usize::try_from(reader.u32()?).map_err(|_| "a selector is too long")?;
    let selector = std::str::from_utf8(reader.bytes(len)?).map_err(|_| "a selector is not text")?;
    Ok(StoredRule {
        selector: selector.to_owned(),
        retention_ms,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::{FILE_NAME, HEADER_BYTES, StoredRule, StoredRules, load_rules, store_rules};
    use crate::{StorageError, format};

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
        assert_eq!(
            load_rules(directory.path()).unwrap(),
            StoredRules::default()
        );
        let with_default = |default_ms| StoredRules {
            limits: rules(),
            default_ms: Some(default_ms),
        };
        for rules in [
            rules().into(),
            with_default(5),
            with_default(0),
            rules()[..1].to_vec().into(),
            StoredRules::default(),
        ] {
            store_rules(directory.path(), &rules).unwrap();
            assert_eq!(load_rules(directory.path()).unwrap(), rules);
        }
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    /// The format is part of the database, so it can't change without a new version.
    #[test]
    fn the_layout_is_fixed() {
        let directory = tempdir().unwrap();
        let mut rules = StoredRules::from(rules()[..1].to_vec());
        store_rules(directory.path(), &rules).unwrap();
        let bytes = fs::read(directory.path().join(FILE_NAME)).unwrap();
        assert_eq!(&bytes[..8], b"NVRL\x01\0\0\0");
        assert_eq!(&bytes[12..27], b"\xe8\x03\0\0\0\0\0\0\x03\0\0\0cpu");
        assert_eq!(bytes.len(), 31);

        // Builds that don't know the default limit must not open it.
        rules.default_ms = Some(2000);
        store_rules(directory.path(), &rules).unwrap();
        let bytes = fs::read(directory.path().join(FILE_NAME)).unwrap();
        assert_eq!(&bytes[..8], b"NVRL\x02\0\0\0");
        assert_eq!(&bytes[12..20], [0; 8]);
        assert_eq!(&bytes[20..36], b"\x01\xe8\x03\0\0\0\0\0\0\x03\0\0\0cpu");
        assert_eq!(&bytes[36..45], b"\x03\xd0\x07\0\0\0\0\0\0");
        assert_eq!(bytes.len(), 49);
    }

    /// Kinds that are added later don't need another version, and this build must not ignore them.
    #[test]
    fn entries_of_newer_builds_are_not_ignored() {
        let directory = tempdir().unwrap();
        let default = b"\x03\x01\0\0\0\0\0\0\0";
        for (start, entries, code) in [
            (0_u64, &default[..], None),
            (1, &default[..], Some("UNSUPPORTED_VERSION")),
            (0, b"\x02", Some("UNSUPPORTED_VERSION")),
            (0, b"", Some("CORRUPT")),
            (0, &[&default[..], default].concat(), Some("CORRUPT")),
        ] {
            let mut bytes = format::header(*b"NVRL", 2).to_vec();
            bytes.extend([&start.to_le_bytes()[..], entries].concat());
            let checksum = crc32fast::hash(&bytes[HEADER_BYTES..]);
            bytes.extend(checksum.to_le_bytes());
            fs::write(directory.path().join(FILE_NAME), bytes).unwrap();
            let found = load_rules(directory.path());
            assert_eq!(found.err().map(|error| error.code()), code);
        }
    }

    #[test]
    fn any_damage_is_found() {
        let directory = tempdir().unwrap();
        let rules = StoredRules {
            limits: rules(),
            default_ms: Some(7),
        };
        store_rules(directory.path(), &rules).unwrap();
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
