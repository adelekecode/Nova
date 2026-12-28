//! Lets tests make reads of a part of a file fail, as on a disk that can't read some of its sectors: once, as a loose
//! cable or a read that the disk gets right when it tries again, or every time, as a sector that is gone.
//!
//! A fault belongs to the file and not to its name, as a bad sector belongs to the data: the file keeps it when it is
//! renamed, and a copy of it doesn't have it. Only reads through Nova's own functions fail, and they fail with the
//! error that a disk gives, `EIO`. Nothing of this is in a normal build.

use std::{
    fs::File,
    io,
    ops::Range,
    os::unix::fs::MetadataExt,
    path::Path,
    sync::{
        Arc, PoisonError, RwLock,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
};

/// How often a read of the part fails.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Failing {
    /// The first read fails, and those after it don't.
    Once,
    /// Every read fails, until the fault is dropped.
    Always,
}

/// Which file it is. Another file can get the number of one that was removed, but not also the same time of its last
/// change, to the nanosecond, so a fault doesn't move on to a file of another test that runs at the same time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Identity {
    device: u64,
    number: u64,
    changed: (i64, i64),
}

impl Identity {
    fn of(metadata: &std::fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            number: metadata.ino(),
            changed: (metadata.mtime(), metadata.mtime_nsec()),
        }
    }
}

struct Fault {
    file: Identity,
    bytes: Range<u64>,
    failing: Failing,
    error: i32,
    is_used_up: AtomicBool,
    failed: AtomicUsize,
}

static FAULTS: RwLock<Vec<Arc<Fault>>> = RwLock::new(Vec::new());

/// Makes reads of these bytes of a file fail, until the returned value is dropped. A read fails if any of its bytes is
/// in the part.
///
/// # Panics
///
/// Panics if the file can't be found.
pub fn fail_reads(path: &Path, bytes: Range<u64>, failing: Failing) -> ReadFault {
    fail_reads_with(path, bytes, failing, EIO)
}

/// Like [`fail_reads`], with another error of the system than that of a sector that can't be read, such as `ENXIO`
/// when the disk is gone.
///
/// # Panics
///
/// Panics if the file can't be found.
pub fn fail_reads_with(path: &Path, bytes: Range<u64>, failing: Failing, error: i32) -> ReadFault {
    let metadata = std::fs::metadata(path).expect("a file whose reads are to fail");
    let fault = Arc::new(Fault {
        file: Identity::of(&metadata),
        bytes,
        failing,
        error,
        is_used_up: AtomicBool::new(false),
        failed: AtomicUsize::new(0),
    });
    let mut faults = FAULTS.write().unwrap_or_else(PoisonError::into_inner);
    faults.push(Arc::clone(&fault));
    ReadFault(fault)
}

/// Ends what [`fail_reads`] started when it is dropped.
#[must_use]
pub struct ReadFault(Arc<Fault>);

impl ReadFault {
    /// How many reads failed.
    #[must_use]
    pub fn failed(&self) -> usize {
        self.0.failed.load(SeqCst)
    }
}

impl Drop for ReadFault {
    fn drop(&mut self) {
        let mut faults = FAULTS.write().unwrap_or_else(PoisonError::into_inner);
        faults.retain(|fault| !Arc::ptr_eq(fault, &self.0));
    }
}

/// Returns the error of a disk if a read of `len` bytes from `offset` is to fail. Costs nothing more than a look at an
/// empty list while no test makes reads fail.
pub(crate) fn check(file: &File, offset: u64, len: usize) -> io::Result<()> {
    let faults = FAULTS.read().unwrap_or_else(PoisonError::into_inner);
    if faults.is_empty() {
        return Ok(());
    }
    let Ok(metadata) = file.metadata() else {
        return Ok(());
    };
    let (file, end) = (Identity::of(&metadata), offset.saturating_add(len as u64));
    let is_hit = |fault: &&Arc<Fault>| {
        let overlaps = fault.bytes.start < end && offset < fault.bytes.end;
        fault.file == file && overlaps && len > 0
    };
    for fault in faults.iter().filter(is_hit) {
        let is_first = !fault.is_used_up.swap(true, SeqCst);
        if is_first || fault.failing == Failing::Always {
            fault.failed.fetch_add(1, SeqCst);
            return Err(io::Error::from_raw_os_error(fault.error));
        }
    }
    Ok(())
}

/// The error of a disk that can't read a sector, `EIO`.
const EIO: i32 = 5;

/// The error of a disk that is gone, `ENXIO`, which has this number on Linux and on macOS.
pub const NO_DEVICE: i32 = 6;

/// Checks a read that starts where the file is now.
pub(crate) fn check_here(file: &File, len: usize) -> io::Result<()> {
    if FAULTS
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .is_empty()
    {
        return Ok(());
    }
    let offset = io::Seek::stream_position(&mut &*file)?;
    check(file, offset, len)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::{Failing, fail_reads};
    use crate::{files::read_exact_at, repair::is_unreadable};

    /// A loose cable fails one read, and a bad sector every read, of only its own bytes and only of its own file, also
    /// under another name. A copy of the file doesn't have it, nor does the file once the fault is dropped.
    #[test]
    fn reads_of_a_part_of_a_file_fail_once_or_always() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("1.seg");
        fs::write(&path, [7; 100]).unwrap();
        let read = |path: &std::path::Path, offset, len| {
            let mut buffer = vec![0; len];
            read_exact_at(&fs::File::open(path).unwrap(), &mut buffer, offset)
        };

        let once = fail_reads(&path, 10..20, Failing::Once);
        read(&path, 0, 10).unwrap();
        read(&path, 20, 80).unwrap();
        assert!(is_unreadable(&read(&path, 5, 6).unwrap_err()));
        read(&path, 5, 6).unwrap();
        assert_eq!(once.failed(), 1);
        drop(once);

        let always = fail_reads(&path, 10..20, Failing::Always);
        let moved = directory.path().join("2.seg");
        fs::rename(&path, &moved).unwrap();
        for _ in 0..3 {
            assert!(is_unreadable(&read(&moved, 19, 1).unwrap_err()));
        }
        read(&moved, 19, 0).unwrap();
        let copy = directory.path().join("3.seg");
        fs::copy(&moved, &copy).unwrap();
        read(&copy, 0, 100).unwrap();
        assert_eq!(always.failed(), 3);
        drop(always);
        read(&moved, 0, 100).unwrap();
    }
}
