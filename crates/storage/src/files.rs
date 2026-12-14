//! Atomic file publication, directory synchronization, and positional reads.

use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, ErrorKind, Write},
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
        let temporary = with_suffix(&path, TEMPORARY_SUFFIX);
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

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(suffix);
    name.into()
}

/// Durably gives a file a second name that is not in use yet and that nothing reads or deletes, and
/// returns it. The file is copied only where the filesystem doesn't support that.
pub fn keep_original(path: &Path) -> Result<PathBuf, StorageError> {
    let mut number = 1;
    loop {
        let backup = with_suffix(path, &format!(".damaged-{number}"));
        let kept = match fs::hard_link(path, &backup) {
            Err(error) if error.kind() != ErrorKind::AlreadyExists => copy_new(path, &backup),
            result => result,
        };
        match kept {
            Ok(()) => {
                sync_parent(&backup)?;
                return Ok(backup);
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => number += 1,
            Err(error) => return Err(StorageError::io(&backup, error)),
        }
    }
}

/// Copies a file without ever replacing an existing one.
fn copy_new(from: &Path, to: &Path) -> io::Result<()> {
    // Opened first, so that nothing is created if this fails.
    let mut input = File::open(from)?;
    let mut output = OpenOptions::new().write(true).create_new(true).open(to)?;
    let copied = io::copy(&mut input, &mut output).and_then(|_| output.sync_all());
    if copied.is_err() {
        // What is left is not a copy.
        let _ = fs::remove_file(to);
    }
    copied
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

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::{copy_new, keep_original};

    #[test]
    fn originals_are_kept_under_names_that_are_free() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("1.seg");
        assert!(keep_original(&path).is_err());
        for number in 1..3 {
            fs::write(&path, [number]).unwrap();
            let backup = keep_original(&path).unwrap();
            assert!(backup.ends_with(format!("1.seg.damaged-{number}")));
            assert_eq!(fs::read(&backup).unwrap(), [number]);
            fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn a_copy_never_replaces_a_file_or_stays_incomplete() {
        let directory = tempdir().unwrap();
        let [from, to, other] = ["a", "b", "c"].map(|name| directory.path().join(name));
        fs::write(&from, b"a").unwrap();
        copy_new(&from, &to).unwrap();
        fs::write(&from, b"changed").unwrap();
        assert!(copy_new(&from, &to).is_err());
        assert_eq!(fs::read(&to).unwrap(), b"a");

        // A directory can be opened on some systems, but never copied.
        assert!(copy_new(directory.path(), &other).is_err());
        assert!(!other.exists());
    }
}
