use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use nova_storage::{BackupFile, DiskSpace, Wal, check_backup};
use nova_types::Point;
use tempfile::{TempDir, tempdir};

use super::name_at;
use crate::{
    Description, DiskSegment, Engine, EngineError, EngineOptions, Hook, UtcTime,
    checkpoint::{
        Stage,
        tests::{damage_block, hook, limits},
    },
    disk::tests::LIMITS,
    logs,
    retention::tests::{
        DAY, HOUR, START, Setup, files, key, key_selector, let_it_run, read, wait_until, write,
    },
};

/// Makes a database from a backup without anything that a restore does besides.
fn open_copy(setup: &Setup, backup: &Path) -> (TempDir, Engine) {
    let directory = tempdir().unwrap();
    let checked = check_backup(backup).unwrap();
    assert!(checked.is_intact(), "{:?}", checked.faults);
    fs::create_dir(directory.path().join("segments")).unwrap();
    for entry in &checked.backup.files {
        fs::copy(entry.file.path(backup), entry.file.path(directory.path())).unwrap();
    }
    let segments = directory.path().join("segments");
    let first_log = nova_storage::SegmentStore::read_first_log(&segments).unwrap();
    if first_log > 0 {
        logs::remove(directory.path(), 0).unwrap();
        Wal::create(logs::path(directory.path(), first_log)).unwrap();
    }
    let engine = setup.open(directory.path());
    (directory, engine)
}

/// Returns what is in the directory of all backups.
fn names(directory: &Path) -> Vec<String> {
    let entries = fs::read_dir(directory).unwrap();
    let mut names: Vec<_> = entries
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Opens an engine whose backups go to a disk with some free space.
fn open_with_backup_disk(
    setup: &Setup,
    directory: &Path,
    free: impl Fn() -> u64 + Send + Sync + 'static,
    call: impl Fn(Stage) -> io::Result<()> + Send + Sync + 'static,
) -> Engine {
    let options = EngineOptions {
        limits: limits(setup.segment_points),
        retention: Some(setup.retention.parse().unwrap()),
        expiry_delay: setup.delay,
        disk: LIMITS,
        ..EngineOptions::default()
    };
    let clock = setup.clock.clone();
    let hook = Hook {
        clock: Some(Box::new(move || clock.now())),
        disk: Some(setup.disk.look()),
        backup_disk: Some(Box::new(move || DiskSpace {
            free_bytes: free(),
            size_bytes: u64::MAX,
        })),
        ..hook(call)
    };
    Engine::open_with_hook(directory, options, hook).unwrap()
}

/// Stops a backup at some stage until it is told to go on.
struct Pause {
    stage: Stage,
    is_on: AtomicBool,
    reached: Mutex<mpsc::Sender<()>>,
    go_on: Mutex<mpsc::Receiver<()>>,
}

impl Pause {
    fn at(stage: Stage) -> (Arc<Self>, mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (reached, has_reached) = mpsc::channel();
        let (resume, go_on) = mpsc::channel();
        let pause = Self {
            stage,
            is_on: AtomicBool::new(true),
            reached: Mutex::new(reached),
            go_on: Mutex::new(go_on),
        };
        (Arc::new(pause), has_reached, resume)
    }

    /// Only the first time.
    fn hook(self: &Arc<Self>) -> impl Fn(Stage) -> io::Result<()> + Send + Sync + 'static {
        let pause = Arc::clone(self);
        move |stage| {
            if stage == pause.stage && pause.is_on.swap(false, Ordering::Relaxed) {
                pause.reached.lock().unwrap().send(()).unwrap();
                let _ = pause.go_on.lock().unwrap().recv();
            }
            Ok(())
        }
    }
}

fn forever() -> Setup {
    Setup {
        retention: "forever",
        ..Setup::default()
    }
}

#[test]
fn names_come_from_the_time_in_utc() {
    for (millis, expected) in [
        (0, "1970-01-01T000000Z"),
        (951_782_399_999, "2000-02-28T235959Z"),
        (951_782_400_000, "2000-02-29T000000Z"),
        (951_868_800_000, "2000-03-01T000000Z"),
        (1_709_164_800_000, "2024-02-29T000000Z"),
        (1_765_678_500_000, "2025-12-14T021500Z"),
        (1_767_225_599_000, "2025-12-31T235959Z"),
        (1_767_225_600_000, "2026-01-01T000000Z"),
        (4_107_542_399_000, "2100-02-28T235959Z"),
        (4_107_542_400_000, "2100-03-01T000000Z"),
        (-1, "1969-12-31T235959Z"),
    ] {
        assert_eq!(name_at(millis), expected);
    }
    assert_eq!(
        UtcTime::from_millis(1_765_678_503_999).to_string(),
        "2025-12-14 02:15:03 UTC"
    );
}

#[test]
fn a_backup_has_everything_that_was_confirmed_before_it() {
    let (directory, backups) = (tempdir().unwrap(), tempdir().unwrap());
    let setup = forever();
    let engine = setup.open(directory.path());
    let empty = engine.back_up(backups.path(), None).unwrap();
    assert_eq!(empty.path, backups.path().join(name_at(START)));
    assert_eq!(empty.contents.points, 0);

    write(&engine, "cpu", 0..4);
    wait_until("a segment", || engine.disk_segment_count() == 1);
    write(&engine, "cpu", [2, 4]);
    write(&engine, r#"mem{host="a"}"#, [7]);
    engine
        .set_retention(key_selector("cpu"), "9000d".parse().unwrap())
        .unwrap();
    let description = Description {
        retention: Some("5d".parse().unwrap()),
        labels: vec![("floor".into(), "2".into())],
    };
    engine
        .create_series(key("room"), description.clone())
        .unwrap();
    engine.delete_series(key("cpu"), 1, 1).unwrap();
    let report = engine.back_up(backups.path(), Some("first")).unwrap();
    assert_eq!(names(backups.path()), [".lock", &name_at(START), "first"]);
    assert_eq!(report.contents.damaged_blocks(), 0);
    assert!(report.unusable.is_empty());

    // None of this is part of it.
    write(&engine, "cpu", [5]);
    engine.delete_series(key("cpu"), 0, 3).unwrap();
    engine.remove_retention(key_selector("cpu")).unwrap();
    engine
        .create_series(key("later"), Description::default())
        .unwrap();

    let (_copy, copy) = open_copy(&setup, &report.path);
    assert_eq!(read(&copy, "cpu"), [0, 2, 3, 4]);
    assert_eq!(read(&copy, r#"mem{host="a"}"#), [7]);
    let rules = copy.retention_rules();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].retention, "9000d".parse().unwrap());
    assert_eq!(
        copy.description(&key("room")).unwrap().as_ref(),
        &description
    );
    assert!(!copy.has_series(&key("later")));
    // It can be used like any other.
    write(&copy, "cpu", [9]);
    assert_eq!(read(&copy, "cpu"), [0, 2, 3, 4, 9]);

    let (_copy, copy) = open_copy(&setup, &empty.path);
    assert_eq!(copy.series_count(), 0);
}

/// Each backup has the writes up to one of them and no others, and at least those that were confirmed before.
#[test]
fn backups_under_load_end_between_two_writes() {
    let (directory, backups) = (tempdir().unwrap(), tempdir().unwrap());
    let setup = forever();
    let engine = setup.open(directory.path());
    let confirmed = AtomicUsize::new(0);
    let is_done = AtomicBool::new(false);
    let reports = thread::scope(|scope| {
        scope.spawn(|| {
            for number in 0.. {
                let point = || Point::new(i64::try_from(number).unwrap(), 1.0);
                engine
                    .write_batch([(key("a"), point()), (key("b"), point())])
                    .unwrap();
                confirmed.store(number + 1, Ordering::SeqCst);
                if is_done.load(Ordering::SeqCst) {
                    break;
                }
            }
        });
        let back_up = |number: usize| {
            wait_until("a write", || confirmed.load(Ordering::SeqCst) > number * 10);
            let before = confirmed.load(Ordering::SeqCst);
            let name = number.to_string();
            let report = engine.back_up(backups.path(), Some(&name)).unwrap();
            (before, report)
        };
        let reports: Vec<_> = (0..5).map(back_up).collect();
        is_done.store(true, Ordering::SeqCst);
        reports
    });
    for (before, report) in reports {
        let (_copy, copy) = open_copy(&setup, &report.path);
        let points = read(&copy, "a");
        assert!(points.len() >= before, "{} of {before}", points.len());
        assert!(
            points
                .iter()
                .copied()
                .eq(0..i64::try_from(points.len()).unwrap())
        );
        assert_eq!(read(&copy, "b"), points);
    }
}

#[test]
fn segments_that_are_replaced_meanwhile_stay_until_they_are_copied() {
    let (directory, backups) = (tempdir().unwrap(), tempdir().unwrap());
    let setup = forever();
    let (pause, reached, resume) = Pause::at(Stage::BackupCaptured);
    let engine = setup.open_with(directory.path(), pause.hook());
    for start in [0, 4] {
        write(&engine, "cpu", start..start + 4);
    }
    wait_until("two segments", || engine.disk_segment_count() == 2);
    let before: Vec<_> = engine.shared.read_memory().disk().to_vec();
    let paths: Vec<PathBuf> = before
        .iter()
        .map(|segment| segment.path().to_owned())
        .collect();
    let indexes: Vec<_> = before.iter().map(Arc::downgrade).collect();
    drop(before);
    let report = thread::scope(|scope| {
        let report = scope.spawn(|| engine.back_up(backups.path(), None));
        reached.recv().unwrap();
        let end = write_until_replaced(&engine, &indexes, 8);
        // Only the files stay, and not what they take up in memory.
        let files_stay = paths.iter().all(|path| path.exists());
        resume.send(()).unwrap();
        assert!(end.is_some(), "the segments were never merged");
        assert!(files_stay);
        report.join().unwrap().unwrap()
    });
    assert!(paths.iter().all(|path| !path.exists()));
    let_it_run(&engine);
    assert_eq!(files(directory.path()), engine.disk_segment_count());
    let (_copy, copy) = open_copy(&setup, &report.path);
    assert!(read(&copy, "cpu").into_iter().eq(0..8));
}

/// Writes a segment after another until merges have replaced some, which can take several for a small one. Returns
/// where the points end, or `None` if that takes too long.
fn write_until_replaced(
    engine: &Engine,
    replaced: &[Weak<DiskSegment>],
    mut end: i64,
) -> Option<i64> {
    let deadline = Instant::now() + Duration::from_secs(60);
    while replaced.iter().any(|index| index.upgrade().is_some()) {
        if Instant::now() > deadline {
            return None;
        }
        write(engine, "cpu", end..end + 4);
        end += 4;
        // Each new segment interrupts a merge, so that one has to end first.
        let_it_run(engine);
    }
    Some(end)
}

/// Changes one byte of a file, counted from its start or its end.
fn damage(path: &Path, from_start: Option<usize>, from_end: usize) {
    let mut bytes = fs::read(path).unwrap();
    let position = from_start.unwrap_or(bytes.len() - from_end);
    bytes[position] ^= 1;
    fs::write(path, bytes).unwrap();
}

#[test]
fn a_damaged_database_is_backed_up_as_well_as_possible() {
    let (directory, backups) = (tempdir().unwrap(), tempdir().unwrap());
    let setup = Setup::default();
    let engine = setup.open(directory.path());
    write(&engine, "cpu", (0..4).map(|point| START - HOUR + point));
    wait_until("a segment", || engine.disk_segment_count() == 1);
    let path = engine.shared.read_memory().disk()[0].path().to_owned();
    damage_block(&path, 0);
    let report = engine.back_up(backups.path(), Some("block")).unwrap();
    assert_eq!(report.contents.damaged_blocks(), 1);
    assert!(report.unusable.is_empty());
    let (_copy, copy) = open_copy(&setup, &report.path);
    // The points of the damaged block are missing from the copy, and reads go on without them.
    assert_eq!(copy.range(&key("cpu"), 0, START).unwrap(), []);

    // The index, of which there is a copy next to the segment.
    damage(&path, None, 20);
    let report = engine.back_up(backups.path(), Some("one")).unwrap();
    assert!(report.unusable.is_empty());

    // Without it, only the engine still has the index, in memory.
    fs::remove_file(path.with_extension("index")).unwrap();
    let report = engine.back_up(backups.path(), Some("index")).unwrap();
    assert_eq!(report.contents.damaged_blocks(), 1);
    assert_eq!(report.unusable, [path]);
    let (_copy, _opens) = open_copy(&setup, &report.path);
}

/// What has expired is gone within a day. Until then, its damage doesn't count.
#[test]
fn damage_to_expired_points_does_not_count() {
    let (directory, backups) = (tempdir().unwrap(), tempdir().unwrap());
    let setup = Setup {
        delay: std::time::Duration::MAX,
        ..Setup::default()
    };
    let engine = setup.open(directory.path());
    write(&engine, "cpu", (0..4).map(|point| START - 2 * DAY + point));
    write(&engine, "mem", [START]);
    wait_until("a segment", || engine.disk_segment_count() == 1);
    let path = engine.shared.read_memory().disk()[0].path().to_owned();
    damage_block(&path, 0);
    let report = engine.back_up(backups.path(), None).unwrap();
    assert_eq!(report.contents.damaged_blocks(), 0);
}

/// Once others have taken its place, the backup doesn't need a segment that can't be opened anymore.
#[test]
fn a_backup_starts_again_if_a_replaced_segment_is_damaged() {
    let (directory, backups) = (tempdir().unwrap(), tempdir().unwrap());
    let setup = forever();
    let (pause, reached, resume) = Pause::at(Stage::BackupCaptured);
    let engine = setup.open_with(directory.path(), pause.hook());
    write(&engine, "cpu", 0..4);
    wait_until("a segment", || engine.disk_segment_count() == 1);
    let first = Arc::clone(&engine.shared.read_memory().disk()[0]);
    let path = first.path().to_owned();
    let index = Arc::downgrade(&first);
    drop(first);
    let (report, end) = thread::scope(|scope| {
        let report = scope.spawn(|| engine.back_up(backups.path(), Some("one")));
        reached.recv().unwrap();
        let end = write_until_replaced(&engine, &[index], 4);
        // The index, and its copy, without which the segment can't be opened again.
        damage(&path, None, 20);
        fs::remove_file(path.with_extension("index")).unwrap();
        resume.send(()).unwrap();
        let end = end.expect("the segment was never merged");
        (report.join().unwrap().unwrap(), end)
    });
    assert_eq!(report.contents.damaged_blocks(), 0);
    let (_copy, copy) = open_copy(&setup, &report.path);
    assert!(read(&copy, "cpu").into_iter().eq(0..end));
    assert_eq!(names(backups.path()), [".lock", "one"]);
}

#[test]
fn a_backup_that_does_not_fit_is_refused_before_anything_changes() {
    let (directory, backups) = (tempdir().unwrap(), tempdir().unwrap());
    let setup = forever();
    let min = LIMITS.min_free_bytes.unwrap();
    let free = Arc::new(AtomicU64::new(min + 100));
    let look = Arc::clone(&free);
    let engine = open_with_backup_disk(
        &setup,
        directory.path(),
        move || look.load(Ordering::Relaxed),
        |_| Ok(()),
    );
    write(&engine, "cpu", 0..40);
    write(&engine, "cpu", [41]);
    wait_until("a segment", || engine.disk_segment_count() == 1);
    let log = engine.wal_path();
    let error = engine.back_up(backups.path(), Some("a")).unwrap_err();
    assert_eq!(error.code(), "BACKUP_DISK_FULL");
    assert!(
        error
            .to_string()
            .contains("has only 100 bytes that it can use"),
        "{error}"
    );
    assert_eq!(
        (engine.wal_path(), names(backups.path())),
        (log, vec![".lock".to_owned()])
    );
    let last = engine.backup_status().last.unwrap();
    assert_eq!((last.name.as_str(), last.ended), ("a", START));
    assert_eq!(last.failure.unwrap().code, "BACKUP_DISK_FULL");
    assert_eq!(engine.metrics().backup_failures.get(), 1);

    free.store(u64::MAX, Ordering::Relaxed);
    let report = engine.back_up(backups.path(), Some("a")).unwrap();
    assert_eq!(engine.metrics().backup_bytes.get(), report.contents.bytes());
    assert!(engine.backup_status().last.unwrap().failure.is_none());
}

#[test]
fn a_backup_makes_way_if_a_disk_fills_up() {
    let min = LIMITS.min_free_bytes.unwrap();
    let directory = tempdir().unwrap();
    let setup = forever();
    let free = Arc::new(AtomicU64::new(u64::MAX));
    let look = Arc::clone(&free);
    let (pause, reached, resume) = Pause::at(Stage::BackupCaptured);
    let engine = open_with_backup_disk(
        &setup,
        directory.path(),
        move || look.load(Ordering::Relaxed),
        pause.hook(),
    );
    for start in [0, 4] {
        write(&engine, "cpu", start..start + 4);
    }
    wait_until("two segments", || engine.disk_segment_count() == 2);

    // The one with the backups. Something else used it after the second check.
    let backups = tempdir().unwrap();
    thread::scope(|scope| {
        let result = scope.spawn(|| engine.back_up(backups.path(), None));
        reached.recv().unwrap();
        free.store(min - 1, Ordering::Relaxed);
        resume.send(()).unwrap();
        let error = result.join().unwrap().unwrap_err();
        assert_eq!(error.code(), "BACKUP_DISK_FULL");
    });
    assert_eq!(names(backups.path()), [".lock"]);
    free.store(u64::MAX, Ordering::Relaxed);

    // The one with the database, for which a backup on another disk is welcome as long as it keeps nothing.
    setup.disk.set_free(0);
    wait_until("writes to be refused", || {
        engine.shared.disk_shortage().is_some()
    });
    engine.back_up(backups.path(), Some("other")).unwrap();
    assert_eq!(names(backups.path()), [".lock", "other"]);
}

#[test]
fn a_backup_gives_back_the_files_that_a_full_database_needs() {
    let (directory, backups) = (tempdir().unwrap(), tempdir().unwrap());
    let setup = Setup::default();
    let (pause, reached, resume) = Pause::at(Stage::BackupCaptured);
    let engine = setup.open_with(directory.path(), pause.hook());
    write(
        &engine,
        "old",
        (0..4).map(|point| START - DAY + HOUR + point),
    );
    write(&engine, "cpu", (0..4).map(|point| START + point));
    wait_until("two segments", || engine.disk_segment_count() == 2);
    let path = engine.shared.read_memory().disk()[0].path().to_owned();
    thread::scope(|scope| {
        let result = scope.spawn(|| engine.back_up(backups.path(), None));
        reached.recv().unwrap();
        setup.clock.advance(2 * HOUR);
        write(&engine, "cpu", [START + 2 * HOUR]);
        wait_until("the old segment to expire", || {
            engine.disk_segment_count() == 1
        });
        assert!(path.exists());
        setup.disk.set_free(0);
        wait_until("writes to be refused", || {
            engine.shared.disk_shortage().is_some()
        });
        resume.send(()).unwrap();
        let error = result.join().unwrap().unwrap_err();
        assert_eq!(error.code(), "BACKUP_DISK_FULL");
        assert!(
            error.to_string().contains("the disk with the database"),
            "{error}"
        );
    });
    assert!(!path.exists());
    assert_eq!(names(backups.path()), [".lock"]);
}

#[test]
fn a_backup_can_be_stopped_and_only_one_runs() {
    let (directory, backups) = (tempdir().unwrap(), tempdir().unwrap());
    let setup = forever();
    let (pause, reached, resume) = Pause::at(Stage::BackupCaptured);
    let engine = setup.open_with(directory.path(), pause.hook());
    write(&engine, "cpu", 0..4);
    thread::scope(|scope| {
        let result = scope.spawn(|| engine.back_up(backups.path(), Some("a")));
        reached.recv().unwrap();
        let running = engine.backup_status().running.unwrap();
        assert_eq!((running.name.as_str(), running.started), ("a", START));
        let error = engine.back_up(backups.path(), Some("b")).unwrap_err();
        assert_eq!(error.code(), "BACKUP_RUNNING");
        engine.stop_backups();
        resume.send(()).unwrap();
        assert_eq!(result.join().unwrap().unwrap_err().code(), "BACKUP_STOPPED");
    });
    assert_eq!(names(backups.path()), [".lock"]);
    let status = engine.backup_status();
    assert!(status.running.is_none());
    assert_eq!(status.last.unwrap().failure.unwrap().code, "BACKUP_STOPPED");
    let error = engine.back_up(backups.path(), None).unwrap_err();
    assert!(matches!(error, EngineError::BackupStopped));
}

/// A replica that joins must not cost a backup, for example the one of every night.
#[test]
fn a_backup_waits_for_a_copy_and_comes_before_the_next_one() {
    let (directory, backups) = (tempdir().unwrap(), tempdir().unwrap());
    let setup = forever();
    let (pause, reached, resume) = Pause::at(Stage::BackupCaptured);
    let engine = setup.open_replicated_with(directory.path(), pause.hook());
    write(&engine, "cpu", 0..4);
    let copy = thread::scope(|scope| {
        let copy = scope.spawn(|| engine.make_copy());
        reached.recv().unwrap();
        let backup = scope.spawn(|| engine.back_up(backups.path(), Some("a")));
        wait_until("the backup to wait", || {
            engine.backup_status().waiting.is_some()
        });
        let status = engine.backup_status();
        assert!(status.running.unwrap().is_copy);
        let waiting = status.waiting.unwrap();
        assert_eq!((waiting.name.as_str(), waiting.since), ("a", START));
        // Neither a second backup nor another replica gets in between.
        let second = engine.back_up(backups.path(), Some("b")).unwrap_err();
        assert_eq!(second.code(), "BACKUP_RUNNING");
        assert_eq!(engine.make_copy().unwrap_err().code(), "BACKUP_RUNNING");
        assert!(names(backups.path()).is_empty());

        // It has what was confirmed while it waited.
        write(&engine, "cpu", 4..6);
        resume.send(()).unwrap();
        assert_eq!(backup.join().unwrap().unwrap().contents.points, 6);
        copy.join().unwrap().unwrap()
    });
    // The copy didn't have to be sent for that.
    assert!(copy.path.exists());
    assert_eq!(names(backups.path()), [".lock", "a"]);
    let status = engine.backup_status();
    assert!(status.running.is_none() && status.waiting.is_none());
    assert_eq!(status.last.unwrap().name, "a");
    engine.make_copy().unwrap();
    engine.back_up(backups.path(), Some("b")).unwrap();
}

#[test]
fn a_stop_ends_a_backup_that_waits() {
    let (directory, backups) = (tempdir().unwrap(), tempdir().unwrap());
    let setup = forever();
    let (pause, reached, resume) = Pause::at(Stage::BackupCaptured);
    let engine = setup.open_replicated_with(directory.path(), pause.hook());
    write(&engine, "cpu", 0..4);
    thread::scope(|scope| {
        let copy = scope.spawn(|| engine.make_copy());
        reached.recv().unwrap();
        let backup = scope.spawn(|| engine.back_up(backups.path(), Some("a")));
        wait_until("the backup to wait", || {
            engine.backup_status().waiting.is_some()
        });
        engine.stop_backups();
        // The copy still runs.
        assert_eq!(backup.join().unwrap().unwrap_err().code(), "BACKUP_STOPPED");
        assert!(engine.backup_status().waiting.is_none());
        resume.send(()).unwrap();
        assert_eq!(copy.join().unwrap().unwrap_err().code(), "BACKUP_STOPPED");
    });
    assert!(names(backups.path()).is_empty());
}

/// Whoever mistypes a name must not learn it only after the wait.
#[test]
fn a_backup_with_a_name_that_cant_be_never_waits() {
    let (directory, backups) = (tempdir().unwrap(), tempdir().unwrap());
    let (call, waiting) = counting_waits();
    let engine = forever().open_with(directory.path(), call);
    write(&engine, "cpu", 0..4);
    let taken = backups.path().join("taken");
    fs::create_dir(&taken).unwrap();
    let copy = engine
        .shared
        .backups
        .start_copy(directory.path(), "copy", START);
    let copy = copy.unwrap();
    for (name, code) in [("a/b", "INVALID_INPUT"), ("taken", "BACKUP_EXISTS")] {
        let error = engine.back_up(backups.path(), Some(name)).unwrap_err();
        assert_eq!(error.code(), code);
    }
    let error = engine.back_up(directory.path(), Some("a")).unwrap_err();
    assert_eq!(error.code(), "INVALID_INPUT");
    let status = engine.backup_status();
    assert!(status.waiting.is_none() && status.last.is_none());

    // The name can be taken during the wait. Then the status says why there is no backup.
    thread::scope(|scope| {
        let backup = scope.spawn(|| engine.back_up(backups.path(), Some("a")));
        wait_until("the backup", || waiting.load(Ordering::SeqCst) == 1);
        fs::rename(&taken, backups.path().join("a")).unwrap();
        drop(copy);
        assert_eq!(backup.join().unwrap().unwrap_err().code(), "BACKUP_EXISTS");
    });
    let last = engine.backup_status().last.unwrap();
    assert_eq!(last.name, "a");
    assert_eq!(last.failure.unwrap().code, "BACKUP_EXISTS");
}

/// Returns what to call at every stage, and how many backups nothing kept from waiting.
fn counting_waits() -> (
    impl Fn(Stage) -> io::Result<()> + Send + Sync + 'static,
    Arc<AtomicUsize>,
) {
    let waiting = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&waiting);
    let call = move |stage| {
        count.fetch_add(usize::from(stage == Stage::BackupWaits), Ordering::SeqCst);
        Ok(())
    };
    (call, waiting)
}

/// A lack of room is certain if nothing that Nova removes by itself could make enough.
#[test]
fn a_backup_that_does_not_fit_never_waits() {
    let (directory, backups) = (tempdir().unwrap(), tempdir().unwrap());
    let min = LIMITS.min_free_bytes.unwrap();
    let free = Arc::new(AtomicU64::new(min + 100));
    let look = Arc::clone(&free);
    let (call, waiting) = counting_waits();
    let engine = open_with_backup_disk(
        &forever(),
        directory.path(),
        move || look.load(Ordering::SeqCst),
        call,
    );
    write(&engine, "cpu", 0..40);
    let start_copy = || {
        engine
            .shared
            .backups
            .start_copy(directory.path(), "copy", START)
    };
    let copy = start_copy().unwrap();
    let error = engine.back_up(backups.path(), Some("a")).unwrap_err();
    assert_eq!(error.code(), "BACKUP_DISK_FULL");
    let status = engine.backup_status();
    assert!(status.waiting.is_none());
    assert_eq!(waiting.load(Ordering::SeqCst), 0);
    assert_eq!(
        status.last.unwrap().failure.unwrap().code,
        "BACKUP_DISK_FULL"
    );
    drop(copy);

    // What an interrupted backup left is removed before the next one, and so is a copy that was sent.
    let copies = directory.path().join(crate::copies::COPIES_DIRECTORY_NAME);
    let left = [backups.path().join("b.partial"), copies.join("copy-1")];
    for (before, left) in left.into_iter().enumerate() {
        let segments = left.join("segments");
        fs::create_dir_all(&segments).unwrap();
        fs::write(segments.join("1.seg"), vec![0; 1 << 20]).unwrap();
        free.store(min + 100, Ordering::SeqCst);
        let copy = start_copy().unwrap();
        thread::scope(|scope| {
            let backup = scope.spawn(|| engine.back_up(backups.path(), None));
            wait_until("the backup", || {
                waiting.load(Ordering::SeqCst) == before + 1
            });
            free.store(u64::MAX, Ordering::SeqCst);
            fs::remove_dir_all(&left).unwrap();
            drop(copy);
            backup.join().unwrap().unwrap();
        });
        fs::remove_dir_all(backups.path().join(name_at(START))).unwrap();
    }
}

/// A copy that fails holds nobody back either.
#[test]
fn a_backup_starts_after_a_copy_that_failed() {
    let (directory, backups) = (tempdir().unwrap(), tempdir().unwrap());
    let setup = forever();
    let (pause, reached, resume) = Pause::at(Stage::BackupCaptured);
    let is_first = AtomicBool::new(true);
    let pausing = pause.hook();
    let engine = setup.open_replicated_with(directory.path(), move |stage| {
        pausing(stage)?;
        if stage == Stage::BackupCaptured && is_first.swap(false, Ordering::SeqCst) {
            return Err(io::Error::other("planned"));
        }
        Ok(())
    });
    write(&engine, "cpu", 0..4);
    thread::scope(|scope| {
        let copy = scope.spawn(|| engine.make_copy());
        reached.recv().unwrap();
        let backup = scope.spawn(|| engine.back_up(backups.path(), Some("a")));
        wait_until("the backup to wait", || {
            engine.backup_status().waiting.is_some()
        });
        resume.send(()).unwrap();
        assert!(copy.join().unwrap().is_err());
        assert_eq!(backup.join().unwrap().unwrap().contents.points, 4);
    });
}

#[test]
fn a_backup_waits_for_a_slow_disk_but_not_for_one_that_fails() {
    let (directory, backups) = (tempdir().unwrap(), tempdir().unwrap());
    let setup = forever();
    let failures = Arc::new(AtomicUsize::new(0));
    let left = Arc::clone(&failures);
    let engine = setup.open_with(directory.path(), move |stage| {
        let fail = |left: usize| left.checked_sub(1);
        let is_failing = stage == Stage::SegmentWritten
            && left
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, fail)
                .is_ok();
        if is_failing {
            return Err(io::Error::other("broken"));
        }
        Ok(())
    });
    write(&engine, "cpu", [1]);
    failures.store(usize::MAX, Ordering::SeqCst);
    let error = engine.back_up(backups.path(), Some("a")).unwrap_err();
    assert_eq!(error.code(), "BACKUP_FAILED");
    assert!(error.to_string().contains("broken"), "{error}");
    assert_eq!(names(backups.path()), [".lock"]);

    // One failure isn't the end.
    failures.store(1, Ordering::SeqCst);
    let report = engine.back_up(backups.path(), Some("a")).unwrap();
    assert_eq!(report.contents.points, 1);
}

#[test]
fn backups_need_a_directory_outside_of_the_database() {
    let directory = tempdir().unwrap();
    let engine = forever().open(directory.path());
    let inside = directory.path().join("backups");
    fs::create_dir(&inside).unwrap();
    for place in [directory.path(), &inside] {
        let error = engine.back_up(place, None).unwrap_err();
        assert_eq!(error.code(), "INVALID_INPUT");
    }
    // This says nothing about backups, but a disk that is missing does.
    assert!(engine.backup_status().last.is_none());
    let error = engine
        .back_up(&directory.path().join("none"), None)
        .unwrap_err();
    assert_eq!(error.code(), "IO");
    assert!(engine.backup_status().last.is_some());
}

#[test]
fn the_newest_backup_is_known_after_a_restart() {
    let (directory, backups) = (tempdir().unwrap(), tempdir().unwrap());
    let setup = forever();
    let engine = setup.open(directory.path());
    engine.find_newest_backup().unwrap();
    assert_eq!(engine.backup_status().newest, None);
    engine.set_backup_directory(backups.path().to_owned());
    engine.find_newest_backup().unwrap();
    assert_eq!(engine.backup_status().newest, None);

    // The name says nothing about the age.
    write(&engine, "cpu", [1]);
    engine.back_up(backups.path(), Some("z")).unwrap();
    setup.clock.advance(1000);
    write(&engine, "cpu", [2]);
    engine.back_up(backups.path(), Some("a")).unwrap();
    engine
        .back_up(&backups.path().join("none"), Some("b"))
        .unwrap_err();
    let newest = engine.backup_status().newest.unwrap();
    assert_eq!(
        (newest.name.as_str(), newest.timestamp, newest.points),
        ("a", START + 1000, 2)
    );
    drop(engine);

    // Neither what isn't complete, nor what can't be read, nor what isn't a backup.
    for name in ["b.partial", "c"] {
        let copy = backups.path().join(name);
        fs::create_dir(&copy).unwrap();
        fs::copy(backups.path().join("a/BACKUP"), copy.join("BACKUP")).unwrap();
    }
    damage(&backups.path().join("c/BACKUP"), None, 1);
    fs::create_dir(backups.path().join("d")).unwrap();
    fs::write(backups.path().join("e"), "text").unwrap();
    let engine = setup.open(directory.path());
    engine.set_backup_directory(backups.path().to_owned());
    engine.find_newest_backup().unwrap();
    let status = engine.backup_status();
    assert_eq!((status.newest, status.last), (Some(newest), None));
}

/// The database can't be opened again without them, so this is their last copy.
#[test]
fn a_backup_has_files_that_the_database_lost() {
    let (directory, backups) = (tempdir().unwrap(), tempdir().unwrap());
    let setup = forever();
    let engine = setup.open(directory.path());
    write(&engine, "cpu", 0..3);
    engine
        .set_retention(key_selector("cpu"), "forever".parse().unwrap())
        .unwrap();
    engine
        .create_series(key("room"), Description::default())
        .unwrap();
    engine.delete_series(key("cpu"), 1, 1).unwrap();
    for name in ["RULES", "DELETIONS", "DESCRIPTIONS"] {
        fs::remove_file(directory.path().join(name)).unwrap();
    }
    let report = engine.back_up(backups.path(), None).unwrap();
    for file in [
        BackupFile::Rules,
        BackupFile::Deletions,
        BackupFile::Descriptions,
    ] {
        assert!(report.contents.files.iter().any(|entry| entry.file == file));
    }
    let (_copy, copy) = open_copy(&setup, &report.path);
    assert_eq!(read(&copy, "cpu"), [0, 2]);
    assert!(copy.has_series(&key("room")));
}

/// More than are copied at once, so that the parts have to fit together.
#[test]
fn all_descriptions_are_copied() {
    let (directory, backups) = (tempdir().unwrap(), tempdir().unwrap());
    let engine = Engine::open(directory.path()).unwrap();
    let series = |number: usize| key(&format!("room{{number=\"{number}\"}}"));
    let count = super::DESCRIPTIONS_PER_PART + 1;
    let new = (0..count).map(|number| (series(number), Description::default()));
    let created = engine.create_many_series(new.collect());
    assert!(created.iter().all(Result::is_ok));
    let report = engine.back_up(backups.path(), None).unwrap();
    assert_eq!(check_backup(&report.path).unwrap().descriptions, count);
}

/// A backup of a database whose logs have positions notes where the logs after it begin, and one without doesn't.
#[test]
fn a_backup_notes_where_the_logs_after_it_begin() {
    let replication = crate::ReplicationOptions {
        stream: [7; 16],
        term: (1, [8; 16]),
        start: 0,
        keep_log_bytes: 1 << 30,
    };
    for options in [Some(replication), None] {
        let directory = tempdir().unwrap();
        let backups = tempdir().unwrap();
        let engine = Engine::open_with_options(
            directory.path(),
            EngineOptions {
                replication: options,
                ..EngineOptions::default()
            },
        )
        .unwrap();
        for timestamp in 1..=3 {
            engine
                .write(key("cpu"), &Point::new(timestamp, 1.0))
                .unwrap();
        }
        let report = engine.back_up(backups.path(), Some("a")).unwrap();
        engine.write(key("cpu"), &Point::new(4, 1.0)).unwrap();
        let noted = nova_storage::position::read(&report.path).unwrap();
        let Some(options) = options else {
            assert_eq!(noted, nova_storage::position::Noted::Missing);
            continue;
        };
        let first = logs::path(directory.path(), report.first_log);
        let at = Wal::read_position(&first).unwrap().unwrap();
        assert_eq!(at.position, 3);
        let expected = nova_storage::position::LogStart {
            stream: options.stream,
            term: options.term,
            position: 3,
        };
        assert_eq!(noted, nova_storage::position::Noted::At(expected));
    }
}
