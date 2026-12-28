//! Files without which a database must not be opened, because it would show or delete the wrong points.

use std::{
    fmt,
    fs::File,
    path::{Path, PathBuf},
};

use nova_storage::{
    RequiredFiles, SegmentStore, StoredRules, deletions_path, descriptions_path, gaps_path,
    load_rules, rules_path, store_no_descriptions, store_rules,
};
use nova_types::Retention;

use crate::{EngineError, SEGMENTS_DIRECTORY_NAME, segments::lock_existing};

/// Makes sure that a database has every file that its manifest needs, without changing anything. Returns those
/// of all files of this kind that it has.
pub fn check(directory: &Path) -> Result<RequiredFiles, EngineError> {
    let required = SegmentStore::read_required_files(&directory.join(SEGMENTS_DIRECTORY_NAME))?;
    let existing = RequiredFiles::existing(directory)?;
    let is_missing = |file| required.contains(file) && !existing.contains(file);
    if is_missing(RequiredFiles::DELETIONS) {
        return Err(EngineError::MissingDeletions(deletions_path(directory)));
    }
    if is_missing(RequiredFiles::GAPS) {
        return Err(EngineError::MissingGaps(gaps_path(directory)));
    }
    for file in [LimitFile::Rules, LimitFile::Descriptions] {
        if is_missing(file.required()) {
            return Err(file.missing(directory));
        }
    }
    Ok(existing)
}

/// A file with limits that clients set.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LimitFile {
    /// `RULES`, with the limits for several series.
    Rules,
    /// `DESCRIPTIONS`, with the limits and labels that series were created with.
    Descriptions,
}

impl LimitFile {
    const fn required(self) -> RequiredFiles {
        match self {
            Self::Rules => RequiredFiles::RULES,
            Self::Descriptions => RequiredFiles::DESCRIPTIONS,
        }
    }

    fn missing(self, directory: &Path) -> EngineError {
        match self {
            Self::Rules => EngineError::MissingRules(rules_path(directory)),
            Self::Descriptions => EngineError::MissingDescriptions(descriptions_path(directory)),
        }
    }
}

impl fmt::Display for LimitFile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Rules => "RULES",
            Self::Descriptions => "DESCRIPTIONS",
        })
    }
}

/// A file with limits that a closed database needs, but doesn't have. The database stays closed for as long as this
/// exists.
#[derive(Debug)]
pub struct MissingFile {
    directory: PathBuf,
    file: LimitFile,
    _lock: File,
}

/// Returns a file if a closed database needs it and it doesn't exist. A damaged one exists.
///
/// # Errors
///
/// Returns [`EngineError::DataDirectoryLocked`] while an engine has the directory open, or another error if there is
/// no database or its manifest can't be read.
pub fn find_missing(
    data_directory: impl AsRef<Path>,
    file: LimitFile,
) -> Result<Option<MissingFile>, EngineError> {
    let directory = data_directory.as_ref();
    let (segments, lock) = lock_existing(directory)?;
    let is_needed = SegmentStore::read_required_files(&segments)?.contains(file.required());
    let exists = RequiredFiles::existing(directory)?.contains(file.required());
    Ok((is_needed && !exists).then(|| MissingFile {
        directory: directory.to_owned(),
        file,
        _lock: lock,
    }))
}

impl MissingFile {
    /// Returns the limit of the series that no other one applies to once the file was given up, where `setting` is
    /// [`EngineOptions::retention`](crate::EngineOptions::retention).
    ///
    /// # Errors
    ///
    /// Returns an error if the rules are needed for this and can't be read.
    pub fn default_retention(&self, setting: Option<Retention>) -> Result<Retention, EngineError> {
        let stored = || match self.file {
            LimitFile::Rules => Ok(None),
            LimitFile::Descriptions => load_rules(&self.directory).map(|rules| rules.default_ms),
        };
        Ok(match setting {
            Some(retention) => retention,
            None => stored()?.map_or(Retention::FOREVER, Retention::from_millis),
        })
    }

    /// Returns how many rollups are given up with the file, as far as the manifest knows. Only `RULES` has their names.
    ///
    /// # Errors
    ///
    /// Returns an error if the manifest can't be read.
    pub fn rollups(&self) -> Result<usize, EngineError> {
        Ok(match self.file {
            LimitFile::Rules => {
                SegmentStore::count_rollups(&self.directory.join(SEGMENTS_DIRECTORY_NAME))?
            }
            LimitFile::Descriptions => 0,
        })
    }

    /// Creates the file without anything in it, so that the database can be opened again. All limits that were in the
    /// lost one are given up, so that points can be deleted that it would have kept. Without `RULES`, so are the rollups.
    /// Their values stay as series.
    ///
    /// # Errors
    ///
    /// Returns an error if a file can't be written. The database then still needs it, or has it already.
    pub fn give_up(self) -> Result<(), EngineError> {
        match self.file {
            LimitFile::Rules => {
                // First, so that the file is still missing if this ends in between, and can be given up again.
                SegmentStore::forget_rollups(&self.directory.join(SEGMENTS_DIRECTORY_NAME))?;
                store_rules(&self.directory, &StoredRules::default())?;
            }
            LimitFile::Descriptions => store_no_descriptions(&self.directory)?,
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
