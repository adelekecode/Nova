//! Writes the directory of a backup, which has its name only once everything in it is complete and durable.

use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, DirBuilder, File, OpenOptions, TryLockError},
    io, mem,
    path::{Path, PathBuf},
};

use nova_types::SeriesKey;
use nova_wal::sync;

use crate::{
    Backup, BackupEntry, BackupFile, CopiedSegment, DescriptionFile, Gap, RollupProgress, Segment,
    StorageError, StoredDeletion, StoredDescription, StoredRules,
    backup::{self, SEGMENTS_DIRECTORY},
    copies, damaged, deletions, descriptions,
    files::{TEMPORARY_SUFFIX, sync_parent},
    gaps,
    manifest::{self, Manifest, RequiredFiles},
    needs, position, rules, segment_copy, store, store_deletions, store_gaps,
    store_no_descriptions, store_rules,
    times::{self, SegmentTimes, Times},
};

/// Ends the name of a directory that is not a complete backup.
const PARTIAL_SUFFIX: &str = ".partial";
/// Whoever writes a backup has a lock on this file. Its name can't be that of a backup.
const LOCK_FILE_NAME: &str = ".lock";

/// What a backup says about the database, besides its files.
#[derive(Clone, Debug)]
pub struct BackupState {
    /// See [`Backup::timestamp`].
    pub timestamp: i64,
    /// See [`Backup::retention_ms`].
    pub retention_ms: u64,
    /// See [`Backup::version`].
    pub version: String,
    /// The generation of the store, see [`SegmentStore::generation`](crate::SegmentStore::generation).
    pub generation: u64,
    /// The log after all that the segments replace, see
    /// [`SegmentStore::first_log`](crate::SegmentStore::first_log).
    pub first_log: u64,
    /// The numbers of all segments in their order, see
    /// [`SegmentStore::numbers`](crate::SegmentStore::numbers).
    pub segments: Vec<u64>,
    /// The files without which the database must not be opened, see
    /// [`SegmentStore::required_files`](crate::SegmentStore::required_files).
    pub required: RequiredFiles,
    /// How far each rollup is, see [`SegmentStore::rollups`](crate::SegmentStore::rollups).
    pub rollups: Vec<RollupProgress>,
}

/// A backup that is being written. Dropping it removes everything that was written.
#[derive(Debug)]
pub struct BackupWriter {
    path: PathBuf,
    partial: PathBuf,
    files: Vec<BackupEntry>,
    points: u64,
    times: BTreeMap<u64, SegmentTimes>,
    left_out_segments: u64,
    descriptions: Option<DescriptionFile>,
    leftovers: Vec<PathBuf>,
    is_renamed: bool,
    /// How many segments had a part that the disk never read.
    unread_segments: u32,
    /// Released last, so that nobody else finds the directory before it is removed.
    _lock: File,
}

impl BackupWriter {
    /// Starts a backup with a name in the directory of all backups, and removes what interrupted ones left there.
    ///
    /// The directory of all backups has to exist. If it is missing, its disk is probably not mounted, and a new one
    /// would be on the wrong disk.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::InvalidInput`] if the name isn't allowed, [`StorageError::BackupRunning`] if another
    /// backup is being written, [`StorageError::BackupExists`] if there is one with this name, or another error if
    /// nothing can be created.
    pub fn start(directory: &Path, name: &str) -> Result<Self, StorageError> {
        check_name(name)?;
        let lock = lock(directory)?;
        let leftovers = remove_leftovers(directory)?;
        let path = Self::check_free(directory, name)?;
        let partial = directory.join(format!("{name}{PARTIAL_SUFFIX}"));
        let builder = &mut DirBuilder::new();
        // It has everything that is in the database.
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(builder, 0o700);
        builder
            .create(&partial)
            .map_err(|error| StorageError::io(&partial, error))?;
        let writer = Self {
            path,
            partial,
            files: Vec::new(),
            points: 0,
            times: BTreeMap::new(),
            left_out_segments: 0,
            descriptions: None,
            leftovers,
            is_renamed: false,
            unread_segments: 0,
            _lock: lock,
        };
        let segments = writer.partial.join(SEGMENTS_DIRECTORY);
        builder
            .create(&segments)
            .map_err(|error| StorageError::io(&segments, error))?;
        Ok(writer)
    }

    /// Returns where a backup with this name goes, if there can be one. This changes nothing.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::InvalidInput`] if the name isn't allowed, or [`StorageError::BackupExists`] if there is a
    /// backup with this name.
    pub fn check_free(directory: &Path, name: &str) -> Result<PathBuf, StorageError> {
        check_name(name)?;
        let path = directory.join(name);
        let exists = path
            .try_exists()
            .map_err(|error| StorageError::io(&path, error))?;
        if exists {
            return Err(StorageError::BackupExists(path));
        }
        Ok(path)
    }

    /// Returns how much room [`BackupWriter::start`] can make at most, by removing what interrupted backups left. What
    /// can't be read counts as nothing.
    #[must_use]
    pub fn leftover_bytes(directory: &Path) -> u64 {
        let entries = fs::read_dir(directory).into_iter().flatten().flatten();
        let is_partial = |entry: &fs::DirEntry| {
            let name = entry.file_name();
            name.to_str()
                .is_some_and(|name| name.ends_with(PARTIAL_SUFFIX))
        };
        let partial = entries.filter(is_partial);
        partial.map(|entry| bytes_in(&entry.path())).sum()
    }

    /// Returns directories of interrupted backups that could not be removed, or that have files which are not from
    /// Nova.
    #[must_use]
    pub fn leftovers(&self) -> &[PathBuf] {
        &self.leftovers
    }

    /// Copies a segment as [`copy_segment`](crate::copy_segment) does. The result is `None` if `go_on` said so, and the
    /// backup can only be dropped then. Once a few segments had a part that the disk never read, see
    /// [`Self::reads_again_only_once`], parts of others are read again only once, at once, so that a dying disk keeps
    /// the backup waiting for seconds and not for minutes.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`copy_segment`](crate::copy_segment).
    pub fn add_segment(
        &mut self,
        segment: &Segment,
        keep_from: impl Fn(&SeriesKey) -> i64,
        go_on: impl FnMut(u64) -> bool,
    ) -> Result<Option<CopiedSegment>, StorageError> {
        let pauses = if self.reads_again_only_once() {
            damaged::AT_START
        } else {
            segment_copy::PAUSES
        };
        let copied =
            segment_copy::copy_segment_with(segment, &self.partial, keep_from, go_on, pauses)?;
        if let Some(copied) = &copied {
            self.unread_segments += u32::from(copied.has_unread_part);
            self.files.push(copied.entry.clone());
            self.points += segment.points();
            let number = store::segment_number(segment);
            self.times.extend(number.zip(SegmentTimes::of(segment)));
        }
        Ok(copied)
    }

    /// Returns whether so many segments had a part that the disk never read that parts of others are read again only
    /// once, at once.
    #[must_use]
    pub const fn reads_again_only_once(&self) -> bool {
        self.unread_segments >= segment_copy::UNREAD_SEGMENTS
    }

    /// Writes the note with the lowest version of Nova that reads the files of the backup, if a later one than the first
    /// release is needed. It isn't in the list of files: like the note in a database, it is only a note, and a backup
    /// without it, or with a damaged one, can still be restored.
    ///
    /// # Errors
    ///
    /// Returns an error if it can't be written.
    pub fn add_note(&mut self, needed: needs::Version) -> Result<(), StorageError> {
        needs::note(&self.partial, needed)
            .map_err(|error| StorageError::io(&self.partial, error))?;
        Ok(())
    }

    /// Notes where the first log after the backup begins in the history of the database, for restores to a chosen
    /// moment. Like the note above, it isn't in the list of files: earlier builds ignore it.
    ///
    /// # Errors
    ///
    /// Returns an error if it can't be written.
    pub fn add_position(&mut self, start: &position::LogStart) -> Result<(), StorageError> {
        position::write(&self.partial, start)
            .map_err(|error| StorageError::io(&self.partial, error))
    }

    /// Stores the limits that operators have set. A database that requires its file of limits needs this even if there
    /// are none.
    ///
    /// # Errors
    ///
    /// Returns an error if they can't be written.
    pub fn add_rules(&mut self, rules: &StoredRules) -> Result<(), StorageError> {
        store_rules(&self.partial, rules)?;
        without_second(&rules::rules_path(&self.partial))?;
        self.list(BackupFile::Rules)
    }

    /// Stores the deletions that still apply to points in the segments. A database that requires its file of deletions
    /// needs this even if there are none.
    ///
    /// # Errors
    ///
    /// Returns an error if they can't be written.
    pub fn add_deletions(&mut self, deletions: &[StoredDeletion]) -> Result<(), StorageError> {
        store_deletions(&self.partial, deletions)?;
        without_second(&deletions::deletions_path(&self.partial))?;
        self.list(BackupFile::Deletions)
    }

    /// Stores notes about points that can't be read, also those of the `left_out` segments that the backup lacks for
    /// that reason, see [`Backup::left_out_segments`]. Only a backup with notes has the file, which makes it one of
    /// version 2.
    ///
    /// # Errors
    ///
    /// Returns an error if they can't be written, or if there are none.
    pub fn add_gaps(
        &mut self,
        generation: u64,
        notes: &[Gap],
        left_out: u64,
    ) -> Result<(), StorageError> {
        if notes.is_empty() {
            return Err(StorageError::InvalidInput(
                "a backup without notes of gaps has no file for them",
            ));
        }
        store_gaps(&self.partial, generation, notes)?;
        without_second(&gaps::gaps_path(&self.partial))?;
        self.left_out_segments = left_out;
        self.list(BackupFile::Gaps)
    }

    /// Stores descriptions of series, after those of earlier calls. A database that requires its file of descriptions
    /// needs this even if there are none.
    ///
    /// # Errors
    ///
    /// Returns an error if they can't be written. The backup can only be dropped then.
    pub fn add_descriptions(
        &mut self,
        mut descriptions: &[StoredDescription],
    ) -> Result<(), StorageError> {
        let file = match &mut self.descriptions {
            Some(file) => file,
            none => {
                store_no_descriptions(&self.partial)?;
                none.insert(DescriptionFile::open(&self.partial)?.0)
            }
        };
        while !descriptions.is_empty() {
            let count = file.add(descriptions)?;
            descriptions = &descriptions[count..];
        }
        Ok(())
    }

    /// Writes the manifest and the list of files, and gives the directory its name.
    ///
    /// # Errors
    ///
    /// Returns an error if the segments in `state` are not those that were added, if a required file was not added,
    /// or if something can't be written. There is no backup then, unless only the last step failed: it is complete
    /// then, but might not survive a loss of power.
    pub fn finish(mut self, state: BackupState) -> Result<Backup, StorageError> {
        let added = self.files.iter().filter_map(|entry| match entry.file {
            BackupFile::Segment(number) => Some(number),
            _ => None,
        });
        let added: HashSet<_> = added.collect();
        if added != state.segments.iter().copied().collect() {
            return Err(StorageError::InvalidInput(
                "the backup has other segments than the database",
            ));
        }
        if self.descriptions.take().is_some() {
            without_second(&descriptions::descriptions_path(&self.partial))?;
            self.list(BackupFile::Descriptions)?;
        }
        if !backup::has_all(&self.files, state.required) {
            return Err(StorageError::InvalidInput(
                "the backup lacks a file that the database requires",
            ));
        }
        let manifest = Manifest {
            generation: state.generation,
            first_log: state.first_log,
            segments: state.segments,
            required: state.required,
            rollups: state.rollups,
        };
        let segments = self.partial.join(SEGMENTS_DIRECTORY);
        // Not in the list of files, like the note of the version. A backup is intact without it.
        let times = Times {
            generation: manifest.generation,
            next_number: manifest
                .segments
                .iter()
                .max()
                .map_or(0, |number| number.saturating_add(1)),
            segments: mem::take(&mut self.times),
        };
        times.store_durably(&segments)?;
        manifest.store(&segments)?;
        without_second(&segments.join(manifest::FILE_NAME))?;
        self.list(BackupFile::Manifest)?;
        let backup = Backup {
            timestamp: state.timestamp,
            retention_ms: state.retention_ms,
            version: state.version,
            points: self.points,
            files: mem::take(&mut self.files),
            left_out_segments: self.left_out_segments,
        };
        // This also makes the name of the directory with the segments durable.
        backup.store(&self.partial)?;
        fs::rename(&self.partial, &self.path)
            .map_err(|error| StorageError::io(&self.partial, error))?;
        self.is_renamed = true;
        sync_parent(&self.path)?;
        Ok(backup)
    }

    /// Adds a file that is complete to the list.
    fn list(&mut self, file: BackupFile) -> Result<(), StorageError> {
        let path = file.path(&self.partial);
        let contents = fs::read(&path).map_err(|error| StorageError::io(&path, error))?;
        self.files.push(BackupEntry {
            file,
            bytes: contents.len() as u64,
            checksum: crc32fast::hash(&contents),
            damaged_blocks: 0,
        });
        Ok(())
    }
}

impl Drop for BackupWriter {
    fn drop(&mut self) {
        if !self.is_renamed {
            // Windows can't remove files that are open.
            self.descriptions = None;
            // Otherwise, the next backup does this.
            let _ = remove_partial(&self.partial);
        }
    }
}

/// Returns an error unless this can be the name of a backup. It must not lead to another directory, or look like the
/// name of something else here.
/// Returns whether a backup can have a name. One that is incomplete has another kind of name.
#[must_use]
pub fn is_backup_name(name: &str) -> bool {
    let is_allowed = |byte: u8| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte);
    let partial = PARTIAL_SUFFIX.as_bytes();
    // Some file systems don't distinguish upper and lower case.
    let is_partial = name
        .as_bytes()
        .last_chunk::<{ PARTIAL_SUFFIX.len() }>()
        .is_some_and(|end| end.eq_ignore_ascii_case(partial));
    !name.is_empty() && name.bytes().all(is_allowed) && !name.starts_with('.') && !is_partial
}

fn check_name(name: &str) -> Result<(), StorageError> {
    if !is_backup_name(name) {
        return Err(StorageError::InvalidInput(
            "the name of a backup can have letters, digits, `-`, `_`, and `.`, but can't start with a dot or end \
             with `.partial`",
        ));
    }
    Ok(())
}

/// Returns the size of all files in a directory and those in it. Links aren't followed, and what can't be read counts as
/// nothing.
#[must_use]
pub fn bytes_in(directory: &Path) -> u64 {
    let entries = fs::read_dir(directory).into_iter().flatten().flatten();
    let bytes = |entry: fs::DirEntry| match entry.metadata() {
        Ok(metadata) if metadata.is_dir() => bytes_in(&entry.path()),
        Ok(metadata) if metadata.is_file() => metadata.len(),
        _ => 0,
    };
    entries.map(bytes).sum()
}

/// The system releases the lock when the file is closed, also after a crash.
fn lock(directory: &Path) -> Result<File, StorageError> {
    let path = directory.join(LOCK_FILE_NAME);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|error| StorageError::io(&path, error))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(StorageError::BackupRunning(directory.to_owned())),
        Err(TryLockError::Error(error)) => Err(StorageError::io(&path, error)),
    }
}

/// Removes the directories of interrupted backups, and returns those that stay.
fn remove_leftovers(directory: &Path) -> Result<Vec<PathBuf>, StorageError> {
    let read_error = |error| StorageError::io(directory, error);
    let mut kept = Vec::new();
    for entry in fs::read_dir(directory).map_err(read_error)? {
        let entry = entry.map_err(read_error)?;
        let name = entry.file_name();
        let is_partial = name
            .to_str()
            .and_then(|name| name.strip_suffix(PARTIAL_SUFFIX))
            .is_some_and(|name| check_name(name).is_ok());
        // Links are never followed.
        let is_directory = entry.file_type().map_err(read_error)?.is_dir();
        if is_partial && is_directory && !matches!(remove_partial(&entry.path()), Ok(true)) {
            kept.push(entry.path());
        }
    }
    Ok(kept)
}

/// Removes the directory of a backup that isn't complete. If it has anything that isn't from Nova, nothing is removed,
/// and the result is `false`.
fn remove_partial(partial: &Path) -> io::Result<bool> {
    let segments = partial.join(SEGMENTS_DIRECTORY);
    let mut files = Vec::new();
    let mut has_segments = false;
    for entry in fs::read_dir(partial)? {
        let entry = entry?;
        if entry.file_name() == SEGMENTS_DIRECTORY && entry.file_type()?.is_dir() {
            has_segments = true;
        } else if is_file_of(&entry, |name| {
            let others = [
                rules::FILE_NAME,
                deletions::FILE_NAME,
                descriptions::FILE_NAME,
                gaps::FILE_NAME,
                needs::FILE_NAME,
                position::FILE_NAME,
            ];
            // The notes are written under another name first.
            let name = name.strip_suffix(".new").unwrap_or(name);
            name == backup::FILE_NAME || others.contains(&name)
        })? {
            files.push(entry.path());
        } else {
            return Ok(false);
        }
    }
    if has_segments {
        for entry in fs::read_dir(&segments)? {
            let entry = entry?;
            let is_ours = |name: &str| {
                name == manifest::FILE_NAME
                    || name == times::FILE_NAME
                    || store::parse_segment_name(name).is_some()
            };
            if !is_file_of(&entry, is_ours)? {
                return Ok(false);
            }
            files.push(entry.path());
        }
    }
    for file in files {
        fs::remove_file(file)?;
    }
    if has_segments {
        fs::remove_dir(segments)?;
    }
    fs::remove_dir(partial)?;
    sync::parent(partial)?;
    Ok(true)
}

/// Removes the second copy of a file. A backup has one, and a restored database writes the other one at its first
/// start.
fn without_second(path: &Path) -> Result<(), StorageError> {
    let second = copies::second(path);
    match fs::remove_file(&second) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            Err(StorageError::io(&second, error))
        }
        _ => Ok(()),
    }
}

/// Returns whether a file has a name that Nova uses, or had before it was complete. A second copy counts.
fn is_file_of(entry: &fs::DirEntry, is_ours: impl Fn(&str) -> bool) -> io::Result<bool> {
    let name = entry.file_name();
    let is_ours = name.to_str().is_some_and(|name| {
        let name = name.strip_suffix(TEMPORARY_SUFFIX).unwrap_or(name);
        is_ours(name.strip_suffix(copies::SECOND_SUFFIX).unwrap_or(name))
    });
    Ok(is_ours && entry.file_type()?.is_file())
}
