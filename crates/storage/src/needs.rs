//! The file `NEEDS`: a note with the lowest version of Nova that can read the files of a database or a backup.
//!
//! A build that is about to write a file that earlier versions can't read writes the note first. Every build reads it
//! before it opens a database, and stops if the note names a later version than its own, so that it can say which one
//! is needed. It is only a note: if it is missing or can't be read, the files protect themselves as before.
//!
//! The note is text, `nova 0.3.0` in its first line. Everything after the first line is ignored, so later versions can
//! add lines.

use std::{
    fmt, fs,
    io::{self, ErrorKind, Write},
    path::Path,
};

use crate::sync;

/// The name of the note, in a data directory or a backup.
pub const FILE_NAME: &str = "NEEDS";
/// The longest note that is read. A longer one counts as damaged.
const MAX_BYTES: u64 = 4096;

/// A version of Nova: major, minor, and patch. What follows a `-` or `+` isn't part of it, so a release candidate
/// reads what its release reads.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Version {
    major: u32,
    minor: u32,
    patch: u32,
}

/// The first release of Nova. It reads every database that has no note, which includes all that were written before
/// it. So a note that names it, or an earlier version, is never written.
pub const FIRST_RELEASE: Version = Version::new(0, 1, 0);

/// The lowest version that reads every file that this build writes.
///
/// When a build starts to write a format that this version can't read, this becomes the first version that reads it.
/// Under the policy in `docs/COMPATIBILITY.md`, from 1.0 on that is the release before the one that writes it.
pub const WRITTEN: Version = FIRST_RELEASE;

impl Version {
    /// Returns a version from its parts.
    #[must_use]
    pub const fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    /// Returns the version of this build.
    #[must_use]
    pub fn this() -> Self {
        Self::parse(env!("CARGO_PKG_VERSION")).unwrap_or(FIRST_RELEASE)
    }

    /// Reads a version such as `0.3.0` or `1.2.0-rc.1`.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.split(['-', '+']).next()?;
        let mut parts = text.split('.').map(|part| {
            let is_number = !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
            is_number.then(|| part.parse().ok()).flatten()
        });
        let version = Self::new(parts.next()??, parts.next()??, parts.next()??);
        parts.next().is_none().then_some(version)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// What a note says, or why it says nothing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Note {
    /// There is no note. The first release reads the files.
    Missing,
    /// The note can't be read, or doesn't name a version.
    Damaged,
    /// The lowest version that reads the files.
    Needs(Version),
}

impl Note {
    /// Returns the version that the note names, if it can be read.
    #[must_use]
    pub const fn version(self) -> Option<Version> {
        match self {
            Self::Needs(version) => Some(version),
            Self::Missing | Self::Damaged => None,
        }
    }
}

/// A database or a backup needs a later version of Nova than this one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NeedsNewer {
    /// The lowest version that reads its files.
    pub needed: Version,
    /// This version.
    pub this: Version,
    /// Whether the files are those of a backup.
    pub is_backup: bool,
}

impl fmt::Display for NeedsNewer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            needed,
            this,
            is_backup,
        } = self;
        if *is_backup {
            write!(
                formatter,
                "this backup needs Nova {needed} or later, and this is {this}. Nothing was changed. Restore it with \
                 {needed} or later"
            )
        } else {
            write!(
                formatter,
                "this database needs Nova {needed} or later, and this is {this}. Nothing was changed. Install \
                 {needed}, or restore a backup from before the upgrade"
            )
        }
    }
}

impl std::error::Error for NeedsNewer {}

/// Reads the note in a directory.
#[must_use]
pub fn read(directory: &Path) -> Note {
    let path = directory.join(FILE_NAME);
    let bytes = match fs::metadata(&path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Note::Missing,
        Ok(metadata) if metadata.len() <= MAX_BYTES => fs::read(&path),
        Ok(_) | Err(_) => return Note::Damaged,
    };
    match bytes {
        Ok(bytes) => parse(&bytes).map_or(Note::Damaged, Note::Needs),
        Err(error) if error.kind() == ErrorKind::NotFound => Note::Missing,
        Err(_) => Note::Damaged,
    }
}

fn parse(bytes: &[u8]) -> Option<Version> {
    let line = bytes.split(|&byte| byte == b'\n').next()?;
    let line = std::str::from_utf8(line).ok()?.trim_end_matches('\r');
    Version::parse(line.strip_prefix("nova ")?)
}

/// Returns an error if the note in a directory names a later version than `this`. A missing or damaged note is no
/// reason to stop.
///
/// # Errors
///
/// Returns [`NeedsNewer`] if the files need a later version.
pub fn check(directory: &Path, this: Version) -> Result<(), NeedsNewer> {
    check_files(directory, this, false)
}

/// Does the same for a backup.
///
/// # Errors
///
/// Returns [`NeedsNewer`] if the files need a later version.
pub fn check_backup(directory: &Path, this: Version) -> Result<(), NeedsNewer> {
    check_files(directory, this, true)
}

fn check_files(directory: &Path, this: Version, is_backup: bool) -> Result<(), NeedsNewer> {
    match read(directory).version() {
        Some(needed) if needed > this => Err(NeedsNewer {
            needed,
            this,
            is_backup,
        }),
        _ => Ok(()),
    }
}

/// Returns the lowest version that will read the files of a database in a directory once this build has written to
/// it: the one in its note or the one that this build writes for, whichever is later.
///
/// A damaged note is replaced with the version of this build, which has read the files: nobody knows what it said.
#[must_use]
pub fn needed(directory: &Path) -> Version {
    match read(directory) {
        Note::Missing => WRITTEN,
        Note::Damaged => Version::this().max(WRITTEN),
        Note::Needs(version) => version.max(WRITTEN),
    }
}

/// Notes that the files in a directory need `needed` or later, before a file that needs it is written. Returns whether
/// the note was written: it isn't if it says as much already, and for the first release, which reads all files without
/// a note, only in place of a damaged one.
///
/// The note is synchronized, with the directory, before this returns.
///
/// # Errors
///
/// Returns an error if the note can't be written. The file that needs it mustn't be written then.
pub fn note(directory: &Path, needed: Version) -> io::Result<bool> {
    let noted = read(directory);
    let is_enough = match noted {
        Note::Missing => needed <= FIRST_RELEASE,
        Note::Damaged => false,
        // The first release reads what an earlier version needs, too.
        Note::Needs(version) => needed <= version.max(FIRST_RELEASE),
    };
    if is_enough {
        return Ok(false);
    }
    let new = directory.join(format!("{FILE_NAME}.new"));
    let mut file = fs::File::create(&new)?;
    file.write_all(format!("nova {needed}\n").as_bytes())?;
    sync::file(&file)?;
    drop(file);
    fs::rename(&new, directory.join(FILE_NAME))?;
    sync::directory(directory)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::{
        FILE_NAME, FIRST_RELEASE, NeedsNewer, Note, Version, check, check_backup, needed, note,
        read,
    };

    fn version(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    #[test]
    fn versions_are_read_and_compared_by_their_numbers() {
        assert_eq!(version("0.3.0").to_string(), "0.3.0");
        assert_eq!(version("1.2.3-rc.1"), version("1.2.3"));
        assert_eq!(version("1.2.3+build.5"), version("1.2.3"));
        assert!(version("0.10.0") > version("0.9.9"));
        assert!(version("1.0.0") > version("0.99.99"));
        for wrong in [
            "", "1", "1.2", "1.2.3.4", "1..3", "a.b.c", " 1.2.3", "1.2.3 ", "-1.2.3", "1.2.x",
        ] {
            assert_eq!(Version::parse(wrong), None, "{wrong:?}");
        }
        assert_eq!(
            Version::this().to_string(),
            env!("CARGO_PKG_VERSION").split('-').next().unwrap()
        );
    }

    #[test]
    fn a_note_names_a_version_in_its_first_line() {
        let directory = tempdir().unwrap();
        let path = directory.path().join(FILE_NAME);
        let this = version("0.3.0");
        assert_eq!(read(directory.path()), Note::Missing);
        assert_eq!(check(directory.path(), this), Ok(()));
        let cases = [
            ("nova 0.3.0\n", Note::Needs(this)),
            ("nova 0.3.0", Note::Needs(this)),
            (
                "nova 0.3.0\r\nlater versions add lines\n",
                Note::Needs(this),
            ),
            ("nova 0.2.9\n", Note::Needs(version("0.2.9"))),
            ("nova 0.3.1\n", Note::Needs(version("0.3.1"))),
            ("", Note::Damaged),
            ("nova\n", Note::Damaged),
            ("nova 0.3\n", Note::Damaged),
            ("redis 0.3.0\n", Note::Damaged),
            ("\nnova 0.3.0\n", Note::Damaged),
            ("nova 0.3.0 \n", Note::Damaged),
        ];
        for (text, expected) in cases {
            fs::write(&path, text).unwrap();
            assert_eq!(read(directory.path()), expected, "{text:?}");
        }
        fs::write(&path, [0xff, 0xfe]).unwrap();
        assert_eq!(read(directory.path()), Note::Damaged);
        fs::write(&path, "nova 9.0.0\n".repeat(1000)).unwrap();
        assert_eq!(read(directory.path()), Note::Damaged);
    }

    #[test]
    fn only_a_later_version_than_this_stops() {
        let directory = tempdir().unwrap();
        let path = directory.path().join(FILE_NAME);
        let this = version("0.2.1");
        for (text, stops) in [
            ("nova 0.3.0\n", true),
            ("nova 0.2.2\n", true),
            ("nova 0.2.1\n", false),
            ("nova 0.2.1-rc.1\n", false),
            ("nova 0.1.0\n", false),
            ("", false),
            ("damaged", false),
        ] {
            fs::write(&path, text).unwrap();
            let checked = check(directory.path(), this);
            assert_eq!(checked.is_err(), stops, "{text:?}");
        }
        fs::write(&path, "nova 0.3.0\n").unwrap();
        let error = check(directory.path(), this).unwrap_err();
        assert_eq!(
            error,
            NeedsNewer {
                needed: version("0.3.0"),
                this,
                is_backup: false,
            }
        );
        assert_eq!(
            error.to_string(),
            "this database needs Nova 0.3.0 or later, and this is 0.2.1. Nothing was changed. Install 0.3.0, or \
             restore a backup from before the upgrade"
        );
        assert_eq!(
            check_backup(directory.path(), this)
                .unwrap_err()
                .to_string(),
            "this backup needs Nova 0.3.0 or later, and this is 0.2.1. Nothing was changed. Restore it with 0.3.0 or \
             later"
        );
    }

    #[test]
    fn a_note_is_written_only_when_a_later_version_is_needed() {
        let directory = tempdir().unwrap();
        let path = directory.path().join(FILE_NAME);
        // The first release reads databases without a note, so the builds of today write none.
        assert!(!note(directory.path(), FIRST_RELEASE).unwrap());
        assert!(!note(directory.path(), version("0.0.9")).unwrap());
        assert!(!path.exists());
        assert_eq!(needed(directory.path()), FIRST_RELEASE);

        assert!(note(directory.path(), version("0.3.0")).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), "nova 0.3.0\n");
        assert!(!directory.path().join("NEEDS.new").exists());
        // It never goes back.
        assert!(!note(directory.path(), version("0.2.0")).unwrap());
        assert!(!note(directory.path(), version("0.3.0")).unwrap());
        assert_eq!(needed(directory.path()), version("0.3.0"));
        assert!(note(directory.path(), version("0.4.1")).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), "nova 0.4.1\n");

        // A damaged note is written again, with what is needed now.
        fs::write(&path, "nova").unwrap();
        assert_eq!(needed(directory.path()), Version::this().max(FIRST_RELEASE));
        assert!(note(directory.path(), FIRST_RELEASE).unwrap());
        assert_eq!(read(directory.path()), Note::Needs(FIRST_RELEASE));
    }
}
