use std::{
    io,
    sync::mpsc,
    time::{Duration, Instant},
};

use nova_storage::DiskSpace;
use tempfile::tempdir;

use super::{DiskLimit, DiskLimits, DiskUse, DiskWatch, State};
use crate::{Engine, EngineOptions};

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;

fn limits(warn: u64, min: u64) -> DiskLimits {
    DiskLimits {
        warn_free_bytes: Some(warn),
        min_free_bytes: Some(min),
    }
}

fn found(free_bytes: u64) -> DiskUse {
    DiskUse {
        space: DiskSpace {
            free_bytes,
            size_bytes: 1000,
        },
        log_bytes: 7,
    }
}

#[test]
fn defaults_depend_on_the_disk_and_on_the_other_limit() {
    let default = DiskLimits::default();
    assert_eq!(default.resolve(1000 * GIB), (5 * GIB, 512 * MIB));
    assert_eq!(default.resolve(2000 * MIB), (300 * MIB, 100 * MIB));
    assert_eq!(default.resolve(0), (0, 0));

    let warn = |bytes| DiskLimits {
        warn_free_bytes: Some(bytes),
        ..default
    };
    let min = |bytes| DiskLimits {
        min_free_bytes: Some(bytes),
        ..default
    };
    assert_eq!(warn(100 * MIB).resolve(1000 * GIB), (100 * MIB, 100 * MIB));
    assert_eq!(warn(0).resolve(1000 * GIB), (0, 512 * MIB));
    assert_eq!(min(20 * GIB).resolve(1000 * GIB), (20 * GIB, 20 * GIB));
    assert_eq!(min(0).resolve(1000 * GIB), (5 * GIB, 0));
    // What was set is used as it is, however small the disk.
    assert_eq!(limits(9, 8).resolve(1), (9, 8));
}

#[test]
fn a_warning_after_the_other_limit_is_a_mistake() {
    assert!(limits(2, 1).are_ordered());
    assert!(limits(2, 2).are_ordered());
    assert!(!limits(1, 2).are_ordered());
    assert!(limits(0, 2).are_ordered());
    assert!(limits(1, 0).are_ordered());
    assert!(DiskLimits::default().are_ordered());
}

#[test]
fn limits_do_not_flap() {
    let mut limit = DiskLimit::default();
    for (free, is_reached) in [
        (100, false),
        (99, true),
        (100, true),
        (124, true),
        (125, false),
        (100, false),
        (0, true),
    ] {
        limit = limit.update(100, free);
        assert_eq!(limit.is_reached, is_reached, "{free}");
    }
    assert!(!limit.update(0, 0).is_reached, "it is turned off");
    assert!(limit.update(u64::MAX, u64::MAX - 1).is_reached);
}

#[test]
fn the_last_numbers_are_kept_while_the_disk_cannot_be_looked_at() {
    let state = State::default();
    let status = || {
        let last = state.lock();
        (last.status, last.failure.clone())
    };
    state.update(limits(100, 10), Err(io::Error::other("gone")));
    let (nothing, failure) = status();
    assert!(nothing.is_none());
    assert_eq!(failure.unwrap(), "gone");

    state.update(limits(100, 10), Ok(found(50)));
    state.update(limits(100, 10), Err(io::Error::other("gone")));
    let (last, failure) = status();
    let last = last.unwrap();
    assert_eq!(
        (last.free_bytes, last.size_bytes, last.log_bytes),
        (50, 1000, 7)
    );
    assert!(last.warning.is_reached && !last.minimum.is_reached);
    assert!(failure.is_some());

    // It is remembered that the limit was reached.
    state.update(limits(100, 10), Ok(found(110)));
    let (last, failure) = status();
    assert!(last.unwrap().warning.is_reached);
    assert_eq!(failure, None);
}

#[test]
fn changes_are_noticed_and_a_look_that_hangs_blocks_nothing() {
    let (sender, receiver) = mpsc::channel();
    let look = move || receiver.recv().map_err(io::Error::other);
    sender.send(found(500)).unwrap();
    let watch = DiskWatch::start(limits(100, 10), Duration::ZERO, look)
        .unwrap()
        .unwrap();
    assert!(!watch.status().0.unwrap().warning.is_reached);

    sender.send(found(50)).unwrap();
    let started = Instant::now();
    while !watch.status().0.unwrap().warning.is_reached {
        assert!(started.elapsed() < Duration::from_secs(30));
        std::thread::yield_now();
    }
    // By now, the thread waits for a disk that doesn't answer.
    assert!(watch.is_running());
    drop(watch);
    drop(sender);
}

#[test]
fn systems_without_a_way_to_look_have_no_limits() {
    let look = || Err(io::ErrorKind::Unsupported.into());
    let watch = DiskWatch::start(DiskLimits::default(), Duration::ZERO, look).unwrap();
    assert!(watch.is_none());
}

#[cfg(unix)]
#[test]
fn an_engine_watches_its_disk() {
    let directory = tempdir().unwrap();
    let options = EngineOptions {
        disk: limits(u64::MAX, 1),
        ..EngineOptions::default()
    };
    let engine = Engine::open_with_options(directory.path(), options).unwrap();
    engine
        .write("cpu".parse().unwrap(), &nova_types::Point::new(1, 1.0))
        .unwrap();
    let status = engine.status();
    assert!(status.is_background_running);
    let disk = status.disk.unwrap();
    assert!(disk.free_bytes > 0 && disk.free_bytes < disk.size_bytes);
    assert!(disk.warning.is_reached && !disk.minimum.is_reached);
    drop(engine);

    // Opening it looks at the disk right away.
    let engine = Engine::open_with_options(directory.path(), options).unwrap();
    let log = std::fs::metadata(directory.path().join("nova.wal")).unwrap();
    assert_eq!(engine.status().disk.unwrap().log_bytes, log.len());
    assert!(log.len() > 0);
}
