use std::{
    collections::{HashMap, HashSet},
    fs::{self, OpenOptions},
    io,
    os::unix::fs::FileExt,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use nova_storage::{Wal, WalFrame, read_changes};
use nova_types::{Point, Retention, Selector, SeriesKey};
use tempfile::tempdir;

use super::ReplicationOptions;
use crate::{
    DeleteRequest, Durability, Engine, EngineError, EngineOptions, PreparedWrite,
    checkpoint::{
        Stage,
        tests::{copy_at_one_moment, hook},
    },
    commands::{Command, Record},
    last_change, logs,
    rollups::{Rollup, RollupFunctions},
};

const STREAM: [u8; 16] = [5; 16];

fn options(keep_log_bytes: u64) -> EngineOptions {
    EngineOptions {
        replication: Some(ReplicationOptions {
            stream: STREAM,
            term: (1, [1; 16]),
            start: 0,
            keep_log_bytes,
        }),
        ..EngineOptions::default()
    }
}

fn key(text: &str) -> SeriesKey {
    text.parse().unwrap()
}

fn timestamps(engine: &Engine, series: &str) -> Vec<i64> {
    let points = engine.range(&key(series), i64::MIN, i64::MAX).unwrap();
    points.iter().map(|point| point.timestamp).collect()
}

/// Reads every durable change after `after`.
pub fn changes_after(engine: &Engine, after: u64) -> Vec<Vec<u8>> {
    let mut cursor = engine
        .find_change(after)
        .unwrap()
        .expect("the logs have it");
    let mut payloads = Vec::new();
    loop {
        let before = payloads.len();
        engine
            .read_changes(&mut cursor, 1000, &mut payloads)
            .unwrap();
        if payloads.len() == before {
            return payloads;
        }
    }
}

/// Starts a new log, so that the points of the last one move to a segment.
fn new_log(engine: &Engine) {
    let mut log = engine.shared.lock_log();
    engine.shared.replace_log(&mut log);
}

fn wait_until(what: &str, mut is_done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !is_done() {
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "waited for: {what}"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_replica_that_stores_the_changes_has_the_same_points_and_positions() {
    let (primary_directory, replica_directory) = (tempdir().unwrap(), tempdir().unwrap());
    let primary = Engine::open_with_options(primary_directory.path(), options(1 << 30)).unwrap();
    let replica = Engine::open_with_options(replica_directory.path(), options(1 << 30)).unwrap();
    assert_eq!(primary.replication_position(), Some(0));

    primary.write(key("cpu"), &Point::new(1, 1.0)).unwrap();
    let batch = (2..5).map(|timestamp| (key("cpu{host=\"a\"}"), Point::new(timestamp, 2.0)));
    primary.write_batch(batch).unwrap();
    primary.write(key("cpu"), &Point::new(5, 3.0)).unwrap();
    assert_eq!(primary.replication_position(), Some(3));

    // Nothing is sent before it is durable.
    primary.flush().unwrap();
    let changes = changes_after(&primary, 0);
    assert_eq!(changes.len(), 3);
    assert_eq!(replica.apply_changes(&changes).unwrap(), 3);
    assert_eq!(timestamps(&replica, "cpu"), [1, 5]);
    assert_eq!(timestamps(&replica, "cpu{host=\"a\"}"), [2, 3, 4]);
    for position in 1..=3 {
        assert_eq!(
            primary.change_checksum(position).unwrap(),
            replica.change_checksum(position).unwrap(),
        );
    }

    // From the middle, only the rest comes.
    assert_eq!(changes_after(&primary, 2), changes[2..]);
    assert_eq!(changes_after(&primary, 3), Vec::<Vec<u8>>::new());
    // A replica that claims more than the primary has isn't found.
    assert_eq!(primary.find_change(4).unwrap(), None);
}

#[test]
fn positions_survive_a_restart_and_a_new_term_starts_a_new_log() {
    let directory = tempdir().unwrap();
    let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    for timestamp in 0..4 {
        engine
            .write(key("cpu"), &Point::new(timestamp, 1.0))
            .unwrap();
    }
    drop(engine);
    let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    assert_eq!(engine.replication_position(), Some(4));
    engine.write(key("cpu"), &Point::new(9, 1.0)).unwrap();
    assert_eq!(engine.start_term(2, [2; 16]).unwrap(), 5);
    engine.write(key("cpu"), &Point::new(10, 1.0)).unwrap();
    engine.flush().unwrap();
    assert_eq!(changes_after(&engine, 0).len(), 6);
    drop(engine);

    // Another term in the settings also starts a new log, at the same position.
    let mut other = options(1 << 30);
    other.replication.as_mut().unwrap().term = (3, [3; 16]);
    let engine = Engine::open_with_options(directory.path(), other).unwrap();
    assert_eq!(engine.replication_position(), Some(6));
    assert_eq!(changes_after(&engine, 0).len(), 6);
}

/// Some systems drop what they failed to synchronize, and then report success. A replica must not report such changes
/// as durable until their points are in a segment: a primary hands over once the replica has its last change, and a
/// loss of power would take them from the new primary.
#[test]
fn a_replica_reports_no_position_that_a_failed_synchronization_can_have_lost() {
    let (primary_directory, replica_directory) = (tempdir().unwrap(), tempdir().unwrap());
    let primary = Engine::open_with_options(primary_directory.path(), options(1 << 30)).unwrap();
    for timestamp in 1..=3 {
        primary
            .write(key("cpu"), &Point::new(timestamp, 1.0))
            .unwrap();
    }
    primary.flush().unwrap();
    let changes = changes_after(&primary, 0);
    let failing = Arc::new(AtomicBool::new(false));
    let fails = Arc::clone(&failing);
    let fail = hook(move |stage| {
        if stage == Stage::LogSync && fails.swap(false, Ordering::SeqCst) {
            return Err(io::Error::other("planned"));
        }
        Ok(())
    });
    // Writes are confirmed before the disk synchronizes them, which the end of storing the changes does.
    let fast = EngineOptions {
        durability: Durability::Fast,
        ..options(1 << 30)
    };
    let replica = Engine::open_with_hook(replica_directory.path(), fast, fail).unwrap();
    assert_eq!(replica.apply_changes(&changes[..1]).unwrap(), 1);
    let number = replica.shared.lock_log().number;
    let synced = fs::metadata(replica.wal_path()).unwrap().len();

    failing.store(true, Ordering::SeqCst);
    assert_eq!(
        replica.apply_changes(&changes[1..]).unwrap_err().code(),
        "IO"
    );
    // The replica goes on, and the next synchronization works.
    let reported = replica.durable_position().unwrap().unwrap();
    let image = copy_at_one_moment(replica_directory.path());
    drop(replica);
    // What the failed synchronization would have written is gone after a loss of power, wherever the log is now.
    let copy = logs::find(image.path(), number).expect("the log is kept for replicas");
    let file = OpenOptions::new().write(true).open(&copy).unwrap();
    let length = file.metadata().unwrap().len();
    let zeros = vec![0; usize::try_from(length - synced).unwrap()];
    file.write_all_at(&zeros, synced).unwrap();
    let recovered = Engine::open_with_options(image.path(), fast).unwrap();
    let found = recovered.replication_position().unwrap_or(0);
    assert!(
        found >= reported,
        "the replica reported position {reported} as durable, but only {found} is left"
    );
    assert_eq!(timestamps(&recovered, "cpu"), [1, 2, 3]);
}

/// The position can be read while a write holds the log, as it does while the disk hangs, so that a voter that asks
/// for it goes on.
#[test]
fn the_position_is_read_while_the_log_is_held() {
    let directory = tempdir().unwrap();
    let engine = Arc::new(Engine::open_with_options(directory.path(), options(1 << 30)).unwrap());
    engine.write(key("cpu"), &Point::new(1, 1.0)).unwrap();
    assert_eq!(engine.replication_position(), Some(1));
    let held = engine.shared.lock_log();
    let (sender, receiver) = std::sync::mpsc::channel();
    let reader = thread::spawn({
        let engine = Arc::clone(&engine);
        move || sender.send(engine.replication_position()).unwrap()
    });
    let position = receiver.recv_timeout(Duration::from_secs(5));
    drop(held);
    reader.join().unwrap();
    assert_eq!(position, Ok(Some(1)));
    // A new log, and a new term, keep it.
    new_log(&engine);
    assert_eq!(engine.replication_position(), Some(1));
    assert_eq!(engine.start_term(2, [2; 16]).unwrap(), 1);
    engine.write(key("cpu"), &Point::new(2, 1.0)).unwrap();
    assert_eq!(engine.replication_position(), Some(2));
}

#[test]
fn closed_writes_refuse_all_but_a_primarys_until_they_open_again() {
    let (directory, primary_directory) = (tempdir().unwrap(), tempdir().unwrap());
    let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    let primary = Engine::open_with_options(primary_directory.path(), options(1 << 30)).unwrap();
    engine.write(key("cpu"), &Point::new(1, 1.0)).unwrap();
    assert_eq!(engine.close_writes().unwrap(), 1);

    let is_closed = |result: Result<(), EngineError>| {
        let error = result.unwrap_err();
        assert!(matches!(error, EngineError::Closed), "{error}");
        assert_eq!(error.code(), "READ_ONLY");
    };
    is_closed(engine.write(key("cpu"), &Point::new(2, 1.0)));
    let write = PreparedWrite::point(key("cpu"), Point::new(3, 1.0)).unwrap();
    match engine.try_commit(vec![write]) {
        Ok(commit) => is_closed(commit.result),
        // It waits for the writer instead, which refuses it.
        Err(writes) => is_closed(engine.commit(writes).map(|_| ())),
    }
    is_closed(engine.delete_series(key("cpu"), 0, 10));
    is_closed(engine.set_retention("cpu".parse().unwrap(), "1d".parse().unwrap()));
    // What a primary sent is still stored.
    primary.write(key("disk"), &Point::new(1, 1.0)).unwrap();
    primary.flush().unwrap();
    assert_eq!(
        engine.apply_changes(&changes_after(&primary, 0)).unwrap(),
        2
    );
    engine.open_writes();
    engine.write(key("cpu"), &Point::new(4, 1.0)).unwrap();
    assert_eq!(timestamps(&engine, "cpu"), [1, 4]);
    assert_eq!(timestamps(&engine, "disk"), [1]);
    assert_eq!(engine.replication_position(), Some(3));

    // A new term begins the wait before points expire again.
    assert_eq!(engine.shared.terms_begun(), 0);
    engine.start_term(2, [2; 16]).unwrap();
    assert_eq!(engine.shared.terms_begun(), 1);
}

#[test]
fn logs_are_kept_for_replicas_until_they_take_too_much() {
    let directory = tempdir().unwrap();
    let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    for round in 0..3 {
        engine.write(key("cpu"), &Point::new(round, 1.0)).unwrap();
        new_log(&engine);
    }
    wait_until("three logs are kept", || {
        logs::all_numbers(&directory.path().join(logs::KEPT_DIRECTORY_NAME))
            .is_ok_and(|numbers| numbers.len() >= 3)
    });
    engine.flush().unwrap();
    assert_eq!(changes_after(&engine, 0).len(), 3);

    // Without the first of them, the first change can't be read, and the rest can.
    let kept = logs::all_numbers(&directory.path().join(logs::KEPT_DIRECTORY_NAME)).unwrap();
    std::fs::remove_file(logs::kept_path(directory.path(), kept[0])).unwrap();
    assert_eq!(engine.find_change(0).unwrap(), None);
    assert_eq!(changes_after(&engine, 1).len(), 2);
    drop(engine);

    // A small limit leaves only what fits.
    let engine = Engine::open_with_options(directory.path(), options(0)).unwrap();
    engine.write(key("cpu"), &Point::new(9, 1.0)).unwrap();
    new_log(&engine);
    wait_until("old logs are deleted", || engine.kept_log_bytes() == 0);
}

/// Two engines of [`STREAM`] with the same changes: one that keeps no logs for replicas, and one that keeps all.
fn without_and_with_logs() -> [(tempfile::TempDir, Engine); 2] {
    [0, 1 << 30].map(|keep| {
        let directory = tempdir().unwrap();
        let engine = Engine::open_with_options(directory.path(), options(keep)).unwrap();
        (directory, engine)
    })
}

fn write_until(engine: &Engine, timestamps: std::ops::RangeInclusive<i64>) {
    for timestamp in timestamps {
        let point = Point::new(timestamp, 1.0);
        engine.write(key("cpu"), &point).unwrap();
    }
    engine.flush().unwrap();
}

/// Starts a new log, and waits until the change at `position` is in none.
fn lose_log(engine: &Engine, position: u64) {
    new_log(engine);
    wait_until("the log with the change is gone", || {
        engine.find_change(position - 1).unwrap().is_none()
    });
}

/// A server that keeps no logs for replicas still knows the checksum of the change right before its logs, also after a
/// restart, until a newer log goes.
#[test]
fn the_checksum_of_the_last_change_outlives_its_log() {
    let [(directory, engine), (_other, keeps_logs)] = without_and_with_logs();
    write_until(&engine, 1..=3);
    write_until(&keeps_logs, 1..=5);
    let expected = |position| {
        let checksum = keeps_logs.change_checksum(position).unwrap();
        assert!(checksum.is_some());
        checksum
    };
    lose_log(&engine, 3);
    assert_eq!(engine.change_checksum(3).unwrap(), expected(3));
    assert_eq!(engine.change_checksum(2).unwrap(), None);
    assert_eq!(engine.change_checksum(4).unwrap(), None);
    // Logs without changes, which go too, leave the note as it is.
    engine.start_term(2, [2; 16]).unwrap();
    drop(engine);
    let mut next_term = options(0);
    next_term.replication.as_mut().unwrap().term = (2, [2; 16]);
    let engine = Engine::open_with_options(directory.path(), next_term).unwrap();
    assert_eq!(engine.change_checksum(3).unwrap(), expected(3));

    // The logs have what came later, and a replica that stopped right before that can go on from them.
    write_until(&engine, 4..=5);
    assert_eq!(engine.change_checksum(3).unwrap(), expected(3));
    assert_eq!(engine.change_checksum(5).unwrap(), expected(5));
    assert_eq!(changes_after(&engine, 3).len(), 2);
    lose_log(&engine, 5);
    assert_eq!(engine.change_checksum(5).unwrap(), expected(5));
    assert_eq!(engine.change_checksum(3).unwrap(), None);
    drop(engine);

    // What was noted for another stream doesn't count.
    let mut other_stream = next_term;
    other_stream.replication.as_mut().unwrap().stream = [6; 16];
    other_stream.replication.as_mut().unwrap().start = 5;
    let engine = Engine::open_with_options(directory.path(), other_stream).unwrap();
    assert_eq!(engine.replication_position(), Some(5));
    assert_eq!(engine.change_checksum(5).unwrap(), None);
}

/// A log that goes while a later one has changes already is noted too: a replica that stopped right between them can go
/// on, and has to be checked.
#[test]
fn the_change_right_before_the_oldest_log_is_noted_while_later_ones_exist() {
    let [(directory, engine), (_other, keeps_logs)] = without_and_with_logs();
    drop(engine);
    // All logs stay at first, so that a limit takes the first two at once while the third stays.
    let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    write_until(&keeps_logs, 1..=6);
    for first in [1, 3, 5] {
        write_until(&engine, first..=first + 1);
        new_log(&engine);
    }
    let kept = directory.path().join(logs::KEPT_DIRECTORY_NAME);
    wait_until("three logs are kept", || {
        logs::all_numbers(&kept).is_ok_and(|numbers| numbers.len() == 3)
    });
    let last = *logs::all_numbers(&kept).unwrap().last().unwrap();
    let len = fs::metadata(logs::kept_path(directory.path(), last))
        .unwrap()
        .len();
    // Only the end of a log that this engine closed is read, since logs can go when the disk is busy: damage at the
    // beginning of the second one isn't noticed.
    let second = logs::kept_path(directory.path(), last - 1);
    let mut first_change = 0;
    read_changes(&second, 0, u64::MAX, |after, _| {
        first_change = after;
        false
    })
    .unwrap();
    let file = OpenOptions::new().write(true).open(&second).unwrap();
    file.write_all_at(&[0xff; 4], first_change + 14).unwrap();
    assert!(read_changes(&second, 0, u64::MAX, |_, _| true).is_err());
    let keep = logs::Keep {
        bytes: len,
        ..engine.shared.keep_logs().unwrap()
    };
    logs::trim_kept(directory.path(), keep).unwrap();
    assert_eq!(logs::all_numbers(&kept).unwrap(), [last]);
    assert_eq!(changes_after(&engine, 4).len(), 2);
    for position in [4, 5, 6] {
        let expected = keeps_logs.change_checksum(position).unwrap();
        assert!(expected.is_some());
        assert_eq!(engine.change_checksum(position).unwrap(), expected);
    }
    assert_eq!(engine.change_checksum(3).unwrap(), None);
}

/// A crash after the note and before the log goes leaves both, and they say the same. The next start deletes the log.
#[test]
fn a_crash_between_the_note_and_the_end_of_its_log_loses_nothing() {
    let [(_directory, engine), (kept, keeps_logs)] = without_and_with_logs();
    drop(engine);
    write_until(&keeps_logs, 1..=3);
    new_log(&keeps_logs);
    let mut numbers = Vec::new();
    wait_until("the log is kept", || {
        numbers =
            logs::all_numbers(&kept.path().join(logs::KEPT_DIRECTORY_NAME)).unwrap_or_default();
        numbers.len() == 1
    });
    let expected = keeps_logs.change_checksum(3).unwrap();
    drop(keeps_logs);
    // A log from before the last start is read as a whole.
    let path = logs::kept_path(kept.path(), numbers[0]);
    let closed = last_change::ClosedLogs::default();
    let last = last_change::find(&path, numbers[0], &closed).unwrap();
    last.unwrap().write(kept.path()).unwrap();
    let engine = Engine::open_with_options(kept.path(), options(0)).unwrap();
    assert_eq!(engine.change_checksum(3).unwrap(), expected);
    // Nothing goes before the next log is retired.
    write_until(&engine, 4..=4);
    let last = engine.change_checksum(4).unwrap();
    lose_log(&engine, 4);
    assert_eq!(engine.kept_log_bytes(), 0);
    assert_eq!(engine.change_checksum(4).unwrap(), last);
    assert_eq!(engine.change_checksum(3).unwrap(), None);
}

/// A note that can't be written, or is damaged, counts as none. The log goes nevertheless, since that makes room.
#[test]
fn a_log_goes_without_a_note_that_cannot_be_written() {
    let [(directory, engine), (_other, _keeps_logs)] = without_and_with_logs();
    let blocked = directory
        .path()
        .join(format!("{}.new", last_change::FILE_NAME));
    fs::create_dir(&blocked).unwrap();
    write_until(&engine, 1..=3);
    lose_log(&engine, 3);
    assert_eq!(engine.change_checksum(3).unwrap(), None);
    assert_eq!(timestamps(&engine, "cpu"), [1, 2, 3]);

    fs::remove_dir(&blocked).unwrap();
    write_until(&engine, 4..=4);
    let expected = engine.change_checksum(4).unwrap();
    lose_log(&engine, 4);
    assert_eq!(engine.change_checksum(4).unwrap(), expected);
    let path = directory.path().join(last_change::FILE_NAME);
    let mut bytes = fs::read(&path).unwrap();
    bytes[30] ^= 1;
    fs::write(&path, bytes).unwrap();
    assert_eq!(engine.change_checksum(4).unwrap(), None);
}

/// On a full disk, the logs can go before their note is written. If the power goes in between, the note of an earlier log
/// is left. It doesn't count for the later change, so servers know that nothing compared that one.
#[test]
fn an_older_note_does_not_count_for_a_later_change() {
    let directory = tempdir().unwrap();
    let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    for first in [1, 3] {
        write_until(&engine, first..=first + 1);
        new_log(&engine);
    }
    write_until(&engine, 5..=5);
    let kept = directory.path().join(logs::KEPT_DIRECTORY_NAME);
    wait_until("two logs are kept", || {
        logs::all_numbers(&kept).is_ok_and(|numbers| numbers.len() == 2)
    });
    let [second, fifth] = [2, 5].map(|position| engine.change_checksum(position).unwrap());
    assert!(second.is_some() && fifth.is_some());
    assert!(engine.change_checksum(4).unwrap().is_some());
    let closed = engine.shared.keep_logs().unwrap().closed;
    logs::delete_oldest_kept(directory.path(), closed, 1).unwrap();
    assert_eq!(engine.change_checksum(2).unwrap(), second);
    drop(engine);
    let left = logs::all_numbers(&kept).unwrap();
    assert_eq!(left.len(), 1);
    fs::remove_file(logs::kept_path(directory.path(), left[0])).unwrap();

    let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    // A replica at the fourth change can go on, but without a comparison. One at the second change can't go on.
    assert_eq!(engine.change_checksum(4).unwrap(), None);
    assert_eq!(changes_after(&engine, 4).len(), 1);
    assert!(engine.find_change(2).unwrap().is_none());
    assert_eq!(engine.change_checksum(5).unwrap(), fifth);
}

/// Several threads can delete kept logs at once. Whoever is the last, the note is about the change right before the oldest
/// log that is left.
#[test]
fn threads_that_delete_logs_at_once_leave_the_right_note() {
    const ROUNDS: i64 = 12;
    let directory = tempdir().unwrap();
    let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    // Three of them go in each round.
    for timestamp in 1..=3 * ROUNDS + 1 {
        write_until(&engine, timestamp..=timestamp);
        new_log(&engine);
    }
    let last = u64::try_from(3 * ROUNDS + 1).unwrap();
    let kept = directory.path().join(logs::KEPT_DIRECTORY_NAME);
    wait_until("the logs are kept", || {
        logs::all_numbers(&kept).is_ok_and(|numbers| numbers.len() as u64 == last)
    });
    let checksum = |position| engine.change_checksum(position).unwrap();
    let expected: Vec<_> = (0..=last).map(checksum).collect();
    let keep = engine.shared.keep_logs().unwrap();
    for round in 0..ROUNDS {
        let start = std::sync::Barrier::new(2);
        let count = logs::all_numbers(&kept).unwrap().len() as u64;
        let size = logs::kept_bytes(directory.path()) / count;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                start.wait();
                logs::delete_oldest_kept(directory.path(), keep.closed, 1).unwrap();
            });
            // They have about the same size, so this takes two.
            let bytes = 3 * size / 2;
            start.wait();
            logs::delete_oldest_kept(directory.path(), keep.closed, bytes).unwrap();
        });
        let oldest = (0..=last)
            .find(|&after| engine.find_change(after).unwrap().is_some())
            .unwrap();
        assert_eq!(oldest, 3 * (u64::try_from(round).unwrap() + 1));
        let expected = expected[usize::try_from(oldest).unwrap()];
        assert!(expected.is_some());
        assert_eq!(checksum(oldest), expected, "{round}");
    }
}

/// Nova moves an old log to those that it keeps for replicas at any time, also right before it is opened to read it.
#[test]
fn a_log_that_moves_is_read_from_its_new_place() {
    let directory = tempdir().unwrap();
    let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    engine.write(key("cpu"), &Point::new(1, 1.0)).unwrap();
    new_log(&engine);
    let mut numbers = Vec::new();
    wait_until("the log is kept", || {
        numbers = logs::all_numbers(&directory.path().join(logs::KEPT_DIRECTORY_NAME))
            .unwrap_or_default();
        !numbers.is_empty()
    });
    let used = logs::path(directory.path(), numbers[0]);
    let kept = logs::kept_path(directory.path(), numbers[0]);
    engine.flush().unwrap();
    let expected = engine.change_checksum(1).unwrap();
    assert!(expected.is_some());

    for round in 0..500 {
        std::fs::rename(&kept, &used).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(std::time::Duration::from_micros(round % 100));
                std::fs::rename(&used, &kept).unwrap();
            });
            assert_eq!(engine.change_checksum(1).unwrap(), expected, "{round}");
        });
    }
}

#[test]
fn without_replication_nothing_changes() {
    let directory = tempdir().unwrap();
    let engine = Engine::open(directory.path()).unwrap();
    engine.write(key("cpu"), &Point::new(1, 1.0)).unwrap();
    assert_eq!(engine.replication_position(), None);
    assert_eq!(engine.find_change(0).unwrap(), None);
    new_log(&engine);
    wait_until("the log is removed", || {
        !logs::path(directory.path(), 0).exists()
            || nova_storage::Wal::is_moved(logs::path(directory.path(), 0)).unwrap()
    });
    assert!(!directory.path().join(logs::KEPT_DIRECTORY_NAME).exists());
}

#[test]
fn a_replica_can_begin_its_stream_after_it_opened() {
    let primary_directory = tempdir().unwrap();
    let primary = Engine::open_with_options(primary_directory.path(), options(1 << 30)).unwrap();
    for timestamp in 1..=3 {
        primary
            .write(key("cpu"), &Point::new(timestamp, 1.0))
            .unwrap();
    }
    let directory = tempdir().unwrap();
    let replica = Engine::open(directory.path()).unwrap();
    assert_eq!(replica.replication_position(), None);
    let mut started = options(1 << 30).replication.unwrap();
    started.term = (2, [2; 16]);
    replica.start_replication(started).unwrap();
    assert!(replica.start_replication(started).is_err());
    assert_eq!(replica.replication_position(), Some(0));
    assert_eq!(
        replica.apply_changes(&changes_after(&primary, 0)).unwrap(),
        3
    );
    assert_eq!(timestamps(&replica, "cpu"), vec![1, 2, 3]);
    drop(replica);

    // The settings at the next start say the same.
    let replica = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    assert_eq!(replica.replication_position(), Some(3));
    assert_eq!(changes_after(&replica, 0), changes_after(&primary, 0));
}

/// Counts the changes that are commands, not points.
fn commands_in(changes: &[Vec<u8>]) -> usize {
    let frames = changes
        .iter()
        .map(|payload| WalFrame::from_payload(payload).unwrap());
    frames.filter(|frame| frame.command().is_some()).count()
}

fn selector(text: &str) -> Selector {
    text.parse().unwrap()
}

#[test]
fn deletions_and_rules_reach_a_replica_in_their_place_among_the_points() {
    let (primary_directory, replica_directory) = (tempdir().unwrap(), tempdir().unwrap());
    let primary = Engine::open_with_options(primary_directory.path(), options(1 << 30)).unwrap();
    let replica = Engine::open_with_options(replica_directory.path(), options(1 << 30)).unwrap();
    let years = Retention::from_millis(10 * 365 * 24 * 60 * 60 * 1000);

    for timestamp in 1..=4 {
        primary
            .write(key("cpu"), &Point::new(timestamp, 1.0))
            .unwrap();
    }
    primary.set_retention(selector("mem"), years).unwrap();
    primary.delete_series(key("cpu"), 2, 3).unwrap();
    primary.write(key("cpu"), &Point::new(3, 2.0)).unwrap();
    // A rule that isn't there changes nothing, so the log gets nothing either.
    assert!(!primary.remove_retention(selector("disk")).unwrap());
    primary.set_retention(selector("disk"), years).unwrap();
    assert!(primary.remove_retention(selector("disk")).unwrap());
    primary
        .delete_matching(selector("cpu{host=~\"a.*\"}"), 0, 0)
        .unwrap();

    let changes = changes_after(&primary, 0);
    assert_eq!(changes.len(), 10);
    assert_eq!(commands_in(&changes), 5);
    let position = primary.replication_position().unwrap();
    assert_eq!(replica.apply_changes(&changes).unwrap(), position);
    // The last change was a deletion, so a replica has every limit once it gets there.
    assert_eq!(primary.last_limit_change(), position);
    assert_eq!(replica.last_limit_change(), position);
    for engine in [&primary, &replica] {
        assert_eq!(timestamps(engine, "cpu"), [1, 3, 4]);
        assert_eq!(engine.retention_rules().len(), 1);
        assert_eq!(engine.retention_rules()[0].selector, selector("mem"));
    }
    assert_eq!(
        replica.change_checksum(position - 1).unwrap(),
        primary.change_checksum(position - 1).unwrap()
    );
    // The replica's log has the same changes, for its own replicas.
    assert_eq!(changes_after(&replica, 0), changes);

    drop(replica);
    let replica = Engine::open_with_options(replica_directory.path(), options(1 << 30)).unwrap();
    assert_eq!(replica.replication_position(), Some(position));
    assert_eq!(timestamps(&replica, "cpu"), [1, 3, 4]);
    assert_eq!(replica.retention_rules().len(), 1);
}

/// A change that only a newer version can read, a command of a kind or a format that this one doesn't know, stops the
/// replica where it is: what came before is stored, nothing after it, and trying again can't change that.
#[test]
fn a_change_that_only_a_newer_version_can_read_stops_the_replica_before_it() {
    let (primary_directory, replica_directory) = (tempdir().unwrap(), tempdir().unwrap());
    let primary = Engine::open_with_options(primary_directory.path(), options(1 << 30)).unwrap();
    let replica = Engine::open_with_options(replica_directory.path(), options(1 << 30)).unwrap();
    primary.write(key("cpu"), &Point::new(1, 1.0)).unwrap();
    primary.delete_series(key("cpu"), 5, 6).unwrap();
    primary.write(key("cpu"), &Point::new(2, 1.0)).unwrap();
    let changes = changes_after(&primary, 0);
    assert_eq!(commands_in(&changes), 1);
    assert_eq!(replica.apply_changes(&changes[..1]).unwrap(), 1);
    // The marker takes two bytes, then come the version of the format of commands and the kind of the command.
    for (byte, newer) in [(3, 200), (2, 2)] {
        let mut changes = changes[1..].to_vec();
        changes[0][byte] = newer;
        let error = replica.apply_changes(&changes).unwrap_err();
        assert_eq!(error.code(), "UNSUPPORTED_RECORD", "{error}");
        assert!(!error.needs_copy());
        assert_eq!(replica.replication_position(), Some(1));
        assert_eq!(timestamps(&replica, "cpu"), [1]);
    }
    // The change as it was written goes on.
    assert_eq!(replica.apply_changes(&changes[1..]).unwrap(), 3);
    assert_eq!(timestamps(&replica, "cpu"), [1, 2]);
}

#[test]
fn without_replication_the_log_gets_no_commands() {
    let directory = tempdir().unwrap();
    let engine = Engine::open(directory.path()).unwrap();
    engine.write(key("cpu"), &Point::new(1, 1.0)).unwrap();
    engine.delete_series(key("cpu"), 1, 1).unwrap();
    engine
        .set_retention(selector("cpu"), Retention::from_millis(1))
        .unwrap();
    let number = engine.shared.lock_log().number;
    let path = logs::path(directory.path(), number);
    assert_eq!(Wal::last_command(path).unwrap(), None);
}

/// The log decides: a change that it has counts, even if its file couldn't be stored.
#[test]
fn a_command_whose_file_failed_is_carried_out_before_the_next_write_or_at_a_start() {
    for is_restart in [false, true] {
        let directory = tempdir().unwrap();
        let is_armed = Arc::new(AtomicBool::new(false));
        let armed = Arc::clone(&is_armed);
        // Storing fails until the test lets it work, so that the thread that synchronizes can't carry the deletion out
        // first.
        let failing = hook(move |stage| {
            if stage == Stage::DeletionStored && armed.load(Ordering::SeqCst) {
                return Err(io::Error::other("planned"));
            }
            Ok(())
        });
        let engine = Engine::open_with_hook(directory.path(), options(1 << 30), failing).unwrap();
        for timestamp in 1..=3 {
            engine
                .write(key("cpu"), &Point::new(timestamp, 1.0))
                .unwrap();
        }
        is_armed.store(true, Ordering::SeqCst);
        assert_eq!(
            engine.delete_series(key("cpu"), 1, 1).unwrap_err().code(),
            "IO"
        );
        let position = engine.replication_position().unwrap();
        assert_eq!(position, 4);
        assert!(engine.shared.lock_log().unfinished.is_some());
        let engine = if is_restart {
            drop(engine);
            Engine::open_with_options(directory.path(), options(1 << 30)).unwrap()
        } else {
            is_armed.store(false, Ordering::SeqCst);
            engine.write(key("cpu"), &Point::new(4, 1.0)).unwrap();
            engine
        };
        let expected: &[i64] = if is_restart { &[2, 3] } else { &[2, 3, 4] };
        assert_eq!(timestamps(&engine, "cpu"), expected, "{is_restart}");
        assert_eq!(engine.metrics().deletions.get(), 1);
        // Carrying it out again adds nothing to the log, and the next start doesn't do it a third time.
        let after = position + u64::from(!is_restart);
        assert_eq!(engine.replication_position(), Some(after));
        drop(engine);
        let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
        assert_eq!(timestamps(&engine, "cpu"), expected);
        assert_eq!(engine.metrics().deletions.get(), 0);
    }
}

fn deletion(series: &str, start: i64, end: i64) -> DeleteRequest {
    DeleteRequest::Series {
        series: key(series),
        start,
        end,
    }
}

/// Writes points 1 to 6 of `cpu` and `mem`.
fn write_both(engine: &Engine) {
    for series in ["cpu", "mem"] {
        let records = (1..=6).map(|timestamp| (key(series), Point::new(timestamp, 1.0)));
        engine.write_batch(records.collect::<Vec<_>>()).unwrap();
    }
}

fn both(engine: &Engine) -> [Vec<i64>; 2] {
    ["cpu", "mem"].map(|series| timestamps(engine, series))
}

/// Counts how often the file of deletions was stored, and how often a log was started.
fn with_counters(directory: &Path) -> (Engine, Arc<[AtomicUsize; 2]>) {
    let counters = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
    let counting = Arc::clone(&counters);
    let counting = hook(move |stage| {
        let index = match stage {
            Stage::DeletionStored => 0,
            Stage::LogCreated => 1,
            _ => return Ok(()),
        };
        counting[index].fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    let engine = Engine::open_with_hook(directory, options(1 << 30), counting).unwrap();
    (engine, counters)
}

#[test]
fn deletions_that_come_together_have_a_record_each_and_reach_a_replica_together() {
    let (directory, replica_directory) = (tempdir().unwrap(), tempdir().unwrap());
    let (primary, on_primary) = with_counters(directory.path());
    let (replica, on_replica) = with_counters(replica_directory.path());
    write_both(&primary);
    let reset = |counters: &[AtomicUsize; 2]| {
        counters
            .each_ref()
            .map(|counter| counter.swap(0, Ordering::SeqCst))
    };
    reset(&on_primary);
    let results = primary.delete_many(vec![
        deletion("cpu", 1, 2),
        deletion("cpu", 2, 1),
        deletion("mem", 6, 6),
        deletion("cpu", 4, 4),
    ]);
    assert_eq!(results[1].as_ref().unwrap_err().code(), "INVALID_RANGE");
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 3);
    assert_eq!(reset(&on_primary), [1, 1]);
    // A write after them, and then more of them that the primary carried out one by one.
    primary.write(key("cpu"), &Point::new(1, 2.0)).unwrap();
    primary.delete_series(key("mem"), 1, 1).unwrap();
    primary.delete_series(key("mem"), 2, 2).unwrap();
    let expected = [vec![1, 3, 5, 6], vec![3, 4, 5]];
    assert_eq!(both(&primary), expected);

    let changes = changes_after(&primary, 0);
    assert_eq!((changes.len(), commands_in(&changes)), (8, 5));
    reset(&on_replica);
    assert_eq!(replica.apply_changes(&changes).unwrap(), 8);
    // Three before the write, and two after it.
    assert_eq!(reset(&on_replica)[0], 2);
    assert_eq!(both(&replica), expected);
    assert_eq!(replica.last_limit_change(), primary.last_limit_change());
    assert_eq!(changes_after(&replica, 0), changes);

    // A start finds them in the file, and doesn't carry them out again.
    drop((primary, replica));
    for directory in [&directory, &replica_directory] {
        let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
        assert_eq!(both(&engine), expected);
        assert_eq!(engine.metrics().deletions.get(), 0);
        assert_eq!(engine.replication_position(), Some(8));
    }
}

/// The log has a record of each before the file has any of them, so that all of them count.
#[test]
fn deletions_whose_file_failed_are_all_carried_out_before_the_next_write_or_at_a_start() {
    for is_restart in [false, true] {
        let directory = tempdir().unwrap();
        let (engine, failures) = with_failing_deletion(directory.path(), options(1 << 30));
        write_both(&engine);
        // Until the test lets it work, so that the thread that synchronizes can't carry them out first.
        failures.store(usize::MAX, Ordering::SeqCst);
        let results = engine.delete_many(vec![
            deletion("cpu", 1, 2),
            deletion("mem", 2, 1),
            deletion("mem", 3, 6),
            deletion("cpu", 6, 6),
        ]);
        let codes = results
            .iter()
            .map(|result| result.as_ref().unwrap_err().code());
        assert_eq!(
            codes.collect::<Vec<_>>(),
            ["IO", "INVALID_RANGE", "IO", "IO"]
        );
        assert_eq!(
            both(&engine),
            [vec![1, 2, 3, 4, 5, 6], vec![1, 2, 3, 4, 5, 6]]
        );
        assert_eq!(engine.replication_position(), Some(5));
        let unfinished = engine.shared.lock_log().unfinished.clone();
        assert_eq!(unfinished.map(|commands| commands.len()), Some(3));
        let engine = if is_restart {
            drop(engine);
            Engine::open_with_options(directory.path(), options(1 << 30)).unwrap()
        } else {
            failures.store(0, Ordering::SeqCst);
            engine.write(key("mem"), &Point::new(3, 2.0)).unwrap();
            engine
        };
        let mem = if is_restart {
            vec![1, 2]
        } else {
            vec![1, 2, 3]
        };
        let expected = [vec![3, 4, 5], mem];
        assert_eq!(both(&engine), expected, "{is_restart}");
        assert_eq!(engine.metrics().deletions.get(), 3);
        // The log has each of them once.
        let position = 5 + u64::from(!is_restart);
        assert_eq!(engine.replication_position(), Some(position));
        drop(engine);
        let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
        assert_eq!(both(&engine), expected);
        assert_eq!(engine.metrics().deletions.get(), 0);
    }
}

/// Copies the database at every step until the deletions are stored. From the moment at which the log has them, a start
/// carries out all of them, and before that none.
#[test]
fn a_crash_at_any_step_keeps_all_deletions_that_the_log_has() {
    for on_replica in [false, true] {
        let (directory, primary_directory) = (tempdir().unwrap(), tempdir().unwrap());
        let images = Arc::new(Mutex::new(Vec::new()));
        let is_on = Arc::new(AtomicBool::new(false));
        let copying = {
            let (images, is_on) = (Arc::clone(&images), Arc::clone(&is_on));
            let path = directory.path().to_owned();
            hook(move |stage| {
                if is_on.load(Ordering::SeqCst) {
                    images
                        .lock()
                        .unwrap()
                        .push((stage, copy_at_one_moment(&path)));
                }
                Ok(())
            })
        };
        let engine = Engine::open_with_hook(directory.path(), options(1 << 30), copying).unwrap();
        let requests = vec![
            deletion("cpu", 1, 2),
            deletion("mem", 3, 6),
            deletion("cpu", 6, 6),
        ];
        let primary =
            Engine::open_with_options(primary_directory.path(), options(1 << 30)).unwrap();
        write_both(&primary);
        engine.apply_changes(&changes_after(&primary, 0)).unwrap();
        is_on.store(true, Ordering::SeqCst);
        if on_replica {
            for result in primary.delete_many(requests) {
                result.unwrap();
            }
            engine.apply_changes(&changes_after(&primary, 2)).unwrap();
        } else {
            for result in engine.delete_many(requests) {
                result.unwrap();
            }
        }
        is_on.store(false, Ordering::SeqCst);
        let before = [vec![1, 2, 3, 4, 5, 6], vec![1, 2, 3, 4, 5, 6]];
        let after = [vec![3, 4, 5], vec![1, 2]];
        assert_eq!(both(&engine), after);
        drop(engine);

        let images = std::mem::take(&mut *images.lock().unwrap());
        // What the first start found, once for each step and position.
        let mut seen = HashSet::new();
        let mut copies = HashMap::new();
        for (stage, directory) in images {
            // The background thread repeats its steps afterwards, and a few of each are enough.
            let copies: &mut usize = copies.entry(stage).or_default();
            *copies += 1;
            if *copies > 2 {
                continue;
            }
            let open = || Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
            let engine = open();
            let position = engine.replication_position().unwrap();
            let expected = match position {
                2 => &before,
                5 => &after,
                _ => panic!("{stage:?} left {position} changes"),
            };
            assert_eq!(
                &both(&engine),
                expected,
                "{stage:?} on a replica: {on_replica}"
            );
            seen.insert((stage, position));
            // What is written then is newer than all of them.
            engine.write(key("mem"), &Point::new(4, 2.0)).unwrap();
            drop(engine);
            let mem = if position == 2 {
                vec![1, 2, 3, 4, 5, 6]
            } else {
                vec![1, 2, 4]
            };
            assert_eq!(timestamps(&open(), "mem"), mem, "{stage:?}");
        }
        for step in [
            (Stage::LogCreated, 2),
            (Stage::DeletionsRequired, 5),
            (Stage::DeletionStored, 5),
        ] {
            assert!(seen.contains(&step), "{step:?}");
        }
    }
}

/// Losing power while the records are written can leave the first of them. Nobody has an answer then, so a start
/// carries out those that are there.
#[test]
fn a_start_carries_out_the_deletions_whose_records_were_written() {
    let directory = tempdir().unwrap();
    let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    write_both(&engine);
    {
        let mut log = engine.shared.lock_log();
        engine.shared.start_empty_log(&mut log).unwrap();
        let commands = [("cpu", 1), ("mem", 2)].map(|(series, time)| Command::DeleteSeries {
            series: key(series),
            start: time,
            end: time,
        });
        let records = commands.each_ref().map(|command| (command, Record::New));
        assert!(engine.shared.log_commands(&mut log, &records).unwrap());
    }
    drop(engine);
    for deletions in [2, 0] {
        let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
        assert_eq!(both(&engine), [vec![2, 3, 4, 5, 6], vec![1, 3, 4, 5, 6]]);
        assert_eq!(engine.metrics().deletions.get(), deletions);
        assert_eq!(engine.replication_position(), Some(4));
    }
}

/// An earlier build could log a deletion that it then refused. It doesn't keep a start from carrying out the others.
#[test]
fn a_start_leaves_out_only_the_deletion_that_is_refused() {
    let directory = tempdir().unwrap();
    let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    write_both(&engine);
    {
        let mut log = engine.shared.lock_log();
        engine.shared.start_empty_log(&mut log).unwrap();
        let delete = |series, time| Command::DeleteSeries {
            series: key(series),
            start: time,
            end: time,
        };
        let refused = Command::DeleteMatching {
            selector: selector("cpu{host=~\"(\"}"),
            start: 0,
            end: 9,
        };
        let commands = [delete("cpu", 1), refused, delete("mem", 2)];
        let records = commands.each_ref().map(|command| (command, Record::New));
        assert!(engine.shared.log_commands(&mut log, &records).unwrap());
    }
    drop(engine);
    for deletions in [2, 0] {
        let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
        assert_eq!(both(&engine), [vec![2, 3, 4, 5, 6], vec![1, 3, 4, 5, 6]]);
        assert_eq!(engine.metrics().deletions.get(), deletions);
        engine.write(key("disk"), &Point::new(1, 1.0)).unwrap();
        engine.flush().unwrap();
    }
}

/// A replica must not skip a change, so it stops at the first deletion that it can't carry out.
#[test]
fn a_replica_carries_out_deletions_up_to_the_first_that_fails() {
    let (directory, primary_directory) = (tempdir().unwrap(), tempdir().unwrap());
    let replica = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    let primary = Engine::open_with_options(primary_directory.path(), options(1 << 30)).unwrap();
    write_both(&primary);
    let delete = |start, end| {
        let command = Command::DeleteSeries {
            series: key("cpu"),
            start,
            end,
        };
        let frame = WalFrame::with_command(&command.encode().unwrap()).unwrap();
        frame.payload().to_vec()
    };
    let mut changes = changes_after(&primary, 0);
    changes.extend([delete(1, 1), delete(3, 2), delete(5, 5)]);
    let error = replica.apply_changes(&changes).unwrap_err();
    assert_eq!(error.code(), "INVALID_RANGE");
    assert!(error.needs_copy());
    assert_eq!(timestamps(&replica, "cpu"), [2, 3, 4, 5, 6]);
    assert_eq!(replica.replication_position(), Some(3));

    // One that can't be read stops it in the same way.
    let changes = [delete(4, 4), vec![0; 3], delete(5, 5)];
    assert!(replica.apply_changes(&changes).is_err());
    assert_eq!(timestamps(&replica, "cpu"), [2, 3, 5, 6]);
    assert_eq!(replica.replication_position(), Some(4));
}

/// Opens a database whose deletions fail to store their file as often as the counter says, so that the log has them
/// but the file doesn't.
fn with_failing_deletion(directory: &Path, options: EngineOptions) -> (Engine, Arc<AtomicUsize>) {
    let failures = Arc::new(AtomicUsize::new(0));
    let (engine, _) = with_failures(directory, options, &failures);
    (engine, failures)
}

fn with_failures(
    directory: &Path,
    options: EngineOptions,
    failures: &Arc<AtomicUsize>,
) -> (Engine, Arc<AtomicUsize>) {
    let left = Arc::clone(failures);
    let failing = hook(move |stage| {
        let take = |left: usize| left.checked_sub(1);
        if stage == Stage::DeletionStored
            && left
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, take)
                .is_ok()
        {
            return Err(io::Error::other("planned"));
        }
        Ok(())
    });
    let engine = Engine::open_with_hook(directory, options, failing).unwrap();
    (engine, Arc::clone(failures))
}

/// A write that doesn't wait for the writer would otherwise land in the log of the deletion, behind it, and the
/// deletion that is carried out again would remove it on the primary alone.
#[test]
fn a_write_after_an_unfinished_command_counts_as_after_it_on_primary_and_replica() {
    let (directory, replica_directory) = (tempdir().unwrap(), tempdir().unwrap());
    let fast = EngineOptions {
        durability: Durability::Fast,
        ..options(1 << 30)
    };
    let (primary, is_armed) = with_failing_deletion(directory.path(), fast);
    let replica = Engine::open_with_options(replica_directory.path(), options(1 << 30)).unwrap();
    primary.write(key("cpu"), &Point::new(1, 1.0)).unwrap();
    is_armed.store(1, Ordering::SeqCst);
    assert_eq!(
        primary
            .delete_series(key("cpu"), 0, 100)
            .unwrap_err()
            .code(),
        "IO"
    );
    let write = PreparedWrite::point(key("cpu"), Point::new(50, 1.0)).unwrap();
    match primary.try_commit(vec![write]) {
        Ok(commit) => commit.result.unwrap(),
        Err(writes) => {
            primary.commit(writes).unwrap();
        }
    }
    primary.write(key("cpu"), &Point::new(60, 1.0)).unwrap();
    primary.flush().unwrap();
    let position = primary.replication_position().unwrap();
    assert_eq!(
        replica.apply_changes(&changes_after(&primary, 0)).unwrap(),
        position
    );
    assert_eq!(timestamps(&replica, "cpu"), [50, 60]);
    assert_eq!(timestamps(&primary, "cpu"), [50, 60]);
    drop(primary);
    let primary = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    assert_eq!(timestamps(&primary, "cpu"), [50, 60]);
}

/// A start only finds a command that the files lack at the end of the last log, so a new log mustn't begin before it
/// is carried out.
#[test]
fn a_new_log_carries_out_an_unfinished_command_first() {
    let directory = tempdir().unwrap();
    let (engine, is_armed) = with_failing_deletion(directory.path(), options(1 << 30));
    for timestamp in 1..=3 {
        engine
            .write(key("cpu"), &Point::new(timestamp, 1.0))
            .unwrap();
    }
    is_armed.store(1, Ordering::SeqCst);
    assert_eq!(
        engine.delete_series(key("cpu"), 1, 1).unwrap_err().code(),
        "IO"
    );
    // As when points have been in memory for long.
    new_log(&engine);
    assert!(engine.shared.lock_log().unfinished.is_none());
    assert_eq!(timestamps(&engine, "cpu"), [2, 3]);
    drop(engine);
    let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    assert_eq!(timestamps(&engine, "cpu"), [2, 3]);
}

/// A rule that is refused never reaches the log, or every later write and the next start would carry it out again.
#[test]
fn a_refused_rule_leaves_no_trace_in_the_log() {
    let directory = tempdir().unwrap();
    let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    engine.write(key("cpu"), &Point::new(1, 1.0)).unwrap();
    let position = engine.replication_position().unwrap();
    let years = Retention::from_millis(10 * 365 * 24 * 60 * 60 * 1000);
    // The pattern can't be compiled, which only the rules find out.
    let error = engine
        .set_retention(selector(r#"cpu{a=~"("}"#), years)
        .unwrap_err();
    assert!(!error.is_storage_failure(), "{error}");
    assert_eq!(engine.replication_position(), Some(position));
    assert!(engine.shared.lock_log().unfinished.is_none());
    engine.write(key("cpu"), &Point::new(2, 1.0)).unwrap();
    drop(engine);
    let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    assert_eq!(timestamps(&engine, "cpu"), [1, 2]);
    assert!(engine.retention_rules().is_empty());
}

/// Removing a rollup is the last change when a quiet server stops, and the start finds it done.
#[test]
fn a_removed_rollup_doesnt_keep_a_start_from_working() {
    let directory = tempdir().unwrap();
    let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    let selector = selector("cpu");
    let rollup = Rollup {
        name: Rollup::default_name(&selector.metric, 60_000),
        selector,
        width_ms: 60_000,
        functions: RollupFunctions::ALL,
        retention: Retention::FOREVER,
        output: crate::RollupOutput::Named,
    };
    let name = rollup.name.clone();
    engine.set_rollup(rollup).unwrap();
    engine.remove_rollup(&name).unwrap();
    let position = engine.replication_position().unwrap();
    drop(engine);
    let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    assert_eq!(engine.replication_position(), Some(position));
    assert!(engine.rollups().is_empty());
}

/// An earlier build could log a rule that it then refused. A start leaves such a change out instead of failing.
#[test]
fn a_start_leaves_out_a_logged_change_that_is_refused() {
    let directory = tempdir().unwrap();
    let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    engine.write(key("cpu"), &Point::new(1, 1.0)).unwrap();
    let refused = Command::SetRetention {
        selector: selector(r#"cpu{a=~"("}"#),
        retention: Retention::from_millis(1000),
    };
    let mut log = engine.shared.lock_log();
    assert!(
        engine
            .shared
            .log_command(&mut log, &refused, Record::New)
            .unwrap()
    );
    drop(log);
    let position = engine.replication_position().unwrap();
    drop(engine);
    let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    assert!(engine.shared.lock_log().unfinished.is_none());
    assert!(engine.retention_rules().is_empty());
    assert_eq!(engine.replication_position(), Some(position));
    engine.write(key("cpu"), &Point::new(2, 1.0)).unwrap();
    assert_eq!(timestamps(&engine, "cpu"), [1, 2]);
}

/// A command that can't be stored at a start leaves it unfinished, as while Nova runs, also if the term is new. The
/// new term's log waits for it, so that the next start still finds it, and the thread that synchronizes carries it out.
#[test]
fn a_start_with_a_new_term_waits_with_its_log_for_an_unfinished_command() {
    let directory = tempdir().unwrap();
    let (engine, is_armed) = with_failing_deletion(directory.path(), options(1 << 30));
    for timestamp in 1..=3 {
        engine
            .write(key("cpu"), &Point::new(timestamp, 1.0))
            .unwrap();
    }
    // The thread that synchronizes would otherwise carry it out if it tries before the engine is closed.
    is_armed.store(usize::MAX, Ordering::SeqCst);
    assert_eq!(
        engine.delete_series(key("cpu"), 1, 1).unwrap_err().code(),
        "IO"
    );
    let position = engine.replication_position().unwrap();
    drop(engine);

    let mut next_term = options(1 << 30);
    next_term.replication.as_mut().unwrap().term = (2, [2; 16]);
    // Every attempt fails, also those of the thread that synchronizes.
    let always = Arc::new(AtomicUsize::new(usize::MAX));
    let (engine, _) = with_failures(directory.path(), next_term, &always);
    let log = engine.shared.lock_log();
    assert!(log.unfinished.is_some());
    let number = log.number;
    drop(log);
    assert_eq!(timestamps(&engine, "cpu"), [1, 2, 3]);
    assert_eq!(engine.replication_position(), Some(position));
    drop(engine);

    // The next start finds it again. Its own attempt fails once, and the thread that synchronizes carries it out.
    let once = Arc::new(AtomicUsize::new(1));
    let (engine, _) = with_failures(directory.path(), next_term, &once);
    wait_until("the command is carried out", || {
        engine.shared.lock_log().unfinished.is_none()
    });
    let log = engine.shared.lock_log();
    assert_eq!(log.number, number + 1);
    let at = Wal::read_position(logs::path(directory.path(), log.number))
        .unwrap()
        .unwrap();
    assert_eq!(at.term_number, 2);
    drop(log);
    assert_eq!(timestamps(&engine, "cpu"), [2, 3]);
    assert_eq!(engine.replication_position(), Some(position));
    drop(engine);
    let engine = Engine::open_with_options(directory.path(), next_term).unwrap();
    assert_eq!(timestamps(&engine, "cpu"), [2, 3]);
    assert_eq!(engine.metrics().deletions.get(), 0);
}

/// The command of a start with a new term can succeed while the term's log can't be created yet. Writes wait for that
/// log as well, so that none goes into the old one under the old term.
#[test]
fn writes_wait_for_the_log_of_a_new_term() {
    let directory = tempdir().unwrap();
    let (engine, failures) = with_failing_deletion(directory.path(), options(1 << 30));
    for timestamp in 1..=3 {
        engine
            .write(key("cpu"), &Point::new(timestamp, 1.0))
            .unwrap();
    }
    // Storing fails until the engine is gone, so that the thread that synchronizes can't carry the deletion out first.
    failures.store(usize::MAX, Ordering::SeqCst);
    assert_eq!(
        engine.delete_series(key("cpu"), 1, 1).unwrap_err().code(),
        "IO"
    );
    assert!(engine.shared.lock_log().unfinished.is_some());
    drop(engine);

    // The start fails to store the deletion. Carrying it out later works, but then the new log fails once.
    let (deletion_failed, log_failed) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let (deletion, log) = (Arc::clone(&deletion_failed), Arc::clone(&log_failed));
    let failing = hook(move |stage| {
        let fails = match stage {
            Stage::DeletionStored => !deletion.swap(true, Ordering::SeqCst),
            Stage::LogCreated => {
                deletion.load(Ordering::SeqCst) && !log.swap(true, Ordering::SeqCst)
            }
            _ => false,
        };
        if fails {
            return Err(io::Error::other("planned"));
        }
        Ok(())
    });
    let mut next_term = options(1 << 30);
    next_term.replication.as_mut().unwrap().term = (2, [2; 16]);
    let engine = Engine::open_with_hook(directory.path(), next_term, failing).unwrap();
    let number = engine.shared.lock_log().number;
    wait_until("the command is carried out", || {
        engine.shared.lock_log().unfinished.is_none()
    });
    engine.write(key("cpu"), &Point::new(10, 1.0)).unwrap();
    assert!(log_failed.load(Ordering::SeqCst));
    let log = engine.shared.lock_log();
    assert!(log.number > number);
    let at = Wal::read_position(logs::path(directory.path(), log.number))
        .unwrap()
        .unwrap();
    assert_eq!(at.term_number, 2);
    drop(log);
    drop(engine);
    let engine = Engine::open_with_options(directory.path(), next_term).unwrap();
    assert_eq!(timestamps(&engine, "cpu"), [2, 3, 10]);
}

/// Creating a log can fail after it has its name. It then holds where it begins and nothing else, and the next
/// attempt replaces it.
#[test]
fn a_new_log_replaces_one_that_an_attempt_left() {
    let directory = tempdir().unwrap();
    let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    engine.write(key("cpu"), &Point::new(1, 1.0)).unwrap();
    let log = engine.shared.lock_log();
    let (number, left) = (
        log.number,
        engine.shared.replication.get().unwrap().new_position(&log),
    );
    drop(log);
    drop(
        Wal::create_at(
            logs::path(directory.path(), number + 1),
            left.as_ref(),
            None,
        )
        .unwrap(),
    );
    new_log(&engine);
    let log = engine.shared.lock_log();
    assert_eq!(log.number, number + 1);
    assert!(!log.is_stuck);
    drop(log);
    engine.write(key("cpu"), &Point::new(2, 1.0)).unwrap();
    let position = engine.replication_position();
    drop(engine);
    let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    assert_eq!(timestamps(&engine, "cpu"), [1, 2]);
    assert_eq!(engine.replication_position(), position);
}

/// A copy for a replica can have a change already that comes after its position, such as a rule or a rollup that was
/// removed while the copy was made. Carrying it out again changes nothing, but the replica's log needs it all the same,
/// or its position and the primary's differ from then on.
#[test]
fn a_replica_logs_a_change_that_its_copy_has_already() {
    let primary_directory = tempdir().unwrap();
    let primary = Engine::open_with_options(primary_directory.path(), options(1 << 30)).unwrap();
    let years = Retention::from_millis(10 * 365 * 24 * 60 * 60 * 1000);
    primary.set_retention(selector("disk"), years).unwrap();
    let rollup = Rollup {
        name: Rollup::default_name(&selector("cpu").metric, 60_000),
        selector: selector("cpu"),
        width_ms: 60_000,
        functions: RollupFunctions::ALL,
        retention: Retention::FOREVER,
        output: crate::RollupOutput::Named,
    };
    let name = rollup.name.clone();
    primary.set_rollup(rollup).unwrap();
    let copied = primary.replication_position().unwrap();
    // The copy is made from here on, and has neither of them anymore.
    assert!(primary.remove_retention(selector("disk")).unwrap());
    primary.remove_rollup(&name).unwrap();
    primary.write(key("cpu"), &Point::new(1, 1.0)).unwrap();
    let position = primary.replication_position().unwrap();

    let directory = tempdir().unwrap();
    let mut from_copy = options(1 << 30);
    from_copy.replication.as_mut().unwrap().start = copied;
    let replica = Engine::open_with_options(directory.path(), from_copy).unwrap();
    assert_eq!(replica.replication_position(), Some(copied));
    assert_eq!(
        replica
            .apply_changes(&changes_after(&primary, copied))
            .unwrap(),
        position
    );
    assert_eq!(replica.replication_position(), Some(position));
    assert_eq!(
        changes_after(&replica, copied),
        changes_after(&primary, copied)
    );
    drop(replica);
    let replica = Engine::open_with_options(directory.path(), from_copy).unwrap();
    assert_eq!(replica.replication_position(), Some(position));
    assert_eq!(timestamps(&replica, "cpu"), [1]);
}

/// A deletion stays listed while its log is the last one, so that a start knows that it was stored.
#[test]
fn a_stored_deletion_is_not_carried_out_again_at_a_start() {
    let directory = tempdir().unwrap();
    let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    engine.write(key("cpu"), &Point::new(1, 1.0)).unwrap();
    engine.delete_series(key("cpu"), 1, 1).unwrap();
    let id = engine.shared.deletions().iter().next().unwrap().id();
    let finished = HashSet::from([id]);
    let retire = || {
        let mut files = engine.shared.lock_files();
        engine
            .shared
            .retire_deletions(&mut files, &finished)
            .unwrap();
        engine.shared.deletions().len()
    };
    // Its points can be gone from every file, but its log is still the last one.
    assert_eq!(retire(), 1);
    drop(engine);
    let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    assert_eq!(engine.metrics().deletions.get(), 0);
    engine.write(key("cpu"), &Point::new(1, 2.0)).unwrap();
    drop(engine);
    let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    assert_eq!(timestamps(&engine, "cpu"), [1]);
    assert_eq!(engine.metrics().deletions.get(), 0);
    let id = engine.shared.deletions().iter().next().unwrap().id();
    let finished = HashSet::from([id]);
    let retire = || {
        let mut files = engine.shared.lock_files();
        engine
            .shared
            .retire_deletions(&mut files, &finished)
            .unwrap();
        engine.shared.deletions().len()
    };
    new_log(&engine);
    assert_eq!(retire(), 0);
}

#[test]
fn a_damaged_command_from_a_primary_is_refused() {
    let directory = tempdir().unwrap();
    let replica = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    let damaged = WalFrame::with_command(&[1, 0, 0]).unwrap();
    let error = replica
        .apply_changes(&[damaged.payload().to_vec()])
        .unwrap_err();
    assert_eq!(error.code(), "CORRUPT");
    assert_eq!(replica.replication_position(), Some(0));
}

#[test]
fn a_change_is_described_as_the_commands_that_make_it_again() {
    let directory = tempdir().unwrap();
    let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    let week = Retention::from_millis(7 * 24 * 60 * 60 * 1000);
    engine
        .write(key("cpu{host=\"a\"}"), &Point::new(5, 1.5))
        .unwrap();
    engine.delete_series(key("cpu"), 2, 3).unwrap();
    engine
        .delete_series(key("mem"), i64::MIN, i64::MAX)
        .unwrap();
    engine
        .delete_matching(selector("cpu{host=~\"a.*\"}"), i64::MIN, i64::MAX)
        .unwrap();
    engine.set_retention(selector("mem"), week).unwrap();
    assert!(engine.remove_retention(selector("mem")).unwrap());

    let lines: Vec<_> = changes_after(&engine, 0)
        .iter()
        .flat_map(|change| super::describe_change(change).unwrap())
        .collect();
    let texts: Vec<_> = lines.iter().map(|line| line.text.as_str()).collect();
    assert_eq!(
        texts,
        [
            "WRITE cpu{host=\"a\"} 5 1.5",
            "DELETE cpu 2 3",
            "DELETE mem ALL",
            "DELETE MATCHING cpu{host=~\"a.*\"} ALL",
            &format!("RETENTION SET mem {week}"),
            "RETENTION REMOVE mem",
        ]
    );
    assert_eq!(lines[0].timestamp, Some(5));
    assert!(lines[1..].iter().all(|line| line.timestamp.is_none()));
    assert!(super::describe_change(b"not a change").is_err());
}

/// How the checkpoint goes on in a test of a stop after a synchronization of the log before failed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Checkpoint {
    /// It waits until the test lets it go on.
    Held,
    /// It fails each time.
    Fails,
}

/// An engine whose log before failed to synchronize, with changes 1 to 3 as a primary's writes or a replica's stored
/// changes. Returns the engine and whether the checkpoint may go on.
fn with_failed_previous(
    directory: &Path,
    checkpoint: Checkpoint,
    store: impl Fn(&Engine, usize) -> Result<(), EngineError>,
) -> (Engine, Arc<AtomicBool>) {
    let (failing, going_on) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let (fails, goes_on) = (Arc::clone(&failing), Arc::clone(&going_on));
    let fail = hook(move |stage| {
        if stage == Stage::PreviousLogSync && fails.swap(false, Ordering::SeqCst) {
            return Err(io::ErrorKind::StorageFull.into());
        }
        if stage == Stage::SegmentBegins {
            if checkpoint == Checkpoint::Fails {
                return Err(io::Error::other("planned"));
            }
            let started = Instant::now();
            while !goes_on.load(Ordering::SeqCst) && started.elapsed() < Duration::from_secs(20) {
                thread::sleep(Duration::from_millis(5));
            }
        }
        Ok(())
    });
    let fast = EngineOptions {
        durability: Durability::Fast,
        ..options(1 << 30)
    };
    let engine = Engine::open_with_hook(directory, fast, fail).unwrap();
    for change in 0..3 {
        store(&engine, change).unwrap();
    }
    failing.store(true, Ordering::SeqCst);
    new_log(&engine);
    let mut log = engine.shared.lock_log();
    // Unless the thread that synchronizes was first.
    let _ = engine.shared.finish_previous(&mut log);
    drop(log);
    assert!(engine.shared.has_failed_previous());
    (engine, going_on)
}

/// Stores a change, and tries again while the log before is in doubt, as a client does.
fn store_until_it_works(
    engine: &Engine,
    change: usize,
    store: &impl Fn(&Engine, usize) -> Result<(), EngineError>,
) {
    let started = Instant::now();
    while let Err(error) = store(engine, change) {
        assert!(started.elapsed() < Duration::from_secs(20), "{error}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// After a synchronization of the log before failed, a stop once the disk has room again waits for the points to be
/// in segments, and then succeeds: for a primary that keeps logs for replicas, and for a replica. While it waits, it
/// holds no lock and starts no other log, writes go on, and the positions are all there at the next start.
#[test]
fn a_stop_after_the_log_before_failed_waits_for_segments_and_keeps_positions() {
    let source_directory = tempdir().unwrap();
    let source = Engine::open_with_options(source_directory.path(), options(1 << 30)).unwrap();
    for timestamp in 1..=6 {
        source
            .write(key("cpu"), &Point::new(timestamp, 1.0))
            .unwrap();
    }
    source.flush().unwrap();
    let changes = changes_after(&source, 0);
    for is_replica in [false, true] {
        let store = |engine: &Engine, change: usize| -> Result<(), EngineError> {
            if is_replica {
                engine.apply_changes(&changes[change..=change]).map(|_| ())
            } else {
                let timestamp = i64::try_from(change).unwrap() + 1;
                engine.write(key("cpu"), &Point::new(timestamp, 1.0))
            }
        };
        let directory = tempdir().unwrap();
        let (engine, going_on) = with_failed_previous(directory.path(), Checkpoint::Held, store);
        let number = engine.shared.lock_log().number;
        let (stopped, during) = thread::scope(|scope| {
            let waited = scope.spawn(|| {
                // The stop waits first, without the lock of the log.
                thread::sleep(Duration::from_millis(200));
                let during = engine.shared.lock_log().number;
                going_on.store(true, Ordering::SeqCst);
                // A replica's change that is refused may be stored all the same, see
                // `a_replica_goes_on_from_its_position_after_a_refused_change`, so its changes come after the stop.
                if !is_replica {
                    for change in 3..6 {
                        store_until_it_works(&engine, change, &store);
                    }
                }
                during
            });
            let stopped = engine.flush();
            (stopped, waited.join().unwrap())
        });
        if is_replica {
            for change in 3..6 {
                store(&engine, change).unwrap();
            }
        }
        assert!(stopped.is_ok(), "replica {is_replica}: {stopped:?}");
        assert!(!engine.shared.has_failed_previous());
        // A refused write may begin a log, as on a full disk, but the stop doesn't.
        assert_eq!(during, number, "replica {is_replica}");
        engine.flush().unwrap();
        assert_eq!(
            engine.replication_position(),
            Some(6),
            "replica {is_replica}, before the stop"
        );
        drop(engine);
        let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
        assert_eq!(
            timestamps(&engine, "cpu"),
            [1, 2, 3, 4, 5, 6],
            "replica {is_replica}"
        );
        assert_eq!(
            engine.replication_position(),
            Some(6),
            "replica {is_replica}"
        );
    }
}

/// A replica's change that is refused while the log before is in doubt can be stored all the same: the refusal comes
/// from making it durable. The replica goes on from its position, as the server does, and so stores each change once,
/// with the primary's positions.
#[test]
fn a_replica_goes_on_from_its_position_after_a_refused_change() {
    let source_directory = tempdir().unwrap();
    let source = Engine::open_with_options(source_directory.path(), options(1 << 30)).unwrap();
    for timestamp in 1..=4 {
        source
            .write(key("cpu"), &Point::new(timestamp, 1.0))
            .unwrap();
    }
    source.flush().unwrap();
    let changes = changes_after(&source, 0);
    let store = |engine: &Engine, change: usize| {
        engine.apply_changes(&changes[change..=change]).map(|_| ())
    };
    let directory = tempdir().unwrap();
    let (engine, going_on) = with_failed_previous(directory.path(), Checkpoint::Held, store);
    let refused = store(&engine, 3);
    going_on.store(true, Ordering::SeqCst);
    assert!(refused.is_err(), "the change wasn't refused");
    // Each change has the position after the one before, from 1.
    let started = Instant::now();
    loop {
        let position = engine.replication_position().unwrap();
        let next = usize::try_from(position).unwrap();
        if next == changes.len() {
            break;
        }
        if let Err(error) = engine.apply_changes(&changes[next..]) {
            assert!(started.elapsed() < Duration::from_secs(20), "{error}");
            thread::sleep(Duration::from_millis(5));
        }
    }
    engine.flush().unwrap();
    let check = |engine: &Engine, when: &str| {
        assert_eq!(engine.replication_position(), Some(4), "{when}");
        assert_eq!(timestamps(engine, "cpu"), [1, 2, 3, 4], "{when}");
        assert_eq!(changes_after(engine, 0), changes, "{when}");
    };
    check(&engine, "live");
    drop(engine);
    let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    check(&engine, "after a restart");
}

/// A stop doesn't wait for a checkpoint that fails, nor longer than its limit for one that doesn't end, and then
/// reports the failed synchronization as before.
#[test]
fn a_stop_after_the_log_before_failed_ends() {
    let store = |engine: &Engine, change: usize| {
        let timestamp = i64::try_from(change).unwrap() + 1;
        engine.write(key("cpu"), &Point::new(timestamp, 1.0))
    };
    let directory = tempdir().unwrap();
    let (engine, _going_on) = with_failed_previous(directory.path(), Checkpoint::Fails, store);
    let started = Instant::now();
    assert!(engine.flush().is_err());
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    drop(engine);

    let directory = tempdir().unwrap();
    let (engine, going_on) = with_failed_previous(directory.path(), Checkpoint::Held, store);
    let started = Instant::now();
    assert!(engine.flush().is_err());
    let took = started.elapsed();
    let limit = crate::durability::FAILED_PREVIOUS_WAIT;
    assert!(
        took >= limit && took < limit + Duration::from_secs(2),
        "{took:?}"
    );
    going_on.store(true, Ordering::SeqCst);
    drop(engine);
    let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    assert_eq!(timestamps(&engine, "cpu"), [1, 2, 3]);
}

/// A stop without a failure before starts no log and writes no segment.
#[test]
fn a_stop_without_a_failure_starts_no_log_and_writes_no_segment() {
    fn files(directory: &Path) -> Vec<String> {
        let mut found = Vec::new();
        let mut directories = vec![directory.to_owned()];
        while let Some(directory) = directories.pop() {
            for entry in fs::read_dir(&directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    directories.push(path.clone());
                }
                found.push(path.display().to_string());
            }
        }
        found.sort();
        found
    }
    let directory = tempdir().unwrap();
    let engine = Engine::open_with_options(directory.path(), options(1 << 30)).unwrap();
    for timestamp in 1..=3 {
        engine
            .write(key("cpu"), &Point::new(timestamp, 1.0))
            .unwrap();
    }
    // The background thread writes files of its own after a start, such as the space that it keeps.
    let signals = &engine.shared.signals;
    crate::retention::tests::wait_until("the background thread", || signals.is_idle());
    let (before, number) = (files(directory.path()), engine.shared.lock_log().number);
    engine.flush().unwrap();
    let after = files(directory.path());
    let came: Vec<_> = after.iter().filter(|file| !before.contains(file)).collect();
    let went: Vec<_> = before.iter().filter(|file| !after.contains(file)).collect();
    assert!(
        came.is_empty() && went.is_empty(),
        "came {came:?}, went {went:?}"
    );
    assert_eq!(engine.shared.lock_log().number, number);
}
