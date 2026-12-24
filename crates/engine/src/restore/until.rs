//! Which logs of an old data directory a restore replays after a backup, and where it stops (RFC 0020, part 3).
//!
//! Their changes are carried out in the new database as a replica carries out those of its primary, up to the place
//! where the restore stops. Deletions, limits, rollups and created series are commands in the logs, so they come back
//! in their order.

use std::path::{Path, PathBuf};

use nova_storage::{
    Change, LogPosition, Moment, MomentsEnd, WalError,
    position::{LogStart, Noted},
    read_changes, read_moments,
};

use crate::{DiskLimits, Engine, EngineError, EngineOptions, UtcTime, logs};

/// Marks further apart than this say that the clock jumped, or that the log wasn't synchronized for a while.
const JUMP_MS: i64 = 60_000;

/// Where a restore with logs stops.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Until {
    /// At the end of the logs, the last intact write.
    End,
    /// In front of the first mark that is later than this time, in milliseconds since 1970.
    Time(i64),
    /// In front of this byte of this log, where a frame begins or the log ends.
    Position { log: u64, byte: u64 },
}

/// The logs of an old data directory that a restore replays after a backup.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RestoreLogs {
    pub directory: PathBuf,
    pub until: Until,
}

/// Where a restore with logs stopped, and what it replayed.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Stopped {
    /// The log and the byte in front of which it stopped.
    pub log: u64,
    pub byte: u64,
    /// The changes that it carried out.
    pub changes: u64,
    /// The time of the last mark before the place where it stopped, and of the first one after it in the same log, if
    /// there are.
    pub mark_before: Option<i64>,
    pub mark_after: Option<i64>,
    /// Whether it stopped at the end of the live log of the old directory, which was intact.
    pub is_end: bool,
    /// Whether it stopped at the chosen moment or place, and not at the end of the logs.
    pub is_moment: bool,
    /// Marks after the place where it stopped, in the same log, that went back or jumped by more than a minute: the
    /// times before and after.
    pub jumps: Vec<(i64, i64)>,
}

/// A log to copy, and where it ends.
#[derive(Debug, Eq, PartialEq)]
pub(super) struct Part {
    pub number: u64,
    pub path: PathBuf,
    pub cut: u64,
}

/// What reading one log found.
#[derive(Default)]
struct Read {
    position: Option<LogPosition>,
    cut: Option<u64>,
}

/// Finds the logs that follow a backup and where to stop, without changing anything in the old directory. Its server
/// mustn't run, so its lock is held while it is read.
pub(super) fn plan(
    backup: &Path,
    first_log: u64,
    backup_ms: i64,
    now_ms: i64,
    options: &RestoreLogs,
) -> Result<(Stopped, Vec<Part>), EngineError> {
    let start = noted_start(backup, backup_ms)?;
    if let Until::Time(time) = options.until {
        check_time(time, backup_ms, now_ms)?;
    }
    let old = &options.directory;
    if !old.is_dir() {
        return refuse(format!("{} isn't a data directory", old.display()));
    }
    let _lock = crate::lock_data_directory(old)?;
    let live = logs::list(old).map_err(WalError::from)?.last().copied();
    let mut parts = Vec::new();
    let mut stopped = Stopped::default();
    let mut expected = start.position;
    let mut is_stopped = false;
    let mut number = first_log;
    while !is_stopped {
        let Some(path) = logs::find(old, number) else {
            if number == first_log {
                return refuse(format!(
                    "{} has no log {number}, where the logs after the backup begin. It may have gone to make room on \
                     the disk. {}. Choose a later backup",
                    old.display(),
                    only_the_backup(backup_ms)
                ));
            }
            let numbers = logs::all_numbers(old).map_err(WalError::from)?;
            if numbers.iter().any(|later| *later > number) {
                return refuse(format!(
                    "{} has no log {number}, but later ones: changes are missing. {}",
                    old.display(),
                    last_moment(&stopped, backup_ms)
                ));
            }
            break;
        };
        let (mut read, end) =
            read_log(&path, number, options.until, &mut stopped, &mut is_stopped)?;
        // The first frame says where the log begins, and it must be where the logs before it end.
        let at = read.position.filter(|at| at.stream == start.stream);
        let Some(at) = at else {
            return refuse(format!(
                "{} belongs to another history than the backup. {}",
                path.display(),
                last_moment(&stopped, backup_ms)
            ));
        };
        if at.position != expected {
            return refuse(format!(
                "{} doesn't begin where the logs before it end: changes are missing. {}",
                path.display(),
                last_moment(&stopped, backup_ms)
            ));
        }
        expected = start.position + stopped.changes;
        let (end_byte, is_damaged) = match end {
            MomentsEnd::Intact(byte) => (byte, false),
            MomentsEnd::Damaged(byte) => (byte, true),
        };
        if !is_stopped
            && options.until
                == (Until::Position {
                    log: number,
                    byte: end_byte,
                })
        {
            is_stopped = true;
            read.cut = Some(end_byte);
        }
        if is_damaged && !is_stopped {
            return refuse(format!(
                "{} is damaged at byte {end_byte}. {}",
                path.display(),
                last_moment(&stopped, backup_ms)
            ));
        }
        stopped.log = number;
        stopped.byte = read.cut.unwrap_or(end_byte);
        // Also without a stop, a frame that was being written when the server ended is left out, as a start would.
        parts.push(Part {
            number,
            path,
            cut: stopped.byte,
        });
        number += 1;
    }
    stopped.is_moment = is_stopped;
    if !is_stopped {
        stopped.is_end = live == Some(stopped.log) && logs::path(old, stopped.log).is_file();
        check_end(&stopped, options)?;
    }
    Ok((stopped, parts))
}

/// Reads one log for [`plan`], and notes in `stopped` what it holds up to the place where the restore stops.
fn read_log(
    path: &Path,
    number: u64,
    until: Until,
    stopped: &mut Stopped,
    is_stopped: &mut bool,
) -> Result<(Read, MomentsEnd), EngineError> {
    let mut read = Read::default();
    let mut last_mark = stopped.mark_before;
    let end = read_moments(path, |before, moment| {
        if !*is_stopped
            && let Until::Position { log, byte } = until
            && log == number
            && before == byte
        {
            *is_stopped = true;
            read.cut = Some(byte);
        }
        match moment {
            Moment::Position(at) => read.position = Some(at),
            Moment::Write if !*is_stopped => stopped.changes += 1,
            Moment::Write => {}
            Moment::Mark(mark) => {
                let time = mark.time_ms;
                if !*is_stopped && matches!(until, Until::Time(until) if time > until) {
                    *is_stopped = true;
                    read.cut = Some(before);
                }
                if *is_stopped {
                    if let Some(last) = last_mark
                        && (time < last || time - last > JUMP_MS)
                    {
                        stopped.jumps.push((last, time));
                    }
                    stopped.mark_after.get_or_insert(time);
                } else {
                    stopped.mark_before = Some(time);
                }
                last_mark = Some(time);
            }
        }
        true
    })
    .map_err(|error| refusal(format!("{} can't be read: {error}", path.display())))?;
    Ok((read, end))
}

/// Refuses a moment before the backup or in the future.
fn check_time(time: i64, backup_ms: i64, now_ms: i64) -> Result<(), EngineError> {
    if time < backup_ms {
        return refuse(format!(
            "the backup is from {}, after {}. Choose an older one",
            UtcTime::from_millis(backup_ms),
            UtcTime::from_millis(time)
        ));
    }
    if time > now_ms {
        return refuse(format!(
            "{} is in the future: it is now {}",
            UtcTime::from_millis(time),
            UtcTime::from_millis(now_ms)
        ));
    }
    Ok(())
}

/// Refuses a restore that reached the end of the logs without its moment or place, unless the end is the moment.
fn check_end(stopped: &Stopped, options: &RestoreLogs) -> Result<(), EngineError> {
    match options.until {
        Until::End => Ok(()),
        Until::Position { log, byte } => refuse(format!(
            "no frame of log {log} begins at byte {byte}. Use a place that a restore printed"
        )),
        // Without a later mark, the end is the moment if nothing is missing after it.
        Until::Time(_) if stopped.is_end => Ok(()),
        Until::Time(_) => refuse(format!(
            "the logs reach until {}, and the live log of {} is missing, so writes after that may be missing",
            stopped.mark_before.map_or_else(
                || "the backup".to_owned(),
                |ms| UtcTime::from_millis(ms).to_string()
            ),
            options.directory.display()
        )),
    }
}

/// Returns where the logs after a backup begin, or refuses.
fn noted_start(backup: &Path, backup_ms: i64) -> Result<LogStart, EngineError> {
    match nova_storage::position::read(backup).map_err(WalError::from)? {
        Noted::At(start) => Ok(start),
        Noted::Missing => refuse(format!(
            "{} doesn't say where the logs after it begin: the database didn't archive logs when it was made. Choose a \
             backup made after log_archive_max_bytes was set. {}, without --logs",
            backup.display(),
            only_the_backup(backup_ms)
        )),
        Noted::Damaged(reason) => refuse(format!(
            "{} is damaged ({reason}), so the logs after the backup can't be found. {}, without --logs, or choose \
             another backup",
            backup.join(nova_storage::position::FILE_NAME).display(),
            only_the_backup(backup_ms)
        )),
    }
}

/// Says up to which moment a restore is possible, at a refusal.
fn last_moment(stopped: &Stopped, backup_ms: i64) -> String {
    match stopped.mark_before {
        Some(ms) => format!(
            "A restore is possible up to {}, the last moment before it",
            UtcTime::from_millis(ms)
        ),
        None => only_the_backup(backup_ms),
    }
}

fn only_the_backup(backup_ms: i64) -> String {
    format!(
        "Only the backup itself can be restored, which reaches {}",
        UtcTime::from_millis(backup_ms)
    )
}

const fn refusal(text: String) -> EngineError {
    EngineError::RestoreRefused(text)
}

fn refuse<T>(text: String) -> Result<T, EngineError> {
    Err(refusal(text))
}

/// How many bytes of changes are carried out at a time.
const BATCH_BYTES: usize = 4 << 20;

/// Carries out the changes of the logs in the database that a restore has written, in order, as a replica carries out
/// those of its primary. So deletions and other commands take effect as they did, which a start, that only replays
/// writes, wouldn't do.
pub(super) fn apply(directory: &Path, parts: &[Part], disk: DiskLimits) -> Result<(), EngineError> {
    let options = EngineOptions {
        disk,
        ..EngineOptions::default()
    };
    let engine = Engine::open_restoring(directory, options)?;
    let mut payloads = Vec::new();
    let mut bytes = 0;
    for part in parts {
        let mut failed = None;
        read_changes(&part.path, 0, part.cut, |_, change| {
            let Change::Write(payload) = change else {
                return true;
            };
            payloads.push(payload.to_vec());
            bytes += payload.len();
            if bytes < BATCH_BYTES {
                return true;
            }
            bytes = 0;
            let applied = engine.apply_changes(&payloads);
            payloads.clear();
            failed = applied.err();
            failed.is_none()
        })
        .map_err(|error| refusal(format!("{} can't be read: {error}", part.path.display())))?;
        if let Some(error) = failed {
            return Err(error);
        }
    }
    engine.apply_changes(&payloads)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{path::Path, thread, time::Duration};

    use nova_types::Point;
    use tempfile::tempdir;

    use super::{RestoreLogs, Until};
    use crate::{
        Durability, Engine, EngineOptions, ReplicationOptions, RestoreOptions, restore,
        restore_with_logs, system_time,
    };

    fn engine_options(stream: u8) -> EngineOptions {
        EngineOptions {
            durability: Durability::Always,
            replication: Some(ReplicationOptions {
                stream: [stream; 16],
                term: (1, [8; 16]),
                start: 0,
                keep_log_bytes: 1 << 30,
            }),
            ..EngineOptions::default()
        }
    }

    fn write(engine: &Engine, timestamps: std::ops::RangeInclusive<i64>) {
        for timestamp in timestamps {
            engine
                .write("cpu".parse().unwrap(), &Point::new(timestamp, 1.0))
                .unwrap();
        }
    }

    fn timestamps(directory: &Path) -> Vec<i64> {
        let engine = Engine::open(directory).unwrap();
        let points = engine
            .range(&"cpu".parse().unwrap(), i64::MIN, i64::MAX)
            .unwrap();
        points.iter().map(|point| point.timestamp).collect()
    }

    /// A database with a backup after points 1 to 3, and points 4 to 7 after it, with a moment between 5 and 6, when
    /// points 1 to 5 are deleted. Some of the later ones are in a kept log.
    fn old_database(old: &Path, backups: &Path) -> i64 {
        let engine = Engine::open_with_options(old, engine_options(7)).unwrap();
        write(&engine, 1..=3);
        engine.back_up(backups, Some("a")).unwrap();
        write(&engine, 4..=4);
        engine.move_logs_to_segments().unwrap();
        write(&engine, 5..=5);
        engine.move_logs_to_segments().unwrap();
        thread::sleep(Duration::from_millis(20));
        let moment = system_time();
        thread::sleep(Duration::from_millis(20));
        engine.delete_series("cpu".parse().unwrap(), 1, 5).unwrap();
        write(&engine, 6..=7);
        moment
    }

    #[test]
    fn the_logs_after_a_backup_are_replayed_to_the_end_or_a_moment() {
        let (old, backups, places) = (tempdir().unwrap(), tempdir().unwrap(), tempdir().unwrap());
        let moment = old_database(old.path(), backups.path());
        let backup = backups.path().join("a");
        let logs = |until| RestoreLogs {
            directory: old.path().to_owned(),
            until,
        };
        let options = RestoreOptions::default();
        for (name, until, changes, expected) in [
            ("end", Until::End, 5, &[6, 7][..]),
            ("moment", Until::Time(moment), 2, &[1, 2, 3, 4, 5]),
        ] {
            let restored = places.path().join(name);
            let report = restore_with_logs(&backup, &restored, options, &logs(until)).unwrap();
            let stopped = report.logs.unwrap();
            assert_eq!(stopped.changes, changes, "{name}");
            assert_eq!(stopped.is_end, until == Until::End, "{name}");
            assert_eq!(stopped.is_moment, until != Until::End, "{name}");
            assert_eq!(timestamps(&restored), expected, "{name}");
            // A history of its own: the server starts a new stream for it.
            for file in ["POSITION", "REPLICATION"] {
                assert!(!restored.join(file).exists(), "{name}: {file}");
            }
        }
        // The backup alone.
        let restored = places.path().join("alone");
        restore(&backup, &restored, options).unwrap();
        assert_eq!(timestamps(&restored), [1, 2, 3]);

        // The place that a restore printed stops there too.
        let stopped = restore_with_logs(
            &backup,
            &places.path().join("again"),
            options,
            &logs(Until::Time(moment)),
        )
        .unwrap()
        .logs
        .unwrap();
        let restored = places.path().join("position");
        let until = Until::Position {
            log: stopped.log,
            byte: stopped.byte,
        };
        restore_with_logs(&backup, &restored, options, &logs(until)).unwrap();
        assert_eq!(timestamps(&restored), [1, 2, 3, 4, 5]);
    }

    #[test]
    fn logs_that_dont_fit_are_refused_and_nothing_is_written() {
        let (old, backups, places) = (tempdir().unwrap(), tempdir().unwrap(), tempdir().unwrap());
        old_database(old.path(), backups.path());
        let backup = backups.path().join("a");
        let options = RestoreOptions::default();
        let refused = |directory: &Path, until| {
            let restored = places.path().join("refused");
            let logs = RestoreLogs {
                directory: directory.to_owned(),
                until,
            };
            let error = restore_with_logs(&backup, &restored, options, &logs).unwrap_err();
            assert_eq!(error.code(), "RESTORE_REFUSED", "{error}");
            assert!(!restored.exists());
            error.to_string()
        };
        assert!(refused(old.path(), Until::Time(0)).contains("Choose an older one"));
        let future = system_time() + 3_600_000;
        assert!(refused(old.path(), Until::Time(future)).contains("in the future"));

        // Another history, with the same numbers of logs.
        let other = tempdir().unwrap();
        let engine = Engine::open_with_options(other.path(), options_of_other()).unwrap();
        write(&engine, 1..=3);
        engine.back_up(places.path(), Some("other")).unwrap();
        write(&engine, 4..=7);
        drop(engine);
        let refusal = refused(other.path(), Until::End);
        assert!(refusal.contains("another history"), "{refusal}");
        assert!(refusal.contains("Only the backup itself"), "{refusal}");

        // A server that runs there.
        let engine = Engine::open_with_options(old.path(), engine_options(7)).unwrap();
        let restored = places.path().join("locked");
        let logs = RestoreLogs {
            directory: old.path().to_owned(),
            until: Until::End,
        };
        let error = restore_with_logs(&backup, &restored, options, &logs).unwrap_err();
        assert_eq!(error.code(), "DATA_DIRECTORY_LOCKED", "{error}");
        assert!(!restored.exists());
        drop(engine);

        // A gap.
        let kept = old.path().join(crate::logs::KEPT_DIRECTORY_NAME);
        let list = || {
            let mut names: Vec<_> = std::fs::read_dir(&kept)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            names.sort();
            names
        };
        // The background thread may still be moving the last one.
        let started = std::time::Instant::now();
        while list().len() < 3 {
            assert!(started.elapsed() < Duration::from_secs(10), "{:?}", list());
            thread::sleep(Duration::from_millis(1));
        }
        let names = list();
        // The last one is the second after the backup, and the live log follows.
        let last = names.last().unwrap().clone();
        let gap = places.path().join("gap");
        std::fs::rename(&last, &gap).unwrap();
        let refusal = refused(old.path(), Until::End);
        assert!(refusal.contains("changes are missing"), "{refusal}");
        assert!(refusal.contains("A restore is possible up to"), "{refusal}");
        std::fs::rename(&gap, &last).unwrap();

        // A damaged POSITION counts as missing.
        let position = backup.join("POSITION");
        let mut bytes = std::fs::read(&position).unwrap();
        bytes[5] ^= 1;
        std::fs::write(&position, bytes).unwrap();
        let refusal = refused(old.path(), Until::End);
        assert!(refusal.contains("is damaged"), "{refusal}");
        assert!(refusal.contains("Only the backup itself"), "{refusal}");
    }

    fn options_of_other() -> EngineOptions {
        engine_options(9)
    }
}
