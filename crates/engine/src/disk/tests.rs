use std::{
    io,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use nova_storage::{DiskSpace, WalError};
use nova_types::Point;
use tempfile::tempdir;

use super::{DiskLimit, DiskLimits, DiskStatus, DiskUse, DiskWatch, PERIOD, Room, State};
use crate::{
    Description, Engine, EngineError, EngineOptions,
    checkpoint::Stage,
    retention::tests::{HOUR, START, Setup, files, key, let_it_run, read, wait_until, write},
};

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
        kept_log_bytes: 0,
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
    let watch = DiskWatch::start(limits(100, 10), look, || {}, |_| 0)
        .unwrap()
        .unwrap();
    assert!(!watch.status().0.unwrap().warning.is_reached);

    sender.send(found(50)).unwrap();
    let started = Instant::now();
    while !watch.status().0.unwrap().warning.is_reached {
        assert!(started.elapsed() < Duration::from_secs(30));
        thread::yield_now();
    }
    // By now, the thread waits for a disk that doesn't answer.
    assert!(watch.is_running());
    drop(watch);
    drop(sender);
}

#[test]
fn room_that_a_merge_waits_for_wakes_it_once() {
    let (sender, receiver) = mpsc::channel();
    let look = move || receiver.recv().map_err(io::Error::other);
    sender.send(found(450)).unwrap();
    let woken = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&woken);
    let watch = DiskWatch::start(
        limits(200, 100),
        look,
        move || {
            counted.fetch_add(1, Relaxed);
        },
        |_| 0,
    );
    let watch = watch.unwrap().unwrap();
    // Each look is numbered. One is over once the next has started, so the last one is repeated.
    let numbers = AtomicU64::new(0);
    let looks = |frees: &[u64]| {
        for &free in frees.iter().chain(frees.last()) {
            let number = numbers.fetch_add(1, Relaxed) + 1;
            let look = DiskUse {
                log_bytes: number,
                ..found(free)
            };
            sender.send(look).unwrap();
            wait_until("the look", || watch.status().0.unwrap().log_bytes == number);
        }
    };
    let mut room = Room::default();
    room.add(400, false);
    room.add(380, false);
    room.add(460, true);
    assert_eq!(
        room,
        Room {
            rewrite: Some(460),
            other: Some(380)
        }
    );

    // The smaller file fits with 480 bytes free, and nothing else changes then.
    watch.wait_for_room(room);
    looks(&[450, 479]);
    assert_eq!(woken.load(Relaxed), 0);
    assert!(!watch.take_room_returned());
    looks(&[480]);
    assert_eq!(woken.load(Relaxed), 1);
    assert!(watch.take_room_returned());
    assert!(!watch.take_room_returned());

    // The disk goes back and forth, but nothing waits anymore.
    looks(&[450, 480, 450, 480]);
    assert_eq!(woken.load(Relaxed), 1);
    assert!(!watch.take_room_returned());

    // Until the merge asks again, once more.
    watch.wait_for_room(room);
    looks(&[450, 480, 450, 480]);
    assert_eq!(woken.load(Relaxed), 2);
    // A segment that is written again alone may use half of the space below the limit.
    watch.wait_for_room(Room {
        rewrite: Some(460),
        other: None,
    });
    looks(&[509]);
    assert_eq!(woken.load(Relaxed), 2);
    looks(&[510]);
    assert_eq!(woken.load(Relaxed), 3);
    // Nothing to wait for.
    watch.wait_for_room(Room::default());
    looks(&[450, 1000]);
    assert_eq!(woken.load(Relaxed), 3);
    assert!(!watch.take_room_returned());
    drop(sender);
}

#[test]
fn room_that_nova_makes_itself_starts_a_waiting_merge_at_that_look() {
    let (sender, receiver) = mpsc::channel();
    let look = move || receiver.recv().map_err(io::Error::other);
    sender.send(found(300)).unwrap();
    let woken = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&woken);
    // What the next look frees, and what was asked for last.
    let freeing = Arc::new(AtomicU64::new(0));
    let asked = Arc::new(AtomicU64::new(0));
    let (frees, asks) = (Arc::clone(&freeing), Arc::clone(&asked));
    let watch = DiskWatch::start(
        limits(800, 100),
        look,
        move || {
            counted.fetch_add(1, Relaxed);
        },
        move |needed| {
            asks.store(needed, Relaxed);
            frees.swap(0, Relaxed)
        },
    );
    let watch = watch.unwrap().unwrap();
    let numbers = AtomicU64::new(0);
    let looks = |frees: &[u64]| {
        for &free in frees.iter().chain(frees.last()) {
            let number = numbers.fetch_add(1, Relaxed) + 1;
            let look = DiskUse {
                log_bytes: number,
                ..found(free)
            };
            sender.send(look).unwrap();
            wait_until("the look", || watch.status().0.unwrap().log_bytes == number);
        }
    };
    // A merge of 300 bytes needs 400 free, 100 above the limit.
    watch.wait_for_room(Room {
        rewrite: None,
        other: Some(300),
    });
    looks(&[300, 300]);
    assert_eq!(woken.load(Relaxed), 0);
    // Halfway to the warning: 450 bytes free.
    assert_eq!(asked.load(Relaxed), 150);

    // The look that frees enough brings the merge forward. The one after it frees nothing and has no room.
    freeing.store(150, Relaxed);
    sender
        .send(DiskUse {
            log_bytes: 100,
            ..found(300)
        })
        .unwrap();
    wait_until("the look", || watch.status().0.unwrap().log_bytes == 100);
    looks(&[300]);
    assert_eq!(woken.load(Relaxed), 1);
    assert!(watch.take_room_returned());

    // Once: more room, made again and again, brings nothing more forward.
    for _ in 0..3 {
        freeing.store(150, Relaxed);
        looks(&[300]);
    }
    assert_eq!(woken.load(Relaxed), 1);
    assert!(!watch.take_room_returned());
    drop(sender);
}

#[test]
fn systems_without_a_way_to_look_have_no_limits() {
    let look = || Err(io::ErrorKind::Unsupported.into());
    let watch = DiskWatch::start(DiskLimits::default(), look, || {}, |_| 0).unwrap();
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
        .write("cpu".parse().unwrap(), &Point::new(1, 1.0))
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
    // The start may add a mark after the look.
    let looked = engine.status().disk.unwrap().log_bytes;
    let mark = crate::checkpoint::tests::END_MARK_BYTES as u64;
    assert!(
        looked == log.len() || looked + mark == log.len(),
        "{looked}"
    );
    // Without the point, it would have 4,108.
    assert!(log.len() > 4108);
}

// How an engine uses the limits.

pub const LIMITS: DiskLimits = DiskLimits {
    warn_free_bytes: Some(20_000),
    min_free_bytes: Some(8_000),
};
/// Enough for everything.
const PLENTY: u64 = 500_000;
/// Writes go on, but there is nothing left for merging.
const LITTLE: u64 = 8_001;

/// A disk that has as much space as a test says.
#[derive(Clone)]
pub struct FakeDisk {
    free: Arc<AtomicU64>,
    had_reserve: Arc<AtomicBool>,
}

impl Default for FakeDisk {
    fn default() -> Self {
        Self {
            free: Arc::new(AtomicU64::new(PLENTY)),
            had_reserve: Arc::default(),
        }
    }
}

impl FakeDisk {
    pub fn set_free(&self, bytes: u64) {
        self.free.store(bytes, Relaxed);
    }

    pub fn is_full(&self) -> bool {
        self.free.load(Relaxed) == 0
    }

    pub fn look(&self) -> Box<dyn Fn() -> io::Result<DiskUse> + Send + Sync> {
        let free = Arc::clone(&self.free);
        Box::new(move || {
            Ok(DiskUse {
                space: DiskSpace {
                    free_bytes: free.load(Relaxed),
                    // Only the size of the reserve depends on this, which is 1,000 bytes.
                    size_bytes: 20_000,
                },
                log_bytes: 0,
                kept_log_bytes: 0,
            })
        })
    }

    /// Fails if the disk is full. Deleting the reserve makes some room.
    pub fn allocate(&self, reserve: &Path) -> io::Result<()> {
        let is_kept = reserve.exists();
        let was_kept = self.had_reserve.swap(is_kept, Relaxed);
        if self.is_full() {
            if is_kept || !was_kept {
                return Err(io::ErrorKind::StorageFull.into());
            }
            self.set_free(1_000);
        }
        Ok(())
    }
}

/// Opens an engine whose own steps fail while the disk is full.
fn open(setup: &Setup, directory: &Path) -> Engine {
    let (disk, reserve) = (setup.disk.clone(), directory.join("RESERVE"));
    setup.open_with(directory, move |stage| match stage {
        Stage::SpaceNeeded => disk.allocate(&reserve),
        _ => Ok(()),
    })
}

/// Waits until the engine has seen how much space there is.
fn wait_for_look(engine: &Engine, free: u64) {
    wait_until("a look at the disk", || {
        engine.status().disk.unwrap().free_bytes == free
    });
}

fn try_to_write(engine: &Engine, series: &str, timestamp: i64) -> Result<(), EngineError> {
    engine.write(key(series), &Point::new(timestamp, 1.0))
}

#[test]
fn writes_are_refused_while_the_disk_is_almost_full() {
    let directory = tempdir().unwrap();
    let setup = Setup::default();
    let engine = open(&setup, directory.path());
    write(&engine, "cpu", [START]);

    setup.disk.set_free(7_999);
    wait_for_look(&engine, 7_999);
    let error = try_to_write(&engine, "new", START).unwrap_err();
    assert_eq!(error.code(), "DISK_FULL");
    assert!(error.to_string().contains("only 7999 bytes"), "{error}");
    let created = engine.create_series(key("new"), Description::default());
    assert_eq!(created.unwrap_err().code(), "DISK_FULL");
    assert!(!engine.has_series(&key("new")));
    assert_eq!(engine.series_count(), 1);
    // Everything else goes on.
    assert_eq!(read(&engine, "cpu"), [START]);
    engine
        .set_retention("cpu".parse().unwrap(), "2d".parse().unwrap())
        .unwrap();

    // A little more isn't enough, so that small changes don't matter.
    setup.disk.set_free(9_999);
    wait_for_look(&engine, 9_999);
    assert!(try_to_write(&engine, "cpu", START + 1).is_err());
    setup.disk.set_free(10_000);
    wait_for_look(&engine, 10_000);
    try_to_write(&engine, "cpu", START + 1).unwrap();
    assert_eq!(read(&engine, "cpu"), [START, START + 1]);
}

#[test]
fn a_fast_writer_is_noticed_before_the_next_look() {
    let (sender, receiver) = mpsc::channel();
    let look = move || receiver.recv().map_err(io::Error::other);
    sender.send(found(500)).unwrap();
    let watch = DiskWatch::start(limits(200, 100), look, || {}, |_| 0).unwrap();
    let watch = watch.unwrap();
    assert!(watch.has_room_for(400, false) && !watch.has_room_for(401, false));
    // What makes the database smaller can use half of the rest.
    assert!(watch.has_room_for(450, true) && !watch.has_room_for(451, true));
    watch.add_written(400);
    assert_eq!(watch.shortage(), None);
    watch.add_written(1);
    assert_eq!(watch.shortage(), Some(99));
    assert!(!watch.has_room_for(0, false) && watch.has_room_for(49, true));
    // The next look started before these writes, so they still count afterwards.
    thread::sleep(PERIOD * 4);
    sender.send(found(101)).unwrap();
    wait_until("the look", || watch.status().0.unwrap().free_bytes == 101);
    assert_eq!(watch.shortage(), None);

    // Without knowing more, nothing is refused.
    watch.add_written(50);
    assert_eq!(watch.shortage(), Some(51));
    drop(sender);
    wait_until("a failure", || watch.status().1.is_some());
    assert_eq!(watch.shortage(), None);
    assert!(watch.has_room_for(u64::MAX, false));
}

#[test]
fn space_is_kept_once_the_disk_fills_up() {
    let directory = tempdir().unwrap();
    let setup = Setup::default();
    let engine = open(&setup, directory.path());
    let reserve = directory.path().join("RESERVE");
    let_it_run(&engine);
    assert!(!reserve.exists());
    // It would make writes fail now.
    for free in [LITTLE, 10_999] {
        setup.disk.set_free(free);
        wait_for_look(&engine, free);
        let_it_run(&engine);
        assert!(!reserve.exists());
    }
    setup.disk.set_free(11_000);
    wait_until("the reserve", || reserve.exists());
    assert_eq!(std::fs::metadata(&reserve).unwrap().len(), 1_000);
}

#[test]
fn space_that_cant_be_kept_is_kept_later() {
    let directory = tempdir().unwrap();
    let setup = Setup::default();
    let engine = open(&setup, directory.path());
    let reserve = directory.path().join("RESERVE");
    // The reserve is written there first, and a directory can't be written.
    let unfinished = directory.path().join("RESERVE.tmp");
    std::fs::create_dir(&unfinished).unwrap();
    setup.disk.set_free(11_000);
    wait_for_look(&engine, 11_000);
    // Once more, to be sure that it was tried after the look.
    engine.shared.signals.request();
    let_it_run(&engine);
    assert!(!reserve.exists());
    try_to_write(&engine, "cpu", START).unwrap();

    std::fs::remove_dir(&unfinished).unwrap();
    engine.shared.signals.request();
    wait_until("the reserve", || reserve.exists());
    assert_eq!(std::fs::metadata(&reserve).unwrap().len(), 1_000);
}

#[test]
fn how_much_is_kept_depends_on_the_disk() {
    let reserve = |free_bytes, size_bytes, (warn, min)| {
        let limit = |bytes| DiskLimit {
            bytes,
            is_reached: false,
        };
        let status = DiskStatus {
            checked_at: Instant::now(),
            free_bytes,
            size_bytes,
            log_bytes: 0,
            kept_log_bytes: 0,
            warning: limit(warn),
            minimum: limit(min),
        };
        status.reserve_bytes()
    };
    let defaults = |size| DiskLimits::default().resolve(size);
    let large = 1000 * GIB;
    assert_eq!(reserve(5 * GIB, large, defaults(large)), None);
    assert_eq!(reserve(5 * GIB - 1, large, defaults(large)), Some(64 * MIB));
    assert_eq!(reserve(704 * MIB, large, defaults(large)), Some(64 * MIB));
    assert_eq!(reserve(704 * MIB - 1, large, defaults(large)), None);
    assert_eq!(reserve(140 * MIB, GIB, defaults(GIB)), Some(GIB / 20));
    // A low limit doesn't make it smaller, and it doesn't need a warning.
    assert_eq!(reserve(128 * MIB, large, (0, 1000)), Some(64 * MIB));
    assert_eq!(reserve(129 * MIB, large, (0, 1000)), None);
    assert_eq!(reserve(128 * MIB, large, (GIB, 0)), None);
}

/// Such as with a quota, which the free space doesn't show.
#[test]
fn writes_that_really_fail_show_what_time_it_is() {
    let directory = tempdir().unwrap();
    let setup = Setup::default();
    let is_full = Arc::new(AtomicBool::new(false));
    let engine = {
        let is_full = Arc::clone(&is_full);
        setup.open_with(directory.path(), move |stage| {
            if stage == Stage::Append && is_full.load(Relaxed) {
                return Err(io::ErrorKind::QuotaExceeded.into());
            }
            Ok(())
        })
    };
    write(&engine, "old", START..START + 4);
    wait_until("the segment", || engine.disk_segment_count() == 1);
    is_full.store(true, Relaxed);
    setup.clock.advance(25 * HOUR);
    let_it_run(&engine);
    assert_eq!(files(directory.path()), 1);
    let error = try_to_write(&engine, "new", START + 25 * HOUR).unwrap_err();
    assert_eq!(error.code(), "DISK_FULL");
    wait_until("the removal", || files(directory.path()) == 0);
}

/// Runs something on a new database again and again. Each time, the disk is full at another step that frees space, but
/// only until the space is used that was kept. Returns how many steps there are.
fn fill_at_each_step(run: impl Fn(&Setup, &Engine, &Path)) -> usize {
    let mut full_at = 0;
    loop {
        let directory = tempdir().unwrap();
        let reserve = directory.path().join("RESERVE");
        let setup = Setup::default();
        // The steps that went on, and whether one failed. Two threads can reach a step at once, such as a deletion
        // that starts a log while the checkpoint writes a segment, so both are decided under one lock.
        let calls = Arc::new(Mutex::new((0, false)));
        let engine = {
            let (reserve, calls) = (reserve.clone(), Arc::clone(&calls));
            setup.open_with(directory.path(), move |stage| {
                if stage != Stage::SpaceNeeded {
                    return Ok(());
                }
                let mut calls = calls.lock().unwrap();
                let (count, has_failed) = &mut *calls;
                if *count == full_at && !*has_failed && reserve.exists() {
                    *has_failed = true;
                    return Err(io::ErrorKind::StorageFull.into());
                }
                *count += 1;
                Ok(())
            })
        };
        std::fs::write(&reserve, b"space").unwrap();
        run(&setup, &engine, directory.path());
        let metrics = engine.metrics();
        assert_eq!(metrics.checkpoint_failures.get(), 0, "step {full_at}");
        assert_eq!(metrics.merge_failures.get(), 0, "step {full_at}");
        let (count, _) = *calls.lock().unwrap();
        if count <= full_at {
            assert!(reserve.exists());
            return full_at;
        }
        assert!(!reserve.exists(), "step {full_at} didn't use it");
        full_at += 1;
    }
}

#[test]
fn every_step_that_frees_space_can_use_what_was_kept() {
    let steps = fill_at_each_step(|setup, engine, directory| {
        write(engine, "cpu", START..START + 4);
        wait_until("a segment", || engine.disk_segment_count() == 1);
        let selector = "cpu".parse().unwrap();
        engine
            .set_retention(selector, "2h".parse().unwrap())
            .unwrap();
        setup.clock.advance(3 * HOUR);
        write(engine, "cpu", (0..4).map(|index| START + 3 * HOUR + index));
        wait_until("the removal", || files(directory) == 1);
        let_it_run(engine);
        assert_eq!(engine.disk_segment_count(), 1);
    });
    // Two logs, two segments, two manifests, two old logs, the rule with its manifest, and the removal.
    assert_eq!(steps, 11);
}

#[test]
fn every_step_of_a_deletion_can_use_what_was_kept() {
    let steps = fill_at_each_step(|_, engine, directory| {
        write(engine, "cpu", START..START + 4);
        wait_until("a segment", || engine.disk_segment_count() == 1);
        write(engine, "mem", [START]);
        engine
            .delete_series(key("cpu"), i64::MIN, i64::MAX)
            .unwrap();
        wait_until("the removal", || engine.shared.deletions().is_empty());
        assert_eq!(read(engine, "cpu"), []);
        assert_eq!(read(engine, "mem"), [START]);
        assert_eq!(files(directory), 1);
    });
    // Two logs, two segments, two manifests, and two old logs. The first list of deletions, the manifest that
    // requires it, and the deletion. The removal, and the list without the deletion.
    assert_eq!(steps, 13);
}

#[test]
fn deleting_makes_room_for_writes() {
    let directory = tempdir().unwrap();
    let setup = Setup {
        retention: "forever",
        ..Setup::default()
    };
    let engine = open(&setup, directory.path());
    let delete = || engine.delete_series(key("cpu"), i64::MIN, i64::MAX);
    setup.disk.set_free(15_000);
    let reserve = directory.path().join("RESERVE");
    wait_until("the reserve", || reserve.exists());
    write(&engine, "cpu", START..START + 4);
    write(&engine, "cpu", START + 4..START + 7);
    write(&engine, "mem", [START]);
    wait_until("the segments", || engine.disk_segment_count() == 2);
    // The last steps of moving points to disk would use what was kept.
    let_it_run(&engine);

    // Without any space, whole segments can go.
    setup.disk.set_free(0);
    wait_for_look(&engine, 0);
    assert!(try_to_write(&engine, "new", START).is_err());
    delete().unwrap();
    assert!(!reserve.exists(), "it was needed for this");
    assert_eq!(read(&engine, "cpu"), []);
    wait_until("the first one", || files(directory.path()) == 1);
    let_it_run(&engine);
    assert!(engine.status().is_waiting_for_room);
    assert!(!engine.shared.deletions().is_empty());

    // Writing the other one again needs some, but less than writes of clients.
    setup.disk.set_free(5_000);
    wait_for_look(&engine, 5_000);
    assert!(try_to_write(&engine, "new", START).is_err());
    wait_until("the rest", || engine.shared.deletions().is_empty());
    wait_until("the note", || !engine.status().is_waiting_for_room);
    assert_eq!(read(&engine, "mem"), [START]);
    assert_eq!(engine.metrics().merge_failures.get(), 0);

    // With nothing left at all, the client gets an error, and nothing changes.
    setup.disk.set_free(PLENTY);
    wait_until("writes", || try_to_write(&engine, "cpu", START).is_ok());
    setup.disk.set_free(0);
    assert_eq!(delete().unwrap_err().code(), "DISK_FULL");
    assert_eq!(read(&engine, "cpu"), [START]);
}

/// The rest is for the manifest, new logs, and points from memory.
#[test]
fn rewriting_leaves_half_of_the_space_below_the_limit() {
    let half = LIMITS.min_free_bytes.unwrap() / 2;
    let directory = tempdir().unwrap();
    let segments = directory.path().join("segments");
    let size = move || -> u64 {
        let files = std::fs::read_dir(&segments).unwrap();
        files
            .map(|file| file.unwrap().metadata().unwrap().len())
            .sum()
    };
    let setup = Setup {
        retention: "forever",
        ..Setup::default()
    };
    // How much there was when the size of all segments was the second number, and the least since then.
    let start = Arc::new(Mutex::new(None::<(u64, u64)>));
    let lowest = Arc::new(AtomicU64::new(u64::MAX));
    let engine = {
        let (disk, start, size) = (setup.disk.clone(), Arc::clone(&start), size.clone());
        let lowest = Arc::clone(&lowest);
        setup.open_with(directory.path(), move |stage| {
            let is_rewriting = matches!(
                stage,
                Stage::Merging | Stage::MergeWritten | Stage::MergePublished
            );
            if let Some((free, before)) = start.lock().unwrap().filter(|_| is_rewriting) {
                let left = free + before - size();
                lowest.fetch_min(left, Relaxed);
                disk.set_free(left);
            }
            Ok(())
        })
    };
    write(&engine, "cpu", START..START + 3);
    write(&engine, "mem", [START]);
    wait_until("the segment", || engine.disk_segment_count() == 1);
    let_it_run(&engine);
    let before = size();
    let bytes = {
        let files = engine.shared.lock_files();
        let segment = &files.store.segments()[0];
        // The new segment comes with a copy of its index.
        segment.file_bytes() + segment.index_copy_bytes()
    };

    let set_free = |free: u64| {
        *start.lock().unwrap() = Some((free, before));
        setup.disk.set_free(free);
        wait_for_look(&engine, free);
    };
    set_free(half + bytes - 1);
    engine
        .delete_series(key("cpu"), i64::MIN, i64::MAX)
        .unwrap();
    wait_until("the note", || engine.status().is_waiting_for_room);
    let_it_run(&engine);
    assert_eq!(lowest.load(Relaxed), u64::MAX, "it doesn't even start");
    assert_eq!(engine.disk_segment_count(), 1);

    set_free(half + bytes);
    wait_until("the removal", || engine.shared.deletions().is_empty());
    let lowest = lowest.load(Relaxed);
    assert!((half..half + bytes).contains(&lowest), "{lowest}");
    assert_eq!(read(&engine, "mem"), [START]);
}

/// Such as a write that starts a new log while the background thread writes a segment.
#[test]
fn steps_at_the_same_time_can_share_what_was_kept() {
    let directory = tempdir().unwrap();
    let engine = open(&Setup::default(), directory.path());
    let attempt = |is_kept: bool| {
        if is_kept {
            std::fs::write(directory.path().join("RESERVE"), b"space").unwrap();
        }
        let mut attempts = 0;
        let result = engine.shared.with_reserve(|| {
            attempts += 1;
            if attempts == 1 {
                // The other step is faster.
                engine.shared.reserve.release();
                return Err(WalError::from(io::Error::from(io::ErrorKind::StorageFull)).into());
            }
            Ok(())
        });
        (result.is_ok(), attempts)
    };
    assert_eq!(attempt(true), (true, 2));
    // Trying again can't help if there was nothing to give up.
    assert_eq!(attempt(false), (false, 1));
}

#[test]
fn a_full_disk_recovers_by_deleting_expired_segments() {
    let directory = tempdir().unwrap();
    let setup = Setup::default();
    let engine = open(&setup, directory.path());
    setup.disk.set_free(15_000);
    let reserve = directory.path().join("RESERVE");
    wait_until("the reserve", || reserve.exists());
    write(&engine, "old", START..START + 4);
    write(&engine, "old", START + 4..START + 8);
    wait_until("the segments", || engine.disk_segment_count() == 2);
    let_it_run(&engine);

    setup.disk.set_free(0);
    wait_for_look(&engine, 0);
    assert_eq!(
        try_to_write(&engine, "new", START).unwrap_err().code(),
        "DISK_FULL"
    );
    // The clock alone could be wrong. But clients go on, and their writes show what time it is.
    setup.clock.advance(25 * HOUR);
    let_it_run(&engine);
    assert_eq!(files(directory.path()), 2);
    assert!(try_to_write(&engine, "new", START + 25 * HOUR).is_err());
    wait_until("the removal", || files(directory.path()) == 0);
    assert!(!reserve.exists(), "it was needed for this");
    assert_eq!(read(&engine, "old"), []);

    setup.disk.set_free(15_000);
    wait_until("writes", || {
        try_to_write(&engine, "new", START + 25 * HOUR).is_ok()
    });
    wait_until("the next reserve", || reserve.exists());
}

#[test]
fn merging_waits_until_there_is_room() {
    let directory = tempdir().unwrap();
    let setup = Setup {
        retention: "forever",
        ..Setup::default()
    };
    let engine = open(&setup, directory.path());
    setup.disk.set_free(LITTLE);
    wait_for_look(&engine, LITTLE);
    for batch in 0..6 {
        write(
            &engine,
            "cpu",
            (0..4).map(|index| START + batch * 4 + index),
        );
        // Until the next look, what was written counts as used, and one byte more would be too much.
        wait_until("the next look", || engine.shared.disk_shortage().is_none());
    }
    wait_until("the segments", || engine.disk_segment_count() == 6);
    wait_until("the note", || engine.status().is_waiting_for_room);
    assert_eq!(engine.status().merge_failure, None);
    assert_eq!(engine.metrics().merge_seconds.count(), 0);

    setup.disk.set_free(PLENTY);
    wait_until("merges", || engine.disk_segment_count() < 3);
    wait_until("the note", || !engine.status().is_waiting_for_room);
    assert_eq!(read(&engine, "cpu").len(), 24);
}

#[test]
fn a_merge_that_waits_for_room_starts_once_room_returns() {
    let directory = tempdir().unwrap();
    let setup = Setup {
        retention: "forever",
        // Without the room returning, it would wait for longer than any test.
        room_period: Some(Duration::from_secs(60 * 60)),
        ..Setup::default()
    };
    let engine = open(&setup, directory.path());
    setup.disk.set_free(LITTLE);
    wait_for_look(&engine, LITTLE);
    for batch in 0..3 {
        write(
            &engine,
            "cpu",
            (0..4).map(|index| START + batch * 4 + index),
        );
        wait_until("the next look", || engine.shared.disk_shortage().is_none());
    }
    wait_until("the segments", || engine.disk_segment_count() == 3);
    wait_until("the note", || engine.status().is_waiting_for_room);
    // Looks at a disk that stays as full bring nothing forward.
    let looked = Instant::now();
    while looked.elapsed() < PERIOD * 20 {
        setup.disk.set_free(LITTLE - 1);
        wait_for_look(&engine, LITTLE - 1);
        setup.disk.set_free(LITTLE);
        wait_for_look(&engine, LITTLE);
    }
    assert_eq!(engine.metrics().merge_seconds.count(), 0);
    assert_eq!(engine.disk_segment_count(), 3);

    let started = Instant::now();
    setup.disk.set_free(PLENTY);
    wait_until("the merge", || engine.disk_segment_count() == 1);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    wait_until("the note", || !engine.status().is_waiting_for_room);
    assert_eq!(read(&engine, "cpu").len(), 12);
}

#[test]
fn a_merge_is_given_up_when_the_disk_fills_up() {
    let directory = tempdir().unwrap();
    let setup = Setup {
        retention: "forever",
        ..Setup::default()
    };
    let is_filling = Arc::new(AtomicBool::new(true));
    let engine = {
        let (disk, is_filling) = (setup.disk.clone(), Arc::clone(&is_filling));
        setup.open_with(directory.path(), move |stage| {
            if stage == Stage::Merging && is_filling.load(Relaxed) {
                disk.set_free(0);
                thread::sleep(PERIOD * 10);
            }
            Ok(())
        })
    };
    for batch in 0..3 {
        write(
            &engine,
            "cpu",
            (0..4).map(|index| START + batch * 4 + index),
        );
    }
    wait_until("the note", || engine.status().is_waiting_for_room);
    assert_eq!(engine.metrics().merge_seconds.count(), 0);
    let unfinished = || {
        let entries = std::fs::read_dir(directory.path().join("segments")).unwrap();
        let mut names = entries.map(|entry| entry.unwrap().file_name());
        names.any(|name| {
            Path::new(&name)
                .extension()
                .is_some_and(|found| found == "tmp")
        })
    };
    assert!(!unfinished(), "it takes up space");

    is_filling.store(false, Relaxed);
    setup.disk.set_free(PLENTY);
    wait_until("the merge", || engine.disk_segment_count() == 1);
    assert_eq!(read(&engine, "cpu").len(), 12);
}

#[test]
fn a_database_can_be_opened_and_read_while_the_disk_is_full() {
    let directory = tempdir().unwrap();
    let setup = Setup {
        retention: "forever",
        segment_points: 1_000,
        ..Setup::default()
    };
    let engine = open(&setup, directory.path());
    write(&engine, "cpu", START..START + 50);
    drop(engine);

    // With smaller segments, the log would be divided.
    setup.disk.set_free(0);
    let setup = Setup {
        segment_points: 4,
        ..setup
    };
    let engine = open(&setup, directory.path());
    assert_eq!(read(&engine, "cpu").len(), 50);
    assert!(try_to_write(&engine, "cpu", START).is_err());
    setup.disk.set_free(PLENTY);
    wait_until("writes", || try_to_write(&engine, "cpu", START).is_ok());
    wait_until("a segment", || engine.disk_segment_count() > 0);
    assert_eq!(read(&engine, "cpu").len(), 50);
}
