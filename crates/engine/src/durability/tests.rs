use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{Error, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering::SeqCst},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use nova_storage::{LogEnd, Mark, UnclearStart, inspect};
use nova_types::{Point, SeriesKey};
use nova_wal::sync::watch::{Watch, watch};
use tempfile::{TempDir, tempdir};

use super::{Busy, Durability, MARK_PERIOD, Unsynced, Waiter, Waiting};
use crate::{
    Description, Engine, EngineOptions, Hook, MAX_LOG_BYTES, PreparedWrite,
    checkpoint::{
        Stage,
        tests::{copy_at_one_moment, hook, limits},
    },
};

/// The length of a mark in a log, with its header.
const MARK_FRAME_BYTES: u64 = 12 + 19;

/// Long enough that the background thread does nothing during a test.
const NEVER: Duration = Duration::from_secs(1_000);

fn options(durability: Durability, segment_points: usize, max_unsynced: Duration) -> EngineOptions {
    EngineOptions {
        limits: limits(segment_points),
        durability,
        max_unsynced,
        ..EngineOptions::default()
    }
}

fn series() -> SeriesKey {
    "cpu".parse().unwrap()
}

fn write(engine: &Engine, timestamp: i64) -> Result<(), crate::EngineError> {
    engine.write(series(), &Point::new(timestamp, 1.0))
}

fn timestamps(engine: &Engine) -> Vec<i64> {
    let points = engine.range(&series(), i64::MIN, i64::MAX).unwrap();
    points.iter().map(|point| point.timestamp).collect()
}

fn wait_until(what: &str, mut is_done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !is_done() {
        assert!(started.elapsed() < Duration::from_secs(10), "{what}");
        thread::sleep(Duration::from_millis(1));
    }
}

fn is_background() -> bool {
    thread::current().name() == Some("nova-log-sync")
}

#[test]
fn names_can_be_parsed() {
    for durability in Durability::ALL {
        assert_eq!(durability.to_string().parse(), Ok(durability));
    }
    // The old name of fast still works.
    assert_eq!("unsafe".parse(), Ok(Durability::Fast));
    assert!("Fast".parse::<Durability>().is_err());
    assert_eq!(Durability::default(), Durability::Group);
}

#[test]
fn the_oldest_write_counts_until_it_is_durable() {
    let first = Instant::now();
    let time = |seconds| first + Duration::from_secs(seconds);
    let mut unsynced = Unsynced::default();
    assert!(!unsynced.start());
    unsynced.add(time(0));
    unsynced.add(time(1));
    assert_eq!(unsynced.oldest(), Some(time(0)));
    assert!(unsynced.start());
    unsynced.add(time(2));
    assert_eq!(unsynced.oldest(), Some(time(0)));
    unsynced.fail();
    assert_eq!(unsynced.oldest(), Some(time(0)));
    assert!(unsynced.start());
    unsynced.add(time(3));
    unsynced.in_progress = None;
    assert_eq!(unsynced.oldest(), Some(time(3)));
}

#[test]
fn each_mode_synchronizes_as_often_as_it_promises() {
    for (durability, appends, unsynced) in [
        (Durability::Always, 3, false),
        (Durability::Group, 1, false),
        (Durability::Fast, 1, true),
    ] {
        let directory = tempdir().unwrap();
        let options = options(durability, 100, NEVER);
        let engine = Engine::open_with_options(directory.path(), options).unwrap();
        let writes = (0..3)
            .map(|time| PreparedWrite::point(series(), Point::new(time, 1.0)).unwrap())
            .collect();
        let results = engine.commit(writes).unwrap();
        assert!(results.len() == 3 && results.iter().all(Result::is_ok));
        assert_eq!(timestamps(&engine), [0, 1, 2]);

        let metrics = engine.metrics();
        assert_eq!(metrics.log_append_seconds.count(), appends, "{durability}");
        assert_eq!(metrics.log_sync_seconds.count(), 0);
        assert_eq!(!engine.status().unsynced_for.is_zero(), unsynced);
        assert!(engine.status().is_background_running);

        engine.flush().unwrap();
        assert!(engine.status().unsynced_for.is_zero());
        let syncs = metrics.log_sync_seconds.count();
        assert_eq!(syncs, u64::from(unsynced), "{durability}");
    }
}

#[test]
fn with_always_each_write_has_its_own_result() {
    let directory = tempdir().unwrap();
    let mut options = options(Durability::Always, 100, NEVER);
    options.limits.series.series = 1;
    let engine = Engine::open_with_options(directory.path(), options).unwrap();
    let writes = [("cpu", 0), ("mem", 1), ("cpu", 2)].map(|(key, time)| {
        PreparedWrite::point(key.parse().unwrap(), Point::new(time, 1.0)).unwrap()
    });
    let results = engine.commit(writes.into()).unwrap();
    let is_stored: Vec<_> = results.iter().map(Result::is_ok).collect();
    assert_eq!(is_stored, [true, false, true]);
}

#[test]
fn a_commit_counts_the_series_that_each_write_creates() {
    let directory = tempdir().unwrap();
    let options = options(Durability::Group, 100, NEVER);
    let engine = Engine::open_with_options(directory.path(), options).unwrap();
    let described: SeriesKey = "described".parse().unwrap();
    engine
        .create_series(described, Description::default())
        .unwrap();
    let batch = |keys: &[&str]| {
        let points = keys
            .iter()
            .map(|key| (key.parse().unwrap(), Point::new(0, 1.0)));
        PreparedWrite::batch(points).unwrap()
    };
    let writes = || {
        vec![
            batch(&["cpu", "cpu", "described"]),
            batch(&["cpu"]),
            batch(&["mem", "described", "disk"]),
        ]
    };
    let count = |writes| -> Vec<_> {
        let results = engine.commit(writes).unwrap();
        results.into_iter().map(Result::unwrap).collect()
    };
    // A described series counts when its first point arrives.
    assert_eq!(count(writes()), [2, 0, 2]);
    assert_eq!(count(writes()), [0, 0, 0]);
}

#[test]
fn writes_become_durable_soon_without_more_writes() {
    let directory = tempdir().unwrap();
    let options = options(Durability::Fast, 100, Duration::from_millis(400));
    let engine = Engine::open_with_options(directory.path(), options).unwrap();
    let syncs = || engine.metrics().log_sync_seconds.count();
    for time in 0..2 {
        write(&engine, time).unwrap();
        let expected = syncs() + 1;
        wait_until("the write was not synchronized", || syncs() == expected);
        assert!(engine.status().unsynced_for.is_zero());
    }
    // Nothing is synchronized again without a reason.
    let before = syncs();
    thread::sleep(Duration::from_millis(500));
    assert_eq!(syncs(), before);
}

/// The disk takes longer than writes may stay in danger. They have to wait for it then.
#[test]
fn writes_wait_for_a_slow_disk_instead_of_breaking_the_promise() {
    const LIMIT: Duration = Duration::from_millis(100);
    let directory = tempdir().unwrap();
    let (release, held) = mpsc::channel::<()>();
    let held = Mutex::new(held);
    let background_syncs = Arc::new(AtomicUsize::new(0));
    let foreground_syncs = Arc::new(AtomicUsize::new(0));
    let (background, foreground) = (Arc::clone(&background_syncs), Arc::clone(&foreground_syncs));
    let slow = hook(move |stage| {
        if stage == Stage::LogSync {
            if is_background() {
                background.fetch_add(1, SeqCst);
                let _ = held.lock().unwrap().recv();
            } else {
                foreground.fetch_add(1, SeqCst);
            }
        }
        Ok(())
    });
    let options = options(Durability::Fast, 100, LIMIT);
    let engine = Engine::open_with_hook(directory.path(), options, slow).unwrap();
    // Dropped before the engine, which waits for the hook. A failure here would hang otherwise.
    let release = release;
    write(&engine, 0).unwrap();
    wait_until("no synchronization started", || {
        background_syncs.load(SeqCst) == 1
    });
    // Writes go on while the disk is busy.
    write(&engine, 1).unwrap();
    wait_until("time does not pass", || {
        engine.status().unsynced_for >= LIMIT
    });
    let before = foreground_syncs.load(SeqCst);
    let last_written = Instant::now();
    write(&engine, 2).unwrap();
    assert_eq!(foreground_syncs.load(SeqCst), before + 1);
    // Only the last write is left. The earlier ones are older than it, however slow the machine is.
    let unsynced_for = engine.status().unsynced_for;
    assert!(unsynced_for <= last_written.elapsed());
    drop(release);
    drop(engine);
}

/// After a failure, the log can't be trusted even if the next attempt succeeds. The points must reach
/// the disk in another way, and no write is accepted before that is possible.
#[test]
fn a_failed_synchronization_stops_writes_and_stores_the_points_again() {
    for in_background in [false, true] {
        let directory = tempdir().unwrap();
        let is_failing = Arc::new(AtomicBool::new(false));
        let fails = Arc::clone(&is_failing);
        let fail = hook(move |stage| {
            if stage == Stage::LogSync && fails.load(SeqCst) {
                return Err(Error::other("injected failure"));
            }
            Ok(())
        });
        let max_unsynced = if in_background {
            Duration::from_millis(20)
        } else {
            NEVER
        };
        let options = options(Durability::Fast, 100, max_unsynced);
        let engine = Engine::open_with_hook(directory.path(), options, fail).unwrap();
        let log = engine.wal_path();

        is_failing.store(true, SeqCst);
        write(&engine, 0).unwrap();
        if in_background {
            wait_until("the failure was not reported", || {
                engine.status().sync_failure.is_some()
            });
        } else {
            assert_eq!(engine.flush().unwrap_err().code(), "IO");
        }
        for _ in 0..2 {
            assert_eq!(write(&engine, 1).unwrap_err().code(), "IO");
        }
        assert_eq!(timestamps(&engine), [0]);
        assert!(engine.status().sync_failure.unwrap().contains("injected"));
        assert!(!engine.status().unsynced_for.is_zero());
        assert!(engine.metrics().log_sync_failures.get() >= 3);
        assert_eq!(engine.wal_path(), log);

        is_failing.store(false, SeqCst);
        write(&engine, 2).unwrap();
        assert_eq!(engine.status().sync_failure, None);
        assert_ne!(engine.wal_path(), log);
        wait_until("the points were not stored again", || {
            engine.disk_segment_count() == 1
        });
        drop(engine);
        let engine = Engine::open_with_limits(directory.path(), limits(100)).unwrap();
        assert_eq!(timestamps(&engine), [0, 2]);
    }
}

/// A failed write can cost the log a mark that wasn't synchronized. A start would cut the log there, so no later write may go
/// into it, even while no new log can be started.
#[test]
fn nothing_follows_a_mark_that_a_failed_write_can_have_lost() {
    for has_mark in [false, true] {
        let directory = tempdir().unwrap();
        let failing = Arc::new(Mutex::new(None));
        let fails = Arc::clone(&failing);
        let fail = hook(move |stage| {
            if *fails.lock().unwrap() == Some(stage) {
                return Err(Error::other("injected failure"));
            }
            Ok(())
        });
        let options = options(Durability::Group, 100, NEVER);
        let engine = Engine::open_with_hook(directory.path(), options, fail).unwrap();
        let log = engine.wal_path();
        write(&engine, 0).unwrap();
        if has_mark {
            engine.shared.mark_log(&mut engine.shared.lock_log());
        }

        *failing.lock().unwrap() = Some(Stage::Append);
        assert_eq!(write(&engine, 1).unwrap_err().code(), "IO");
        *failing.lock().unwrap() = Some(Stage::LogCreating);
        for _ in 0..2 {
            assert_eq!(write(&engine, 2).is_err(), has_mark);
        }
        assert_eq!(engine.wal_path(), log);
        *failing.lock().unwrap() = None;
        write(&engine, 3).unwrap();
        assert_eq!(engine.wal_path() != log, has_mark);
        let expected: &[i64] = if has_mark { &[0, 3] } else { &[0, 2, 3] };
        assert_eq!(timestamps(&engine), expected);
        drop(engine);
        let engine = Engine::open_with_limits(directory.path(), limits(100)).unwrap();
        assert_eq!(timestamps(&engine), expected);
    }
}

#[test]
fn only_one_write_tries_to_move_points_to_disk_that_were_due_while_the_log_was_busy() {
    let directory = tempdir().unwrap();
    let tries = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&tries);
    let fail = hook(move |stage| {
        if stage == Stage::LogCreating {
            counted.fetch_add(1, SeqCst);
            return Err(Error::other("injected failure"));
        }
        Ok(())
    });
    let options = options(Durability::Group, 100, NEVER);
    let engine = Engine::open_with_hook(directory.path(), options, fail).unwrap();
    write(&engine, 0).unwrap();
    let number = engine.shared.lock_log().number;
    engine.shared.want_move(number);
    for timestamp in 1..6 {
        write(&engine, timestamp).unwrap();
    }
    assert_eq!(tries.load(SeqCst), 1);
    assert!(!engine.shared.is_move_wanted(&engine.shared.lock_log()));
    assert_eq!(timestamps(&engine), [0, 1, 2, 3, 4, 5]);
}

#[test]
fn closing_makes_writes_durable_and_opening_does_so_after_a_crash() {
    let directory = tempdir().unwrap();
    let syncs = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&syncs);
    let count = hook(move |stage| {
        counted.fetch_add(usize::from(stage == Stage::LogSync), SeqCst);
        Ok(())
    });
    let options = options(Durability::Fast, 100, NEVER);
    let engine = Engine::open_with_hook(directory.path(), options, count).unwrap();
    write(&engine, 0).unwrap();
    assert_eq!(syncs.load(SeqCst), 0);
    drop(engine);
    assert_eq!(syncs.load(SeqCst), 1);

    // The process may have ended before that, and the mode may have changed since.
    let fail = hook(|stage| match stage {
        Stage::LogSync => Err(Error::other("injected failure")),
        _ => Ok(()),
    });
    let opened = Engine::open_with_hook(directory.path(), limits(100), fail);
    assert_eq!(opened.err().unwrap().code(), "IO");
}

fn log_sizes(directory: &Path) -> BTreeMap<PathBuf, u64> {
    fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "wal"))
        .filter_map(|path| Some((path.clone(), fs::metadata(path).ok()?.len())))
        .collect()
}

/// Losing power undoes what was not synchronized. What is left must be everything up to some write,
/// including all that was promised, and the database must open without a repair.
#[test]
fn losing_power_at_any_stage_loses_only_the_last_writes() {
    const WRITES: i64 = 60;
    struct Image {
        stage: Stage,
        directory: TempDir,
        written: i64,
        promised: i64,
    }
    /// What would survive at the moment.
    #[derive(Default)]
    struct Synced {
        sizes: BTreeMap<PathBuf, u64>,
        writes: i64,
    }

    let directory = tempdir().unwrap();
    let path = directory.path().to_owned();
    let written = Arc::new(AtomicI64::new(0));
    let images = Arc::new(Mutex::new(Vec::new()));
    let synced = Mutex::new(Synced::default());
    let (stored, captured) = (Arc::clone(&written), Arc::clone(&images));
    let capture = hook(move |stage| {
        let mut synced = synced.lock().unwrap();
        let copy = copy_at_one_moment(&path);
        for (log, size) in log_sizes(copy.path()) {
            // The marker for log 0 is always durable.
            if nova_storage::Wal::is_moved(&log).unwrap() {
                continue;
            }
            let durable = synced.sizes.get(Path::new(log.file_name().unwrap()));
            let file = OpenOptions::new().write(true).open(&log).unwrap();
            file.set_len(size.min(durable.copied().unwrap_or(0)))
                .unwrap();
        }
        captured.lock().unwrap().push(Image {
            stage,
            directory: copy,
            written: stored.load(SeqCst),
            promised: synced.writes,
        });
        if stage == Stage::PreviousLogSync {
            // The log before the one in use, through its end. Log 0 comes first.
            let mut logs: Vec<_> = log_sizes(&path).into_iter().collect();
            logs.sort_by_key(|(log, _)| (!log.ends_with("nova.wal"), log.clone()));
            let (log, size) = logs.into_iter().rev().nth(1).unwrap();
            synced.sizes.insert(log.file_name().unwrap().into(), size);
        }
        if stage == Stage::LogSync {
            // This succeeds before the next stage, and nothing is written in the meantime. It only
            // covers the log in use, which is the last one by name unless there is only log 0.
            let logs = log_sizes(&path).into_iter();
            let (log, size) = logs
                .max_by_key(|(log, _)| !log.ends_with("nova.wal"))
                .unwrap();
            let name = log.file_name().unwrap().into();
            synced.sizes.insert(name, size);
            synced.writes = stored.load(SeqCst);
        }
        Ok(())
    });
    let options = options(Durability::Fast, 4, NEVER);
    let engine = Engine::open_with_hook(directory.path(), options, capture).unwrap();
    for time in 0..WRITES {
        write(&engine, time).unwrap();
        written.store(time + 1, SeqCst);
        if time % 7 == 0 {
            engine.flush().unwrap();
        }
    }
    drop(engine);

    let images = std::mem::take(&mut *images.lock().unwrap());
    assert!(images.len() > 60);
    let mut lost = 0;
    for image in images {
        let context = format!("{:?}, {} writes", image.stage, image.promised);
        let engine = Engine::open_with_options(image.directory.path(), options)
            .unwrap_or_else(|error| panic!("{context}: {error}"));
        let found = timestamps(&engine);
        let count = i64::try_from(found.len()).unwrap();
        assert_eq!(found, (0..count).collect::<Vec<_>>(), "{context}");
        assert!(count >= image.promised, "{context}: only {count} are left");
        lost += usize::from(count < image.written);
    }
    // Otherwise this would not test anything.
    assert!(lost > 10);
}

#[test]
fn a_log_also_ends_once_it_is_large() {
    let directory = tempdir().unwrap();
    let open = || {
        let options = options(Durability::Group, 100, NEVER);
        Engine::open_with_options(directory.path(), options).unwrap()
    };
    // What the engine counts is what is in the file, marks included.
    let log = |engine: &Engine| {
        let path = engine.wal_path();
        let log = engine.shared.lock_log();
        assert_eq!(log.bytes, fs::metadata(path).unwrap().len());
        log.number
    };

    let engine = open();
    assert_eq!(log(&engine), 0);
    write(&engine, 1).unwrap();
    assert_eq!(log(&engine), 0);
    drop(engine);
    // What was written before the start counts, too.
    let engine = open();
    write(&engine, 2).unwrap();
    assert_eq!(log(&engine), 0);

    // The first write after this reaches the limit, and the next one is in a new log.
    engine.shared.lock_log().bytes = MAX_LOG_BYTES - 1;
    write(&engine, 3).unwrap();
    assert_eq!(log(&engine), 1);
    write(&engine, 4).unwrap();
    assert_eq!(log(&engine), 1);
    write(&engine, 5).unwrap();
    assert_eq!(log(&engine), 1);
    assert_eq!(timestamps(&engine), [1, 2, 3, 4, 5]);
    drop(engine);
    assert_eq!(timestamps(&open()), [1, 2, 3, 4, 5]);
}

/// Writes that wait for memory keep the log locked, so nothing else could synchronize it.
#[test]
fn nothing_stays_in_danger_while_writes_wait_for_memory() {
    let directory = tempdir().unwrap();
    let mut options = options(Durability::Fast, 100, NEVER);
    options.limits.memory.total_bytes = 64 * 1024;
    options.limits.memory.segment_bytes = 8 * 1024;
    let fail = hook(|stage| match stage {
        Stage::SegmentWritten => Err(Error::other("injected failure")),
        _ => Ok(()),
    });
    let engine = Engine::open_with_hook(directory.path(), options, fail).unwrap();
    let refused = (0..100_000).find_map(|time| write(&engine, time).err());
    assert_eq!(refused.unwrap().code(), "MEMORY_LIMIT");
    assert!(engine.status().unsynced_for.is_zero());
}

/// The log was synchronized and replaced while the background thread was still busy with it. What
/// happens there no longer matters, since the points are moving to a segment.
#[test]
fn a_late_failure_does_not_affect_the_next_log() {
    let directory = tempdir().unwrap();
    let (release, held) = mpsc::channel::<()>();
    let held = Mutex::new(held);
    let background_syncs = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&background_syncs);
    let late = hook(move |stage| {
        if stage == Stage::LogSync && is_background() && counted.fetch_add(1, SeqCst) == 0 {
            let _ = held.lock().unwrap().recv();
            return Err(Error::other("injected failure"));
        }
        Ok(())
    });
    let options = options(Durability::Fast, 2, Duration::from_millis(500));
    let engine = Engine::open_with_hook(directory.path(), options, late).unwrap();
    // Dropped before the engine, which waits for the hook. A failure here would hang otherwise.
    let release = release;
    let log = engine.wal_path();
    write(&engine, 0).unwrap();
    wait_until("no synchronization started", || {
        background_syncs.load(SeqCst) == 1
    });
    write(&engine, 1).unwrap();
    assert_ne!(engine.wal_path(), log);
    let log = engine.wal_path();

    release.send(()).unwrap();
    write(&engine, 2).unwrap();
    wait_until("the next log was not synchronized", || {
        background_syncs.load(SeqCst) == 2 && engine.status().unsynced_for.is_zero()
    });
    assert_eq!(engine.metrics().log_sync_failures.get(), 0);
    assert_eq!(engine.wal_path(), log);
    assert_eq!(timestamps(&engine), [0, 1, 2]);
}

/// The failure is reported late, after another synchronization of the same log has succeeded. That
/// success proves nothing then.
#[test]
fn a_late_failure_replaces_the_log_and_is_forgotten() {
    let directory = tempdir().unwrap();
    let (release, held) = mpsc::channel::<()>();
    let held = Mutex::new(held);
    let is_held = Arc::new(AtomicBool::new(false));
    let holds = Arc::clone(&is_held);
    let late = hook(move |stage| {
        if stage == Stage::LogSync && is_background() && !holds.swap(true, SeqCst) {
            let _ = held.lock().unwrap().recv();
            return Err(Error::other("injected failure"));
        }
        Ok(())
    });
    let options = options(Durability::Fast, 100, Duration::from_millis(50));
    let engine = Engine::open_with_hook(directory.path(), options, late).unwrap();
    let release = release;
    let log = engine.wal_path();
    write(&engine, 0).unwrap();
    wait_until("no synchronization started", || is_held.load(SeqCst));
    engine.flush().unwrap();
    release.send(()).unwrap();
    wait_until("the log was not replaced", || engine.wal_path() != log);
    assert_eq!(engine.metrics().log_sync_failures.get(), 1);
    assert_eq!(engine.status().sync_failure, None);
    // The new log is trusted, and not replaced again.
    let log = engine.wal_path();
    write(&engine, 1).unwrap();
    assert_eq!(engine.wal_path(), log);
    assert_eq!(timestamps(&engine), [0, 1]);
}

/// Returns the marks of a log with their positions.
fn marks(path: &Path) -> Vec<(u64, Mark)> {
    inspect(path, LogEnd::Open, UnclearStart::Refuse)
        .unwrap()
        .marks
}

fn len(path: &Path) -> u64 {
    fs::metadata(path).unwrap().len()
}

#[test]
fn each_mode_notes_soon_how_far_the_log_was_synchronized() {
    for durability in [Durability::Always, Durability::Group, Durability::Fast] {
        let directory = tempdir().unwrap();
        let options = options(durability, 100, Duration::from_millis(20));
        let engine = Engine::open_with_options(directory.path(), options).unwrap();
        let path = engine.wal_path();
        // Nothing was written that a mark could tell about.
        assert_eq!(marks(&path), []);
        write(&engine, 1).unwrap();
        let written = len(&path);
        wait_until("a mark", || !marks(&path).is_empty());
        let (offset, mark) = marks(&path)[0];
        assert_eq!((offset, mark.synced), (written, written), "{durability}");
        assert!(!mark.is_last);
        thread::sleep(MARK_PERIOD * 2);
        assert_eq!(marks(&path).len(), 1, "{durability}");

        // The next write follows the mark.
        write(&engine, 2).unwrap();
        let (offset, _) = marks(&path)[0];
        assert!(offset < len(&path));
        assert_eq!(engine.shared.lock_log().bytes, len(&path));
        drop(engine);
        let engine = Engine::open_with_options(directory.path(), options).unwrap();
        assert_eq!(timestamps(&engine), [1, 2]);
    }
}

#[test]
fn closing_and_opening_note_that_everything_is_durable() {
    let directory = tempdir().unwrap();
    let options = options(Durability::Fast, 100, NEVER);
    let engine = Engine::open_with_options(directory.path(), options).unwrap();
    let path = engine.wal_path();
    write(&engine, 1).unwrap();
    assert_eq!(marks(&path), []);
    drop(engine);
    let (offset, mark) = *marks(&path).last().unwrap();
    assert_eq!(
        (mark.synced, len(&path)),
        (offset, offset + MARK_FRAME_BYTES)
    );

    // An unfinished write is cut off, which the mark after opening takes into account.
    let durable = len(&path);
    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(&[5, 0, 0])
        .unwrap();
    let engine = Engine::open_with_options(directory.path(), options).unwrap();
    let (offset, mark) = *marks(&path).last().unwrap();
    assert_eq!((offset, mark.synced), (durable, durable));
    assert_eq!(engine.shared.lock_log().bytes, len(&path));
    write(&engine, 2).unwrap();
    drop(engine);
    let engine = Engine::open_with_options(directory.path(), options).unwrap();
    assert_eq!(timestamps(&engine), [1, 2]);
}

#[test]
fn a_replaced_log_says_that_it_is_complete() {
    let directory = tempdir().unwrap();
    let options = options(Durability::Fast, 100, NEVER);
    let engine = Engine::open_with_options(directory.path(), options).unwrap();
    let first = engine.wal_path();
    write(&engine, 1).unwrap();
    engine.shared.lock_log().bytes = MAX_LOG_BYTES;
    write(&engine, 2).unwrap();
    assert_ne!(engine.wal_path(), first);
    let (offset, mark) = *marks(&first).last().unwrap();
    assert!(mark.is_last);
    assert_eq!(offset + MARK_FRAME_BYTES, len(&first));
    // Unsynchronized writes are only durable after the mark.
    assert!(mark.synced < offset);
}

#[test]
fn no_marks_follow_a_failed_synchronization() {
    let directory = tempdir().unwrap();
    let fail = Arc::new(AtomicBool::new(false));
    let failing = Arc::clone(&fail);
    let hook = hook(move |stage| match stage {
        Stage::LogSync if failing.load(SeqCst) => Err(Error::other("injected failure")),
        _ => Ok(()),
    });
    let options = options(Durability::Fast, 100, Duration::from_millis(20));
    let engine = Engine::open_with_hook(directory.path(), options, hook).unwrap();
    let path = engine.wal_path();
    fail.store(true, SeqCst);
    write(&engine, 1).unwrap();
    wait_until("a failure", || engine.metrics().log_sync_failures.get() > 0);
    thread::sleep(MARK_PERIOD);
    drop(engine);
    assert_eq!(marks(&path), []);
}

/// A disk that hangs shows in how long the engine has waited for it, in each mode, so that automatic failover can give
/// up the lease. The wait ends with the disk's answer.
#[test]
fn a_hung_disk_shows_how_long_it_has_kept_the_log_waiting() {
    for durability in [Durability::Fast, Durability::Group, Durability::Always] {
        let directory = tempdir().unwrap();
        let (release, held) = mpsc::channel::<()>();
        let held = Mutex::new(held);
        let hung = Arc::new(AtomicBool::new(false));
        let is_hung = Arc::clone(&hung);
        let hanging = hook(move |stage| {
            // A hung disk keeps a write waiting where it stores frames, or where it synchronizes them.
            if matches!(stage, Stage::LogSync | Stage::Append) && is_hung.load(SeqCst) {
                let _ = held.lock().unwrap().recv();
            }
            Ok(())
        });
        let options = options(durability, 100, Duration::from_millis(1));
        let engine = Arc::new(Engine::open_with_hook(directory.path(), options, hanging).unwrap());
        write(&engine, 0).unwrap();
        wait_until("the first write stays unsynchronized", || {
            engine.status().unsynced_for.is_zero()
        });
        // The background thread notes in the log that the write is durable, which takes a moment on the disk too.
        wait_until("nothing waits", || engine.disk_waited().is_zero());
        hung.store(true, SeqCst);
        let writer = Arc::clone(&engine);
        let writing = thread::spawn(move || write(&writer, 1));
        wait_until(&format!("the wait doesn't show with {durability}"), || {
            engine.disk_waited() >= Duration::from_millis(50)
        });
        hung.store(false, SeqCst);
        drop(release);
        writing.join().unwrap().unwrap();
        wait_until("the wait doesn't end", || engine.disk_waited().is_zero());
    }
}

/// A wait for the disk that has begun, with the times between which it began.
struct Begun<'a> {
    before: Instant,
    after: Instant,
    waiting: Waiting<'a>,
}

fn begin(busy: &Busy, waiter: Waiter) -> Begun<'_> {
    let before = Instant::now();
    let waiting = busy.wait(waiter);
    let after = Instant::now();
    thread::sleep(Duration::from_millis(20));
    Begun {
        before,
        after,
        waiting,
    }
}

/// Checks that the time waited is that of the oldest wait that hasn't ended, and never that of one that has.
fn assert_waited(busy: &Busy, oldest: Option<&Begun<'_>>, case: &str) {
    let Some(oldest) = oldest else {
        assert_eq!(busy.waited(), Duration::ZERO, "{case}");
        return;
    };
    let least = oldest.after.elapsed();
    let waited = busy.waited();
    // Times are kept in microseconds.
    let most = oldest.before.elapsed() + Duration::from_micros(1);
    assert!(
        least <= waited && waited <= most,
        "{case}: {waited:?} not within {least:?} to {most:?}"
    );
}

/// Two waits can overlap: one while the log is locked, and the background thread's synchronization. Whichever began
/// first and whichever ends first, the time is always that of the oldest one that is still waiting.
#[test]
fn overlapping_waits_count_from_the_oldest_that_hasnt_ended() {
    for (first, second) in [(Waiter::Log, Waiter::Syncer), (Waiter::Syncer, Waiter::Log)] {
        for first_ends_first in [true, false] {
            let case = format!("{first:?} began first, the first ends first: {first_ends_first}");
            let busy = Busy::default();
            assert_waited(&busy, None, &case);
            let a = begin(&busy, first);
            assert_waited(&busy, Some(&a), &case);
            let b = begin(&busy, second);
            assert_waited(&busy, Some(&a), &case);
            if first_ends_first {
                drop(a.waiting);
                thread::sleep(Duration::from_millis(20));
                assert_waited(&busy, Some(&b), &case);
                drop(b.waiting);
            } else {
                drop(b.waiting);
                thread::sleep(Duration::from_millis(20));
                assert_waited(&busy, Some(&a), &case);
                drop(a.waiting);
            }
            assert_waited(&busy, None, &case);
            // A wait that begins later counts from its own start.
            let c = begin(&busy, second);
            assert_waited(&busy, Some(&c), &case);
            drop(c.waiting);
            assert_waited(&busy, None, &case);
        }
    }
}

/// The background thread's synchronization doesn't keep the log locked, so a write can begin to wait for the disk while
/// it waits. If the synchronization ends first and the write hangs, the write's wait still counts.
#[test]
fn a_write_that_hangs_after_a_synchronization_ended_still_shows() {
    let directory = tempdir().unwrap();
    let (release, held) = mpsc::channel::<()>();
    let held = Mutex::new(held);
    let syncing = Arc::new(AtomicBool::new(false));
    let appending = Arc::new(AtomicBool::new(false));
    let (is_syncing, is_appending) = (Arc::clone(&syncing), Arc::clone(&appending));
    let hanging = hook(move |stage| {
        match stage {
            // The synchronization ends once the write has begun to wait.
            Stage::LogSync if is_background() => {
                is_syncing.store(true, SeqCst);
                let started = Instant::now();
                while !is_appending.load(SeqCst) && started.elapsed() < Duration::from_secs(10) {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            Stage::Append if is_syncing.load(SeqCst) => {
                is_appending.store(true, SeqCst);
                let _ = held.lock().unwrap().recv();
            }
            _ => {}
        }
        Ok(())
    });
    let options = options(Durability::Fast, 100, Duration::from_millis(200));
    let engine = Arc::new(Engine::open_with_hook(directory.path(), options, hanging).unwrap());
    write(&engine, 0).unwrap();
    wait_until("the synchronization", || syncing.load(SeqCst));
    let writer = Arc::clone(&engine);
    let writing = thread::spawn(move || write(&writer, 1));
    wait_until("the write", || appending.load(SeqCst));
    wait_until("the wait of the write", || {
        engine.disk_waited() >= Duration::from_millis(50)
    });
    drop(release);
    writing.join().unwrap().unwrap();
    wait_until("the end of the wait", || engine.disk_waited().is_zero());
    assert_eq!(timestamps(&engine), [0, 1]);
}

/// A new log is created while the log is locked, so every write waits while the disk hangs there. That shows as well.
#[test]
fn a_hung_disk_shows_while_a_new_log_is_created() {
    let directory = tempdir().unwrap();
    let (release, held) = mpsc::channel::<()>();
    let held = Mutex::new(held);
    let hung = Arc::new(AtomicBool::new(false));
    let is_hung = Arc::clone(&hung);
    let hanging = hook(move |stage| {
        if stage == Stage::LogCreating && is_hung.load(SeqCst) {
            let _ = held.lock().unwrap().recv();
        }
        Ok(())
    });
    let options = options(Durability::Group, 100, NEVER);
    let engine = Arc::new(Engine::open_with_hook(directory.path(), options, hanging).unwrap());
    write(&engine, 0).unwrap();
    hung.store(true, SeqCst);
    // A deletion begins a new log.
    let deleter = Arc::clone(&engine);
    let deleting = thread::spawn(move || deleter.delete_series(series(), i64::MIN, i64::MAX));
    wait_until("the wait for the new log", || {
        engine.disk_waited() >= Duration::from_millis(50)
    });
    hung.store(false, SeqCst);
    drop(release);
    deleting.join().unwrap().unwrap();
    // The log before is synchronized in the background after the switch, which can take a moment.
    wait_until("the end of the wait", || engine.disk_waited().is_zero());
    assert_eq!(timestamps(&engine), []);
}

/// The background threads' operations on the disk count only while the thread that holds the log waits for another
/// one, and only from the later of the two starts. Each operation counts on its own, so many short ones never add up.
#[test]
fn background_work_counts_only_while_the_log_waits_for_it() {
    for background in [Waiter::Checkpoint, Waiter::Rollup] {
        let case = format!("{background:?}");
        let busy = Busy::default();
        // Without a wait of the log, nothing counts.
        let disk = begin(&busy, background);
        assert_waited(&busy, None, &case);
        // From the start of the log's wait, which is the later one.
        let blocked = begin(&busy, Waiter::Blocked);
        assert_waited(&busy, Some(&blocked), &case);
        drop(disk.waiting);
        assert_waited(&busy, None, &case);
        // From the start of the operation, which is now the later one.
        let disk = begin(&busy, background);
        assert_waited(&busy, Some(&disk), &case);
        drop(disk.waiting);
        // Many short operations while the log waits.
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(200) {
            let _operation = busy.wait(background);
            thread::sleep(Duration::from_millis(1));
            assert!(
                busy.waited() < Duration::from_millis(100),
                "{case}: short operations add up"
            );
        }
        drop(blocked.waiting);
        assert_waited(&busy, None, &case);
        // A wait of the log for the disk itself still counts from its own start, also when it is older.
        let log = begin(&busy, Waiter::Log);
        let blocked = begin(&busy, Waiter::Blocked);
        let disk = begin(&busy, background);
        assert_waited(&busy, Some(&log), &case);
        drop(log.waiting);
        assert_waited(&busy, Some(&disk), &case);
        drop((blocked.waiting, disk.waiting));
        assert_waited(&busy, None, &case);
    }
}

/// An engine whose background threads' operations on the disk go through `operation` first.
fn with_background_disk(
    directory: &Path,
    options: EngineOptions,
    operation: impl Fn(Waiter) + Send + Sync + 'static,
) -> Arc<Engine> {
    let hook = Hook {
        background_disk: Some(Box::new(operation)),
        ..Hook::default()
    };
    Arc::new(Engine::open_with_hook(directory, options, hook).unwrap())
}

/// Options with little memory, which writes soon fill while the background thread is slow.
fn little_memory() -> EngineOptions {
    let mut options = options(Durability::Fast, 100, NEVER);
    options.limits.memory.total_bytes = 64 * 1024;
    options.limits.memory.segment_bytes = 8 * 1024;
    options
}

/// Writes in a loop until told to stop.
struct Writing {
    thread: thread::JoinHandle<()>,
    stop: Arc<AtomicBool>,
    /// When the write under way began, in microseconds after `base`, plus 1. 0 between writes.
    since: Arc<AtomicU64>,
    base: Instant,
}

impl Writing {
    fn start(engine: &Arc<Engine>) -> Self {
        let (stop, since, base) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU64::new(0)),
            Instant::now(),
        );
        let (writer, is_stopped, write_since) =
            (Arc::clone(engine), Arc::clone(&stop), Arc::clone(&since));
        let thread = thread::spawn(move || {
            for time in 0.. {
                if is_stopped.load(SeqCst) {
                    break;
                }
                write_since.store(
                    u64::try_from(base.elapsed().as_micros()).unwrap() + 1,
                    SeqCst,
                );
                // Never refused: the writes wait for the segments to reach the disk.
                write(&writer, time).unwrap();
                write_since.store(0, SeqCst);
            }
        });
        Self {
            thread,
            stop,
            since,
            base,
        }
    }

    /// How long the write under way has lasted.
    fn current(&self) -> Duration {
        match self.since.load(SeqCst) {
            0 => Duration::ZERO,
            since => self
                .base
                .elapsed()
                .saturating_sub(Duration::from_micros(since - 1)),
        }
    }

    fn finish(self) {
        self.stop.store(true, SeqCst);
        self.thread.join().unwrap();
    }
}

/// A disk that hangs while the background thread writes a segment keeps writes waiting once memory is full. That
/// shows, but only from then on.
#[test]
fn a_hung_segment_shows_once_writes_wait_for_room() {
    let directory = tempdir().unwrap();
    let (release, held) = mpsc::channel::<()>();
    let held = Mutex::new(held);
    let hung = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(AtomicBool::new(false));
    let (is_hung, is_entered) = (Arc::clone(&hung), Arc::clone(&entered));
    let engine = with_background_disk(directory.path(), little_memory(), move |waiter| {
        if matches!(waiter, Waiter::Checkpoint) && is_hung.load(SeqCst) {
            is_entered.store(true, SeqCst);
            let _ = held.lock().unwrap().recv();
        }
    });
    hung.store(true, SeqCst);
    let writing = Writing::start(&engine);
    wait_until("the background thread's hang", || entered.load(SeqCst));
    wait_until("the wait for room", || {
        engine.disk_waited() >= Duration::from_millis(50)
    });
    hung.store(false, SeqCst);
    drop(release);
    writing.finish();
    wait_until("the end of the wait", || engine.disk_waited().is_zero());
}

/// The same hang doesn't show while there is room in memory, since no write waits for it.
#[test]
fn a_hung_segment_doesnt_show_while_there_is_room() {
    let directory = tempdir().unwrap();
    let (release, held) = mpsc::channel::<()>();
    let held = Mutex::new(held);
    let entered = Arc::new(AtomicBool::new(false));
    let is_entered = Arc::clone(&entered);
    let options = options(Durability::Fast, 100, NEVER);
    let engine = with_background_disk(directory.path(), options, move |waiter| {
        if matches!(waiter, Waiter::Checkpoint) {
            is_entered.store(true, SeqCst);
            let _ = held.lock().unwrap().recv();
        }
    });
    let mut time = 0;
    while !entered.load(SeqCst) {
        write(&engine, time).unwrap();
        time += 1;
    }
    let started = Instant::now();
    let mut most = Duration::ZERO;
    while started.elapsed() < Duration::from_millis(300) {
        write(&engine, time).unwrap();
        time += 1;
        most = most.max(engine.disk_waited());
        thread::sleep(Duration::from_millis(1));
    }
    // Before the check, since the engine waits for the background thread when it closes.
    drop(release);
    assert!(most < Duration::from_millis(50), "the hang shows: {most:?}");
}

/// A slow background thread that keeps writes waiting for room, with many short operations, as a long merge has,
/// shows only as long as each operation lasts.
#[test]
fn many_short_operations_dont_add_up() {
    let directory = tempdir().unwrap();
    let slow = Arc::new(AtomicBool::new(true));
    let is_slow = Arc::clone(&slow);
    let engine = with_background_disk(directory.path(), little_memory(), move |waiter| {
        if matches!(waiter, Waiter::Checkpoint) && is_slow.load(SeqCst) {
            thread::sleep(Duration::from_millis(50));
        }
    });
    let writing = Writing::start(&engine);
    let started = Instant::now();
    let mut most = Duration::ZERO;
    // Until a write has waited for much longer than an operation lasts, however long it takes to fill the memory. Alone,
    // that happens while the first or second segment is written; on a busy machine, it can take ten or more, at two
    // seconds each, so the limit only stops a test that hangs.
    while writing.current() < Duration::from_millis(600)
        && started.elapsed() < Duration::from_secs(120)
    {
        most = most.max(engine.disk_waited());
        thread::sleep(Duration::from_millis(1));
    }
    let longest = writing.current();
    slow.store(false, SeqCst);
    writing.finish();
    // Otherwise the test would show nothing.
    assert!(
        longest >= Duration::from_millis(600),
        "no write waited long: {longest:?}"
    );
    // How long one lasted at most, from its start to its end, and not only the sleep: on a busy machine, a sleep and
    // the disk take longer, and a synchronization of the log can be slow too.
    let slowest = engine.shared.busy.longest();
    assert!(
        most < slowest + Duration::from_millis(150),
        "operations of at most {slowest:?} added up to {most:?}"
    );
}

/// The background thread also works on the disk outside the storage crate, such as when it removes a log that
/// segments replaced. A hang there shows as well, once writes wait for room.
#[test]
fn a_hang_while_a_replaced_log_is_removed_shows() {
    let directory = tempdir().unwrap();
    let (release, held) = mpsc::channel::<()>();
    let held = Mutex::new(held);
    // 1 once the manifest no longer needs the logs that new segments replace, 2 just before the oldest of them is
    // removed, and 3 once that hangs. 4 if it was removed without an operation that counts.
    let state = Arc::new(AtomicUsize::new(0));
    let staging = Arc::clone(&state);
    let hook = Hook {
        call: Some(Box::new(move |stage| {
            if thread::current().name() == Some("nova-checkpoint") {
                let from = match stage {
                    Stage::ManifestCommitted => 0,
                    // In `with_reserve`, after it looked at the reserve file and right before the step.
                    Stage::SpaceNeeded => 1,
                    Stage::LogRemoved => {
                        let _ = staging.compare_exchange(2, 4, SeqCst, SeqCst);
                        return Ok(());
                    }
                    _ => return Ok(()),
                };
                let _ = staging.compare_exchange(from, from + 1, SeqCst, SeqCst);
            }
            Ok(())
        })),
        background_disk: Some(Box::new({
            let state = Arc::clone(&state);
            move |waiter| {
                let is_due = || state.compare_exchange(2, 3, SeqCst, SeqCst).is_ok();
                if matches!(waiter, Waiter::Checkpoint) && is_due() {
                    let _ = held.lock().unwrap().recv();
                }
            }
        })),
        ..Hook::default()
    };
    let engine = Arc::new(Engine::open_with_hook(directory.path(), little_memory(), hook).unwrap());
    let writing = Writing::start(&engine);
    wait_until("the removal of the log", || state.load(SeqCst) >= 3);
    assert_eq!(
        state.load(SeqCst),
        3,
        "the log was removed without an operation that counts"
    );
    wait_until("the wait for room", || {
        engine.disk_waited() >= Duration::from_millis(50)
    });
    drop(release);
    writing.finish();
    wait_until("the end of the wait", || engine.disk_waited().is_zero());
}

/// Injects a failure at the stage in `failing`, if any. Only the thread of the test synchronizes the log, so that the
/// log before stays as it is until the test makes it durable.
/// Keeps the background from synchronizing the logs or moving points to segments, and fails the stage that is set on the
/// test's own thread.
fn failing_hook() -> (Hook, Arc<Mutex<Option<Stage>>>) {
    let failing = Arc::new(Mutex::new(None));
    let fails = Arc::clone(&failing);
    let test = thread::current().id();
    let fail = hook(move |stage| {
        let is_sync = matches!(
            stage,
            Stage::LogSync | Stage::PreviousLogSync | Stage::SegmentBegins
        );
        let is_other = is_sync && thread::current().id() != test;
        if is_other || *fails.lock().unwrap() == Some(stage) {
            return Err(Error::other("injected failure"));
        }
        Ok(())
    });
    (fail, failing)
}

/// A new log takes writes before the one before is durable through its end. A process that ends then leaves the log
/// before torn or whole, and the start decides from that whether the newer log counts. Nothing in it was confirmed yet.
#[test]
fn a_log_that_came_after_a_torn_one_is_removed_and_one_after_a_whole_one_gets_its_mark() {
    for is_torn in [false, true] {
        let directory = tempdir().unwrap();
        let (fail, _) = failing_hook();
        let options = options(Durability::Fast, 100, NEVER);
        let engine = Engine::open_with_hook(directory.path(), options, fail).unwrap();
        write(&engine, 0).unwrap();
        let before = engine.wal_path();
        engine
            .shared
            .try_replace_log(&mut engine.shared.lock_log())
            .unwrap();
        let after = engine.wal_path();
        assert!(engine.shared.lock_previous().is_some());
        write(&engine, 1).unwrap();
        let copy = copy_at_one_moment(directory.path());
        drop(engine);

        let path_in = |log: &Path| copy.path().join(log.file_name().unwrap());
        if is_torn {
            // The system wrote the newer log's pages, but not the end of the log before.
            let file = OpenOptions::new()
                .write(true)
                .open(path_in(&before))
                .unwrap();
            let len = file.metadata().unwrap().len();
            file.set_len(len - 3).unwrap();
        }
        // Neither a check nor a repair calls a torn end of the log before damage, since a start settles it by itself.
        let found = crate::inspect_logs(copy.path(), UnclearStart::Refuse).unwrap();
        assert!(
            found.iter().all(|(_, report)| report.damage.is_empty()),
            "{found:?}"
        );
        let repaired =
            crate::repair_logs(copy.path(), nova_storage::RepairOptions::default()).unwrap();
        assert!(repaired.iter().all(|(_, repair)| repair.backup.is_none()));
        let engine = Engine::open_with_limits(copy.path(), limits(100)).unwrap();
        let expected: &[i64] = if is_torn { &[0] } else { &[0, 1] };
        assert_eq!(timestamps(&engine), expected);
        assert_eq!(path_in(&after).exists(), !is_torn);
        if !is_torn {
            // The start made the log before durable, and said so in the newer one.
            assert!(engine.shared.lock_previous().is_none());
            let report = inspect(&path_in(&after), LogEnd::Open, UnclearStart::Refuse).unwrap();
            let names = |mark: &Mark| mark.previous.is_some_and(|previous| previous.number == 0);
            assert!(report.marks.iter().any(|(_, mark)| names(mark)));
        }
    }
}

/// The mark that says that the log before is durable is written without a synchronization of its own. A failed write can
/// cost the log that mark, and the system can report success for it anyway. Writes that are confirmed afterwards go to
/// another log, whose own mark says that this one counts, so a start keeps them.
#[test]
fn writes_confirmed_after_a_failed_write_stay_when_the_mark_for_the_log_before_is_lost() {
    for is_lost in [false, true] {
        let directory = tempdir().unwrap();
        let (fail, failing) = failing_hook();
        let options = options(Durability::Fast, 100, NEVER);
        let engine = Engine::open_with_hook(directory.path(), options, fail).unwrap();
        write(&engine, 0).unwrap();
        engine
            .shared
            .try_replace_log(&mut engine.shared.lock_log())
            .unwrap();
        let second = engine.wal_path();
        let unmarked = fs::metadata(&second).unwrap().len();
        engine
            .shared
            .finish_previous(&mut engine.shared.lock_log())
            .unwrap();
        assert!(fs::metadata(&second).unwrap().len() > unmarked);
        assert!(engine.shared.lock_log().wal.has_unsynced_end());

        *failing.lock().unwrap() = Some(Stage::Append);
        assert_eq!(write(&engine, 1).unwrap_err().code(), "IO");
        *failing.lock().unwrap() = None;
        write(&engine, 2).unwrap();
        engine.flush().unwrap();
        assert_ne!(engine.wal_path(), second);
        drop(engine);

        if is_lost {
            let file = OpenOptions::new().write(true).open(&second).unwrap();
            file.set_len(unmarked).unwrap();
        }
        let engine = Engine::open_with_limits(directory.path(), limits(100)).unwrap();
        assert_eq!(timestamps(&engine), [0, 2]);
    }
}

/// A write that is confirmed as durable right after a switch, before the background made the log before durable, waits
/// for that: the mark that says so comes before it in the new log. Otherwise a loss of power could take the end of the
/// log before, and a start would remove the new log with the confirmed write.
#[test]
fn no_write_is_confirmed_in_a_new_log_before_the_mark_for_the_log_before() {
    for durability in [Durability::Group, Durability::Fast] {
        let directory = tempdir().unwrap();
        let (fail, _) = failing_hook();
        let options = options(durability, 100, NEVER);
        let engine = Engine::open_with_hook(directory.path(), options, fail).unwrap();
        write(&engine, 0).unwrap();
        engine
            .shared
            .try_replace_log(&mut engine.shared.lock_log())
            .unwrap();
        let path = engine.wal_path();
        let before_write = fs::metadata(&path).unwrap().len();
        write(&engine, 1).unwrap();
        if durability == Durability::Fast {
            engine.flush().unwrap();
        }
        assert!(engine.shared.lock_previous().is_none(), "{durability}");
        let report = inspect(&path, LogEnd::Open, UnclearStart::Refuse).unwrap();
        let mark = report
            .marks
            .iter()
            .find(|(_, mark)| mark.previous.is_some_and(|previous| previous.number == 0));
        let (offset, _) = mark.unwrap_or_else(|| panic!("{durability}: no mark"));
        // With group, the write waited for the mark, which came right before it. With fast, the write wasn't confirmed
        // until the flush, which added the mark before it synchronized the new log.
        if durability == Durability::Group {
            assert_eq!(*offset, before_write);
        }
        drop(engine);
    }
}

/// Earlier versions, and a switch that synchronizes the old log at once, confirm writes in a new log that has no mark,
/// after a log that has no end. A start must keep that newer log: only a log that says from its start that it took
/// writes before the log before was durable can have come before that log's end.
#[test]
fn a_start_keeps_a_newer_log_without_marks_after_a_log_without_an_end() {
    let open = |directory: &Path| {
        let options = options(Durability::Group, 100, NEVER);
        Engine::open_with_options(directory, options).unwrap()
    };
    let (directory, other) = (tempdir().unwrap(), tempdir().unwrap());
    let engine = open(directory.path());
    write(&engine, 0).unwrap();
    let first = engine.wal_path();
    drop(engine);
    let engine = open(other.path());
    write(&engine, 1).unwrap();
    let written = engine.wal_path();
    drop(engine);
    // What an earlier version left: the log ends without the mark that says that it is complete, and the next one has
    // a confirmed write, but no mark that names the log before.
    let report = inspect(&first, LogEnd::Open, UnclearStart::Refuse).unwrap();
    assert!(!report.is_complete());
    let second = crate::logs::path(directory.path(), 1);
    fs::copy(written, &second).unwrap();
    let report = inspect(&second, LogEnd::Open, UnclearStart::Refuse).unwrap();
    assert!(report.marks.iter().all(|(_, mark)| mark.previous.is_none()));

    let engine = open(directory.path());
    assert!(second.exists());
    assert_eq!(timestamps(&engine), [0, 1]);
}

/// With `fast`, writes don't wait for the log before. When the thread that synchronizes fails at it, the log that takes
/// writes becomes suspect, and writes are refused from then on until the points of the log before are in a segment: a
/// start could drop what they add, since the log before may be torn. Nothing confirmed is lost.
#[test]
fn fast_writes_are_refused_after_a_failed_synchronization_of_the_log_before() {
    let directory = tempdir().unwrap();
    let is_held = Arc::new(AtomicBool::new(true));
    let held = Arc::clone(&is_held);
    let fail = hook(move |stage| match stage {
        Stage::PreviousLogSync | Stage::SegmentBegins if held.load(SeqCst) => {
            Err(Error::other("injected failure"))
        }
        _ => Ok(()),
    });
    // No write makes room or starts a log. The thread that synchronizes runs every 10 ms.
    let options = options(Durability::Fast, 1_000_000, Duration::from_millis(20));
    let engine = Engine::open_with_hook(directory.path(), options, fail).unwrap();
    write(&engine, 0).unwrap();
    engine.flush().unwrap();
    engine
        .shared
        .try_replace_log(&mut engine.shared.lock_log())
        .unwrap();
    let mut confirmed = vec![0];
    let mut timestamp = 1;
    wait_until("a write was refused", || {
        let result = write(&engine, timestamp);
        if result.is_ok() {
            confirmed.push(timestamp);
        }
        timestamp += 1;
        result.is_err()
    });
    assert!(engine.shared.has_failed_previous());
    for _ in 0..3 {
        thread::sleep(Duration::from_millis(5));
        assert_eq!(write(&engine, timestamp).unwrap_err().code(), "IO");
    }

    is_held.store(false, SeqCst);
    engine.shared.signals.request();
    wait_until("the points of the log before were not stored", || {
        engine.shared.lock_previous().is_none()
    });
    wait_until("writes were not taken again", || {
        write(&engine, timestamp).is_ok()
    });
    confirmed.push(timestamp);
    engine.flush().unwrap();
    let copy = copy_at_one_moment(directory.path());
    drop(engine);

    let engine = Engine::open_with_limits(copy.path(), limits(100)).unwrap();
    assert_eq!(timestamps(&engine), confirmed);
}

/// A synchronization of the log before can fail once and then report success, while the system dropped some of its
/// pages. Nothing is confirmed on top of it then: its points go to a segment first, and only then are writes confirmed
/// again. A loss of power afterwards keeps every confirmed write.
#[test]
fn a_failed_synchronization_of_the_log_before_holds_writes_until_its_points_are_in_a_segment() {
    let directory = tempdir().unwrap();
    let failing = Arc::new(Mutex::new(None));
    let is_held = Arc::new(AtomicBool::new(true));
    let (fails, held) = (Arc::clone(&failing), Arc::clone(&is_held));
    let test = thread::current().id();
    let fail = hook(move |stage| {
        let is_background = matches!(
            stage,
            Stage::LogSync | Stage::PreviousLogSync | Stage::SegmentBegins
        );
        let is_held = is_background && thread::current().id() != test && held.load(SeqCst);
        if is_held || *fails.lock().unwrap() == Some(stage) {
            return Err(Error::other("injected failure"));
        }
        Ok(())
    });
    let options = options(Durability::Fast, 100, NEVER);
    let engine = Engine::open_with_hook(directory.path(), options, fail).unwrap();
    write(&engine, 0).unwrap();
    engine.flush().unwrap();
    let first = engine.wal_path();
    let durable = fs::metadata(&first).unwrap().len();
    write(&engine, 1).unwrap();
    engine
        .shared
        .try_replace_log(&mut engine.shared.lock_log())
        .unwrap();

    *failing.lock().unwrap() = Some(Stage::PreviousLogSync);
    assert!(engine.shared.sync_previous(None).is_err());
    *failing.lock().unwrap() = None;
    // The system dropped what it failed to write, and reports success from now on.
    let file = OpenOptions::new().write(true).open(&first).unwrap();
    file.set_len(durable).unwrap();
    drop(file);
    assert_eq!(engine.flush().unwrap_err().code(), "IO");
    assert!(engine.shared.lock_previous().is_some());

    is_held.store(false, SeqCst);
    engine.shared.signals.request();
    wait_until("the points of the log before were not stored", || {
        engine.shared.lock_previous().is_none()
    });
    assert_eq!(engine.disk_segment_count(), 1);
    engine.flush().unwrap();
    write(&engine, 2).unwrap();
    engine.flush().unwrap();
    let copy = copy_at_one_moment(directory.path());
    drop(engine);

    let engine = Engine::open_with_limits(copy.path(), limits(100)).unwrap();
    assert_eq!(timestamps(&engine), [0, 1, 2]);
}

/// Values of rollups have to be durable before the manifest says so. A write at the same time doesn't wait for that, and
/// what it adds isn't promised.
#[test]
fn a_synchronization_beside_writes_covers_what_came_before_it() {
    let directory = tempdir().unwrap();
    let options = options(Durability::Fast, 100, NEVER);
    let engine = Engine::open_with_options(directory.path(), options).unwrap();
    let (_watch, release, syncing) = hold_values(&engine);
    write(&engine, 0).unwrap();
    let written = engine.shared.lock_log().wal.bytes();
    let values = sync_values(&engine);
    wait_until("the synchronization", || syncing.load(SeqCst));
    // This would never return if the log was held.
    write(&engine, 1).unwrap();
    assert!(!values.is_finished());
    drop(release);
    values.join().unwrap().unwrap();
    let syncer = engine.shared.lock_log().wal.syncer();
    // The write that came meanwhile still counts as unsynced, whether the disk has it or not.
    assert_eq!(syncer.synced_bytes(), written);
    assert!(engine.shared.lock_unsynced().oldest().is_some());
}

/// Whoever waits for values to be durable learns of a failure, and so does the next write, which begins a new log.
#[test]
fn a_synchronization_beside_writes_that_fails_says_so() {
    let directory = tempdir().unwrap();
    let failing = Arc::new(AtomicBool::new(false));
    let fails = Arc::clone(&failing);
    let fail = hook(move |stage| match stage {
        Stage::LogSync if fails.load(SeqCst) => Err(Error::other("injected failure")),
        _ => Ok(()),
    });
    let options = options(Durability::Fast, 100, NEVER);
    let engine = Engine::open_with_hook(directory.path(), options, fail).unwrap();
    write(&engine, 0).unwrap();
    let before = engine.wal_path();
    failing.store(true, SeqCst);
    let error = engine.shared.sync_beside_writes(true).unwrap_err();
    assert!(error.to_string().contains("injected failure"), "{error}");
    assert!(engine.shared.lock_log().is_suspect);
    engine.shared.sync_beside_writes(true).unwrap_err();

    failing.store(false, SeqCst);
    engine.shared.sync_beside_writes(true).unwrap();
    assert_ne!(engine.wal_path(), before);
    write(&engine, 1).unwrap();
    assert_eq!(timestamps(&engine), [0, 1]);
}

/// The background thread notes in the log how far it is durable. That note is no reason to synchronize again.
#[test]
fn a_database_without_writes_is_not_synchronized_again_and_again() {
    let directory = tempdir().unwrap();
    let syncs = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&syncs);
    let count = hook(move |stage| {
        counted.fetch_add(usize::from(stage == Stage::LogSync), SeqCst);
        Ok(())
    });
    let options = options(Durability::Fast, 100, Duration::from_millis(10));
    let engine = Engine::open_with_hook(directory.path(), options, count).unwrap();
    write(&engine, 0).unwrap();
    wait_until("the synchronization", || {
        engine.shared.lock_unsynced().oldest().is_none()
    });
    let before = syncs.load(SeqCst);
    // The background thread looks every five milliseconds.
    thread::sleep(Duration::from_millis(300));
    let after = syncs.load(SeqCst);
    assert!(after <= before + 1, "{before} and then {after}");
}

/// The name of the thread that synchronizes values for an engine. Other tests do the same at the same time.
fn values_name(engine: &Engine) -> String {
    format!("values {}", engine.shared.directory.display())
}

/// Holds synchronizations on the thread of [`sync_values`] until the sender is dropped, and says whether one is held.
/// It has found out by then up to where it makes the log durable, but hasn't asked the disk.
fn hold_values(engine: &Engine) -> (Watch, mpsc::Sender<()>, Arc<AtomicBool>) {
    let (release, held) = mpsc::channel::<()>();
    let held = Mutex::new(held);
    let syncing = Arc::new(AtomicBool::new(false));
    let is_syncing = Arc::clone(&syncing);
    let name = values_name(engine);
    let watch = watch(move |_| {
        if thread::current().name() == Some(&name) {
            is_syncing.store(true, SeqCst);
            let _ = held.lock().unwrap().recv();
        }
        None
    });
    (watch, release, syncing)
}

/// Synchronizes as a round of a rollup does, on a thread of its own.
fn sync_values(engine: &Engine) -> thread::JoinHandle<Result<(), nova_storage::WalError>> {
    let shared = Arc::clone(&engine.shared);
    let values = thread::Builder::new().name(values_name(engine));
    values
        .spawn(move || shared.sync_beside_writes(true))
        .unwrap()
}

/// The system can tell only one of two synchronizations at the same time that the disk failed. The one that a thread
/// with the log heard of also counts for the one beside writes, although that one succeeded and ended first.
#[test]
fn a_synchronization_beside_writes_counts_a_failure_of_another_at_the_same_time() {
    for is_replaced in [false, true] {
        let directory = tempdir().unwrap();
        let options = options(Durability::Fast, 100, NEVER);
        let engine = Engine::open_with_options(directory.path(), options).unwrap();
        write(&engine, 0).unwrap();
        let (values_watch, release_values, syncing_values) = hold_values(&engine);

        let writer = format!("writer {}", directory.path().display());
        let (release_writer, held) = mpsc::channel::<()>();
        let (held, syncing_writer) = (Mutex::new(held), Arc::new(AtomicBool::new(false)));
        let (name, is_syncing) = (writer.clone(), Arc::clone(&syncing_writer));
        let writer_watch = watch(move |_| {
            let is_first =
                thread::current().name() == Some(&name) && !is_syncing.swap(true, SeqCst);
            is_first.then(|| {
                let _ = held.lock().unwrap().recv();
                Err(Error::other("injected failure"))
            })
        });

        let values = sync_values(&engine);
        wait_until("the values", || syncing_values.load(SeqCst));
        let shared = Arc::clone(&engine.shared);
        let writing = thread::Builder::new().name(writer).spawn(move || {
            let mut log = shared.lock_log();
            shared.sync_log(&mut log).unwrap_err();
            if is_replaced {
                // As the next write does. The system reports success now.
                shared.sync_log(&mut log).unwrap();
            }
        });
        wait_until("the writer", || syncing_writer.load(SeqCst));
        drop(release_values);
        let since = &engine.shared.busy.since[Waiter::Syncer as usize];
        wait_until("the end of the values", || since.load(SeqCst) == 0);
        assert!(!values.is_finished());
        drop(release_writer);
        writing.unwrap().join().unwrap();

        let error = values.join().unwrap().unwrap_err();
        assert!(error.to_string().contains("failed"), "{error}");
        let log = engine.shared.lock_log();
        assert_eq!(log.is_suspect, !is_replaced);
        // The first log has the number 0, which also says that no log is in doubt.
        assert_eq!(
            (log.number, log.doubted_before),
            if is_replaced { (1, 1) } else { (0, 0) }
        );
        drop(log);
        // The failure is still reported until a synchronization proves something again.
        let is_reported = engine.shared.lock_failures().sync.is_some();
        assert_eq!(is_reported, !is_replaced);
        drop((values_watch, writer_watch));
    }
}

/// A write that waits for the disk makes its own record durable. A synchronization that began before it says nothing
/// about it, and neither does its end.
#[test]
fn a_write_that_waits_for_the_disk_doesnt_count_an_earlier_synchronization() {
    for durability in [Durability::Group, Durability::Always] {
        let directory = tempdir().unwrap();
        let options = options(durability, 100, NEVER);
        let engine = Engine::open_with_options(directory.path(), options).unwrap();
        let (_watch, release, syncing) = hold_values(&engine);
        write(&engine, 0).unwrap();
        // Only a mark can be at the end without being durable in these modes.
        engine.shared.mark_log(&mut engine.shared.lock_log());
        assert!(engine.shared.lock_log().wal.has_unsynced_end());
        let values = sync_values(&engine);
        wait_until("the synchronization", || syncing.load(SeqCst));

        write(&engine, 1).unwrap();
        assert!(!values.is_finished());
        assert!(!engine.shared.lock_log().wal.has_unsynced_end());
        drop(release);
        values.join().unwrap().unwrap();
        assert!(!engine.shared.lock_log().wal.has_unsynced_end());
    }
}

/// Replicas get only what is durable, in the order of the log, however the log was synchronized.
#[test]
fn replicas_get_values_once_they_are_durable_and_in_order() {
    use crate::replication::tests::changes_after;

    let directory = tempdir().unwrap();
    let options = EngineOptions {
        replication: Some(crate::ReplicationOptions {
            stream: [7; 16],
            term: (1, [1; 16]),
            start: 0,
            keep_log_bytes: 1 << 30,
        }),
        ..options(Durability::Fast, 100, NEVER)
    };
    let engine = Engine::open_with_options(directory.path(), options).unwrap();
    let (_watch, release, syncing) = hold_values(&engine);
    write(&engine, 0).unwrap();
    let values = sync_values(&engine);
    wait_until("the synchronization", || syncing.load(SeqCst));
    write(&engine, 1).unwrap();
    assert!(changes_after(&engine, 0).is_empty());
    drop(release);
    values.join().unwrap().unwrap();
    let sent = changes_after(&engine, 0);
    assert!(!sent.is_empty());

    engine.flush().unwrap();
    let all = changes_after(&engine, 0);
    assert_eq!(all.len(), 2);
    assert_eq!(sent, all[..sent.len()]);
}
