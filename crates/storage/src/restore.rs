//! Writes the files of a database from a backup.

use std::{
    fs::File,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    sync::Arc,
};

use nova_wal::sync;

use crate::{
    BackupEntry, BackupFile, RequiredFiles, Segment, SegmentMerge, SegmentWriter, StorageError,
    backup::SEGMENTS_DIRECTORY,
    copies,
    files::{self, UnpublishedFile},
    manifest::{self, Manifest},
    segment_number, store,
};

/// How much of a file is copied at once.
const PART_BYTES: usize = 1024 * 1024;

/// Creates the files of a database from those of a backup, except for logs. The manifest comes last, so that nothing
/// before it can be taken for a database.
///
/// Segments keep their order, because later ones win. One that is written again gets a number that nothing in the backup
/// has.
#[derive(Debug)]
pub struct RestoreWriter {
    backup: PathBuf,
    directory: PathBuf,
    /// That of the backup.
    manifest: Manifest,
    /// The numbers of the new database.
    segments: Vec<u64>,
    next_number: u64,
    buffer: Vec<u8>,
}

impl RestoreWriter {
    /// Starts to restore a backup for which [`check_backup`](crate::check_backup) found no faults, in a directory
    /// that exists and has no database. New segments get at least the number `next_segment`.
    ///
    /// # Errors
    ///
    /// Returns an error if the list of segments can't be read, or the directory for them can't be created.
    pub fn start(backup: &Path, directory: &Path, next_segment: u64) -> Result<Self, StorageError> {
        let from = backup.join(SEGMENTS_DIRECTORY);
        let Some(manifest) = Manifest::load(&from)? else {
            let path = from.join(manifest::FILE_NAME);
            return Err(StorageError::io(&path, ErrorKind::NotFound.into()));
        };
        let segments = directory.join(SEGMENTS_DIRECTORY);
        sync::create_directory(&segments, manifest::FILE_NAME)
            .map_err(|error| StorageError::io(&segments, error))?;
        let highest = manifest.segments.iter().max();
        let next_number = highest
            .map_or(Some(0), |number| number.checked_add(1))
            .ok_or(StorageError::InvalidInput("segment numbers are used up"))?;
        Ok(Self {
            backup: backup.to_owned(),
            directory: directory.to_owned(),
            manifest,
            segments: Vec::new(),
            next_number: next_number.max(next_segment),
            buffer: vec![0; PART_BYTES],
        })
    }

    /// The numbers of the segments in the backup, oldest first. They have to be copied, written again, or left out in
    /// this order.
    #[must_use]
    pub fn numbers(&self) -> &[u64] {
        &self.manifest.segments
    }

    /// The first log that could have points which are missing in the segments of the backup.
    #[must_use]
    pub const fn first_log(&self) -> u64 {
        self.manifest.first_log
    }

    /// Copies a file as it is, but not the manifest. A small file gets its second copy as well.
    ///
    /// # Errors
    ///
    /// Returns an error if the file isn't as the list of the backup says, or if it can't be read or written.
    pub fn copy(&mut self, entry: &BackupEntry) -> Result<(), StorageError> {
        if entry.file == BackupFile::Manifest {
            return Err(StorageError::InvalidInput(
                "a restored database has a manifest of its own",
            ));
        }
        let from = entry.file.path(&self.backup);
        let on_error = |error| StorageError::io(&from, error);
        let mut input = File::open(&from).map_err(on_error)?;
        let mut output = UnpublishedFile::create(entry.file.path(&self.directory))?;
        let mut hasher = crc32fast::Hasher::new();
        loop {
            let count = match input.read(&mut self.buffer) {
                Ok(0) => break,
                Ok(count) => count,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(on_error(error)),
            };
            hasher.update(&self.buffer[..count]);
            output.write(&self.buffer[..count])?;
        }
        if hasher.finalize() != entry.checksum {
            return Err(StorageError::damaged(
                &from,
                "it isn't the same as a moment ago",
            ));
        }
        output.publish()?;
        if let BackupFile::Segment(number) = entry.file {
            self.segments.push(number);
        } else {
            // A backup has one copy of each small file, and a database two.
            let copied = entry.file.path(&self.directory);
            files::copy(&copied, &copies::second(&copied))?;
        }
        Ok(())
    }

    /// Starts to write a segment of the backup again, to leave out some of its points. See [`SegmentMerge::step`].
    ///
    /// # Errors
    ///
    /// Returns an error if the segment can't be opened or the new one can't be created.
    pub fn rewrite(&mut self, segment: &Arc<Segment>) -> Result<SegmentMerge, StorageError> {
        let number = self.next_number;
        self.next_number = number
            .checked_add(1)
            .ok_or(StorageError::InvalidInput("segment numbers are used up"))?;
        let name = store::segment_name(number);
        let path = self.directory.join(SEGMENTS_DIRECTORY).join(name);
        SegmentMerge::new(std::slice::from_ref(segment), SegmentWriter::create(path)?)
    }

    /// Adds a segment that was written again.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::InvalidInput`] if the segment isn't from [`RestoreWriter::rewrite`].
    pub fn add(&mut self, segment: &Segment) -> Result<(), StorageError> {
        let is_here = segment.path().parent() == Some(&self.directory.join(SEGMENTS_DIRECTORY));
        let number = segment_number(segment).filter(|_| is_here);
        self.segments.push(number.ok_or(StorageError::InvalidInput(
            "the segment belongs to another database",
        ))?);
        Ok(())
    }

    /// Writes the manifest. From then on, the directory has a database. It needs every file with limits and deletions
    /// that is there now.
    ///
    /// # Errors
    ///
    /// Returns an error if the manifest can't be written.
    pub fn finish(self, first_log: u64) -> Result<(), StorageError> {
        let manifest = Manifest {
            generation: self.manifest.generation.saturating_add(1),
            first_log,
            required: RequiredFiles::existing(&self.directory)?,
            segments: self.segments,
        };
        manifest.store(&self.directory.join(SEGMENTS_DIRECTORY))
    }
}
