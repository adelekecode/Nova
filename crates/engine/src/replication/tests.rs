use std::{
    thread,
    time::{Duration, Instant},
};

use nova_types::{Point, SeriesKey};
use tempfile::tempdir;

use super::ReplicationOptions;
use crate::{Engine, EngineOptions, logs};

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
fn changes_after(engine: &Engine, after: u64) -> Vec<Vec<u8>> {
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
            started.elapsed() < Duration::from_secs(20),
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
