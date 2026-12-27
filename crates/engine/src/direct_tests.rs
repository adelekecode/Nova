//! A write that a connection commits itself, with [`Engine::try_commit`].

use std::{
    fs,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use nova_storage::DiskSpace;
use nova_types::{Point, SeriesKey};
use tempfile::tempdir;

use crate::{
    DirectCommit, Durability, Engine, EngineOptions, Hook, MAX_LOG_BYTES, PreparedWrite,
    checkpoint::tests::limits,
    disk::{
        DiskUse,
        tests::{FakeDisk, LIMITS},
    },
    last_change::ClosedLogs,
    logs,
};

/// The background thread synchronizes every half of this, so it does nothing during a test.
const MAX_UNSYNCED: Duration = Duration::from_secs(60);

fn open(
    directory: &Path,
    durability: Durability,
    segment_points: usize,
    disk: &FakeDisk,
) -> Engine {
    let options = EngineOptions {
        limits: limits(segment_points),
        durability,
        max_unsynced: MAX_UNSYNCED,
        disk: LIMITS,
        ..EngineOptions::default()
    };
    let hook = Hook {
        disk: Some(disk.look()),
        ..Hook::default()
    };
    Engine::open_with_hook(directory, options, hook).unwrap()
}

fn series() -> SeriesKey {
    "cpu".parse().unwrap()
}

fn write(timestamp: i64, value: f64) -> PreparedWrite {
    PreparedWrite::point(series(), Point::new(timestamp, value)).unwrap()
}

/// Commits through the writer's path.
fn commit(engine: &Engine, timestamp: i64, value: f64) {
    let results = engine.commit_group(vec![write(timestamp, value)]).unwrap();
    assert!(results.iter().all(Result::is_ok), "{results:?}");
}

fn points(engine: &Engine) -> Vec<(i64, f64)> {
    let points = engine.range(&series(), i64::MIN, i64::MAX).unwrap();
    points
        .iter()
        .map(|point| (point.timestamp, point.value))
        .collect()
}

/// What a write changes.
#[derive(Debug, PartialEq)]
struct State {
    log: u64,
    bytes: u64,
    file: u64,
    points: Vec<(i64, f64)>,
    is_unsynced: bool,
    written: u64,
}

fn state(engine: &Engine) -> State {
    let shared = &engine.shared;
    let log = shared.lock_log();
    let path = logs::path(&shared.directory, log.number);
    State {
        log: log.number,
        bytes: log.bytes,
        file: fs::metadata(path).unwrap().len(),
        points: points(engine),
        is_unsynced: shared.unsynced_for() > Duration::ZERO,
        written: shared.metrics.points_written.get(),
    }
}

/// Commits one write at once, or gives it back.
fn try_commit(engine: &Engine, write: PreparedWrite) -> Result<DirectCommit, PreparedWrite> {
    engine.try_commit(vec![write]).map_err(|mut writes| {
        assert_eq!(writes.len(), 1);
        writes.pop().unwrap()
    })
}

/// How long a test tries to commit writes at once before it fails.
const RETRY_FOR: Duration = Duration::from_secs(10);

/// Commits writes at once. Background threads take the log and memory for a moment too, the one that moves points to
/// disk right after a start for example, and the writes are given back while they do. So it tries again until they
/// are committed, for some seconds.
fn commit_at_once(engine: &Engine, mut writes: Vec<PreparedWrite>) -> DirectCommit {
    let started = Instant::now();
    loop {
        match engine.try_commit(writes) {
            Ok(commit) => return commit,
            Err(given_back) => {
                assert!(started.elapsed() < RETRY_FOR, "given back: {given_back:?}");
                writes = given_back;
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

/// Commits one write at once, which must succeed.
fn committed(engine: &Engine, write: PreparedWrite) -> DirectCommit {
    let commit = commit_at_once(engine, vec![write]);
    commit.result.as_ref().unwrap();
    commit
}

#[test]
fn a_lone_write_to_a_series_that_exists_is_committed_at_once() {
    let directory = tempdir().unwrap();
    let disk = FakeDisk::default();
    let engine = open(directory.path(), Durability::Fast, 1_000, &disk);
    commit(&engine, 100, 1.0);
    let before = state(&engine);
    let commit = committed(&engine, write(200, 2.0));
    assert!(!commit.is_full);
    let after = state(&engine);
    assert_eq!(after.log, before.log);
    assert!(
        after.file > before.file && after.bytes == after.file,
        "{after:?}"
    );
    assert_eq!(after.points, [(100, 1.0), (200, 2.0)]);
    assert_eq!(after.written, before.written + 1);
    assert!(
        after.is_unsynced,
        "the background thread synchronizes it later"
    );
    drop(engine);
    // It is in the log like any other.
    let engine = open(directory.path(), Durability::Fast, 1_000, &disk);
    assert_eq!(points(&engine), [(100, 1.0), (200, 2.0)]);
}

/// The order in memory and after a restart is the order in which the writes took the log, whichever path they took.
#[test]
fn writes_keep_their_order_on_both_paths() {
    let directory = tempdir().unwrap();
    let disk = FakeDisk::default();
    let engine = open(directory.path(), Durability::Fast, 1_000, &disk);
    commit(&engine, 100, 1.0);
    committed(&engine, write(100, 2.0));
    assert_eq!(points(&engine), [(100, 2.0)]);
    commit(&engine, 100, 3.0);
    committed(&engine, write(100, 4.0));
    assert_eq!(points(&engine), [(100, 4.0)]);
    drop(engine);
    let engine = open(directory.path(), Durability::Fast, 1_000, &disk);
    assert_eq!(points(&engine), [(100, 4.0)]);
}

/// Each reason why the writer's path would wait, synchronize or start a new log. The write comes back unchanged, and
/// then the writer's path stores it as before.
#[test]
fn a_write_that_would_wait_is_given_back_before_anything_changes() {
    type Prepare = fn(&Engine, &FakeDisk);
    let cases: [(&str, Durability, Prepare); 7] = [
        ("group", Durability::Group, |_, _| {}),
        ("always", Durability::Always, |_, _| {}),
        ("a sync is due", Durability::Fast, |engine, _| {
            let long_ago = Instant::now().checked_sub(MAX_UNSYNCED * 2).unwrap();
            // Only the oldest unsynchronized write counts, so the one before goes first.
            engine.flush().unwrap();
            engine.shared.add_unsynced(long_ago);
        }),
        ("the log is suspect", Durability::Fast, |engine, _| {
            engine.shared.lock_log().is_suspect = true;
        }),
        ("the log takes no writes", Durability::Fast, |engine, _| {
            engine.shared.lock_log().wal.refuse_writes();
        }),
        ("the log is full", Durability::Fast, |engine, _| {
            engine.shared.lock_log().bytes = MAX_LOG_BYTES;
        }),
        (
            "the disk is short of space",
            Durability::Fast,
            |engine, disk| {
                disk.set_free(0);
                let started = Instant::now();
                while engine.shared.disk_shortage().is_none() {
                    assert!(
                        started.elapsed() < Duration::from_secs(10),
                        "a look at the disk"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
            },
        ),
    ];
    for (case, durability, prepare) in cases {
        let directory = tempdir().unwrap();
        let disk = FakeDisk::default();
        let engine = open(directory.path(), durability, 1_000, &disk);
        commit(&engine, 100, 1.0);
        prepare(&engine, &disk);
        let before = state(&engine);
        let given_back = try_commit(&engine, write(200, 2.0));
        let Err(given_back) = given_back else {
            panic!("{case}: committed");
        };
        assert_eq!(state(&engine), before, "{case}");
        assert_eq!(given_back.frame, write(200, 2.0).frame, "{case}");
        // The writer's path does what it did before.
        let result = engine.commit_group(vec![given_back]);
        if case == "the disk is short of space" {
            assert_eq!(result.unwrap_err().code(), "DISK_FULL");
        } else {
            assert!(result.unwrap()[0].is_ok(), "{case}");
            assert_eq!(points(&engine), [(100, 1.0), (200, 2.0)], "{case}");
        }
    }
}

/// A connection must not wait for a lock that another thread holds.
#[test]
fn a_write_is_given_back_while_the_log_or_memory_is_held() {
    let directory = tempdir().unwrap();
    let disk = FakeDisk::default();
    let engine = open(directory.path(), Durability::Fast, 1_000, &disk);
    commit(&engine, 100, 1.0);
    let before = state(&engine);
    let log = engine.shared.lock_log();
    let given_back = try_commit(&engine, write(200, 2.0)).unwrap_err();
    drop(log);
    let memory = engine.shared.write_memory();
    let given_back = try_commit(&engine, given_back).unwrap_err();
    drop(memory);
    assert_eq!(state(&engine), before);
    committed(&engine, given_back);
}

/// As a command of Redis creates its key.
#[test]
fn a_lone_write_creates_its_series_at_once() {
    let directory = tempdir().unwrap();
    let disk = FakeDisk::default();
    let engine = open(directory.path(), Durability::Fast, 1_000, &disk);
    let before = state(&engine);
    assert!(!committed(&engine, write(100, 1.0)).is_full);
    let after = state(&engine);
    assert_eq!(after.points, [(100, 1.0)]);
    assert_eq!(after.written, before.written + 1);
    assert!(after.bytes > before.bytes, "in the log");
    assert_eq!(engine.status().series, 1);
    // The next one finds it.
    committed(&engine, write(200, 2.0));
    assert_eq!(points(&engine), [(100, 1.0), (200, 2.0)]);

    // After a start, it is there with its points.
    drop(engine);
    let engine = open(directory.path(), Durability::Fast, 1_000, &disk);
    assert_eq!(points(&engine), [(100, 1.0), (200, 2.0)]);
}

/// The writer refuses it, and says why, as for any write.
#[test]
fn a_write_whose_series_would_be_refused_is_given_back() {
    let directory = tempdir().unwrap();
    let disk = FakeDisk::default();
    let mut limits = limits(1_000);
    limits.series.series = 1;
    let options = EngineOptions {
        limits,
        durability: Durability::Fast,
        max_unsynced: MAX_UNSYNCED,
        disk: LIMITS,
        ..EngineOptions::default()
    };
    let hook = Hook {
        disk: Some(disk.look()),
        ..Hook::default()
    };
    let engine = Engine::open_with_hook(directory.path(), options, hook).unwrap();
    commit(&engine, 100, 1.0);
    let other = || PreparedWrite::point("mem".parse().unwrap(), Point::new(100, 1.0)).unwrap();
    let before = state(&engine);
    let given_back = try_commit(&engine, other()).unwrap_err();
    assert_eq!(state(&engine), before);
    assert_eq!(engine.status().series, 1);
    assert_eq!(given_back.frame, other().frame);
    let results = engine.commit_group(vec![given_back]).unwrap();
    assert!(results[0].is_err(), "{results:?}");
}

/// Creating a series keeps queries out for a moment. A connection doesn't wait for one that reads.
#[test]
fn a_write_that_creates_a_series_is_given_back_while_memory_is_read() {
    let directory = tempdir().unwrap();
    let disk = FakeDisk::default();
    let engine = open(directory.path(), Durability::Fast, 1_000, &disk);
    let before = state(&engine);
    let reading = engine.shared.read_memory();
    let given_back = try_commit(&engine, write(100, 1.0)).unwrap_err();
    drop(reading);
    assert_eq!(state(&engine), before);
    assert_eq!(engine.status().series, 0);
    committed(&engine, given_back);
    assert_eq!(points(&engine), [(100, 1.0)]);
}

/// A direct write may fill memory. The next one goes to the writer then, and so does a commit without writes, which
/// the server sends so that a new log starts even if no write follows.
#[test]
fn a_direct_write_that_fills_memory_leaves_the_new_log_to_the_writer() {
    let directory = tempdir().unwrap();
    let disk = FakeDisk::default();
    let engine = open(directory.path(), Durability::Fast, 3, &disk);
    commit(&engine, 100, 1.0);
    assert!(!committed(&engine, write(200, 2.0)).is_full);
    assert!(committed(&engine, write(300, 3.0)).is_full);
    let full = state(&engine);
    let given_back = try_commit(&engine, write(400, 4.0)).unwrap_err();
    assert_eq!(state(&engine), full);

    assert!(engine.commit_group(Vec::new()).unwrap().is_empty());
    let after = state(&engine);
    assert_eq!(after.log, full.log + 1, "a new log");
    assert_eq!(after.points, full.points);
    committed(&engine, given_back);
}

/// The server may send a commit without writes late or twice. Without anything full, it changes nothing.
#[test]
fn a_commit_without_writes_changes_nothing_while_nothing_is_full() {
    let directory = tempdir().unwrap();
    let disk = FakeDisk::default();
    let engine = open(directory.path(), Durability::Fast, 1_000, &disk);
    commit(&engine, 100, 1.0);
    let before = state(&engine);
    assert!(before.is_unsynced);
    for _ in 0..2 {
        assert!(engine.commit_group(Vec::new()).unwrap().is_empty());
        // Still unsynchronized, so it didn't synchronize either.
        assert_eq!(state(&engine), before);
    }
}

/// A connection hands over all the writes it has read together, as Redis carries out a pipeline.
#[test]
fn writes_that_come_together_are_committed_at_once() {
    let directory = tempdir().unwrap();
    let disk = FakeDisk::default();
    let engine = open(directory.path(), Durability::Fast, 1_000, &disk);
    commit(&engine, 100, 1.0);
    let other = |timestamp| {
        PreparedWrite::point("mem".parse().unwrap(), Point::new(timestamp, 9.0)).unwrap()
    };
    let before = state(&engine);
    let writes = vec![write(200, 2.0), other(200), write(300, 3.0), other(300)];
    let commit = commit_at_once(&engine, writes);
    commit.result.unwrap();
    assert!(!commit.is_full);
    let after = state(&engine);
    assert_eq!(after.points, [(100, 1.0), (200, 2.0), (300, 3.0)]);
    assert_eq!(after.written, before.written + 4);
    assert_eq!(engine.status().series, 2, "one created");
    let range = engine
        .range(&"mem".parse().unwrap(), i64::MIN, i64::MAX)
        .unwrap();
    assert_eq!(range.len(), 2);

    drop(engine);
    let engine = open(directory.path(), Durability::Fast, 1_000, &disk);
    assert_eq!(points(&engine), [(100, 1.0), (200, 2.0), (300, 3.0)]);
    assert_eq!(engine.status().series, 2);
}

/// If one of them would be refused, all go to the writer, which refuses only that one. The series that the others
/// would have created aren't kept meanwhile.
#[test]
fn writes_of_which_one_would_be_refused_are_all_given_back() {
    let directory = tempdir().unwrap();
    let disk = FakeDisk::default();
    let mut limits = limits(1_000);
    limits.series.series = 2;
    let options = EngineOptions {
        limits,
        durability: Durability::Fast,
        max_unsynced: MAX_UNSYNCED,
        disk: LIMITS,
        ..EngineOptions::default()
    };
    let hook = Hook {
        disk: Some(disk.look()),
        ..Hook::default()
    };
    let engine = Engine::open_with_hook(directory.path(), options, hook).unwrap();
    commit(&engine, 100, 1.0);
    let other =
        |metric: &str| PreparedWrite::point(metric.parse().unwrap(), Point::new(100, 1.0)).unwrap();
    let writes = || vec![write(200, 2.0), other("mem"), other("disk")];
    let before = state(&engine);
    let given_back = engine.try_commit(writes()).unwrap_err();
    assert_eq!(state(&engine), before);
    assert_eq!(engine.status().series, 1);
    let frames = |writes: &[PreparedWrite]| {
        writes
            .iter()
            .map(|write| write.frame.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(frames(&given_back), frames(&writes()));

    let results = engine.commit_group(given_back).unwrap();
    assert!(results[0].is_ok() && results[1].is_ok(), "{results:?}");
    assert!(results[2].is_err(), "{results:?}");
    assert_eq!(points(&engine), [(100, 1.0), (200, 2.0)]);
}

/// A disk whose free space is `free` less the kept logs. While `paused` is set, the next look waits.
#[derive(Default)]
struct KeptDisk {
    free: AtomicU64,
    paused: AtomicBool,
    looks: AtomicU64,
}

impl KeptDisk {
    fn new(free: u64) -> Arc<Self> {
        let disk = Self::default();
        disk.free.store(free, Relaxed);
        Arc::new(disk)
    }

    /// Waits until a look has seen the free space as it is now, and keeps the next one from ending.
    fn pause_after_a_look(&self) {
        let looks = self.looks.load(Relaxed);
        wait_for("two more looks", || self.looks.load(Relaxed) >= looks + 2);
        self.paused.store(true, Relaxed);
        let looks = self.looks.load(Relaxed);
        // One that began before may still end.
        wait_for("a look that waits", || self.looks.load(Relaxed) > looks);
    }
}

/// Opens an engine whose changes have positions, on a disk with kept logs, and gives it four kept logs. `change` sets
/// more hooks.
fn open_with_kept_logs(
    directory: &Path,
    disk: &Arc<KeptDisk>,
    change: impl FnOnce(&mut Hook),
) -> Engine {
    let look = {
        let (directory, disk) = (directory.to_owned(), Arc::clone(disk));
        Box::new(move || {
            disk.looks.fetch_add(1, Relaxed);
            while disk.paused.load(Relaxed) {
                std::thread::sleep(Duration::from_millis(1));
            }
            let free = &disk.free;
            Ok(DiskUse {
                space: DiskSpace {
                    free_bytes: free
                        .load(Relaxed)
                        .saturating_sub(logs::kept_bytes(&directory)),
                    size_bytes: 20_000,
                },
                log_bytes: 0,
                kept_log_bytes: logs::kept_bytes(&directory),
            })
        }) as Box<dyn Fn() -> std::io::Result<DiskUse> + Send + Sync>
    };
    let options = EngineOptions {
        limits: limits(1_000),
        max_unsynced: MAX_UNSYNCED,
        disk: LIMITS,
        replication: Some(crate::ReplicationOptions {
            stream: [7; 16],
            term: (1, [8; 16]),
            start: 0,
            keep_log_bytes: 1 << 30,
        }),
        ..EngineOptions::default()
    };
    let mut hook = Hook {
        disk: Some(look),
        ..Hook::default()
    };
    change(&mut hook);
    let engine = Engine::open_with_hook(directory, options, hook).unwrap();
    for timestamp in 1..=4 {
        commit(&engine, timestamp, 1.0);
        engine.move_logs_to_segments().unwrap();
    }
    // The background thread may be moving the last one at the same time.
    wait_for("four kept logs", || kept_logs(directory).len() == 4);
    engine
}

/// Returns the checksums of the changes up to `last`, by their positions.
fn checksums(engine: &Engine, last: u64) -> Vec<Option<u32>> {
    let checksums = (0..=last).map(|position| engine.change_checksum(position).unwrap());
    checksums.collect()
}

/// Checks that an engine without some of its logs still knows the change right before those that are left, from which a
/// replica can go on.
fn check_noted(engine: &Engine, before: &[Option<u32>]) {
    let is_left = |after: &u64| engine.find_change(*after).unwrap().is_some();
    let oldest = (0..before.len() as u64).find(is_left).unwrap();
    assert!(oldest > 0, "no log with changes went");
    let expected = before[usize::try_from(oldest).unwrap()];
    assert!(expected.is_some());
    assert_eq!(engine.change_checksum(oldest).unwrap(), expected);
    assert_eq!(engine.change_checksum(oldest - 1).unwrap(), None);
}

fn kept_logs(directory: &Path) -> Vec<String> {
    let kept = directory.join(logs::KEPT_DIRECTORY_NAME);
    let mut names: Vec<_> = fs::read_dir(kept).map_or_else(
        |_| Vec::new(),
        |entries| {
            entries
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect()
        },
    );
    names.sort();
    names
}

fn wait_for(what: &str, mut is_done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !is_done() {
        assert!(started.elapsed() < Duration::from_secs(10), "{what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Once the disk is below the limit for warnings, the oldest kept logs go, only as many as make room some distance above
/// the limit for writes, and before any write is refused.
#[test]
fn a_shortage_that_half_of_the_kept_logs_solve_leaves_the_newer_half() {
    let directory = tempdir().unwrap();
    let disk = KeptDisk::new(1 << 40);
    let engine = open_with_kept_logs(directory.path(), &disk, |_| {});
    let before = kept_logs(directory.path());
    let changes = checksums(&engine, 4);
    let kept = logs::kept_bytes(directory.path());
    // The disk thread wants 14,000 bytes: halfway between the limits of 8,000 and 20,000.
    disk.free.store(14_000 + kept / 2, Relaxed);
    wait_for("room on the disk", || kept_logs(directory.path()).len() < 4);
    std::thread::sleep(Duration::from_millis(50));
    let after = kept_logs(directory.path());
    assert!(!after.is_empty(), "every kept log went");
    assert_eq!(
        after,
        before[before.len() - after.len()..],
        "the oldest go first"
    );
    check_noted(&engine, &changes);
    commit(&engine, 10, 1.0);
}

/// A replica that was reading a kept log that goes to make room gets a copy: the logs have a gap for it, and no change
/// after its position can be found anymore, so the primary offers a copy when it asks again.
#[test]
fn a_replica_reading_a_kept_log_that_goes_gets_a_copy() {
    let directory = tempdir().unwrap();
    let disk = KeptDisk::new(1 << 40);
    let engine = open_with_kept_logs(directory.path(), &disk, |_| {});
    let mut cursor = engine.find_change(0).unwrap().unwrap();

    logs::delete_oldest_kept(directory.path(), &ClosedLogs::default(), u64::MAX).unwrap();
    let mut payloads = Vec::new();
    let read = engine.read_changes(&mut cursor, 1 << 20, &mut payloads);
    assert!(read.is_err(), "{payloads:?}");
    assert!(engine.find_change(0).unwrap().is_none());
    commit(&engine, 10, 1.0);
}

/// Whether a write is refused because the disk is full.
fn is_refused_for_space(engine: &Engine, timestamp: i64) -> bool {
    let error = match engine.commit_group(vec![write(timestamp, 1.0)]) {
        Ok(mut results) => match results.pop().unwrap() {
            Ok(_) => return false,
            Err(error) => error,
        },
        Err(error) => error,
    };
    assert_eq!(error.code(), "DISK_FULL", "{error}");
    true
}

/// A write on a full disk makes room by itself, and goes on at once, without waiting for the next look at the disk.
/// With nothing left to delete, it is refused, and writes try once for each look, not each time.
#[test]
fn a_write_on_a_full_disk_makes_room_once_for_each_look() {
    let directory = tempdir().unwrap();
    let disk = KeptDisk::new(1 << 40);
    let tries = Arc::new(AtomicU64::new(0));
    let engine = open_with_kept_logs(directory.path(), &disk, |hook| {
        // Only writes make room here.
        hook.room_from_thread = Some(Box::new(|_| 0));
        let tries = Arc::clone(&tries);
        hook.room_from_write = Some(Box::new(move || {
            tries.fetch_add(1, Relaxed);
        }));
    });
    // A larger kept log, so that deleting the kept logs makes room above the limit.
    let writes = (100..600).map(|timestamp| write(timestamp, 1.0)).collect();
    let results = engine.commit_group(writes).unwrap();
    assert!(results.iter().all(Result::is_ok));
    engine.move_logs_to_segments().unwrap();
    wait_for("five kept logs", || kept_logs(directory.path()).len() == 5);
    let kept = logs::kept_bytes(directory.path());
    assert!(kept > 10_000, "{kept}");
    let changes = checksums(&engine, 504);
    // Below the limit of 8,000 for writes, by less than the kept logs take.
    disk.free.store(7_000 + kept, Relaxed);
    disk.pause_after_a_look();
    assert!(!is_refused_for_space(&engine, 10));
    assert_eq!(tries.load(Relaxed), 1);
    let left = kept_logs(directory.path());
    assert!(left.len() < 5, "{left:?}");
    check_noted(&engine, &changes);

    // Nothing to delete anymore.
    logs::delete_oldest_kept(directory.path(), &ClosedLogs::default(), u64::MAX).unwrap();
    disk.free.store(7_000, Relaxed);
    disk.paused.store(false, Relaxed);
    disk.pause_after_a_look();
    let before = tries.load(Relaxed);
    for timestamp in 11..14 {
        assert!(is_refused_for_space(&engine, timestamp));
    }
    assert_eq!(tries.load(Relaxed), before + 1, "one try for each look");
    disk.paused.store(false, Relaxed);
    disk.pause_after_a_look();
    assert!(is_refused_for_space(&engine, 14));
    assert_eq!(tries.load(Relaxed), before + 2);
    disk.paused.store(false, Relaxed);
}
