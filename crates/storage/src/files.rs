//! Atomic file publication, directory synchronization, and positional reads.

use std::{
    ffi::OsString,
    fs::{self, File},
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
};

use crate::StorageError;

/// Suffix of files that were never completed. Nothing reads them.
pub const TEMPORARY_SUFFIX: &str = ".tmp";

/// A file that appears under its final name only once it is complete and durable.
///
/// It is written under a temporary name, which is removed if the file is dropped unpublished. A
/// crash can leave the temporary file behind, but never a partial file under the final name.
#[derive(Debug)]
pub struct UnpublishedFile {
    path: PathBuf,
    temporary: PathBuf,
    output: BufWriter<File>,
    renamed: bool,
}

impl UnpublishedFile {
    pub fn create(path: PathBuf) -> Result<Self, StorageError> {
        let mut temporary = OsString::from(&path);
        temporary.push(TEMPORARY_SUFFIX);
        let temporary = PathBuf::from(temporary);
        let file = File::create(&temporary).map_err(|error| StorageError::io(&temporary, error))?;
        Ok(Self {
            path,
            temporary,
            output: BufWriter::new(file),
            renamed: false,
        })
    }

    /// The final name.
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn write(&mut self, bytes: &[u8]) -> Result<(), StorageError> {
        self.output
            .write_all(bytes)
            .map_err(|error| StorageError::io(&self.temporary, error))
    }

    /// Makes the file durable under its final name, replacing any file already there.
    ///
    /// If this fails after the rename, the complete file is in place but might not survive a crash.
    pub fn publish(mut self) -> Result<(), StorageError> {
        self.output
            .flush()
            .and_then(|()| self.output.get_ref().sync_all())
            .and_then(|()| fs::rename(&self.temporary, &self.path))
            .map_err(|error| StorageError::io(&self.temporary, error))?;
        self.renamed = true;
        sync_parent(&self.path)
    }
}

impl Drop for UnpublishedFile {
    fn drop(&mut self) {
        if !self.renamed {
            // A leftover is harmless, so there is nothing to report.
            let _ = fs::remove_file(&self.temporary);
        }
    }
}

/// Makes new names in a file's directory durable.
pub fn sync_parent(path: &Path) -> Result<(), StorageError> {
    #[cfg(unix)]
    {
        let parent = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| StorageError::io(parent, error))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Fills a buffer from a position in a file. Concurrent reads of one file do not interfere.
#[cfg(unix)]
pub fn read_exact_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buffer, offset)
}

/// Fills a buffer from a position in a file. Concurrent reads of one file do not interfere.
#[cfg(windows)]
pub fn read_exact_at(file: &File, mut buffer: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buffer.is_empty() {
        match std::os::windows::fs::FileExt::seek_read(file, buffer, offset) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => {
                buffer = &mut buffer[read..];
                offset += read as u64;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}
