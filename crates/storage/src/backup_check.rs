//! Finds out whether a backup is complete and as it was written.

use std::{
    collections::HashSet,
    fmt, fs,
    io::{self, ErrorKind, Read},
    path::{Path, PathBuf},
};

use crate::{
    Backup, BackupEntry, BackupFile, Segment, StorageError,
    backup::{FILE_NAME, SEGMENTS_DIRECTORY, has_all},
    load_deletions, load_gaps, load_rules,
    manifest::Manifest,
    read_descriptions,
};

/// How much of a file is read at once.
const PART_BYTES: usize = 1024 * 1024;

/// What a check of a backup found.
#[derive(Debug)]
pub struct CheckedBackup {
    /// What the backup says about itself.
    pub backup: Backup,
    /// How many limits it has for some series, without those in descriptions.
    pub rules: usize,
    /// How many rollups it has.
    pub rollups: usize,
    /// How many deletions still apply to points in its segments.
    pub deletions: usize,
    /// How many descriptions of series it has.
    pub descriptions: usize,
    /// How many notes it has about points that can't be read, also of segments that it lacks for that reason.
    pub gaps: usize,
    /// How many of those are without a block: they say that the backup lacks a whole segment, or all points of a series
    /// in one, wherever the note is from. Notes of blocks are counted in [`Backup::damaged_blocks`] instead.
    pub segment_gaps: usize,
    /// The files that are not as they were when the backup was made, or that this build can't use. With any of
    /// them, a restore is refused.
    ///
    /// Blocks that were damaged before that are not among these, see [`Backup::damaged_blocks`].
    pub faults: Vec<BackupFault>,
}

impl CheckedBackup {
    /// Returns whether every file is as it was, so that the backup can be restored.
    #[must_use]
    pub const fn is_intact(&self) -> bool {
        self.faults.is_empty()
    }
}

/// A file of a backup that can't be used anymore.
#[derive(Debug)]
pub struct BackupFault {
    /// The file.
    pub path: PathBuf,
    /// What is wrong with it.
    pub reason: FaultReason,
}

impl fmt::Display for BackupFault {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // These errors name the file already.
        if let FaultReason::Unusable(error) = &self.reason {
            return error.fmt(formatter);
        }
        write!(formatter, "{} {}", self.path.display(), self.reason)
    }
}

/// What is wrong with a file of a backup.
#[derive(Debug)]
pub enum FaultReason {
    /// There is no file with this name.
    Missing,
    /// The file has another length.
    Length {
        /// How long it is.
        found: u64,
        /// How long it was.
        expected: u64,
    },
    /// The contents are not the same.
    Checksum,
    /// The file can't be read.
    Unreadable(io::Error),
    /// The file is as it was written, but this build can't use it. Most likely, a newer one made the backup.
    Unusable(StorageError),
}

impl fmt::Display for FaultReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => formatter.write_str("is missing"),
            Self::Length { found, expected } => {
                write!(formatter, "has {found} bytes instead of {expected}")
            }
            Self::Checksum => formatter.write_str("doesn't match its checksum"),
            Self::Unreadable(error) => write!(formatter, "can't be read: {error}"),
            Self::Unusable(error) => write!(formatter, "can't be used: {error}"),
        }
    }
}

/// Reads every file of a backup and compares it with the list in `BACKUP`. Nothing is changed.
///
/// Files that are not in the list are ignored.
///
/// # Errors
///
/// Returns [`StorageError::NoBackup`] if the directory has no file `BACKUP`, or another error if that file is
/// damaged, has an unsupported version, or can't be read. Whatever is wrong with other files is part of the
/// result.
pub fn check_backup(directory: &Path) -> Result<CheckedBackup, StorageError> {
    let backup = Backup::load(directory)?;
    let mut checked = CheckedBackup {
        backup,
        rules: 0,
        rollups: 0,
        deletions: 0,
        descriptions: 0,
        gaps: 0,
        segment_gaps: 0,
        faults: Vec::new(),
    };
    let mut buffer = vec![0; PART_BYTES];
    let mut manifest = None;
    let mut rollups = Vec::new();
    for entry in &checked.backup.files {
        let path = entry.file.path(directory);
        let found = compare(&path, entry, &mut buffer).and_then(|()| {
            match entry.file {
                BackupFile::Rules => {
                    let rules = load_rules(directory)?;
                    checked.rules = rules.limits.len();
                    rollups = rules.rollups;
                }
                BackupFile::Deletions => {
                    checked.deletions = load_deletions(directory)?.map_or(0, |found| found.len());
                }
                BackupFile::Descriptions => {
                    checked.descriptions = read_descriptions(directory)?.len();
                }
                BackupFile::Gaps => {
                    let notes = load_gaps(directory)?.1;
                    checked.gaps = notes.len();
                    checked.segment_gaps = notes.iter().filter(|note| note.block.is_none()).count();
                }
                BackupFile::Manifest => {
                    manifest = Manifest::load(&directory.join(SEGMENTS_DIRECTORY))?;
                }
                BackupFile::Segment(_) => drop(Segment::open(&path)?),
            }
            Ok(())
        });
        // A backup has one copy of each small file. Reading it would take a second copy that is newer, so one that is
        // there can't be from Nova, and the backup isn't used as long as it is.
        let second = crate::copies::second(&path);
        if let Err(reason) = found {
            checked.faults.push(BackupFault { path, reason });
        }
        if !matches!(entry.file, BackupFile::Segment(_)) && fs::symlink_metadata(&second).is_ok() {
            let problem = "a backup has one copy of each file, and this one isn't in its list";
            let reason = FaultReason::Unusable(StorageError::damaged(&second, problem));
            checked.faults.push(BackupFault {
                path: second,
                reason,
            });
        }
    }
    checked.rollups = rollups.iter().filter(|rollup| !rollup.is_removed).count();
    let problem = manifest.and_then(|manifest| {
        let has_rule = |number| rollups.iter().any(|rollup| rollup.number == number);
        if checked.is_intact() && !manifest.rollups.iter().all(|found| has_rule(found.number)) {
            return Some("it lacks the rule of a rollup");
        }
        difference(&checked.backup, manifest)
    });
    if let Some(problem) = problem {
        let path = directory.join(FILE_NAME);
        let reason = FaultReason::Unusable(StorageError::damaged(&path, problem));
        checked.faults.push(BackupFault { path, reason });
    }
    Ok(checked)
}

/// Returns how the list of files contradicts the manifest, or `None` if it doesn't.
fn difference(backup: &Backup, manifest: Manifest) -> Option<&'static str> {
    if !has_all(&backup.files, manifest.required) {
        return Some("it doesn't list a file that the manifest requires");
    }
    let listed = backup.files.iter().map(|entry| entry.file);
    let segments = listed.filter(|file| matches!(file, BackupFile::Segment(_)));
    let live = manifest.segments.into_iter().map(BackupFile::Segment);
    let has_same = segments.collect::<HashSet<_>>() == live.collect();
    (!has_same).then_some("it lists other segments than the manifest")
}

/// Returns an error unless a file has the length and the contents from the list. Only a regular file is read, since
/// anything else, such as a pipe or a device, can make reading wait or never end.
fn compare(path: &Path, entry: &BackupEntry, buffer: &mut [u8]) -> Result<(), FaultReason> {
    let (mut file, found) = match crate::files::open_regular_or_damaged(path, u64::MAX) {
        Ok(opened) => opened,
        Err(StorageError::Io { source, .. }) if source.kind() == ErrorKind::NotFound => {
            return Err(FaultReason::Missing);
        }
        Err(StorageError::Io { source, .. }) => return Err(FaultReason::Unreadable(source)),
        // Not a regular file: there is none with this name.
        Err(_) => return Err(FaultReason::Missing),
    };
    let expected = entry.bytes;
    if found != expected {
        return Err(FaultReason::Length { found, expected });
    }
    let mut hasher = crc32fast::Hasher::new();
    loop {
        match file.read(buffer) {
            Ok(0) => break,
            Ok(count) => hasher.update(&buffer[..count]),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(FaultReason::Unreadable(error)),
        }
    }
    if hasher.finalize() == entry.checksum {
        Ok(())
    } else {
        Err(FaultReason::Checksum)
    }
}

impl From<StorageError> for FaultReason {
    fn from(error: StorageError) -> Self {
        Self::Unusable(error)
    }
}
