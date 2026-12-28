//! What all files of a database do with damage: read again before anything is changed, and keep damaged bytes in
//! a folder of their own, `damaged/`, instead of deleting them.
//!
//! A disk that fails now and then, a loose cable, or faulty memory can make intact bytes look damaged for a moment.
//! So a read that finds damage is repeated, each time after asking the system to forget what it has cached of the
//! file, since otherwise the same wrong bytes would come back from memory. Decisions that only choose what to read
//! can be made at once ([`AT_START`]). Changing a file waits for the longer check ([`IN_BACKGROUND`]).
//!
//! Nothing in `damaged/` is needed to run. It is for people who want to look at what was lost, so its oldest files
//! are deleted when the disk would otherwise be full ([`make_room`]). Live files are never put there or removed
//! from here.

use std::{
    fs::{self, File},
    io,
    ops::Range,
    path::{Path, PathBuf},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::{
    StorageError,
    files::{self, UnpublishedFile, sync_parent},
    repair::is_unreadable,
};

/// Reads again once, at once. For decisions at the start, which can't wait.
pub const AT_START: &[Duration] = &[Duration::ZERO];
/// Reads again at once, after a second, and after ten more. Before a file is changed because of damage.
pub const IN_BACKGROUND: &[Duration] = &[
    Duration::ZERO,
    Duration::from_secs(1),
    Duration::from_secs(10),
];

/// The name of the folder in a data directory.
pub const DAMAGED_DIRECTORY_NAME: &str = "damaged";

/// Returns whether an error means that bytes are damaged, or that the disk can't read them. Others, such as a
/// missing file, missing rights, or too many open files, say nothing about the data, and a file of a newer version
/// isn't damaged either.
#[must_use]
pub fn is_damage(error: &StorageError) -> bool {
    match error {
        StorageError::Damaged { .. } => true,
        StorageError::DamagedBlock(_) => !error.needs_newer_version(),
        StorageError::Io { source, .. } => is_unreadable(source),
        _ => false,
    }
}

/// Reads a whole file, and passes its bytes to `check`. If that finds damage, the file is read again after each
/// pause, after asking the system to forget its cached pages, until `check` accepts it. A file that isn't regular, or
/// is longer than `max_bytes`, is damaged and isn't read, see [`files::read_whole`].
///
/// # Errors
///
/// Returns the last error if every attempt found damage, and at once any error that isn't damage.
pub fn read_again<T>(
    path: &Path,
    max_bytes: u64,
    pauses: &[Duration],
    mut check: impl FnMut(&[u8]) -> Result<T, StorageError>,
) -> Result<T, StorageError> {
    let read = |is_again: bool| {
        files::read_whole_or_damaged(path, max_bytes, |file| {
            if is_again {
                forget_cache(file, None);
            }
        })
    };
    attempt(pauses, |is_again| check(&read(is_again)?))
}

/// Reads a part of an open file, and passes it to `check`, as [`read_again`] does for a whole file. `path` is the
/// file's name, for errors.
///
/// # Errors
///
/// Returns the last error if every attempt found damage, and at once any error that isn't damage. A file that ends
/// before the part counts as damaged.
pub fn read_part_again<T>(
    path: &Path,
    file: &File,
    range: Range<u64>,
    pauses: &[Duration],
    mut check: impl FnMut(&[u8]) -> Result<T, StorageError>,
) -> Result<T, StorageError> {
    let len = usize::try_from(range.end.saturating_sub(range.start))
        .map_err(|_| StorageError::damaged(path, "a part is too large for this platform"))?;
    let read = |is_again: bool| -> Result<Vec<u8>, StorageError> {
        if is_again {
            forget_cache(file, Some(&range));
        }
        let mut bytes = vec![0; len];
        match files::read_exact_at(file, &mut bytes, range.start) {
            Ok(()) => Ok(bytes),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                Err(StorageError::damaged(path, "the file ends before the part"))
            }
            Err(error) => Err(StorageError::io(path, error)),
        }
    };
    attempt(pauses, |is_again| check(&read(is_again)?))
}

/// Tries once, and again after each pause while what fails is damage.
fn attempt<T>(
    pauses: &[Duration],
    mut once: impl FnMut(bool) -> Result<T, StorageError>,
) -> Result<T, StorageError> {
    let mut result = once(false);
    for &pause in pauses {
        match &result {
            Err(error) if is_damage(error) => {}
            _ => break,
        }
        thread::sleep(pause);
        result = once(true);
    }
    result
}

/// Asks the system to forget the cached pages of a file, or of a part of it, so that the next read comes from the
/// disk. This is only a request, and some systems ignore it.
pub(crate) fn forget_cache(file: &File, range: Option<&Range<u64>>) {
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    {
        let (offset, len) = range.map_or((0, None), |range| {
            (
                range.start,
                std::num::NonZeroU64::new(range.end.saturating_sub(range.start)),
            )
        });
        let _ = rustix::fs::fadvise(file, offset, len, rustix::fs::Advice::DontNeed);
    }
    #[cfg(target_vendor = "apple")]
    {
        // Reads through this handle bypass the cache from now on.
        let _ = range;
        let _ = rustix::fs::fcntl_nocache(file, true);
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_vendor = "apple"
    )))]
    let _ = (file, range);
}

/// Returns the folder for damaged bytes in a data directory.
#[must_use]
pub fn damaged_directory(data: &Path) -> PathBuf {
    data.join(DAMAGED_DIRECTORY_NAME)
}

/// Durably keeps a whole file in `damaged/`, under its name and the time in milliseconds, and returns where. It
/// gets a second name where the filesystem can, and is copied otherwise. The original isn't changed.
///
/// # Errors
///
/// Returns an error if the folder can't be created or the file can't be kept.
pub fn put_aside(data: &Path, file: &Path) -> Result<PathBuf, StorageError> {
    let name = file
        .file_name()
        .ok_or(StorageError::InvalidInput("the file has no name"))?;
    let kept = free_name(data, &name.to_string_lossy())?;
    if fs::hard_link(file, &kept).is_ok() {
        sync_parent(&kept)?;
    } else {
        files::copy(file, &kept)?;
    }
    Ok(kept)
}

/// Durably keeps some bytes in `damaged/`, such as those of one damaged block, under a name that says where they
/// came from and the time in milliseconds, and returns where.
///
/// # Errors
///
/// Returns an error if the folder can't be created or the bytes can't be written.
pub fn put_bytes_aside(data: &Path, name: &str, bytes: &[u8]) -> Result<PathBuf, StorageError> {
    let kept = free_name(data, name)?;
    let mut file = UnpublishedFile::create(kept.clone())?;
    file.write(bytes)?;
    file.publish()?;
    Ok(kept)
}

/// Creates `damaged/` if needed, and returns a name in it that isn't used yet.
fn free_name(data: &Path, name: &str) -> Result<PathBuf, StorageError> {
    if name.is_empty() || name.contains(['/', '\\']) || name.starts_with('.') {
        return Err(StorageError::InvalidInput(
            "a name for damaged bytes must be a plain file name",
        ));
    }
    let directory = damaged_directory(data);
    if !directory.is_dir() {
        fs::create_dir_all(&directory).map_err(|error| StorageError::io(&directory, error))?;
        sync_parent(&directory)?;
    }
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_millis());
    let mut number = 0;
    loop {
        let suffix = if number == 0 {
            String::new()
        } else {
            format!("-{number}")
        };
        let path = directory.join(format!("{name}.{millis}{suffix}"));
        let is_used = path
            .try_exists()
            .map_err(|error| StorageError::io(&path, error))?;
        if !is_used {
            return Ok(path);
        }
        number += 1;
    }
}

/// Deletes the oldest files in `damaged/` until at least `needed` bytes are free on its disk, or none is left, and
/// returns what it deleted, oldest first. Only files that were put there are deleted.
///
/// # Errors
///
/// Returns an error if the folder can't be listed or a file can't be deleted. Where the free space can't be found
/// out, nothing is deleted.
pub fn make_room(data: &Path, needed: u64) -> Result<Vec<PathBuf>, StorageError> {
    let directory = damaged_directory(data);
    let mut kept = match fs::read_dir(&directory) {
        Ok(entries) => entries
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<io::Result<Vec<_>>>()
            .map_err(|error| StorageError::io(&directory, error))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(StorageError::io(&directory, error)),
    };
    kept.retain(|path| path.is_file());
    // Newest first, so that the oldest is at the end.
    kept.sort_by_key(|path| std::cmp::Reverse(age_key(path)));
    let mut deleted = Vec::new();
    while let Some(oldest) = kept.last() {
        let Ok(space) = files::disk_space(&directory) else {
            break;
        };
        if space.free_bytes >= needed {
            break;
        }
        fs::remove_file(oldest).map_err(|error| StorageError::io(oldest, error))?;
        deleted.extend(kept.pop());
    }
    if !deleted.is_empty() {
        sync_parent(&deleted[0])?;
    }
    Ok(deleted)
}

/// The time at which a file was put aside, from its name, and the number that makes the name unique.
fn age_key(path: &Path) -> (u128, u64, PathBuf) {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    let name = name.unwrap_or_default();
    let last = name.rsplit('.').next().unwrap_or_default();
    let (millis, number) = last.split_once('-').unwrap_or((last, "0"));
    (
        millis.parse().unwrap_or(0),
        number.parse().unwrap_or(0),
        path.to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        fs,
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    use tempfile::tempdir;

    use nova_compression::CodecError;
    use nova_types::SeriesKey;

    use super::{
        AT_START, IN_BACKGROUND, damaged_directory, is_damage, make_room, put_aside,
        put_bytes_aside, read_again, read_part_again,
    };
    use crate::{BlockFault, DamagedBlock, StorageError};

    const SHORT: &[Duration] = &[Duration::ZERO, Duration::from_millis(1)];

    /// Names have the time in milliseconds, so two files of the same name can come within one. Every name of two seconds
    /// is taken here, so that this happens every time.
    #[test]
    fn two_files_within_one_millisecond_keep_both() {
        let data = tempdir().unwrap();
        let directory = damaged_directory(data.path());
        fs::create_dir_all(&directory).unwrap();
        let now = || SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        // Taking the names can be slower than the time that they are for, so they are for a moment ahead. If that has
        // passed meanwhile, others are taken for one that is further ahead. How often that happens depends on the
        // machine, so no line is only for it.
        let take = |ahead: u32| {
            let start = now() + Duration::from_secs(1) * ahead;
            for taken in start.as_millis()..(start + Duration::from_secs(2)).as_millis() {
                fs::write(directory.join(format!("block.{taken}")), b"").unwrap();
            }
            start
        };
        let start = (0..32)
            .map(|doubled| take(1 << doubled))
            .find(|&start| now() < start)
            .unwrap();
        std::thread::sleep((start + Duration::from_millis(1)).saturating_sub(now()));
        let first = put_bytes_aside(data.path(), "block", b"first").unwrap();
        let second = put_bytes_aside(data.path(), "block", b"second").unwrap();
        let name =
            |path: &std::path::Path| path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name(&first).ends_with("-1"), "{first:?}");
        let second_name = name(&second);
        assert!(
            second_name.ends_with("-1") || second_name.ends_with("-2"),
            "{second:?}"
        );
        assert_ne!(first, second);
        assert_eq!(fs::read(&first).unwrap(), b"first");
        assert_eq!(fs::read(&second).unwrap(), b"second");
    }

    fn damaged() -> StorageError {
        StorageError::damaged("x".as_ref(), "checksum mismatch")
    }

    #[test]
    fn a_read_is_repeated_while_it_finds_damage() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("RULES");
        fs::write(&path, b"intact").unwrap();
        // Bytes that look damaged twice, then intact.
        let attempts = Cell::new(0);
        let found = read_again(&path, 64, SHORT, |bytes| {
            attempts.set(attempts.get() + 1);
            if attempts.get() < 3 {
                Err(damaged())
            } else {
                Ok(bytes.to_vec())
            }
        });
        assert_eq!(found.unwrap(), b"intact");
        assert_eq!(attempts.get(), 3);

        // Once more than there are pauses: the last error.
        attempts.set(0);
        let found = read_again(&path, 64, AT_START, |_| -> Result<(), _> {
            attempts.set(attempts.get() + 1);
            Err(damaged())
        });
        assert!(matches!(found, Err(StorageError::Damaged { .. })));
        assert_eq!(attempts.get(), 2);

        // Errors that aren't damage end it at once.
        attempts.set(0);
        let found = read_again(&path, 64, SHORT, |_| -> Result<(), _> {
            attempts.set(attempts.get() + 1);
            Err(StorageError::InvalidInput("no"))
        });
        assert!(found.is_err());
        assert_eq!(attempts.get(), 1);
        let missing = read_again(&directory.path().join("other"), 64, SHORT, |_| Ok(()));
        assert!(matches!(missing, Err(StorageError::Io { .. })));
        assert_eq!(IN_BACKGROUND.len(), 3);
    }

    #[test]
    fn parts_of_a_file_are_read_again_too() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("00000000000000000001.seg");
        fs::write(&path, b"0123456789").unwrap();
        let file = fs::File::open(&path).unwrap();
        let attempts = Cell::new(0);
        let found = read_part_again(&path, &file, 2..5, SHORT, |bytes| {
            attempts.set(attempts.get() + 1);
            if attempts.get() < 2 {
                Err(damaged())
            } else {
                Ok(bytes.to_vec())
            }
        });
        assert_eq!(found.unwrap(), b"234");
        // A file that ends before the part is damaged.
        let found = read_part_again(&path, &file, 8..12, SHORT, |bytes| Ok(bytes.to_vec()));
        assert!(matches!(found, Err(StorageError::Damaged { .. })));
        // Other errors of the read say nothing about the bytes, and end it at once, before anything is checked.
        let write_only = fs::OpenOptions::new().write(true).open(&path).unwrap();
        let found = read_part_again(&path, &write_only, 2..5, SHORT, |bytes| Ok(bytes.to_vec()));
        assert!(matches!(found, Err(StorageError::Io { .. })));
    }

    #[test]
    fn only_damage_is_damage() {
        assert!(is_damage(&damaged()));
        let io = |code| StorageError::Io {
            path: "x".into(),
            source: std::io::Error::from_raw_os_error(code),
        };
        assert!(is_damage(&io(if cfg!(windows) { 23 } else { 5 })));
        assert!(!is_damage(&io(2)));
        let newer = StorageError::UnsupportedVersion {
            path: "x".into(),
            version: 9,
        };
        assert!(!is_damage(&newer));
        assert!(!is_damage(&StorageError::MissingSegment("x".into())));
        let block = |fault| {
            StorageError::DamagedBlock(DamagedBlock {
                path: "x".into(),
                series: "cpu".parse::<SeriesKey>().unwrap(),
                block: 0,
                bytes: 0..1,
                fault,
            })
        };
        assert!(is_damage(&block(BlockFault::Checksum)));
        // A codec of a newer version.
        assert!(!is_damage(&block(BlockFault::Column(
            CodecError::UnknownCodec
        ))));
    }

    #[test]
    fn files_and_bytes_are_kept_without_changing_the_original() {
        let data = tempdir().unwrap();
        let original = data.path().join("RULES");
        fs::write(&original, b"rules").unwrap();
        let first = put_aside(data.path(), &original).unwrap();
        let second = put_aside(data.path(), &original).unwrap();
        assert_ne!(first, second);
        for kept in [&first, &second] {
            assert_eq!(kept.parent().unwrap(), damaged_directory(data.path()));
            assert!(
                kept.file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with("RULES.")
            );
            assert_eq!(fs::read(kept).unwrap(), b"rules");
        }
        assert_eq!(fs::read(&original).unwrap(), b"rules");

        let block =
            put_bytes_aside(data.path(), "00000000000000000001.seg-block-7", b"bytes").unwrap();
        assert_eq!(fs::read(&block).unwrap(), b"bytes");
        for name in ["", "a/b", "../b", ".hidden"] {
            let error = put_bytes_aside(data.path(), name, b"").unwrap_err();
            assert!(matches!(error, StorageError::InvalidInput(_)), "{name:?}");
        }
        assert!(put_aside(data.path(), "/".as_ref()).is_err());
        // A folder can't get a second name, and it isn't a file that could be copied either.
        let folder = data.path().join("folder");
        fs::create_dir(&folder).unwrap();
        assert!(put_aside(data.path(), &folder).is_err());
        let kept = fs::read_dir(damaged_directory(data.path())).unwrap();
        assert_eq!(kept.count(), 3);
    }

    #[test]
    fn room_is_made_with_the_oldest_first() {
        let data = tempdir().unwrap();
        assert!(make_room(data.path(), u64::MAX).unwrap().is_empty());
        // Something in the way of the folder.
        let blocked = tempdir().unwrap();
        fs::write(damaged_directory(blocked.path()), b"").unwrap();
        let error = make_room(blocked.path(), u64::MAX).unwrap_err();
        assert!(matches!(error, StorageError::Io { .. }), "{error}");
        let original = data.path().join("MANIFEST");
        fs::write(&original, b"manifest").unwrap();
        let kept: Vec<_> = (0..3)
            .map(|_| put_aside(data.path(), &original).unwrap())
            .collect();
        let directory = damaged_directory(data.path());
        fs::create_dir(directory.join("not a file")).unwrap();

        assert!(make_room(data.path(), 0).unwrap().is_empty());
        let deleted = make_room(data.path(), u64::MAX).unwrap();
        // Where Nova can't find out the free space, nothing is deleted.
        assert_eq!(deleted, if cfg!(unix) { kept } else { Vec::new() });
        assert!(original.exists());
        assert!(directory.join("not a file").exists());
    }
}
