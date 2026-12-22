//! Two copies of each small file that a database needs: the file itself, and the same under `<name>.2`.
//!
//! Both are replaced in one step each, and the second only once the first is durable. Files that an older version
//! names are only deleted after that. So the copies are the same, or one of them is one version older, and every file
//! that it names still exists. Reading takes the intact copy that the file itself says is newer, such as the manifest by
//! its generation, and otherwise the first one, since it is written first. A damaged copy is read once more first, as
//! [`crate::damaged`] does. The other copy is written again from it. A copy that is still damaged after the longer
//! check is put aside in `damaged/` first.
//!
//! This only helps against a file that is damaged or deleted on its own. A disk that confirms flushes that it never did
//! can lose both copies of the newest version, as they are written milliseconds apart.

use std::{
    fmt,
    io::ErrorKind,
    path::{Path, PathBuf},
    time::Duration,
};

use crate::{
    StorageError,
    damaged::{self, AT_START},
    files::{UnpublishedFile, with_suffix},
};

/// Added to the name of a file for its second copy.
pub const SECOND_SUFFIX: &str = ".2";

/// Returns the name of the second copy of a file.
#[must_use]
pub fn second(path: &Path) -> PathBuf {
    with_suffix(path, SECOND_SUFFIX)
}

/// Returns whether either copy of a file exists.
///
/// # Errors
///
/// Returns an error if that can't be found out.
pub fn exists(path: &Path) -> Result<bool, StorageError> {
    for path in [path.to_owned(), second(path)] {
        if path
            .try_exists()
            .map_err(|error| StorageError::io(&path, error))?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Durably replaces both copies of a file, the second only after the first.
///
/// # Errors
///
/// Returns an error if either can't be written. The first can be the new version then, and the second the old one.
pub fn publish(path: &Path, bytes: &[u8]) -> Result<(), StorageError> {
    publish_noting(path, bytes, &mut false)
}

/// Does the same, and sets `may_be_in_place` once a copy of the new version can be in place, as
/// [`UnpublishedFile::publish_noting`] does. If that is so when the second copy fails, the first one already is.
///
/// # Errors
///
/// As [`publish`].
pub fn publish_noting(
    path: &Path,
    bytes: &[u8],
    may_be_in_place: &mut bool,
) -> Result<(), StorageError> {
    for path in [path.to_owned(), second(path)] {
        let mut file = UnpublishedFile::create(path)?;
        file.write(bytes)?;
        file.publish_noting(may_be_in_place)?;
    }
    Ok(())
}

fn write(path: &Path, bytes: &[u8]) -> Result<(), StorageError> {
    let mut file = UnpublishedFile::create(path.to_owned())?;
    file.write(bytes)?;
    file.publish()
}

/// What was wrong with a copy that was written again.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Fault {
    Missing,
    /// It couldn't be read or understood, and was put aside in `damaged/` under the name that this has.
    Damaged {
        problem: String,
        kept: Option<PathBuf>,
    },
    /// It was intact, but held an older version.
    Older,
}

impl fmt::Display for Fault {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => formatter.write_str("it was missing"),
            Self::Damaged {
                problem,
                kept: Some(kept),
            } => write!(formatter, "{problem}; it is kept as {}", kept.display()),
            Self::Damaged {
                problem,
                kept: None,
            } => formatter.write_str(problem),
            Self::Older => formatter.write_str("it held an older version"),
        }
    }
}

/// A copy that was missing, damaged, or older, and was written again unless that failed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Healed {
    pub path: PathBuf,
    pub fault: Fault,
    /// Why it couldn't be written again. The intact copy counts until then, and the next change writes both.
    pub failure: Option<String>,
}

/// What one copy of a file holds.
#[derive(Debug)]
pub(crate) enum Copy<T> {
    Missing,
    Intact { value: T, bytes: Vec<u8> },
    Damaged(StorageError),
}

/// Reads one copy. Before it counts as damaged, it is read again after each pause. A file from a newer version is
/// never damage, nor is any error that says nothing about the bytes.
pub(crate) fn read_one<T>(
    path: &Path,
    max_bytes: u64,
    decode: &impl Fn(&Path, &[u8]) -> Result<T, StorageError>,
    pauses: &[Duration],
) -> Result<Copy<T>, StorageError> {
    let read = damaged::read_again(path, pauses, |bytes| {
        if bytes.len() as u64 > max_bytes {
            return Err(StorageError::damaged(path, "file is too long"));
        }
        Ok((decode(path, bytes)?, bytes.to_vec()))
    });
    match read {
        Ok((value, bytes)) => Ok(Copy::Intact { value, bytes }),
        Err(StorageError::Io { source, .. }) if source.kind() == ErrorKind::NotFound => {
            Ok(Copy::Missing)
        }
        Err(error) if damaged::is_damage(&error) => Ok(Copy::Damaged(error)),
        Err(error) => Err(error),
    }
}

/// Both copies of a file, and which of them counts.
pub struct Copies<T> {
    /// What the newest intact copy holds, or `None` if neither exists.
    pub value: Option<T>,
    bytes: Vec<u8>,
    /// The copies that have to be written again, and what is wrong with them.
    faults: Vec<(PathBuf, Fault)>,
    /// Returns whether a copy is still damaged after reading it again after each pause.
    is_damaged: Box<IsDamaged>,
}

/// See [`Copies::is_damaged`].
type IsDamaged = dyn Fn(&Path, &[Duration]) -> bool;

/// Reads both copies of a file, and takes the intact one that `is_newer` prefers, or else the first. A damaged copy is
/// read once more at once, since this has to decide quickly.
///
/// # Errors
///
/// Returns an error if neither copy is intact, but one exists, or if either is from a newer version. Nothing is changed.
pub fn read<T: 'static>(
    path: &Path,
    max_bytes: u64,
    decode: impl Fn(&Path, &[u8]) -> Result<T, StorageError> + 'static,
    is_newer: impl Fn(&T, &T) -> bool,
) -> Result<Copies<T>, StorageError> {
    let paths = [path.to_owned(), second(path)];
    let [first, other] = [
        read_one(&paths[0], max_bytes, &decode, AT_START)?,
        read_one(&paths[1], max_bytes, &decode, AT_START)?,
    ];
    let mut faults = Vec::new();
    let mut fault = |path: &Path, copy: Copy<T>| match copy {
        Copy::Missing => faults.push((path.to_owned(), Fault::Missing)),
        Copy::Damaged(error) => faults.push((
            path.to_owned(),
            Fault::Damaged {
                problem: error.to_string(),
                kept: None,
            },
        )),
        Copy::Intact { .. } => faults.push((path.to_owned(), Fault::Older)),
    };
    let (value, bytes) = match (first, other) {
        (Copy::Missing, Copy::Missing) => (None, Vec::new()),
        (
            Copy::Intact { value, bytes },
            Copy::Intact {
                value: older,
                bytes: other_bytes,
            },
        ) if !is_newer(&older, &value) => {
            // The first copy is written first, so it is newer if they differ.
            if is_newer(&value, &older) || other_bytes != bytes {
                fault(
                    &paths[1],
                    Copy::Intact {
                        value: older,
                        bytes: Vec::new(),
                    },
                );
            }
            (Some(value), bytes)
        }
        (other, Copy::Intact { value, bytes }) => {
            fault(&paths[0], other);
            (Some(value), bytes)
        }
        (Copy::Intact { value, bytes }, other) => {
            fault(&paths[1], other);
            (Some(value), bytes)
        }
        (Copy::Damaged(error), _) | (Copy::Missing, Copy::Damaged(error)) => return Err(error),
    };
    let is_damaged = move |path: &Path, pauses: &[Duration]| {
        matches!(
            read_one(path, max_bytes, &decode, pauses),
            Ok(Copy::Damaged(_))
        )
    };
    Ok(Copies {
        value,
        bytes,
        faults,
        is_damaged: Box::new(is_damaged),
    })
}

impl<T> Copies<T> {
    /// Returns whether a copy has to be written again.
    #[cfg(test)]
    pub fn needs_healing(&self) -> bool {
        !self.faults.is_empty()
    }

    /// Writes the copies again that are missing, damaged, or older. A damaged one is first read again after each
    /// pause, and left alone if it is intact then. Otherwise it is put aside in `damaged/` of the data directory
    /// `data`, and isn't replaced if that fails. The intact copy is never changed.
    pub fn heal(self, data: &Path, pauses: &[Duration]) -> (Option<T>, Vec<Healed>) {
        let mut healed = Vec::new();
        for (path, mut fault) in self.faults {
            if matches!(fault, Fault::Damaged { .. }) && !(self.is_damaged)(&path, pauses) {
                // It looked damaged for a moment only. The next change of the file writes it anyway.
                continue;
            }
            let written = (|| {
                if let Fault::Damaged { kept, .. } = &mut fault {
                    *kept = Some(damaged::put_aside(data, &path)?);
                }
                write(&path, &self.bytes)
            })();
            let failure = written.err().map(|error| error.to_string());
            healed.push(Healed {
                path,
                fault,
                failure,
            });
        }
        (self.value, healed)
    }
}

/// Reads both copies of every small file of a database, and then writes those again that are missing, damaged, or
/// older. `segments` is the directory of its segments, which has the manifest. Before a damaged copy is replaced, it is
/// read again after each pause, such as [`damaged::IN_BACKGROUND`].
///
/// # Errors
///
/// Returns an error, and changes nothing, if a file has no intact copy but exists, or is from a newer version.
pub fn heal_copies(
    directory: &Path,
    segments: &Path,
    pauses: &[Duration],
) -> Result<Vec<Healed>, StorageError> {
    let manifest = crate::manifest::read(segments)?;
    let rules = crate::rules::read(directory)?;
    let deletions = crate::deletions::read(directory)?;
    let descriptions = crate::descriptions::read(&crate::descriptions_path(directory))?;
    let mut healed = manifest.heal(directory, pauses).1;
    healed.extend(rules.heal(directory, pauses).1);
    healed.extend(deletions.heal(directory, pauses).1);
    healed.extend(descriptions.heal(directory, pauses).1);
    Ok(healed)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::{Copies, Fault, Healed, publish, read, second};
    use crate::StorageError;

    /// A file with one byte for its version, which must be at most 2, and one for its generation.
    fn decode(path: &std::path::Path, bytes: &[u8]) -> Result<u8, StorageError> {
        match bytes {
            [version, generation] if *version <= 2 => Ok(*generation),
            [_, _] => Err(StorageError::UnsupportedVersion {
                path: path.to_owned(),
                version: 3,
            }),
            _ => Err(StorageError::damaged(path, "wrong length")),
        }
    }

    /// The first copy, the second, the generation that counts, and whether the first or the second was wrong, and how.
    type Case<'a> = (
        Option<&'a [u8]>,
        Option<&'a [u8]>,
        Option<u8>,
        Option<(bool, &'a str)>,
    );

    fn read_test(path: &std::path::Path) -> Result<Copies<u8>, StorageError> {
        read(path, 100, decode, |new, old| new > old)
    }

    #[test]
    fn the_newest_intact_copy_counts_and_heals_the_other() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("FILE");
        let cases: [Case; 10] = [
            (None, None, None, None),
            (Some(&[1, 5]), Some(&[1, 5]), Some(5), None),
            (
                Some(&[1, 6]),
                Some(&[1, 5]),
                Some(6),
                Some((false, "older")),
            ),
            // The same generation, but other bytes. The first copy is written first.
            (
                Some(&[2, 5]),
                Some(&[1, 5]),
                Some(5),
                Some((false, "older")),
            ),
            // A disk that lost the newer version of the first copy only.
            (Some(&[1, 5]), Some(&[2, 6]), Some(6), Some((true, "older"))),
            (None, Some(&[1, 5]), Some(5), Some((true, "missing"))),
            (Some(&[1, 5]), None, Some(5), Some((false, "missing"))),
            (Some(&[9]), Some(&[1, 5]), Some(5), Some((true, "damaged"))),
            (Some(&[1, 5]), Some(&[]), Some(5), Some((false, "damaged"))),
            (
                Some(&[1, 5, 0]),
                Some(&[1, 5]),
                Some(5),
                Some((true, "damaged")),
            ),
        ];
        for (first, other, expected, fault) in cases {
            let _ = fs::remove_file(&path);
            let _ = fs::remove_file(second(&path));
            for (path, bytes) in [(path.clone(), first), (second(&path), other)] {
                if let Some(bytes) = bytes {
                    fs::write(path, bytes).unwrap();
                }
            }
            let copies = read_test(&path).unwrap();
            assert_eq!(copies.value, expected);
            let (value, healed) = copies.heal(directory.path(), &[]);
            assert_eq!(value, expected);
            match fault {
                None => assert!(healed.is_empty(), "{healed:?}"),
                Some((is_first, kind)) => {
                    assert_eq!(healed.len(), 1, "{healed:?}");
                    let healed = &healed[0];
                    let wanted = if is_first {
                        path.clone()
                    } else {
                        second(&path)
                    };
                    assert_eq!(healed.path, wanted);
                    assert_eq!(healed.failure, None);
                    let found = match &healed.fault {
                        Fault::Missing => "missing",
                        Fault::Older => "older",
                        Fault::Damaged { kept, .. } => {
                            let kept = kept.as_ref().unwrap();
                            let original = if is_first { first } else { other };
                            assert_eq!(fs::read(kept).unwrap(), original.unwrap());
                            assert!(kept.starts_with(directory.path().join("damaged")));
                            fs::remove_file(kept).unwrap();
                            "damaged"
                        }
                    };
                    assert_eq!(found, kind);
                }
            }
            if expected.is_some() {
                // Both are the same now, and nothing is left to heal.
                assert_eq!(fs::read(&path).unwrap(), fs::read(second(&path)).unwrap());
                assert!(!read_test(&path).unwrap().needs_healing());
            }
        }
    }

    #[test]
    fn nothing_is_changed_without_an_intact_copy_or_with_a_newer_version() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("FILE");
        for (first, other, is_newer) in [
            (Some(&[9][..]), Some(&[8][..]), false),
            (None, Some(&[9][..]), false),
            (Some(&[9][..]), None, false),
            (Some(&[3, 1][..]), Some(&[1, 1][..]), true),
            (Some(&[1, 1][..]), Some(&[3, 1][..]), true),
        ] {
            let _ = fs::remove_file(&path);
            let _ = fs::remove_file(second(&path));
            for (path, bytes) in [(path.clone(), first), (second(&path), other)] {
                if let Some(bytes) = bytes {
                    fs::write(path, bytes).unwrap();
                }
            }
            let error = read_test(&path).map(|_| ()).unwrap_err();
            assert_eq!(
                matches!(error, StorageError::UnsupportedVersion { .. }),
                is_newer,
                "{error}"
            );
            // Nothing is put aside either.
            let files = fs::read_dir(directory.path()).unwrap().count();
            assert_eq!(
                files,
                usize::from(first.is_some()) + usize::from(other.is_some())
            );
        }
    }

    /// A read that found damage only once, such as from a loose cable, changes nothing.
    #[test]
    fn a_copy_that_was_damaged_for_a_moment_is_left_alone() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("FILE");
        fs::write(&path, [1, 5]).unwrap();
        fs::write(second(&path), [9]).unwrap();
        let copies = read_test(&path).unwrap();
        fs::write(second(&path), [1, 5]).unwrap();
        let (value, healed) = copies.heal(directory.path(), &[]);
        assert_eq!((value, healed), (Some(5), Vec::new()));
        assert!(!directory.path().join("damaged").exists());
    }

    /// Longer files are never read whole, since a damaged length could need any memory.
    #[test]
    fn a_copy_that_is_too_long_is_damaged() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("FILE");
        fs::write(&path, [1; 101]).unwrap();
        fs::write(second(&path), [1, 5]).unwrap();
        let (value, healed) = read_test(&path).unwrap().heal(directory.path(), &[]);
        assert_eq!(value, Some(5));
        assert!(matches!(
            &healed[..],
            [Healed {
                fault: Fault::Damaged { .. },
                failure: None,
                ..
            }]
        ));
        assert_eq!(fs::read(&path).unwrap(), [1, 5]);
    }

    #[test]
    fn faults_say_what_was_wrong() {
        let damaged = |kept: Option<&str>| Fault::Damaged {
            problem: "checksum mismatch".to_owned(),
            kept: kept.map(Into::into),
        };
        assert_eq!(damaged(None).to_string(), "checksum mismatch");
        let kept = damaged(Some("damaged/RULES.1")).to_string();
        assert_eq!(kept, "checksum mismatch; it is kept as damaged/RULES.1");
        assert_eq!(Fault::Missing.to_string(), "it was missing");
        assert_eq!(Fault::Older.to_string(), "it held an older version");
    }

    #[test]
    fn both_copies_are_written_in_turn() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("FILE");
        publish(&path, &[1, 7]).unwrap();
        assert_eq!(fs::read(&path).unwrap(), [1, 7]);
        assert_eq!(fs::read(second(&path)).unwrap(), [1, 7]);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
    }
}
