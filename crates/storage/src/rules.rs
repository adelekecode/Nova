//! The file of rules that operators set while a database is in use.
//!
//! After the header, version 1 holds for each rule the retention in milliseconds as a `u64`, and the length
//! of the selector as a `u32` followed by its text. A checksum of all rules ends the file.
//!
//! Version 2 is only used if there is something that the first one can't hold. The header is followed by the number of
//! the next rollup as a `u64`, or zero if there are no rollups. Each entry starts with its kind, and they are in this
//! order: 1 for a rule as above, 2 for a rollup, see [`StoredRollup`], 3 for the default limit in milliseconds as a
//! `u64`, of which there is at most one, and 4 for where in the stream of replication a rollup was added, as its number
//! and the position, both as a `u64`. `docs/rfcs/0019-rollups.md` describes them.

use std::path::{Path, PathBuf};

use crate::{
    StorageError, copies,
    format::{self, ByteReader, HEADER_BYTES},
    rollups::{StoredRollup, Unreadable},
};

pub const FILE_NAME: &str = "RULES";
const MAGIC: [u8; 4] = *b"NVRL";
const VERSION: u32 = 1;
const VERSION_WITH_KINDS: u32 = 2;
/// The newest version that this build writes. See [`crate::WRITTEN_FORMATS`].
pub(crate) const NEWEST_VERSION: u32 = VERSION_WITH_KINDS;
const LIMIT: u8 = 1;
const ROLLUP: u8 = 2;
const DEFAULT_LIMIT: u8 = 3;
const ROLLUP_POSITION: u8 = 4;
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
    /// The rollups, in the order of their numbers.
    pub rollups: Vec<StoredRollup>,
    /// The number for the next rollup, higher than all that are in use. It is zero exactly if there are no rollups.
    pub next_rollup: u64,
    /// The limit of all others in milliseconds, or zero to keep points forever. It is only known here if the database
    /// was restored from a backup.
    pub default_ms: Option<u64>,
}

impl From<Vec<StoredRule>> for StoredRules {
    fn from(limits: Vec<StoredRule>) -> Self {
        Self {
            limits,
            ..Self::default()
        }
    }
}

/// Reads the rules in a directory, from the first intact copy, without changing anything. There are none if neither
/// copy exists.
///
/// # Errors
///
/// Returns an error if no copy is intact, either has an unsupported version, or they cannot be read. Guessing the
/// rules could delete data.
pub fn load_rules(directory: &Path) -> Result<StoredRules, StorageError> {
    Ok(read(directory)?.value.unwrap_or_default())
}

/// Both copies are replaced in turn, so if they differ, the first is newer.
pub(crate) fn read(directory: &Path) -> Result<copies::Copies<StoredRules>, StorageError> {
    copies::read(&rules_path(directory), MAX_FILE_BYTES, decode, |_, _| false)
}

/// Atomically and durably replaces the rules in a directory, the first copy and then the second.
///
/// # Errors
///
/// Returns [`StorageError::InvalidInput`] if the rules are too large, or the numbers of the rollups are not in order or
/// not below the next one. Otherwise returns an error if they cannot be written. The earlier rules are then still in
/// place, unless only the last step failed. In that case, either may be found after a restart.
pub fn store_rules(directory: &Path, rules: &StoredRules) -> Result<(), StorageError> {
    if !has_valid_numbers(rules) {
        return Err(StorageError::InvalidInput(
            "the numbers of the rollups are wrong",
        ));
    }
    let bytes = encode(rules)
        .filter(|bytes| bytes.len() as u64 <= MAX_FILE_BYTES)
        .ok_or(StorageError::InvalidInput("the rules are too large"))?;
    copies::publish(&rules_path(directory), &bytes)
}

/// Returns where the rules of a database are. The second copy has [`copies::SECOND_SUFFIX`] added.
#[must_use]
pub fn rules_path(directory: &Path) -> PathBuf {
    directory.join(FILE_NAME)
}

/// A number that is used twice, or again for another rule, would give a rule the progress of the other.
fn has_valid_numbers(rules: &StoredRules) -> bool {
    let numbers = || rules.rollups.iter().map(|rollup| rollup.number);
    match numbers().next_back() {
        Some(last) => last < rules.next_rollup && numbers().is_sorted_by(|a, b| a < b),
        None => rules.next_rollup == 0,
    }
}

fn encode(rules: &StoredRules) -> Option<Vec<u8>> {
    let has_kinds = rules.default_ms.is_some() || !rules.rollups.is_empty();
    let mut bytes = if has_kinds {
        let header = format::header(MAGIC, VERSION_WITH_KINDS);
        [&header[..], &rules.next_rollup.to_le_bytes()].concat()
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
    for rollup in &rules.rollups {
        bytes.push(ROLLUP);
        rollup.encode(&mut bytes)?;
    }
    if let Some(default_ms) = rules.default_ms {
        bytes.push(DEFAULT_LIMIT);
        bytes.extend_from_slice(&default_ms.to_le_bytes());
    }
    for rollup in rules.rollups.iter().filter(|rollup| rollup.set_at > 0) {
        bytes.push(ROLLUP_POSITION);
        bytes.extend_from_slice(&rollup.number.to_le_bytes());
        bytes.extend_from_slice(&rollup.set_at.to_le_bytes());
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
        decode_limits(&mut reader)
            .map(Into::into)
            .map_err(Into::into)
    };
    // Whoever guessed what the rest means could delete data.
    rules.map_err(|error| error.in_file(path, version))
}

fn decode_limits(reader: &mut ByteReader<'_>) -> Result<Vec<StoredRule>, &'static str> {
    let mut rules = Vec::new();
    while !reader.is_empty() {
        rules.push(decode_limit(reader)?);
    }
    Ok(rules)
}

fn decode_kinds(reader: &mut ByteReader<'_>) -> Result<StoredRules, Unreadable> {
    let mut rules = StoredRules {
        next_rollup: reader.u64()?,
        ..StoredRules::default()
    };
    let (mut last_kind, mut last_position) = (0, None);
    // Positions come after all rollups, in their order, so each is looked for after the last one.
    let mut searched = 0;
    while !reader.is_empty() {
        let [kind] = reader.array()?;
        match kind {
            LIMIT => rules.limits.push(decode_limit(reader)?),
            ROLLUP => rules.rollups.push(StoredRollup::decode(reader)?),
            DEFAULT_LIMIT => {
                if rules.default_ms.replace(reader.u64()?).is_some() {
                    return Err(Unreadable::Damaged("there are two default limits"));
                }
            }
            ROLLUP_POSITION => {
                let (number, set_at) = (reader.u64()?, reader.u64()?);
                // In the order of the rollups, and none without a position.
                let is_next = last_position.is_none_or(|last| last < number);
                last_position = Some(number);
                let rest = &rules.rollups[searched..];
                searched += rest
                    .iter()
                    .take_while(|rollup| rollup.number < number)
                    .count();
                match rules.rollups.get_mut(searched) {
                    Some(rollup) if rollup.number == number && is_next && set_at > 0 => {
                        rollup.set_at = set_at;
                    }
                    _ => return Err(Unreadable::Damaged("a position is of no rollup")),
                }
            }
            _ => return Err(Unreadable::Unknown),
        }
        // The same rules are always stored in the same way.
        if kind < last_kind {
            return Err(Unreadable::Damaged("the entries are out of order"));
        }
        last_kind = kind;
    }
    if last_kind <= LIMIT {
        return Err(Unreadable::Damaged("version 2 holds nothing that needs it"));
    }
    if !has_valid_numbers(&rules) {
        return Err(Unreadable::Damaged("the numbers of the rollups are wrong"));
    }
    Ok(rules)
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

    use super::{FILE_NAME, HEADER_BYTES, StoredRule, StoredRules, load_rules, read, store_rules};
    use crate::{
        RollupFunctions, RollupOutput, StorageError, StoredRollup, copies::second, format,
    };

    fn rules() -> Vec<StoredRule> {
        [("cpu", 1000), (r#"cpu{host="wéb 1"}"#, 0), ("", u64::MAX)]
            .map(|(selector, retention_ms)| StoredRule {
                selector: selector.to_owned(),
                retention_ms,
            })
            .to_vec()
    }

    /// Many rollups take a time that grows with their number, not with its square.
    #[test]
    fn many_rollups_are_read_quickly() {
        let rules = StoredRules {
            rollups: (0..100_000).map(rollup).collect(),
            next_rollup: 100_000,
            ..StoredRules::default()
        };
        let bytes = super::encode(&rules).unwrap();
        let started = std::time::Instant::now();
        let read = super::decode(std::path::Path::new("RULES"), &bytes).unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(read, rules);
    }

    fn rollup(number: u64) -> StoredRollup {
        StoredRollup {
            number,
            is_removed: number == 4,
            width_ms: 60_000,
            retention_ms: 5 * number,
            created: -2,
            set_at: 3 * number,
            functions: RollupFunctions::MIN.with(RollupFunctions::COUNT),
            output: RollupOutput::Named,
            selector: "cpu".to_owned(),
            name: "wéb".to_owned(),
        }
    }

    fn all_kinds() -> StoredRules {
        StoredRules {
            limits: rules(),
            rollups: vec![rollup(0), rollup(4)],
            next_rollup: 7,
            default_ms: Some(7),
        }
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
            ..StoredRules::default()
        };
        let without_default = StoredRules {
            default_ms: None,
            ..all_kinds()
        };
        for rules in [
            rules().into(),
            all_kinds(),
            without_default,
            with_default(5),
            with_default(0),
            rules()[..1].to_vec().into(),
            StoredRules::default(),
        ] {
            store_rules(directory.path(), &rules).unwrap();
            assert_eq!(load_rules(directory.path()).unwrap(), rules);
        }
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
    }

    /// The format is part of the database, so it can't change without a new version.
    #[test]
    fn the_layout_is_fixed() {
        let directory = tempdir().unwrap();
        let mut rules = StoredRules::from(rules()[..1].to_vec());
        store_rules(directory.path(), &rules).unwrap();
        let path = directory.path().join(FILE_NAME);
        let bytes = fs::read(&path).unwrap();
        assert_eq!(&bytes[..8], b"NVRL\x01\0\0\0");
        assert_eq!(&bytes[12..27], b"\xe8\x03\0\0\0\0\0\0\x03\0\0\0cpu");
        assert_eq!(bytes.len(), 31);
        assert_eq!(fs::read(second(&path)).unwrap(), bytes);

        // Builds that don't know the default limit must not open it.
        rules.default_ms = Some(2000);
        store_rules(directory.path(), &rules).unwrap();
        let bytes = fs::read(&path).unwrap();
        assert_eq!(&bytes[..8], b"NVRL\x02\0\0\0");
        assert_eq!(&bytes[12..20], [0; 8]);
        assert_eq!(&bytes[20..36], b"\x01\xe8\x03\0\0\0\0\0\0\x03\0\0\0cpu");
        assert_eq!(&bytes[36..45], b"\x03\xd0\x07\0\0\0\0\0\0");
        assert_eq!(bytes.len(), 49);
        assert_eq!(fs::read(second(&path)).unwrap(), bytes);

        rules.rollups = vec![rollup(4)];
        rules.next_rollup = 9;
        store_rules(directory.path(), &rules).unwrap();
        let bytes = fs::read(&path).unwrap();
        assert_eq!(&bytes[..8], b"NVRL\x02\0\0\0");
        assert_eq!(&bytes[12..20], b"\x09\0\0\0\0\0\0\0");
        assert_eq!(&bytes[36..46], b"\x02\x04\0\0\0\0\0\0\0\x01");
        assert_eq!(&bytes[46..62], b"\x60\xea\0\0\0\0\0\0\x14\0\0\0\0\0\0\0");
        assert_eq!(&bytes[62..70], (-2_i64).to_le_bytes());
        assert_eq!(&bytes[70..75], b"\x09\0\0\0\0");
        assert_eq!(&bytes[75..90], "\x03\0\0\0cpu\x04\0\0\0wéb".as_bytes());
        assert_eq!(&bytes[90..99], b"\x03\xd0\x07\0\0\0\0\0\0");
        assert_eq!(&bytes[99..108], b"\x04\x04\0\0\0\0\0\0\0");
        assert_eq!(&bytes[108..116], b"\x0c\0\0\0\0\0\0\0");
        assert_eq!(bytes.len(), 120);
        assert_eq!(fs::read(second(&path)).unwrap(), bytes);
    }

    /// Kinds that are added later don't need another version, and this build must not ignore them.
    #[test]
    fn entries_of_newer_builds_are_not_ignored() {
        let directory = tempdir().unwrap();
        let default = b"\x03\x01\0\0\0\0\0\0\0";
        let limit = b"\x01\x01\0\0\0\0\0\0\0\0\0\0\0";
        // Its functions are at 34, its output at 38.
        let mut rollup = [0; 47];
        (rollup[0], rollup[10], rollup[34]) = (2, 1, 15);
        let changed = |position: usize, value| {
            let mut rollup = rollup;
            rollup[position] = value;
            rollup.to_vec()
        };
        let position = |number: u64, set_at: u64| {
            [&[4][..], &number.to_le_bytes(), &set_at.to_le_bytes()].concat()
        };
        // One function of one series, as `TS.CREATERULE` makes it.
        let mut into_series = changed(34, 16);
        into_series[38] = 1;
        for (next, entries, code) in [
            (0_u64, default.to_vec(), None),
            (1, default.to_vec(), Some("CORRUPT")),
            (0, b"\x05".to_vec(), Some("UNSUPPORTED_VERSION")),
            (
                0,
                [&default[..], b"\x05"].concat(),
                Some("UNSUPPORTED_VERSION"),
            ),
            (1, [&rollup[..], &position(0, 7)].concat(), None),
            (1, [&rollup[..], default, &position(0, 7)].concat(), None),
            (
                2,
                [&rollup[..], &changed(1, 1), &position(1, 7)].concat(),
                None,
            ),
            // Of no rollup, without a position, twice, out of order, before the rollup, and cut off.
            (1, [&rollup[..], &position(1, 7)].concat(), Some("CORRUPT")),
            (1, [&rollup[..], &position(0, 0)].concat(), Some("CORRUPT")),
            (
                1,
                [&rollup[..], &position(0, 7), &position(0, 7)].concat(),
                Some("CORRUPT"),
            ),
            (
                2,
                [
                    &rollup[..],
                    &changed(1, 1),
                    &position(1, 7),
                    &position(0, 7),
                ]
                .concat(),
                Some("CORRUPT"),
            ),
            (1, [&position(0, 7)[..], &rollup].concat(), Some("CORRUPT")),
            (
                1,
                [&rollup[..], &position(0, 7)[..9]].concat(),
                Some("CORRUPT"),
            ),
            (0, Vec::new(), Some("CORRUPT")),
            (0, limit.to_vec(), Some("CORRUPT")),
            (0, [&default[..], default].concat(), Some("CORRUPT")),
            (0, [&default[..], limit].concat(), Some("CORRUPT")),
            (1, rollup.to_vec(), None),
            (0, rollup.to_vec(), Some("CORRUPT")),
            (1, [&limit[..], &rollup, default].concat(), None),
            (1, [&rollup[..], limit].concat(), Some("CORRUPT")),
            (2, [rollup, rollup].concat(), Some("CORRUPT")),
            (2, [&rollup[..], &changed(1, 1)].concat(), None),
            (2, [&changed(1, 1)[..], &rollup].concat(), Some("CORRUPT")),
            (1, changed(9, 1), None),
            (1, changed(9, 2), Some("UNSUPPORTED_VERSION")),
            (1, changed(10, 0), Some("CORRUPT")),
            (1, changed(34, 0), Some("CORRUPT")),
            (1, changed(34, 16), Some("CORRUPT")),
            (1, changed(34, 32), Some("UNSUPPORTED_VERSION")),
            (1, changed(38, 1), Some("CORRUPT")),
            (1, into_series, None),
            (1, changed(38, 2), Some("UNSUPPORTED_VERSION")),
            (1, changed(39, 1), Some("CORRUPT")),
        ] {
            let mut bytes = format::header(*b"NVRL", 2).to_vec();
            bytes.extend([&next.to_le_bytes()[..], &entries].concat());
            let checksum = crc32fast::hash(&bytes[HEADER_BYTES..]);
            bytes.extend(checksum.to_le_bytes());
            fs::write(directory.path().join(FILE_NAME), bytes).unwrap();
            let found = load_rules(directory.path());
            assert_eq!(
                found.err().map(|error| error.code()),
                code,
                "{next} {entries:?}"
            );
        }
    }

    /// Otherwise, a rule could take over the progress of another one.
    #[test]
    fn numbers_of_rollups_are_never_stored_if_they_are_wrong() {
        let directory = tempdir().unwrap();
        store_rules(directory.path(), &all_kinds()).unwrap();
        for (numbers, next_rollup) in [
            (&[][..], 1),
            (&[0], 0),
            (&[4], 4),
            (&[3, 3], 5),
            (&[3, 2], 5),
        ] {
            let rules = StoredRules {
                rollups: numbers.iter().copied().map(rollup).collect(),
                next_rollup,
                ..all_kinds()
            };
            let error = store_rules(directory.path(), &rules).unwrap_err();
            assert_eq!(error.code(), "INVALID_INPUT");
            assert_eq!(load_rules(directory.path()).unwrap(), all_kinds());
        }
    }

    #[test]
    fn any_damage_is_found_and_the_other_copy_used() {
        let directory = tempdir().unwrap();
        store_rules(directory.path(), &all_kinds()).unwrap();
        let path = directory.path().join(FILE_NAME);
        let intact = fs::read(&path).unwrap();
        for position in 0..intact.len() {
            let mut bytes = intact.clone();
            bytes[position] ^= 1;
            for damaged in [&bytes[..], &intact[..position]] {
                fs::write(&path, damaged).unwrap();
                let found = load_rules(directory.path()).unwrap();
                assert_eq!(found, all_kinds(), "{position}");
                fs::write(second(&path), damaged).unwrap();
                let error = load_rules(directory.path()).unwrap_err();
                // A damaged version number is found by the checksum of the header.
                assert!(matches!(error, StorageError::Damaged { .. }), "{position}");
                fs::write(second(&path), &intact).unwrap();
            }
        }
    }

    /// The process ended after the first copy had the new rules, and before the second had them.
    #[test]
    fn the_first_copy_counts_if_both_are_intact() {
        let directory = tempdir().unwrap();
        let path = directory.path().join(FILE_NAME);
        store_rules(directory.path(), &rules().into()).unwrap();
        let older = fs::read(&path).unwrap();
        store_rules(directory.path(), &rules()[..1].to_vec().into()).unwrap();
        fs::write(second(&path), &older).unwrap();
        let (found, healed) = read(directory.path()).unwrap().heal(directory.path(), &[]);
        assert_eq!(found.unwrap().limits, rules()[..1]);
        assert_eq!(healed.len(), 1);
        assert_eq!(healed[0].path, second(&path));
        assert_eq!(fs::read(&path).unwrap(), fs::read(second(&path)).unwrap());
    }

    /// A rule from one series into another fits version 2: it is stored as a rollup, and differs from one with named
    /// output only in the byte of the output. Builds from before such rules took any other value of that byte, as of
    /// functions they didn't know, for a newer version, and refused the file instead of reading it wrongly.
    #[test]
    fn a_rule_between_series_differs_only_in_a_byte_that_earlier_builds_refuse() {
        let encoded = |output| {
            let rollup = StoredRollup {
                functions: RollupFunctions::MIN,
                output,
                ..rollup(1)
            };
            let rules = StoredRules {
                rollups: vec![rollup],
                next_rollup: 2,
                ..StoredRules::default()
            };
            super::encode(&rules).unwrap()
        };
        let named = encoded(RollupOutput::Named);
        let series = encoded(RollupOutput::Series);
        assert_eq!(named.len(), series.len());
        assert_eq!(named[..HEADER_BYTES], series[..HEADER_BYTES]);
        let body = named.len() - 4;
        let differ: Vec<_> = (0..body).filter(|&at| named[at] != series[at]).collect();
        assert_eq!(differ.len(), 1);
        // Earlier builds wrote 0 there and took nothing else.
        assert_eq!((named[differ[0]], series[differ[0]]), (0, 1));
    }
}
