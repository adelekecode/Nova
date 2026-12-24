//! Tests that databases with logs of earlier versions stay readable, and that nothing is added to such logs.

use std::{
    fs, io,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
};

use nova_types::{Point, SeriesKey};
use nova_wal::to_earlier_format;
use tempfile::{TempDir, tempdir};

use super::path;
use crate::{
    Engine, EngineError, EngineLimits,
    checkpoint::{
        Stage,
        tests::{hook, limits, wait_until_idle},
    },
};

/// Bytes of a log without writes.
const EMPTY: u64 = 4108;
/// Bytes of a log without writes that a switch started before the log before was durable: its start names that log.
const FOLLOWING: u64 = EMPTY + 12 + 39;

fn cpu() -> SeriesKey {
    "cpu".parse().unwrap()
}

fn write(engine: &Engine, timestamp: i64) -> Result<(), EngineError> {
    engine.write(cpu(), &Point::new(timestamp, 1.0))
}

fn timestamps(engine: &Engine) -> Vec<i64> {
    let points = engine.range(&cpu(), i64::MIN, i64::MAX).unwrap();
    points.iter().map(|point| point.timestamp).collect()
}

/// Creates a database that an earlier version left with some points in its only log, and returns that log, too.
fn earlier_database(points: i64) -> (TempDir, Vec<u8>) {
    let directory = tempdir().unwrap();
    let engine = Engine::open(directory.path()).unwrap();
    for timestamp in 0..points {
        write(&engine, timestamp).unwrap();
    }
    let path = engine.wal_path();
    drop(engine);
    let log = to_earlier_format(&fs::read(&path).unwrap());
    fs::write(path, &log).unwrap();
    (directory, log)
}

/// Opens a database whose next logs can't be created as long as the returned value is `true`.
fn open_without_space(directory: &Path, limits: EngineLimits) -> (Engine, Arc<AtomicBool>) {
    let is_full = Arc::new(AtomicBool::new(true));
    let fails = Arc::clone(&is_full);
    let full = hook(move |stage| {
        if stage == Stage::SpaceNeeded && fails.load(SeqCst) {
            return Err(io::ErrorKind::StorageFull.into());
        }
        Ok(())
    });
    let engine = Engine::open_with_hook(directory, limits, full).unwrap();
    (engine, is_full)
}

#[test]
fn a_start_moves_the_points_of_an_earlier_log_to_a_segment() {
    // With small segments, the start also has to divide the log.
    for (points, segment_points) in [(0, 100), (3, 100), (10, 4)] {
        let (directory, _) = earlier_database(points);
        let before: Vec<_> = (0..points).collect();
        let open = || Engine::open_with_limits(directory.path(), limits(segment_points)).unwrap();
        let engine = open();
        assert_eq!(engine.wal_path(), path(directory.path(), 1));
        assert_eq!(fs::metadata(engine.wal_path()).unwrap().len(), EMPTY);
        assert_eq!(timestamps(&engine), before);
        wait_until_idle(&engine);
        assert_eq!(engine.disk_segment_count() > 0, points > 0);

        write(&engine, 100).unwrap();
        drop(engine);
        let engine = open();
        // The new log goes on after a restart.
        assert_eq!(engine.wal_path(), path(directory.path(), 1));
        assert_eq!(timestamps(&engine), [&before[..], &[100]].concat());
    }
}

#[test]
fn an_earlier_log_stays_as_it_is_until_there_is_room_for_a_new_one() {
    for points in [0, 3] {
        let (directory, log) = earlier_database(points);
        let before: Vec<_> = (0..points).collect();
        let (engine, is_full) = open_without_space(directory.path(), limits(100));
        for attempt in 0..3 {
            assert_eq!(write(&engine, 100).unwrap_err().code(), "DISK_FULL");
            assert!(engine.status().log_failure.is_some());
            assert_eq!(engine.metrics().log_failures.get(), attempt + 2);
            assert_eq!(timestamps(&engine), before);
        }
        let path = path(directory.path(), 0);
        assert_eq!(engine.wal_path(), path);
        assert_eq!(fs::read(&path).unwrap(), log);

        is_full.store(false, SeqCst);
        write(&engine, 100).unwrap();
        assert_ne!(engine.wal_path(), path);
        assert!(engine.status().log_failure.is_none());
        drop(engine);
        let engine = Engine::open(directory.path()).unwrap();
        assert_eq!(timestamps(&engine), [&before[..], &[100]].concat());
    }
}

#[test]
fn points_of_an_earlier_log_can_be_deleted() {
    let (directory, log) = earlier_database(4);
    let (engine, is_full) = open_without_space(directory.path(), limits(100));
    let delete = || engine.delete_series(cpu(), 1, 2);
    assert_eq!(delete().unwrap_err().code(), "DISK_FULL");
    assert_eq!(timestamps(&engine), [0, 1, 2, 3]);
    assert_eq!(fs::read(engine.wal_path()).unwrap(), log);

    is_full.store(false, SeqCst);
    delete().unwrap();
    write(&engine, 2).unwrap();
    assert_eq!(timestamps(&engine), [0, 2, 3]);
    drop(engine);
    let engine = Engine::open(directory.path()).unwrap();
    assert_eq!(timestamps(&engine), [0, 2, 3]);
}

#[test]
fn a_new_log_without_writes_is_used_again_if_starting_it_failed() {
    let directory = tempdir().unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&attempts);
    let failing = hook(move |stage| {
        if stage == Stage::LogCreated && counted.fetch_add(1, SeqCst) < 2 {
            return Err(io::Error::other("injected failure"));
        }
        Ok(())
    });
    let engine = Engine::open_with_hook(directory.path(), limits(2), failing).unwrap();
    let mut created = Vec::new();
    for timestamp in 0..4 {
        write(&engine, timestamp).unwrap();
        created.push(fs::read(path(directory.path(), 1)).unwrap_or_default());
    }
    // Each attempt replaces what the one before left.
    assert_eq!(attempts.load(SeqCst), 3);
    assert!(created[0].is_empty());
    assert_eq!(created[1].len() as u64, FOLLOWING);
    assert_eq!(created[2].len() as u64, FOLLOWING);
    assert_ne!(created[1], created[2]);
    assert_eq!(timestamps(&engine), [0, 1, 2, 3]);
    drop(engine);
    let engine = Engine::open(directory.path()).unwrap();
    assert_eq!(timestamps(&engine), [0, 1, 2, 3]);
}

#[test]
fn a_start_removes_what_is_left_of_logs_that_were_never_created() {
    let directory = tempdir().unwrap();
    let file = |name: &str| directory.path().join(name);
    let leftovers = ["nova.wal.new", "nova-00000000000000000007.wal.new"];
    // Nova doesn't know these.
    let others = ["nova-7.wal.new", "notes.new", "nova.wal.old"];
    for name in leftovers.iter().chain(&others) {
        fs::write(file(name), "x").unwrap();
    }
    let engine = Engine::open(directory.path()).unwrap();
    assert!(leftovers.iter().all(|name| !file(name).exists()));
    assert!(others.iter().all(|name| file(name).exists()));
    write(&engine, 1).unwrap();
}
