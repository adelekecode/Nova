//! Atomic file publication, directory synchronization, and positional reads.

use std::{
    ffi::OsString,
    fs::{self, File},
    io::{self, BufWriter, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use nova_wal::sync;

use crate::{
    StorageError,
    watch::{Watched, on_disk},
};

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
    output: BufWriter<Watched<File>>,
    renamed: bool,
}

impl UnpublishedFile {
    pub fn create(path: PathBuf) -> Result<Self, StorageError> {
        let temporary = with_suffix(&path, TEMPORARY_SUFFIX);
        let file = on_disk(|| File::create(&temporary))
            .map_err(|error| StorageError::io(&temporary, error))?;
        Ok(Self {
            path,
            temporary,
            output: BufWriter::new(Watched(file)),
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

    /// Replaces the first bytes, which must have been written already. Nothing can be written after this.
    pub fn write_start(&mut self, bytes: &[u8]) -> Result<(), StorageError> {
        self.output
            .seek(SeekFrom::Start(0))
            .map_err(|error| StorageError::io(&self.temporary, error))?;
        self.write(bytes)
    }

    /// Makes the file durable under its final name, replacing any file already there.
    ///
    /// If this fails after the rename, the complete file is in place but might not survive a crash.
    pub fn publish(self) -> Result<(), StorageError> {
        self.publish_noting(&mut false)
    }

    /// Does the same, and sets `may_be_in_place` once the new file can be under its final name, which is from the
    /// moment the rename is tried. Nothing changes it before, also if this fails.
    pub fn publish_noting(mut self, may_be_in_place: &mut bool) -> Result<(), StorageError> {
        self.output
            .flush()
            .and_then(|()| on_disk(|| sync::file(&self.output.get_ref().0)))
            .map_err(|error| StorageError::io(&self.temporary, error))?;
        *may_be_in_place = true;
        on_disk(|| fs::rename(&self.temporary, &self.path))
            .map_err(|error| StorageError::io(&self.temporary, error))?;
        self.renamed = true;
        sync_parent(&self.path)
    }
}

impl Drop for UnpublishedFile {
    fn drop(&mut self) {
        if !self.renamed {
            // A leftover is harmless, so there is nothing to report.
            let _ = on_disk(|| fs::remove_file(&self.temporary));
        }
    }
}

pub(crate) fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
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
        let is_used = backup
            .try_exists()
            .map_err(|error| StorageError::io(&backup, error))?;
        if !is_used {
            if fs::hard_link(path, &backup).is_ok() {
                sync_parent(&backup)?;
            } else {
                copy(path, &backup)?;
            }
            return Ok(backup);
        }
        number += 1;
    }
}

/// Durably copies a file. The copy has its name only once it is complete.
pub(crate) fn copy(from: &Path, to: &Path) -> Result<(), StorageError> {
    // Opened first, so that nothing is created if this fails.
    let mut input = File::open(from).map_err(|error| StorageError::io(from, error))?;
    let mut output = UnpublishedFile::create(to.to_owned())?;
    io::copy(&mut input, &mut output.output).map_err(|error| StorageError::io(from, error))?;
    output.publish()
}

/// Makes new names in a file's directory durable.
pub fn sync_parent(path: &Path) -> Result<(), StorageError> {
    on_disk(|| sync::parent(path)).map_err(|error| StorageError::io(path, error))
}

/// How much space a disk has.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DiskSpace {
    /// Bytes that this process can still write, without what the system keeps for its administrator.
    pub free_bytes: u64,
    /// Size of the whole disk.
    pub size_bytes: u64,
}

/// Finds out how much space is left on the disk with a file or directory.
///
/// # Errors
///
/// Returns an error if the path doesn't exist or the disk doesn't answer.
#[cfg(unix)]
pub fn disk_space(path: &Path) -> io::Result<DiskSpace> {
    #[cfg(target_vendor = "apple")]
    let (block, free, size) = {
        // The function for other systems counts blocks in 32 bits here, which is wrong from 16 TiB on.
        let found = rustix::fs::statfs(path)?;
        (u64::from(found.f_bsize), found.f_bavail, found.f_blocks)
    };
    #[cfg(not(target_vendor = "apple"))]
    let (block, free, size) = {
        let found = rustix::fs::statvfs(path)?;
        (found.f_frsize, found.f_bavail, found.f_blocks)
    };
    Ok(DiskSpace {
        free_bytes: block.saturating_mul(free),
        size_bytes: block.saturating_mul(size),
    })
}

/// Always returns an error of the kind [`io::ErrorKind::Unsupported`], since there is no way to look.
#[cfg(not(unix))]
pub fn disk_space(_: &Path) -> io::Result<DiskSpace> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Fills a buffer from a position in a file. Concurrent reads of one file do not interfere.
#[cfg(unix)]
pub fn read_exact_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<()> {
    on_disk(|| std::os::unix::fs::FileExt::read_exact_at(file, buffer, offset))
}

/// Fills a buffer from a position in a file. Concurrent reads of one file do not interfere.
#[cfg(windows)]
pub fn read_exact_at(file: &File, mut buffer: &mut [u8], mut offset: u64) -> io::Result<()> {
    let _operation = crate::watch::operation();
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

    use super::{copy, disk_space, keep_original};

    #[cfg(unix)]
    #[test]
    fn a_disk_has_a_size_and_less_free_space() {
        let directory = tempdir().unwrap();
        let space = disk_space(directory.path()).unwrap();
        assert!(space.free_bytes > 0 && space.free_bytes < space.size_bytes);
        assert!(disk_space(&directory.path().join("missing")).is_err());
    }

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
    fn a_copy_is_complete_or_missing() {
        let directory = tempdir().unwrap();
        let [from, to, other] = ["a", "b", "c"].map(|name| directory.path().join(name));
        fs::write(&from, b"a").unwrap();
        // What a crash during an earlier attempt left.
        fs::write(directory.path().join("b.tmp"), b"longer").unwrap();
        copy(&from, &to).unwrap();
        assert_eq!(fs::read(&to).unwrap(), b"a");

        // A directory can be opened on some systems, but never copied.
        assert!(copy(directory.path(), &other).is_err());
        assert!(copy(&other, &other).is_err());
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
    }
}
