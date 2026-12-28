use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use nova_storage::{
    DamagedRange, Intact, LogEnd, LogReport, LogStart, Mark, UnclearStart, Wal, WalError, WalFrame,
    inspect, read_for_start,
    sync::watch::{Synced, watch},
};
use nova_types::{Point, SeriesKey};
use tempfile::tempdir;

use super::{Decision, NOTE_SUFFIX, Note, decide, has_note, with_suffix};
use crate::{
    Durability, Engine, EngineOptions,
    checkpoint::{
        Stage,
        tests::{copy_at_one_moment, hook},
    },
    logs,
};

const START: u64 = 4_108;

fn mark(synced: u64, is_last: bool) -> Mark {
    Mark {
        synced,
        time_ms: 1_700_000_000_000,
        is_last,
        previous: None,
        follows: None,
    }
}

/// A salted log of 10,000 bytes with marks at these positions.
fn report(marks: &[(u64, Mark)], damage: Option<u64>) -> LogReport {
    LogReport {
        len: 10_000,
        damage: damage
            .map(|at| DamagedRange {
                bytes: at..at + 100,
                error: WalError::Corrupt("checksum mismatch"),
            })
            .into_iter()
            .collect(),
        marks: marks.to_vec(),
        is_salted: true,
        start: LogStart::Known,
        ..LogReport::default()
    }
}

#[test]
fn damage_after_the_last_synchronization_is_cut() {
    let marks = [(5_000, mark(5_000, false)), (7_000, mark(6_000, false))];
    let open = LogEnd::Open;
    assert_eq!(decide(&report(&marks, None), open), Decision::Intact);
    for at in [6_000, 6_500, 9_000] {
        assert_eq!(
            decide(&report(&marks, Some(at)), open),
            Decision::Cut { at }
        );
    }
    // Without marks, only the start was surely synchronized.
    assert_eq!(
        decide(&report(&[], Some(START)), open),
        Decision::Cut { at: START }
    );
    let unfinished = LogReport {
        unfinished: Some(9_000..10_000),
        ..report(&marks, None)
    };
    assert_eq!(decide(&unfinished, open), Decision::Cut { at: 9_000 });
}

#[test]
fn damage_before_the_last_synchronization_keeps_everything() {
    let marks = [(5_000, mark(5_000, false)), (7_000, mark(6_000, false))];
    for at in [START, 4_500, 5_999] {
        let decision = decide(&report(&marks, Some(at)), LogEnd::Open);
        assert!(matches!(decision, Decision::Keep { .. }), "{at}");
    }
    // A mark after the damage says just as much as one before it.
    let after = [(8_000, mark(7_500, false))];
    let decision = decide(&report(&after, Some(7_000)), LogEnd::Open);
    assert!(matches!(decision, Decision::Keep { .. }));
    assert!(matches!(
        decide(&report(&[], Some(START - 8)), LogEnd::Open),
        Decision::Keep { .. }
    ));
}

#[test]
fn a_replaced_log_has_to_be_intact_and_complete() {
    let complete = [
        (5_000, mark(5_000, false)),
        (10_000 - 31, mark(9_000, true)),
    ];
    let closed = LogEnd::Closed;
    assert_eq!(decide(&report(&complete, None), closed), Decision::Intact);
    let incomplete = [(5_000, mark(5_000, false))];
    assert!(matches!(
        decide(&report(&incomplete, None), closed),
        Decision::Keep { .. }
    ));
    assert!(matches!(
        decide(&report(&complete, Some(9_500)), closed),
        Decision::Keep { .. }
    ));
    // A mark that says so, but isn't the end.
    let early = [(9_000, mark(9_000, true))];
    assert!(matches!(
        decide(&report(&early, None), closed),
        Decision::Keep { .. }
    ));
}

#[test]
fn logs_of_earlier_versions_are_only_cut_after_an_unfinished_write() {
    let plain = |damage, unfinished| LogReport {
        is_salted: false,
        unfinished,
        ..report(&[], damage)
    };
    assert_eq!(decide(&plain(None, None), LogEnd::Open), Decision::Intact);
    assert_eq!(decide(&plain(None, None), LogEnd::Closed), Decision::Intact);
    let unfinished = plain(None, Some(9_000..10_000));
    assert_eq!(
        decide(&unfinished, LogEnd::Open),
        Decision::Cut { at: 9_000 }
    );
    assert!(matches!(
        decide(&plain(Some(9_000), None), LogEnd::Open),
        Decision::Keep { .. }
    ));
    for start in [LogStart::Unclear, LogStart::Lost] {
        let report = LogReport {
            start,
            ..plain(None, None)
        };
        assert!(matches!(
            decide(&report, LogEnd::Open),
            Decision::Keep { .. }
        ));
    }
}

#[test]
fn a_note_is_durable_before_the_start_goes_on() {
    use std::os::unix::fs::MetadataExt;

    #[derive(Clone, Debug, PartialEq)]
    enum Seen {
        File(u64),
        Directory(PathBuf),
    }
    let directory = tempdir().unwrap();
    // Other tests synchronize other files and directories at the same time.
    let synced: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let seen = Arc::clone(&synced);
    let _watch = watch(move |synced| {
        seen.lock().unwrap().push(match synced {
            Synced::File(file) => Seen::File(file.metadata().map_or(0, |metadata| metadata.ino())),
            Synced::Directory(path) => Seen::Directory(path.to_owned()),
        });
        None
    });
    let note = Note::missing(&directory.path().join("nova-1.wal"), 5);
    note.store(directory.path()).unwrap();
    let synced = synced.lock().unwrap().clone();
    let note_path = directory.path().join("nova-1.wal.damage");
    // Its contents, and then its name.
    let contents = Seen::File(fs::metadata(&note_path).unwrap().ino());
    let name = synced
        .iter()
        .rposition(|seen| *seen == Seen::Directory(directory.path().to_owned()));
    assert!(
        name.is_some_and(|name| synced[..name].contains(&contents)),
        "{synced:?}"
    );
    assert!(has_note(&directory.path().join("nova-1.wal")));
    assert_eq!(super::notes(directory.path()).unwrap(), [(note, 0)]);
}

fn series() -> SeriesKey {
    "cpu".parse().unwrap()
}

fn options(durability: Durability) -> EngineOptions {
    EngineOptions {
        durability,
        max_unsynced: Duration::from_secs(1_000),
        ..EngineOptions::default()
    }
}

fn timestamps(engine: &Engine) -> Vec<i64> {
    let points = engine.range(&series(), i64::MIN, i64::MAX).unwrap();
    points.iter().map(|point| point.timestamp).collect()
}

/// Writes points, and returns a copy of the database as losing power at once could leave it, with the positions of
/// the writes in its log.
fn written(durability: Durability, count: i64) -> (tempfile::TempDir, Vec<u64>) {
    let directory = tempdir().unwrap();
    let engine = Engine::open_with_options(directory.path(), options(durability)).unwrap();
    for timestamp in 1..=count {
        engine.write(series(), &Point::new(timestamp, 1.0)).unwrap();
    }
    let copy = copy_at_one_moment(directory.path());
    drop(engine);
    let mut positions = Vec::new();
    let path = logs::path(copy.path(), 0);
    read_for_start(&path, LogEnd::Open, UnclearStart::Refuse, |intact| {
        if let Intact::Write(write) = intact {
            positions.push(write.offset);
        }
    })
    .unwrap();
    (copy, positions)
}

fn files(directory: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() && !path.ends_with("nova.lock") {
            files.insert(
                path.file_name().unwrap().to_string_lossy().into_owned(),
                fs::read(&path).unwrap(),
            );
        }
    }
    files
}

fn damage(path: &Path, at: u64) {
    let mut log = fs::read(path).unwrap();
    log[usize::try_from(at).unwrap() + 2] ^= 0xFF;
    fs::write(path, log).unwrap();
}

#[test]
fn a_start_cuts_what_was_never_synchronized() {
    let (directory, positions) = written(Durability::Fast, 3);
    let path = logs::path(directory.path(), 0);
    let report = inspect(&path, LogEnd::Open, UnclearStart::Refuse).unwrap();
    assert_eq!(report.known(), START);
    damage(&path, positions[1]);
    let engine = Engine::open(directory.path()).unwrap();
    assert_eq!(timestamps(&engine), [1]);
    assert_eq!(
        engine.metrics().log_bytes_cut.get(),
        report.len - positions[1]
    );
    assert!(engine.status().damaged_logs.is_empty());
    assert!(!has_note(&path));
    engine.write(series(), &Point::new(4, 1.0)).unwrap();
    drop(engine);
    assert_eq!(timestamps(&Engine::open(directory.path()).unwrap()), [1, 4]);
}

#[test]
fn a_start_keeps_a_log_whose_synchronized_part_is_damaged() {
    let (directory, positions) = written(Durability::Group, 3);
    let path = logs::path(directory.path(), 0);
    damage(&path, positions[0]);
    let original = fs::read(&path).unwrap();
    let engine = Engine::open(directory.path()).unwrap();
    // Every intact write, also after the damage.
    assert_eq!(timestamps(&engine), [2, 3]);
    assert_eq!(fs::read(&path).unwrap(), original);
    assert_ne!(engine.wal_path(), path);
    let damaged = engine.status().damaged_logs;
    assert_eq!(damaged.len(), 1);
    assert_eq!(
        (damaged[0].writes, damaged[0].kept_bytes),
        (2, original.len() as u64)
    );
    engine.write(series(), &Point::new(4, 1.0)).unwrap();
    engine.flush().unwrap();

    // Once its points are in a segment, which can be the case already, it is renamed instead of deleted.
    let kept = directory.path().join("nova.wal.damaged-1");
    let now = fs::read(&path).or_else(|_| fs::read(&kept)).unwrap();
    assert_eq!(now, original);
    let started = Instant::now();
    while !kept.exists() {
        assert!(started.elapsed() < Duration::from_secs(10), "never renamed");
        thread::sleep(Duration::from_millis(5));
    }
    drop(engine);
    let engine = Engine::open(directory.path()).unwrap();
    assert_eq!(timestamps(&engine), [2, 3, 4]);
    assert_eq!(fs::read(kept).unwrap(), original);
    assert_eq!(engine.status().damaged_logs.len(), 1);
}

/// The status shows the notes without reading them, so it answers while the disk doesn't. It still notices a note that
/// someone deleted, as the guide to damaged logs says to.
#[test]
fn the_status_shows_damaged_logs_without_reading_the_directory() {
    let (directory, positions) = written(Durability::Group, 3);
    let path = logs::path(directory.path(), 0);
    damage(&path, positions[0]);
    let engine = Engine::open(directory.path()).unwrap();
    assert_eq!(engine.status().damaged_logs.len(), 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let readable = fs::metadata(directory.path()).unwrap().permissions();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o000)).unwrap();
        let damaged = engine.status().damaged_logs;
        fs::set_permissions(directory.path(), readable).unwrap();
        assert_eq!(damaged.len(), 1);
    }

    fs::remove_file(super::with_suffix(&path, super::NOTE_SUFFIX)).unwrap();
    let started = Instant::now();
    while !engine.status().damaged_logs.is_empty() {
        assert!(started.elapsed() < Duration::from_secs(10), "still shown");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_start_goes_on_without_a_missing_log() {
    let directory = tempdir().unwrap();
    // Logs are never removed, because no segment is written.
    let fail = hook(|stage| match stage {
        Stage::SegmentWritten => Err(io::Error::other("injected failure")),
        _ => Ok(()),
    });
    let engine =
        Engine::open_with_hook(directory.path(), options(Durability::Group), fail).unwrap();
    for timestamp in 1..=3 {
        engine.write(series(), &Point::new(timestamp, 1.0)).unwrap();
        engine.shared.replace_log(&mut engine.shared.lock_log());
    }
    let copy = copy_at_one_moment(directory.path());
    drop(engine);
    fs::remove_file(logs::path(copy.path(), 1)).unwrap();
    let engine = Engine::open(copy.path()).unwrap();
    assert_eq!(timestamps(&engine), [1, 3]);
    let damaged = engine.status().damaged_logs;
    assert_eq!(damaged.len(), 1);
    assert!(damaged[0].reason.contains("missing"), "{damaged:?}");
}

#[test]
fn a_start_touches_nothing_that_a_newer_version_wrote() {
    let (directory, _) = written(Durability::Group, 2);
    let path = logs::path(directory.path(), 0);
    // A mark of a kind that only a newer version knows, in the middle of the log, and a record of an unknown kind.
    for payload in [&[0xFA, 0xFF, 9][..], &[0xF0, 0xFF, 1, 2]] {
        let mut wal = Wal::open(&path).unwrap();
        let frame = WalFrame::with_payload(payload).unwrap();
        wal.write_frames([
            &frame,
            &WalFrame::record(&series(), &Point::new(3, 1.0)).unwrap(),
        ])
        .unwrap();
    }
    let before = files(directory.path());
    let error = Engine::open(directory.path()).err().unwrap();
    assert_eq!(error.code(), "UNSUPPORTED_RECORD", "{error}");
    assert_eq!(files(directory.path()), before);
}

/// Only a damaged start counts as damage. A new log would leave this one without its end, so that a later start kept it.
/// Here the log can be read but not written.
#[cfg(unix)]
#[test]
fn a_log_that_cant_be_written_at_the_moment_stops_the_start() {
    use std::os::unix::fs::PermissionsExt;

    let (directory, _) = written(Durability::Group, 3);
    let path = logs::path(directory.path(), 0);
    let names = || {
        let entries = fs::read_dir(directory.path()).unwrap();
        let names = entries.map(|entry| entry.unwrap().file_name());
        names.collect::<std::collections::BTreeSet<_>>()
    };
    // It can be read, so the start reads it, but nothing can be added to it.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
    // Someone who may write every file can't test this.
    if fs::OpenOptions::new().append(true).open(&path).is_err() {
        let before = names();
        assert!(Engine::open(directory.path()).is_err());
        assert_eq!(names(), before);
    }
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let engine = Engine::open(directory.path()).unwrap();
    assert_eq!(timestamps(&engine), [1, 2, 3]);
    assert!(engine.status().damaged_logs.is_empty());
}

/// A start finds a kept log again if the server stops before its points are in segments, and then for another reason.
#[test]
fn a_second_start_keeps_what_the_first_one_found() {
    let (directory, positions) = written(Durability::Group, 3);
    damage(&logs::path(directory.path(), 0), positions[0]);
    let held = || {
        hook(|stage| match stage {
            Stage::SegmentWritten => Err(io::Error::other("points stay in the logs")),
            _ => Ok(()),
        })
    };
    let open =
        || Engine::open_with_hook(directory.path(), options(Durability::Group), held()).unwrap();
    let engine = open();
    let first = engine.status().damaged_logs;
    assert_eq!(first.len(), 1);
    drop(engine);
    thread::sleep(Duration::from_millis(5));

    let engine = open();
    assert_eq!(timestamps(&engine), [2, 3]);
    let second = engine.status().damaged_logs;
    assert_eq!(second.len(), 1);
    assert_eq!(
        (&second[0].reason, second[0].found_ms),
        (&first[0].reason, first[0].found_ms)
    );
}

/// The owner accepted that the oldest copies of damaged data go when the disk would otherwise be full.
#[test]
fn the_oldest_kept_files_go_when_the_disk_is_full() {
    use crate::{
        Hook,
        disk::tests::{FakeDisk, LIMITS},
    };

    let directory = tempdir().unwrap();
    let kept = |number| {
        let log = logs::path(directory.path(), number);
        let mut name = log.into_os_string();
        name.push(".damaged-1");
        PathBuf::from(name)
    };
    for (number, found_ms) in [(8, 2), (7, 1)] {
        fs::write(kept(number), b"damaged").unwrap();
        let mut note = Note::missing(&logs::path(directory.path(), number), found_ms);
        note.reason = "a part that was synchronized is damaged".to_owned();
        note.bytes = 7;
        note.store(directory.path()).unwrap();
    }
    let disk = FakeDisk::default();
    let options = EngineOptions {
        disk: LIMITS,
        ..options(Durability::Group)
    };
    let hook = Hook {
        disk: Some(disk.look()),
        ..Hook::default()
    };
    let engine = Engine::open_with_hook(directory.path(), options, hook).unwrap();
    assert_eq!(engine.status().damaged_logs.len(), 2);
    thread::sleep(Duration::from_millis(50));
    assert!(kept(7).exists(), "nothing goes while there is space");

    disk.set_free(0);
    // Deleting expired points may make room first.
    thread::sleep(Duration::from_millis(300));
    assert!(kept(7).exists(), "deleted at once");
    // It counts once the files and the note are gone. The next one waits a second.
    let started = Instant::now();
    while engine.metrics().damaged_logs_removed.get() == 0 {
        assert!(started.elapsed() < Duration::from_secs(10), "never deleted");
        thread::sleep(Duration::from_millis(1));
    }
    assert!(!kept(7).exists());
    assert!(!has_note(&logs::path(directory.path(), 7)));
    assert!(kept(8).exists(), "the newer one goes later");
    let left = engine.status().damaged_logs;
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].found_ms, 2);
}

/// Returns how often the background thread looked for something to do in a second and a half on a full disk.
fn looks_on_a_full_disk(directory: &Path) -> u64 {
    use crate::{
        Hook,
        disk::tests::{FakeDisk, LIMITS},
    };

    let disk = FakeDisk::default();
    let options = EngineOptions {
        disk: LIMITS,
        ..options(Durability::Group)
    };
    let hook = Hook {
        disk: Some(disk.look()),
        ..Hook::default()
    };
    let engine = Engine::open_with_hook(directory, options, hook).unwrap();
    disk.set_free(0);
    // Kept files can go after a second for the first time.
    thread::sleep(Duration::from_millis(1500));
    assert!(engine.shared.disk_shortage().is_some());
    let before = engine.shared.signals.looks();
    thread::sleep(Duration::from_millis(1500));
    let looks = engine.shared.signals.looks() - before;
    assert_eq!(engine.metrics().damaged_logs_removed.get(), 0);
    looks
}

/// Without kept files to delete, the background thread rests in between, however long the disk stays full.
#[test]
fn the_background_thread_rests_on_a_full_disk_without_kept_files() {
    let directory = tempdir().unwrap();
    let looks = looks_on_a_full_disk(directory.path());
    assert!((1..=20).contains(&looks), "{looks}");
}

/// Nor does it try all the time to delete one that can't be deleted.
#[test]
fn the_background_thread_rests_on_a_full_disk_when_kept_files_stay() {
    let directory = tempdir().unwrap();
    let log = logs::path(directory.path(), 7);
    let mut note = Note::missing(&log, 1);
    note.bytes = 7;
    note.store(directory.path()).unwrap();
    // Deleting a directory as a file fails.
    let mut kept = log.into_os_string();
    kept.push(".damaged-1");
    fs::create_dir(&kept).unwrap();
    let looks = looks_on_a_full_disk(directory.path());
    // While there are notes, it also reads them again every 50 ms in tests.
    assert!((1..=60).contains(&looks), "{looks}");
    assert!(Path::new(&kept).exists());
}

/// A log that a start still reads keeps its note, however old, because its points aren't in segments yet.
#[test]
fn a_log_that_is_still_read_is_never_deleted_for_room() {
    let directory = tempdir().unwrap();
    let kept = |number: u64| {
        let mut name = logs::path(directory.path(), number).into_os_string();
        name.push(".damaged-1");
        PathBuf::from(name)
    };
    let mut read = Note::missing(&logs::path(directory.path(), 3), 1);
    read.bytes = 7;
    read.store(directory.path()).unwrap();
    fs::write(logs::path(directory.path(), 3), b"damaged").unwrap();
    fs::write(kept(3), b"damaged").unwrap();
    let mut renamed = Note::missing(&logs::path(directory.path(), 2), 2);
    renamed.bytes = 7;
    renamed.store(directory.path()).unwrap();
    fs::write(kept(2), b"damaged").unwrap();
    // A crash took its files, but not the note yet.
    let mut left = Note::missing(&logs::path(directory.path(), 1), 0);
    left.bytes = 7;
    left.store(directory.path()).unwrap();
    // Nothing of a missing log is kept.
    let missing = Note::missing(&logs::path(directory.path(), 4), 0);
    missing.store(directory.path()).unwrap();

    let removed = super::remove_oldest_kept(directory.path())
        .unwrap()
        .unwrap();
    assert_eq!(removed.log, left.log);
    assert!(!has_note(&logs::path(directory.path(), 1)));
    let removed = super::remove_oldest_kept(directory.path())
        .unwrap()
        .unwrap();
    assert_eq!(removed.found_ms, 2);
    assert!(!kept(2).exists());
    assert!(kept(3).exists() && has_note(&logs::path(directory.path(), 3)));
    assert!(
        super::remove_oldest_kept(directory.path())
            .unwrap()
            .is_none()
    );
    assert!(has_note(&logs::path(directory.path(), 4)));
}

/// A note is about the log in its name. What it says itself never leads to a file in another directory, also when
/// the disk is full and the files of the oldest note are deleted for room.
#[test]
fn a_note_never_leads_to_a_file_elsewhere() {
    let outer = tempdir().unwrap();
    let directory = outer.path().join("data");
    fs::create_dir(&directory).unwrap();
    let elsewhere = outer.path().join(format!("elsewhere{NOTE_SUFFIX}"));
    fs::write(&elsewhere, b"not Nova's").unwrap();
    let log = logs::path(&directory, 1);
    let mut note = Note::missing(&log, 1);
    note.bytes = 7;
    note.store(&directory).unwrap();
    let path = with_suffix(&log, NOTE_SUFFIX);
    let text = fs::read_to_string(&path).unwrap();
    let text = text.replace(&format!("log {}", note.log), "log ../elsewhere");
    fs::write(&path, text).unwrap();

    assert_eq!(super::note_of(&log).unwrap().log, note.log);
    let removed = super::remove_oldest_kept(&directory).unwrap().unwrap();
    assert_eq!(removed.log, note.log);
    assert!(!path.exists());
    assert!(elsewhere.exists());
}
