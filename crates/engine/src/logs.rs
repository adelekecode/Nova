//! Names and lifetimes of the numbered log files in a data directory.

use std::{
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

use nova_storage::{
    LogEnd, LogReport, Previous, UNFINISHED_LOG_SUFFIX, UnclearStart, Wal, WalError, inspect,
    on_disk, sync,
};
use tracing::warn;

use crate::{
    EngineError,
    last_change::{self, ClosedLogs, LastChange},
    recovery,
};

/// Where logs whose points are in segments stay for replicas that were away (RFC 0021).
pub const KEPT_DIRECTORY_NAME: &str = "kept-logs";
/// Log 0 keeps the name it had when there was only one log.
const FIRST_LOG_NAME: &str = "nova.wal";
/// Log numbers are padded to the length of the largest one, so names sort by age.
const NUMBER_DIGITS: usize = 20;

/// How to keep logs for replicas.
#[derive(Clone, Copy)]
pub struct Keep<'a> {
    /// How many bytes they may take.
    pub bytes: u64,
    /// The logs that this engine closed.
    pub closed: &'a ClosedLogs,
}

/// A log that has to be replayed.
pub struct LiveLog {
    pub number: u64,
    pub path: PathBuf,
    pub end: LogEnd,
}

pub fn path(directory: &Path, number: u64) -> PathBuf {
    if number == 0 {
        directory.join(FIRST_LOG_NAME)
    } else {
        directory.join(format!("nova-{number:0NUMBER_DIGITS$}.wal"))
    }
}

/// Returns where a log is kept for replicas once its points are in segments.
pub fn kept_path(directory: &Path, number: u64) -> PathBuf {
    let path = path(directory, number);
    let name = path.file_name().expect("a log has a name");
    directory.join(KEPT_DIRECTORY_NAME).join(name)
}

/// Returns where a log is now: in the data directory, or kept for replicas. A log that is in neither is gone.
pub fn find(directory: &Path, number: u64) -> Option<PathBuf> {
    [path(directory, number), kept_path(directory, number)]
        .into_iter()
        .find(|path| path.is_file() && !matches!(Wal::is_moved(path), Ok(true)))
}

/// Returns the numbers of all logs that are in the data directory or kept for replicas, in ascending order.
pub fn all_numbers(directory: &Path) -> io::Result<Vec<u64>> {
    let mut numbers = list(directory)?;
    match list(&directory.join(KEPT_DIRECTORY_NAME)) {
        Ok(kept) => numbers.extend(kept),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    numbers.sort_unstable();
    numbers.dedup();
    Ok(numbers)
}

/// Removes a log whose contents are in segments, as [`remove`] does. With `keep`, a log that has a position in the
/// replication stream moves to [`KEPT_DIRECTORY_NAME`] instead, and the oldest kept ones are deleted until they take at
/// most as many bytes as it says.
pub fn retire(directory: &Path, number: u64, keep: Option<Keep<'_>>) -> Result<(), WalError> {
    let Some(keep) = keep else {
        return remove(directory, number);
    };
    let path = path(directory, number);
    let has_position = !on_disk(|| recovery::has_note(&path))
        && !matches!(on_disk(|| Wal::is_moved(&path)), Ok(true))
        && matches!(on_disk(|| Wal::read_position(&path)), Ok(Some(_)));
    if has_position {
        let kept = kept_path(directory, number);
        let parent = kept.parent().expect("in a directory");
        on_disk(|| fs::create_dir_all(parent))?;
        on_disk(|| fs::rename(&path, &kept))?;
    }
    remove(directory, number)?;
    trim_kept(directory, keep)?;
    Ok(())
}

/// Deletes the oldest logs that are kept for replicas and restores until the rest take at most as many bytes as `keep`
/// says.
pub fn trim_kept(directory: &Path, keep: Keep<'_>) -> Result<(), WalError> {
    let choose = |sizes: &[(u64, u64)]| {
        let mut total: u64 = sizes.iter().map(|(_, bytes)| bytes).sum();
        let is_over = |&&(_, bytes): &&(u64, u64)| {
            let is_over = total > keep.bytes;
            total -= bytes;
            is_over
        };
        sizes.iter().take_while(is_over).count()
    };
    delete_kept(directory, keep.closed, choose, LastChange::write).map(drop)
}

/// Deletes the oldest logs that are kept for replicas and restores until `needed` bytes are free, or none are left.
/// Returns how many bytes and logs were deleted.
pub fn delete_oldest_kept(
    directory: &Path,
    closed: &ClosedLogs,
    needed: u64,
) -> Result<(u64, usize), WalError> {
    let choose = |sizes: &[(u64, u64)]| {
        let mut freed = 0;
        let is_needed = |&&(_, bytes): &&(u64, u64)| {
            let is_needed = freed < needed;
            freed += bytes;
            is_needed
        };
        sizes.iter().take_while(is_needed).count()
    };
    delete_kept(directory, closed, choose, LastChange::write)
}

/// Deletes the oldest kept logs, as many as `choose` says from their numbers and sizes, and returns how many bytes and
/// logs that were. The last change of them is noted with `write`.
///
/// Everything that deletes kept logs has to go through here, or the note would be missing. Several threads can do so. They
/// take turns, so that the note is always about the change right before the oldest log that is left.
fn delete_kept(
    directory: &Path,
    closed: &ClosedLogs,
    choose: impl FnOnce(&[(u64, u64)]) -> usize,
    write: impl Fn(&LastChange, &Path) -> io::Result<()>,
) -> Result<(u64, usize), WalError> {
    let _turn = closed.wait_for_turn();
    let numbers = match on_disk(|| list(&directory.join(KEPT_DIRECTORY_NAME))) {
        Ok(numbers) => numbers,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok((0, 0)),
        Err(error) => return Err(error.into()),
    };
    let sizes = numbers.into_iter().map(|number| {
        let metadata = on_disk(|| fs::metadata(kept_path(directory, number)));
        (number, metadata.map_or(0, |metadata| metadata.len()))
    });
    let mut going: Vec<_> = sizes.collect();
    going.truncate(choose(&going));
    let last = last_change_of(directory, closed, &going);
    let is_unwritten = last.is_some_and(|last| on_disk(|| write(&last, directory)).is_err());
    let (mut freed, mut count) = (0, 0);
    let mut result = Ok(());
    for (number, bytes) in going {
        match on_disk(|| fs::remove_file(kept_path(directory, number))) {
            Err(error) if error.kind() != ErrorKind::NotFound => {
                result = Err(error.into());
                break;
            }
            _ => {
                closed.forget(number);
                freed += bytes;
                count += 1;
            }
        }
    }
    // A full disk has room for it now. Only a crash in between can lose it then. The logs go in any case, since that
    // makes room. Without the note, a second check is missing when servers connect, and the primary says so.
    if is_unwritten
        && let Some(last) = last
        && let Err(error) = on_disk(|| write(&last, directory))
    {
        warn!(
            %error,
            position = last.position,
            "failed to note the last change of a log that was deleted"
        );
    }
    result.map(|()| (freed, count))
}

/// Returns the last change of some logs that are about to be deleted, the oldest first. One that can't be read hides
/// those before it, since they aren't right before the logs that stay.
fn last_change_of(
    directory: &Path,
    closed: &ClosedLogs,
    going: &[(u64, u64)],
) -> Option<LastChange> {
    for &(number, _) in going.iter().rev() {
        let path = kept_path(directory, number);
        match last_change::find(&path, number, closed) {
            Ok(None) => {}
            Ok(last) => return last,
            Err(error) => {
                warn!(%error, path = %path.display(), "failed to read the last change of a log before it is deleted");
                return None;
            }
        }
    }
    None
}

/// Returns how many bytes the logs that are kept for replicas take.
#[must_use]
pub fn kept_bytes(directory: &Path) -> u64 {
    let kept = directory.join(KEPT_DIRECTORY_NAME);
    let Ok(numbers) = list(&kept) else {
        return 0;
    };
    let sizes = numbers.into_iter().map(|number| {
        fs::metadata(kept_path(directory, number)).map_or(0, |metadata| metadata.len())
    });
    sizes.sum()
}

/// Parses exactly what [`path`] produces, so that one number never has two names.
fn parse_name(name: &str) -> Option<u64> {
    if name == FIRST_LOG_NAME {
        return Some(0);
    }
    let digits = name.strip_prefix("nova-")?.strip_suffix(".wal")?;
    if digits.len() != NUMBER_DIGITS || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|&number| number > 0)
}

/// Returns the numbers of all logs in ascending order, including those that are no longer needed.
pub(crate) fn list(directory: &Path) -> io::Result<Vec<u64>> {
    let mut numbers = Vec::new();
    for entry in fs::read_dir(directory)? {
        numbers.extend(entry?.file_name().to_str().and_then(parse_name));
    }
    numbers.sort_unstable();
    Ok(numbers)
}

/// Returns the size of all logs, including those that are no longer needed.
pub fn total_bytes(directory: &Path) -> io::Result<u64> {
    let mut total = 0;
    for number in list(directory)? {
        match fs::metadata(path(directory, number)) {
            Ok(metadata) => total += metadata.len(),
            // It was deleted in the meantime.
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(total)
}

/// What [`settle_switch`] found.
#[derive(Debug, Default)]
pub struct Settled {
    /// The log before, if it is whole but the newer log lacks the mark for it.
    pub unmarked: Option<Previous>,
    /// Whether newer logs were removed after a torn one. The log says so, and tests count it.
    #[cfg_attr(not(test), expect(dead_code, reason = "only tests count it"))]
    pub removed_newer: bool,
}

/// Settles what a switch to a new log left, before a start reads the logs (RFC 0012). A new log takes writes before
/// the one before is durable through its end, and gets a mark once it is. Only the last log with writes can lack that
/// mark, since a switch to the next one waits for it.
///
/// Such a log says so from its start, which is durable before it has its name. Without the mark, the system may have
/// written the newer log's pages but not the end of the one before. If that one ends torn, the newer log never counted: none of its writes was confirmed with `always` or `group`, and with `fast`
/// they are within what may be lost. It is removed, and the directory synchronized, before anything cuts the log
/// before. Damage before the last mark of the log before is damage as always, and then nothing is removed.
///
/// Returns the log before if it is whole but the mark is missing. The start synchronizes it then, and adds the mark,
/// before it confirms anything.
///
/// # Errors
///
/// Returns an error if a log can't be read or removed.
pub fn settle_switch(directory: &Path, first_log: u64) -> Result<Settled, EngineError> {
    let numbers = numbers_from(directory, first_log)?;
    let Some((before, report)) = unsettled(directory, &numbers, first_log)? else {
        return Ok(Settled::default());
    };
    let before_path = path(directory, before);
    match recovery::decide(&report, LogEnd::Open) {
        recovery::Decision::Intact if report.is_complete() => {
            let wal = Wal::open(&before_path)?;
            let unmarked = wal.salt().map(|salt| Previous {
                number: before,
                salt,
                len: report.len,
            });
            Ok(Settled {
                unmarked,
                removed_newer: false,
            })
        }
        recovery::Decision::Keep { .. } => Ok(Settled::default()),
        decision @ (recovery::Decision::Intact | recovery::Decision::Cut { .. }) => {
            // Where the log before ends. Without its end mark, it ends with its last intact write.
            let torn_at = match decision {
                recovery::Decision::Cut { at } => at,
                _ => report.len,
            };
            let before_bytes = fs::metadata(&before_path).map_or(0, |metadata| metadata.len());
            for &number in numbers.iter().filter(|&&number| number > before) {
                let removed = path(directory, number);
                let bytes = fs::metadata(&removed).map_or(0, |metadata| metadata.len());
                warn!(
                    log = %removed.display(),
                    bytes,
                    before = %before_path.display(),
                    before_torn_at = torn_at,
                    before_bytes,
                    "removing a log that took writes before the log before was durable through its end: the power loss \
                     took the end of the log before, so none of the removed writes was confirmed with `always` or \
                     `group`, and with `fast` they are within what may be lost"
                );
                fs::remove_file(&removed).map_err(WalError::from)?;
            }
            sync::directory(directory).map_err(WalError::from)?;
            Ok(Settled {
                unmarked: None,
                removed_newer: true,
            })
        }
    }
}

/// Returns the numbers of the logs from `first_log` on, in order.
fn numbers_from(directory: &Path, first_log: u64) -> Result<Vec<u64>, EngineError> {
    let numbers = list(directory).map_err(WalError::from)?;
    Ok(numbers
        .into_iter()
        .filter(|&number| number >= first_log)
        .collect())
}

/// Returns the number of the log before the last one with writes, and what is in it, if that one took writes before
/// the log before was durable through its end and still lacks the mark that says it is. The log before can then end
/// torn, and [`settle_switch`] decides at a start what that means. Checks and repairs read its end as open then, so
/// all of them must find the same log here.
///
/// Only a log with salt is named so, but one whose start is damaged can be read as one without. Its end is read as
/// closed then, and damage there is damage as always.
///
/// # Errors
///
/// Returns an error if a log can't be read.
pub fn unsettled(
    directory: &Path,
    numbers: &[u64],
    first_log: u64,
) -> Result<Option<(u64, LogReport)>, EngineError> {
    let mut newer = None;
    for &number in numbers.iter().rev() {
        if Wal::has_frames(path(directory, number))? {
            newer = Some(number);
            break;
        }
    }
    let Some(newer) = newer.filter(|&newer| newer > first_log) else {
        return Ok(None);
    };
    let before = newer - 1;
    if numbers.binary_search(&before).is_err() {
        return Ok(None);
    }
    let Ok(report) = inspect(&path(directory, newer), LogEnd::Open, UnclearStart::Either) else {
        return Ok(None);
    };
    let names = |named: Option<Previous>| named.is_some_and(|it| it.number == before);
    if report.marks.iter().any(|(_, mark)| names(mark.previous)) {
        return Ok(None);
    }
    // Only a log that says from its start that it took writes before the log before was durable can have come before
    // that log's end. Earlier versions, and a switch that synchronized the log before at once, confirmed writes in a
    // new log without any mark, after a log without an end.
    if !report.marks.iter().any(|(_, mark)| names(mark.follows)) {
        return Ok(None);
    }
    let report = inspect(&path(directory, before), LogEnd::Open, UnclearStart::Either)?;
    Ok(report.is_salted.then_some((before, report)))
}

/// Returns the logs from `first_log` on, in order, and the numbers of those that are missing although later ones are
/// there. Writes in them are lost. Only a new database has no logs at all.
///
/// # Errors
///
/// Returns an error if the directory can't be read.
pub fn live(directory: &Path, first_log: u64) -> Result<(Vec<LiveLog>, Vec<u64>), EngineError> {
    let numbers = list(directory).map_err(WalError::from)?;
    let live: Vec<_> = numbers
        .into_iter()
        .filter(|&number| number >= first_log)
        .collect();
    let last = live.last().copied().unwrap_or(first_log);
    let missing = (first_log..last).filter(|number| live.binary_search(number).is_err());
    let missing = missing.collect();

    // A log is replaced only after all of its writes are durable. If that is interrupted once the new log exists, it
    // has no writes, though, and the old one can get more after that.
    let mut later_are_empty = true;
    let mut logs = Vec::with_capacity(live.len());
    for number in live.into_iter().rev() {
        let path = path(directory, number);
        let end = if later_are_empty {
            LogEnd::Open
        } else {
            LogEnd::Closed
        };
        later_are_empty &= !Wal::has_frames(&path)?;
        logs.push(LiveLog { number, path, end });
    }
    logs.reverse();
    Ok((logs, missing))
}

/// Removes every log before `first_log`, whose contents are in segments, when an engine opens. With `keep`, a number of
/// bytes, see [`retire`].
pub fn remove_before(directory: &Path, first_log: u64, keep: Option<u64>) -> Result<(), WalError> {
    let closed = ClosedLogs::default();
    let keep = keep.map(|bytes| Keep {
        bytes,
        closed: &closed,
    });
    for number in list(directory)? {
        if number < first_log {
            retire(directory, number, keep)?;
        }
    }
    // Restores the marker in case it was deleted by hand.
    if first_log > 0 {
        remove(directory, 0)?;
    }
    Ok(())
}

/// Removes what is left of logs whose creation was interrupted. None of them had any writes.
pub fn remove_unfinished(directory: &Path) -> Result<(), WalError> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let log = name
            .to_str()
            .and_then(|name| name.strip_suffix(UNFINISHED_LOG_SUFFIX));
        if log.and_then(parse_name).is_some() {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// Removes a log whose contents are in segments. Log 0 is replaced by a marker, which stops older
/// versions of Nova from taking the directory for an empty database.
pub fn remove(directory: &Path, number: u64) -> Result<(), WalError> {
    let path = path(directory, number);
    // A start kept it because writes are missing. It stays until someone deletes it, or a full disk needs the space
    // (`recovery::remove_oldest_kept`).
    if on_disk(|| recovery::has_note(&path))
        && !matches!(on_disk(|| Wal::is_moved(&path)), Ok(true))
    {
        // The rename and the synchronization of its directory, as one.
        on_disk(|| recovery::rename_kept(&path))?;
    }
    if number > 0 {
        return match on_disk(|| fs::remove_file(path)) {
            Err(error) if error.kind() != ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        };
    }
    match on_disk(|| Wal::is_moved(&path)) {
        Ok(true) => Ok(()),
        Ok(false) => on_disk(|| Wal::mark_moved(path)),
        Err(WalError::Io(error)) if error.kind() == ErrorKind::NotFound => {
            on_disk(|| Wal::mark_moved(path))
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod earlier_tests;

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        fs,
        io::{self, ErrorKind},
        path::Path,
    };

    use nova_storage::{LogEnd, LogPosition, Wal};
    use nova_types::{Point, SeriesKey};
    use tempfile::tempdir;

    use super::{delete_kept, kept_bytes, kept_path, live, parse_name, path, remove_before};
    use crate::last_change::{ClosedLogs, LastChange};

    /// A disk can be so full that the note doesn't fit. The logs that go make room for it.
    #[test]
    fn a_note_that_does_not_fit_is_written_once_the_logs_are_gone() {
        let directory = tempdir().unwrap();
        let series: SeriesKey = "cpu".parse().unwrap();
        fs::create_dir(directory.path().join(super::KEPT_DIRECTORY_NAME)).unwrap();
        for number in 1..=3 {
            let position = LogPosition {
                stream: [1; 16],
                term_number: 1,
                term_id: [2; 16],
                position: 2 * number - 2,
            };
            let path = kept_path(directory.path(), number);
            let mut wal = Wal::create_at(path, Some(&position), None).unwrap();
            for timestamp in 0..2 {
                wal.append(&series, &Point::new(timestamp, 1.0)).unwrap();
            }
        }
        let bytes = kept_bytes(directory.path());
        let attempts = Cell::new(0);
        let write = |last: &LastChange, to: &Path| {
            attempts.set(attempts.get() + 1);
            if kept_path(to, 2).exists() {
                return Err(io::Error::from(ErrorKind::StorageFull));
            }
            last.write(to)
        };
        let closed = ClosedLogs::default();
        let (freed, count) = delete_kept(directory.path(), &closed, |_| 2, write).unwrap();
        assert_eq!((count, attempts.get()), (2, 2));
        assert_eq!(freed + kept_bytes(directory.path()), bytes);
        let last = LastChange::read(directory.path()).unwrap();
        assert_eq!((last.stream, last.position), ([1; 16], 4));
    }

    #[test]
    fn names_are_parsed_exactly() {
        for number in [0, 1, 42, u64::MAX] {
            let path = path(Path::new("data"), number);
            let name = path.file_name().unwrap().to_str().unwrap();
            assert_eq!(parse_name(name), Some(number), "{name}");
        }
        for name in [
            "nova.wal.damaged-1",
            "nova.wal.moved",
            "nova-1.wal",
            "nova-00000000000000000000.wal",
            "nova-0000000000000000000a.wal",
            "nova-99999999999999999999.wal",
            "nova.lock",
        ] {
            assert_eq!(parse_name(name), None, "{name}");
        }
    }

    #[test]
    fn only_the_last_log_with_contents_can_have_an_unfinished_end() {
        let directory = tempdir().unwrap();
        let ends = |contents: &[&[u8]]| -> Vec<_> {
            for (number, bytes) in (0..).zip(contents) {
                fs::write(path(directory.path(), number), bytes).unwrap();
            }
            let (logs, missing) = live(directory.path(), 0).unwrap();
            assert_eq!(missing, []);
            logs.iter().map(|log| log.end).collect()
        };
        assert!(ends(&[]).is_empty());
        assert_eq!(ends(&[b"a"]), [LogEnd::Open]);
        assert_eq!(ends(&[b"a", b""]), [LogEnd::Open; 2]);
        assert_eq!(ends(&[b"a", b"b"]), [LogEnd::Closed, LogEnd::Open]);
    }

    #[test]
    fn gaps_are_found_and_old_logs_are_removed() {
        let directory = tempdir().unwrap();
        let log = |number| path(directory.path(), number);
        for number in [0, 1, 2, 4] {
            fs::write(log(number), b"x").unwrap();
        }
        let numbers = |first| {
            let (logs, missing) = live(directory.path(), first).unwrap();
            (
                logs.iter().map(|log| log.number).collect::<Vec<_>>(),
                missing,
            )
        };
        assert_eq!(numbers(1), (vec![1, 2, 4], vec![3]));
        assert_eq!(numbers(0), (vec![0, 1, 2, 4], vec![3]));
        // Nothing tells whether later ones are missing.
        assert_eq!(numbers(5), (vec![], vec![]));
        assert_eq!(numbers(4), (vec![4], vec![]));

        for _ in 0..2 {
            remove_before(directory.path(), 4, None).unwrap();
            assert!(Wal::is_moved(log(0)).unwrap());
            assert!(!log(1).exists() && !log(2).exists() && log(4).exists());
        }
        fs::remove_file(log(0)).unwrap();
        remove_before(directory.path(), 4, None).unwrap();
        assert!(Wal::is_moved(log(0)).unwrap());
    }
}
