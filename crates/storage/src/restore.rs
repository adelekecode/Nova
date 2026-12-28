//! Writes the files of a database from a backup.

use std::{
    io::{self, ErrorKind, Read},
    path::{Path, PathBuf},
    sync::Arc,
};

use nova_wal::sync;

use crate::{
    BackupEntry, BackupFile, RequiredFiles, RollupProgress, Segment, SegmentMerge, SegmentWriter,
    StorageError,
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
    /// The numbers that these have in the backup.
    sources: Vec<u64>,
    /// The number in the backup of the segment that is written again.
    rewritten: Option<u64>,
    next_number: u64,
    buffer: Vec<u8>,
    /// Whether segments that are checked become links to the backup's files, which needs no room for their data.
    links: bool,
}

impl RestoreWriter {
    /// Lets segments that are as the list of the backup says become links to the backup's files, where the file system
    /// can do that, instead of copies. Only for a backup that is in the same file system, that nothing changes, and that
    /// is deleted once the database is in place, such as a copy from a primary: a backup of a person's has to stay
    /// apart from the database.
    pub fn link_checked_segments(&mut self) {
        self.links = true;
    }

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
            sources: Vec::new(),
            rewritten: None,
            next_number: next_number.max(next_segment),
            buffer: vec![0; PART_BYTES],
            links: false,
        })
    }

    /// The numbers of the segments in the backup, oldest first. They have to be copied, written again, or left out in
    /// this order.
    #[must_use]
    pub fn numbers(&self) -> &[u64] {
        &self.manifest.segments
    }

    /// Returns the first log that could have points which are missing in the segments of a backup, without writing
    /// anything.
    ///
    /// # Errors
    ///
    /// Returns an error if the manifest of the backup can't be read.
    pub fn first_log_of(backup: &Path) -> Result<u64, StorageError> {
        let from = backup.join(SEGMENTS_DIRECTORY);
        match Manifest::load(&from)? {
            Some(manifest) => Ok(manifest.first_log),
            None => Err(StorageError::io(
                &from.join(manifest::FILE_NAME),
                ErrorKind::NotFound.into(),
            )),
        }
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
        self.copy_file(entry, true)
    }

    /// Copies a segment as it is, even if it isn't as the list of the backup says, so that `nova-server repair` can
    /// deal with what is damaged in it.
    ///
    /// # Errors
    ///
    /// Returns an error if it isn't a segment, or if it can't be read or written.
    pub fn copy_as_it_is(&mut self, entry: &BackupEntry) -> Result<(), StorageError> {
        if !matches!(entry.file, BackupFile::Segment(_)) {
            return Err(StorageError::InvalidInput(
                "only segments are copied with damage",
            ));
        }
        self.copy_file(entry, false)
    }

    fn copy_file(&mut self, entry: &BackupEntry, is_checked: bool) -> Result<(), StorageError> {
        if entry.file == BackupFile::Manifest {
            return Err(StorageError::InvalidInput(
                "a restored database has a manifest of its own",
            ));
        }
        let from = entry.file.path(&self.backup);
        let is_segment = matches!(entry.file, BackupFile::Segment(_));
        if self.links && is_checked && is_segment && self.link(entry, &from)? {
            return Ok(());
        }
        let on_error = |error| StorageError::io(&from, error);
        let mut input = files::Reads(files::open_regular_or_damaged(&from, u64::MAX)?.0);
        let mut output = UnpublishedFile::create(entry.file.path(&self.directory))?;
        let mut hasher = crc32fast::Hasher::new();
        let mut copy = |part: &[u8]| {
            hasher.update(part);
            output.write(part)
        };
        read_parts(&mut input, &mut self.buffer, &mut copy, on_error)?;
        if is_checked && hasher.finalize() != entry.checksum {
            return Err(StorageError::damaged(
                &from,
                "it isn't the same as a moment ago",
            ));
        }
        output.publish()?;
        if let BackupFile::Segment(number) = entry.file {
            self.segments.push(number);
            self.sources.push(number);
        } else {
            // A backup has one copy of each small file, and a database two.
            let copied = entry.file.path(&self.directory);
            files::copy(&copied, &copies::second(&copied))?;
        }
        Ok(())
    }

    /// Makes a segment a link to the backup's file, once all of that has been read and is as the list says. Returns
    /// `false` if the file system can't link it, so that it is copied instead.
    fn link(&mut self, entry: &BackupEntry, from: &Path) -> Result<bool, StorageError> {
        let on_error = |error| StorageError::io(from, error);
        let mut input = files::Reads(files::open_regular_or_damaged(from, u64::MAX)?.0);
        let mut hasher = crc32fast::Hasher::new();
        let mut add = |part: &[u8]| {
            hasher.update(part);
            Ok(())
        };
        read_parts(&mut input, &mut self.buffer, &mut add, on_error)?;
        if hasher.finalize() != entry.checksum {
            return Err(StorageError::damaged(
                from,
                "it isn't the same as a moment ago",
            ));
        }
        // What the backup received is durable, as it is complete. Only the new name has to be made so.
        let to = entry.file.path(&self.directory);
        if files::hard_link(from, &to).is_err() {
            return Ok(false);
        }
        files::sync_parent(&to)?;
        if let BackupFile::Segment(number) = entry.file {
            self.segments.push(number);
            self.sources.push(number);
        }
        Ok(true)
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
        self.rewritten = segment_number(segment);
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
        let (Some(number), Some(source)) = (number, self.rewritten.take()) else {
            return Err(StorageError::InvalidInput(
                "the segment belongs to another database",
            ));
        };
        self.segments.push(number);
        self.sources.push(source);
        Ok(())
    }

    /// Notes the time before which points were left out that a rollup would need to calculate a value again.
    pub fn freeze_rollup(&mut self, number: u64, frozen: i64) {
        let mut rollups = self.manifest.rollups.iter_mut();
        if let Some(rollup) = rollups.find(|rollup| rollup.number == number) {
            rollup.frozen = rollup.frozen.max(frozen);
        }
    }

    /// Forgets every rollup, because the rules that say what they calculate are lost. Their values stay as series.
    pub fn forget_rollups(&mut self) {
        self.manifest.rollups.clear();
    }

    /// Returns how far each rollup was in the backup. The segments that it is done with are the first of
    /// [`RestoreWriter::numbers`].
    #[must_use]
    pub fn rollups(&self) -> &[RollupProgress] {
        &self.manifest.rollups
    }

    /// Writes the manifest. From then on, the directory has a database. It needs every file with limits and deletions
    /// that is there now.
    ///
    /// # Errors
    ///
    /// Returns an error if the manifest can't be written, or if that of the backup has the highest generation.
    pub fn finish(mut self, first_log: u64) -> Result<(), StorageError> {
        for rollup in &mut self.manifest.rollups {
            // Some of the segments that it was done with can have been left out.
            let done = self.manifest.segments.iter().zip(0..rollup.done_segments);
            let kept = done.filter(|(number, _)| self.sources.contains(number));
            rollup.done_segments = kept.count() as u64;
        }
        let manifest = Manifest {
            generation: self.manifest.next_generation()?,
            first_log,
            required: RequiredFiles::existing(&self.directory)?,
            segments: self.segments,
            rollups: self.manifest.rollups,
        };
        manifest.store(&self.directory.join(SEGMENTS_DIRECTORY))
    }
}

/// Reads all of `input` into `buffer`, part by part, and hands each part to `each`. A read that was interrupted is
/// tried again, and any other error ends it.
fn read_parts(
    input: &mut impl Read,
    buffer: &mut [u8],
    each: &mut impl FnMut(&[u8]) -> Result<(), StorageError>,
    on_error: impl Fn(io::Error) -> StorageError,
) -> Result<(), StorageError> {
    loop {
        match input.read(buffer) {
            Ok(0) => return Ok(()),
            Ok(count) => each(&buffer[..count])?,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(on_error(error)),
        }
    }
}

#[cfg(test)]
mod read_tests {
    use std::{
        io::{self, ErrorKind, Read},
        path::Path,
    };

    use super::read_parts;
    use crate::StorageError;

    /// Gives these answers to reads in turn, and then the end of the file.
    struct Answers(Vec<io::Result<&'static [u8]>>);

    impl Read for Answers {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if self.0.is_empty() {
                return Ok(0);
            }
            let bytes = self.0.remove(0)?;
            buffer[..bytes.len()].copy_from_slice(bytes);
            Ok(bytes.len())
        }
    }

    fn read_all(answers: Vec<io::Result<&'static [u8]>>) -> Result<Vec<u8>, StorageError> {
        let mut read = Vec::new();
        let mut each = |part: &[u8]| {
            read.extend_from_slice(part);
            Ok(())
        };
        let on_error = |error| StorageError::io(Path::new("1.seg"), error);
        read_parts(&mut Answers(answers), &mut [0; 8], &mut each, on_error)?;
        Ok(read)
    }

    /// A signal can interrupt a read before it reads anything. That isn't a fault of the disk: the read is tried again,
    /// and nothing is lost or read twice. Any other error names the file.
    #[test]
    fn an_interrupted_read_is_tried_again_and_another_error_names_the_file() {
        let interrupted = || Err(io::Error::from(ErrorKind::Interrupted));
        let read = read_all(vec![Ok(b"abc"), interrupted(), interrupted(), Ok(b"de")]).unwrap();
        assert_eq!(read, b"abcde");

        let failed = Err(io::Error::from_raw_os_error(5));
        let error = read_all(vec![Ok(b"abc"), failed, Ok(b"de")]).unwrap_err();
        assert!(
            matches!(&error, StorageError::Io { path, .. } if path.ends_with("1.seg")),
            "{error}"
        );
    }
}
