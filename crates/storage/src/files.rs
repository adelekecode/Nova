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

/// After how many bytes a file is synchronized while it is written.
///
/// Otherwise the system can keep a gigabyte in memory until the end. Synchronizing the log then has to wait until a slow
/// disk has written all of that, and writes wait for the log.
const PART_BYTES: usize = 4 << 20;

/// After how many bytes of a part the system is asked to start writing them to the disk, without waiting.
///
/// Otherwise all of a part reaches the disk at once when it is synchronized, and a synchronization of the log that comes
/// just after it waits for all of it: 4 MiB take 34 ms at 125 MB/s. A part is a whole number of pieces. Only Linux does
/// something with the request. The model in `slow_disk_model.rs` shows shorter waits, but what a real Linux disk gains
/// is not measured yet.
const PIECE_BYTES: usize = 512 << 10;

/// A file that appears under its final name only once it is complete and durable.
///
/// It is written under a temporary name, which is removed if the file is dropped unpublished. A
/// crash can leave the temporary file behind, but never a partial file under the final name.
#[derive(Debug)]
pub struct UnpublishedFile {
    path: PathBuf,
    temporary: PathBuf,
    output: BufWriter<Watched<File>>,
    /// Bytes written since the file was last synchronized.
    unsynced: usize,
    /// Where the next byte goes.
    position: u64,
    renamed: bool,
}

impl UnpublishedFile {
    pub fn create(path: PathBuf) -> Result<Self, StorageError> {
        let temporary = with_suffix(&path, TEMPORARY_SUFFIX);
        // One that a crash left behind is replaced, and a link of that name isn't followed.
        let file = on_disk(|| sync::create_replacing(&temporary))
            .map_err(|error| StorageError::io(&temporary, error))?;
        Ok(Self {
            path,
            temporary,
            output: BufWriter::new(Watched(file)),
            unsynced: 0,
            position: 0,
            renamed: false,
        })
    }

    /// The final name.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Adds bytes, and synchronizes each part of a large file once it is complete.
    ///
    /// If this fails, the file can only be dropped. A later synchronization could succeed although bytes are missing.
    /// Each step on the disk is an operation of its own, so a large file on a slow disk doesn't look like a disk that
    /// hangs.
    pub fn write(&mut self, bytes: &[u8]) -> Result<(), StorageError> {
        self.write_parts(bytes)
            .map_err(|error| StorageError::io(&self.temporary, error))
    }

    fn write_parts(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        loop {
            let room = PIECE_BYTES - self.unsynced % PIECE_BYTES;
            if bytes.len() < room {
                break;
            }
            let (piece, rest) = bytes.split_at(room);
            self.output.write_all(piece)?;
            self.output.flush()?;
            self.unsynced += piece.len();
            self.position += piece.len() as u64;
            let file = &self.output.get_ref().0;
            if self.unsynced == PART_BYTES {
                on_disk(|| sync::file(file))?;
                self.unsynced = 0;
            } else {
                let start = self.position.saturating_sub(PIECE_BYTES as u64);
                on_disk(|| sync::start_write_back(file, start, PIECE_BYTES as u64));
            }
            bytes = rest;
        }
        self.unsynced += bytes.len();
        self.position += bytes.len() as u64;
        self.output.write_all(bytes)
    }

    /// Replaces the first bytes, which must have been written already. Nothing can be written after this.
    pub fn write_start(&mut self, bytes: &[u8]) -> Result<(), StorageError> {
        self.output
            .seek(SeekFrom::Start(0))
            .map_err(|error| StorageError::io(&self.temporary, error))?;
        self.position = 0;
        self.write(bytes)
    }

    /// Makes the file durable under its final name, replacing any file already there.
    ///
    /// If this fails after the rename, the complete file is in place but might not survive a crash.
    pub fn publish(self) -> Result<(), StorageError> {
        self.publish_noting(&mut false)
    }

    /// Gives the file its final name without waiting for the disk. After a loss of power, the file can be the one from
    /// before, or have anything in it. Only for one that says whether it is intact, and that can be missing.
    pub fn publish_without_sync(mut self) -> Result<(), StorageError> {
        self.output
            .flush()
            .and_then(|()| on_disk(|| fs::rename(&self.temporary, &self.path)))
            .inspect(|()| sync::step(&self.path))
            .map_err(|error| StorageError::io(&self.temporary, error))?;
        self.renamed = true;
        Ok(())
    }

    /// Does the same as [`UnpublishedFile::publish`], and sets `may_be_in_place` once the new file can be under its final name, which is from the
    /// moment the rename is tried. Nothing changes it before, also if this fails.
    pub fn publish_noting(mut self, may_be_in_place: &mut bool) -> Result<(), StorageError> {
        self.output
            .flush()
            .and_then(|()| on_disk(|| sync::file(&self.output.get_ref().0)))
            .map_err(|error| StorageError::io(&self.temporary, error))?;
        *may_be_in_place = true;
        on_disk(|| fs::rename(&self.temporary, &self.path))
            .inspect(|()| sync::step(&self.path))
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
    keep_as(path, "damaged")
}

/// Does the same as [`keep_original`], with another word at the end of the name. A second name that already is the file,
/// or a complete copy of it, is used again, so that repeating this after a later step failed adds no files.
pub fn keep_as(path: &Path, word: &str) -> Result<PathBuf, StorageError> {
    let mut number = 1;
    loop {
        let backup = with_suffix(path, &format!(".{word}-{number}"));
        let is_used = backup
            .try_exists()
            .map_err(|error| StorageError::io(&backup, error))?;
        if is_used && is_same_file(path, &backup)? {
            sync_parent(&backup)?;
            return Ok(backup);
        }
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

/// Returns whether two names are of the same file, or of files with the same bytes.
fn is_same_file(one: &Path, other: &Path) -> Result<bool, StorageError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let first = fs::metadata(one).map_err(|error| StorageError::io(one, error))?;
        let second = fs::metadata(other).map_err(|error| StorageError::io(other, error))?;
        if (first.dev(), first.ino()) == (second.dev(), second.ino()) {
            return Ok(true);
        }
        if first.len() != second.len() {
            return Ok(false);
        }
    }
    let open = |path: &Path| {
        File::open(path)
            .map(|file| io::BufReader::new(Reads(file)))
            .map_err(|error| StorageError::io(path, error))
    };
    let (mut first, mut second) = (open(one)?, open(other)?);
    loop {
        let (left, right) = (
            io::BufRead::fill_buf(&mut first).map_err(|error| StorageError::io(one, error))?,
            io::BufRead::fill_buf(&mut second).map_err(|error| StorageError::io(other, error))?,
        );
        let length = left.len().min(right.len());
        if left[..length] != right[..length] {
            return Ok(false);
        }
        if length == 0 {
            return Ok(left.is_empty() && right.is_empty());
        }
        io::BufRead::consume(&mut first, length);
        io::BufRead::consume(&mut second, length);
    }
}

/// Durably copies a file. The copy has its name only once it is complete.
pub(crate) fn copy(from: &Path, to: &Path) -> Result<(), StorageError> {
    // Opened first, so that nothing is created if this fails.
    let input = File::open(from).map_err(|error| StorageError::io(from, error))?;
    let mut output = UnpublishedFile::create(to.to_owned())?;
    io::copy(&mut Reads(input), &mut output.output)
        .map_err(|error| StorageError::io(from, error))?;
    output.publish()
}

#[cfg(any(test, feature = "test-hooks"))]
thread_local! {
    static NO_LINKS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Makes hard links fail on this thread while `no_links` is set, as on a file system that has none.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub fn pretend_no_links(no_links: bool) {
    NO_LINKS.with(|cell| cell.set(no_links));
}

/// Gives a file a second name, as a hard link.
pub(crate) fn hard_link(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(any(test, feature = "test-hooks"))]
    if NO_LINKS.with(std::cell::Cell::get) {
        return Err(io::Error::from(io::ErrorKind::Unsupported));
    }
    on_disk(|| fs::hard_link(from, to))?;
    sync::step(to);
    Ok(())
}

/// The name of the file that [`can_link_in`] tries a link with.
pub const LINK_TEST_NAME: &str = "LINK-TEST";

/// Returns whether the file system of a directory gives a file a second name, as a hard link. Tries it with an empty
/// file, which it deletes again.
#[must_use]
pub fn can_link_in(directory: &Path) -> bool {
    let file = directory.join(LINK_TEST_NAME);
    let link = with_suffix(&file, ".2");
    // What a crash in the middle left.
    let _ = fs::remove_file(&link);
    let linked = on_disk(|| sync::create_replacing(&file)).and_then(|_| hard_link(&file, &link));
    let _ = fs::remove_file(&link);
    let _ = fs::remove_file(&file);
    linked.is_ok()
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
    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(space) = pretended_space(path) {
        return Ok(space);
    }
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

/// Disks that tests pretend to have, by the directories on them.
#[cfg(any(test, feature = "test-hooks"))]
static PRETENDED: std::sync::Mutex<Vec<(std::path::PathBuf, DiskSpace)>> =
    std::sync::Mutex::new(Vec::new());

/// Makes [`disk_space`] tell `space` for `directory` and everything in it, or the truth again for `None`. Tests that run
/// at once each pretend for their own directory.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub fn pretend_disk_space(directory: &Path, space: Option<DiskSpace>) {
    let mut pretended = PRETENDED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    pretended.retain(|(path, _)| path != directory);
    if let Some(space) = space {
        pretended.push((directory.to_owned(), space));
    }
}

#[cfg(any(test, feature = "test-hooks"))]
fn pretended_space(path: &Path) -> Option<DiskSpace> {
    let pretended = PRETENDED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    pretended
        .iter()
        .find(|(directory, _)| path.starts_with(directory))
        .map(|(_, space)| *space)
}

/// Always returns an error of the kind [`io::ErrorKind::Unsupported`], since there is no way to look.
#[cfg(not(unix))]
pub fn disk_space(_: &Path) -> io::Result<DiskSpace> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Why a file isn't read, which says that it can't be what it should.
#[derive(Debug)]
struct NotReadWhole(&'static str);

impl std::fmt::Display for NotReadWhole {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for NotReadWhole {}

/// Reads a whole file, once it is known to be a regular file of at most `max_bytes`. Anything else, such as a device, a
/// pipe, or a link to one, can give any number of bytes or make reading wait, so it is refused before anything is read.
/// So is a file that is too long, and reading stops one byte after the limit if it grows meanwhile.
///
/// # Errors
///
/// Returns an error of the kind [`io::ErrorKind::InvalidData`] for a file that isn't regular or is too long, and any
/// error opening or reading it.
pub fn read_whole(path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    read_whole_after(path, max_bytes, |_| ())
}

fn refused(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, NotReadWhole(reason))
}

/// Opens a file to read it, once it is known to be a regular file of at most `max_bytes`, and returns it with its
/// length.
fn open_regular(path: &Path, max_bytes: u64) -> io::Result<(File, u64)> {
    // Opening a pipe would wait for something to write to it.
    #[cfg(unix)]
    let file = {
        use rustix::fs::{Mode, OFlags};
        let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC;
        File::from(rustix::fs::open(path, flags, Mode::empty())?)
    };
    #[cfg(not(unix))]
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(refused("is not a regular file"));
    }
    if metadata.len() > max_bytes {
        return Err(refused("file is too long"));
    }
    Ok((file, metadata.len()))
}

/// Like [`open_regular`], but a file that can't be what it should is damaged.
pub(crate) fn open_regular_or_damaged(
    path: &Path,
    max_bytes: u64,
) -> Result<(File, u64), StorageError> {
    open_regular(path, max_bytes).map_err(|error| as_damage(path, error))
}

/// Like [`read_whole`], with `prepare` called first with the open file.
fn read_whole_after(
    path: &Path,
    max_bytes: u64,
    prepare: impl FnOnce(&File),
) -> io::Result<Vec<u8>> {
    let (file, len) = open_regular(path, max_bytes)?;
    prepare(&file);
    let mut bytes = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    io::Read::read_to_end(
        &mut io::Read::take(Reads(file), max_bytes.saturating_add(1)),
        &mut bytes,
    )?;
    if bytes.len() as u64 > max_bytes {
        return Err(refused("file is too long"));
    }
    Ok(bytes)
}

/// Like [`read_whole`], but a file that isn't read because it can't be what it should is damaged. `prepare` is called
/// first with the open file.
pub(crate) fn read_whole_or_damaged(
    path: &Path,
    max_bytes: u64,
    prepare: impl FnOnce(&File),
) -> Result<Vec<u8>, StorageError> {
    read_whole_after(path, max_bytes, prepare).map_err(|error| as_damage(path, error))
}

/// Returns an error of opening or reading a file as damage if it says that the file can't be what it should.
fn as_damage(path: &Path, error: io::Error) -> StorageError {
    match error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<NotReadWhole>())
    {
        Some(NotReadWhole(reason)) => StorageError::damaged(path, reason),
        None => StorageError::io(path, error),
    }
}

/// Fills a buffer from a position in a file. Concurrent reads of one file do not interfere.
#[cfg(unix)]
pub fn read_exact_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<()> {
    #[cfg(any(test, feature = "test-hooks"))]
    crate::read_faults::check(file, offset, buffer.len())?;
    on_disk(|| std::os::unix::fs::FileExt::read_exact_at(file, buffer, offset))
}

/// A file that is read from where it is, whose reads tests can make fail, see `read_faults`. In a normal build it is
/// just the file.
pub(crate) struct Reads<F>(pub F);

impl<F: std::borrow::Borrow<File>> io::Read for Reads<F> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let file = self.0.borrow();
        #[cfg(all(unix, any(test, feature = "test-hooks")))]
        crate::read_faults::check_here(file, buffer.len())?;
        io::Read::read(&mut &*file, buffer)
    }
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

    use super::{copy, disk_space, keep_as, keep_original, read_whole};

    #[test]
    fn only_regular_files_up_to_a_length_are_read_whole() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("MANIFEST");
        fs::write(&path, b"intact").unwrap();
        assert_eq!(read_whole(&path, 6).unwrap(), b"intact");
        let error = read_whole(&path, 5).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("too long"), "{error}");
        let missing = read_whole(&directory.path().join("other"), 6).unwrap_err();
        assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
        assert!(read_whole(directory.path(), 6).is_err());
    }

    /// Devices, pipes, and links to them could give any number of bytes, or make reading wait for ever.
    #[cfg(unix)]
    #[test]
    fn devices_and_pipes_are_not_read_and_links_are_not_written_through() {
        use std::os::unix::fs::symlink;

        let directory = tempdir().unwrap();
        let path = |name: &str| directory.path().join(name);
        fs::write(path("elsewhere"), b"intact").unwrap();
        symlink(path("elsewhere"), path("RULES")).unwrap();
        assert_eq!(read_whole(&path("RULES"), 64).unwrap(), b"intact");
        symlink("/dev/zero", path("MANIFEST")).unwrap();
        let fifo = path("DELETIONS");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(made.success());
        for name in ["MANIFEST", "DELETIONS"] {
            let error = read_whole(&path(name), u64::MAX).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData, "{name}");
            assert!(error.to_string().contains("not a regular file"), "{error}");
        }

        // A file that is written replaces a link of its name, and the file it pointed to stays as it was.
        symlink(path("elsewhere"), path("TIMES.tmp")).unwrap();
        let mut file = super::UnpublishedFile::create(path("TIMES")).unwrap();
        file.write(b"new").unwrap();
        file.publish().unwrap();
        assert_eq!(fs::read(path("elsewhere")).unwrap(), b"intact");
        assert_eq!(fs::read(path("TIMES")).unwrap(), b"new");
        assert!(!fs::symlink_metadata(path("TIMES")).unwrap().is_symlink());
    }

    #[cfg(unix)]
    mod parts {
        use std::{
            fs::{self, File},
            io,
            os::unix::fs::MetadataExt,
            path::Path,
            sync::{
                Arc, Mutex,
                atomic::{AtomicUsize, Ordering::SeqCst},
            },
            thread,
        };

        use nova_wal::sync::watch::{Synced, Watch, watch, watch_write_back};
        use tempfile::tempdir;

        use crate::{
            files::{PART_BYTES, PIECE_BYTES, UnpublishedFile},
            watch::{OperationWatch, watch_thread},
        };

        /// The length of the file that is synchronized, if it is the one with this number.
        fn this_file(synced: Synced<'_>, number: u64) -> Option<u64> {
            let file = match synced {
                Synced::File(file) => file.metadata().ok(),
                Synced::Directory(_) => None,
            };
            file.filter(|file| file.ino() == number)
                .map(|file| file.len())
        }

        /// Notes how long a file is whenever it is synchronized, and lets the one with number `failing` fail.
        fn sizes(path: &Path, failing: usize) -> (Arc<Mutex<Vec<usize>>>, Watch) {
            let number = fs::metadata(path).unwrap().ino();
            let sizes = Arc::new(Mutex::new(Vec::new()));
            let noted = Arc::clone(&sizes);
            // Other tests synchronize files at any time, so theirs take no line of their own, which only some runs would
            // reach.
            let watch = watch(move |synced| {
                let len = this_file(synced, number)?;
                let mut noted = noted.lock().unwrap();
                noted.push(usize::try_from(len).unwrap());
                Some(if noted.len() == failing {
                    Err(io::Error::other("the disk failed"))
                } else {
                    Ok(())
                })
            });
            (sizes, watch)
        }

        #[test]
        fn a_large_file_is_synchronized_in_parts() {
            let directory = tempdir().unwrap();
            let path = directory.path().join("1.seg");
            let bytes: Vec<u8> = (0..=250).cycle().take(PART_BYTES * 3 + 5).collect();
            let mut file = UnpublishedFile::create(path.clone()).unwrap();
            let (sizes, _watch) = sizes(&file.temporary, usize::MAX);
            // Many small writes, one that ends exactly with a part, and one with more than a part in it.
            let (small, rest) = bytes.split_at(PART_BYTES - 1000);
            for bytes in small.chunks(999) {
                file.write(bytes).unwrap();
            }
            assert!(sizes.lock().unwrap().is_empty());
            let (end, rest) = rest.split_at(1000);
            file.write(end).unwrap();
            assert_eq!(*sizes.lock().unwrap(), [PART_BYTES]);
            file.write(rest).unwrap();
            file.write_start(&bytes[..64]).unwrap();
            file.publish().unwrap();
            let parts = [1, 2, 3].map(|parts| parts * PART_BYTES);
            assert_eq!(sizes.lock().unwrap()[..3], parts);
            assert_eq!(sizes.lock().unwrap()[3..], [bytes.len()]);
            assert!(fs::read(&path).unwrap() == bytes);
        }

        #[test]
        fn each_piece_of_a_part_is_started_on_its_way_to_the_disk() {
            let directory = tempdir().unwrap();
            let path = directory.path().join("1.seg");
            let mut file = UnpublishedFile::create(path).unwrap();
            let number = fs::metadata(&file.temporary).unwrap().ino();
            let (sizes, _watch) = sizes(&file.temporary, usize::MAX);
            let started = Arc::new(Mutex::new(Vec::new()));
            let noted = Arc::clone(&started);
            let _write_back = watch_write_back(move |file, offset, len| {
                let file = file.metadata().unwrap();
                if file.ino() == number {
                    noted.lock().unwrap().push((offset, len, file.len()));
                }
            });
            // Writes that end inside a piece, at its end, and across several pieces and a part.
            file.write(&vec![1; PIECE_BYTES - 1]).unwrap();
            assert!(started.lock().unwrap().is_empty());
            file.write(&[1]).unwrap();
            file.write(&vec![1; PART_BYTES + PIECE_BYTES + 7]).unwrap();
            file.publish().unwrap();
            let piece = PIECE_BYTES as u64;
            let pieces = PART_BYTES / PIECE_BYTES;
            // Every piece of the first part but its last, which the part's synchronization writes, and the two whole pieces
            // of the next part. Each was in the file before.
            let expected: Vec<_> = (1..pieces)
                .chain([pieces + 1, pieces + 2])
                .map(|piece_number| {
                    let end = piece * piece_number as u64;
                    (end - piece, piece, end)
                })
                .collect();
            assert_eq!(*started.lock().unwrap(), expected);
            assert_eq!(
                *sizes.lock().unwrap(),
                [PART_BYTES, PART_BYTES + 2 * PIECE_BYTES + 7]
            );
        }

        #[test]
        fn a_small_file_is_synchronized_once() {
            let directory = tempdir().unwrap();
            let mut file = UnpublishedFile::create(directory.path().join("1.seg")).unwrap();
            let (sizes, _watch) = sizes(&file.temporary, usize::MAX);
            file.write(&vec![1; PART_BYTES - 1]).unwrap();
            file.publish().unwrap();
            assert_eq!(*sizes.lock().unwrap(), [PART_BYTES - 1]);
            // What only some runs see, as other tests synchronize at the same time, is seen here every time.
            assert_eq!(this_file(Synced::Directory(directory.path()), 0), None);
            let other = File::open(directory.path().join("1.seg")).unwrap();
            assert_eq!(this_file(Synced::File(&other), u64::MAX), None);
        }

        /// Counts the operations that began and those that ended.
        #[derive(Default)]
        struct Operations {
            begun: AtomicUsize,
            ended: AtomicUsize,
        }

        impl OperationWatch for Operations {
            fn begin(&self) {
                self.begun.fetch_add(1, SeqCst);
            }

            fn end(&self) {
                self.ended.fetch_add(1, SeqCst);
            }
        }

        /// Otherwise, a large file on a slow disk would look like a disk that hangs.
        #[test]
        fn the_parts_of_a_large_write_are_not_one_long_operation() {
            const PARTS: usize = 6;
            let operations = Arc::new(Operations::default());
            let counted = Arc::clone(&operations);
            // Only this thread is watched, and for as long as it runs.
            let writing = thread::spawn(move || {
                let directory = tempdir().unwrap();
                let mut file = UnpublishedFile::create(directory.path().join("1.seg")).unwrap();
                let number = fs::metadata(&file.temporary).unwrap().ino();
                // How many operations had begun and ended when each part was synchronized.
                let synced = Arc::new(Mutex::new(Vec::new()));
                let noted = Arc::clone(&synced);
                let now = Arc::clone(&counted);
                let _watch = watch(move |synced| {
                    this_file(synced, number)?;
                    let counts = (now.begun.load(SeqCst), now.ended.load(SeqCst));
                    noted.lock().unwrap().push(counts);
                    Some(Ok(()))
                });
                watch_thread(counted);
                file.write(&vec![1; PARTS * PART_BYTES]).unwrap();
                synced.lock().unwrap().clone()
            });
            let synced = writing.join().unwrap();
            assert_eq!(synced.len(), PARTS);
            for (begun, ended) in &synced {
                assert_eq!(*begun, ended + 1, "a part is synchronized in an operation");
            }
            for pair in synced.windows(2) {
                // The synchronization of the part before, and at least one write of this part.
                assert!(pair[1].1 >= pair[0].1 + 2, "parts share one: {synced:?}");
            }
            assert_eq!(operations.begun.load(SeqCst), operations.ended.load(SeqCst));
        }

        #[test]
        fn a_part_that_cannot_be_synchronized_fails_the_write() {
            let directory = tempdir().unwrap();
            let mut file = UnpublishedFile::create(directory.path().join("1.seg")).unwrap();
            let (_, _watch) = sizes(&file.temporary, 2);
            file.write(&vec![1; PART_BYTES]).unwrap();
            assert!(file.write(&vec![1; PART_BYTES]).is_err());
            drop(file);
            assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
        }
    }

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
    fn a_name_that_already_keeps_the_file_is_used_again() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("1.seg");
        fs::write(&path, b"some points").unwrap();
        let first = keep_as(&path, "lost").unwrap();
        assert!(first.ends_with("1.seg.lost-1"));
        assert_eq!(keep_as(&path, "lost").unwrap(), first);
        // Where there are no hard links, a complete copy is used again, but not a part of one.
        fs::remove_file(&first).unwrap();
        fs::write(&first, b"some").unwrap();
        let second = keep_as(&path, "lost").unwrap();
        assert!(second.ends_with("1.seg.lost-2"));
        fs::remove_file(&second).unwrap();
        fs::write(&second, b"some points").unwrap();
        assert_eq!(keep_as(&path, "lost").unwrap(), second);
        let names = fs::read_dir(directory.path()).unwrap().count();
        assert_eq!(names, 3);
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
