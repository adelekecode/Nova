use std::{
    cell::Cell,
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use nova_query::{Cancellation, Limits, Operation, Query, TimeRange};
use nova_storage::{
    Gap, GapFault, MAX_GAPS, RequiredFiles, SegmentStore, check_backup, load_rules, segment_number,
    store_gaps,
};
use nova_types::{LabelSet, MetricName, Point, Retention, SeriesKey};
use proptest::{collection::vec, prelude::*, sample::select};
use tempfile::{TempDir, tempdir};

use super::{
    AllowDamage, AppliedLimit, RestoreOptions, RestoreReport, Step, StillExpired, restore_at,
};
use crate::{
    Description, DiskLimits, Engine, EngineError,
    checkpoint::{
        Stage,
        tests::{damage_block, remove_both},
    },
    find_missing,
    gaps::MAX_WIDE,
    inspect_segments,
    required::LimitFile,
    retention::tests::{
        DAY, HOUR, START, Setup, files, key, key_selector, read, wait_until, write,
    },
};

const KEEP: RestoreOptions = RestoreOptions {
    keep_expired: true,
    disk: UNLIMITED,
    allow_damage: None,
};
const LEAVE_OUT: RestoreOptions = RestoreOptions {
    keep_expired: false,
    disk: UNLIMITED,
    allow_damage: None,
};
const ALLOW_DAMAGE: RestoreOptions = RestoreOptions {
    allow_damage: Some(AllowDamage {
        without_rules: false,
        without_descriptions: false,
    }),
    ..LEAVE_OUT
};
const UNLIMITED: DiskLimits = DiskLimits {
    warn_free_bytes: Some(0),
    min_free_bytes: Some(0),
};

/// Nothing is deleted by itself, so that backups have everything that has expired.
fn setup(retention: &'static str) -> Setup {
    Setup {
        retention,
        delay: Duration::MAX,
        ..Setup::default()
    }
}

/// Everything that a test needs, in one directory.
struct Places(TempDir);

impl Places {
    fn new() -> Self {
        let places = Self(tempdir().unwrap());
        fs::create_dir(places.backups()).unwrap();
        places
    }

    fn data(&self) -> PathBuf {
        self.0.path().join("data")
    }

    fn backups(&self) -> PathBuf {
        self.0.path().join("backups")
    }

    fn restored(&self) -> PathBuf {
        self.0.path().join("restored")
    }
}

fn try_restore(setup: &Setup, backup: &Path, to: &Path) -> Result<RestoreReport, EngineError> {
    restore_at(setup.clock.now().wall, backup, to, LEAVE_OUT, None, |_| {
        Ok(())
    })
}

/// Opens a database as if its setting for the limit had this value.
fn open_with_limit(setup: &Setup, directory: &Path, retention: &'static str) -> Engine {
    let setup = Setup {
        clock: setup.clock.clone(),
        retention,
        ..self::setup(retention)
    };
    setup.open(directory)
}

/// Refuses merges, for tests with three segments of the same size, which would be merged sooner or later.
fn keep_every_segment(stage: Stage) -> io::Result<()> {
    match stage {
        Stage::MergeWritten => Err(io::Error::other("this test keeps every segment")),
        _ => Ok(()),
    }
}

/// Writes points that get a segment of their own.
fn write_segment(engine: &Engine, series: &str, timestamps: &[i64]) {
    let count = engine.disk_segment_count();
    assert!(timestamps.len() >= 4);
    write(engine, series, timestamps.iter().copied());
    wait_until("a segment", || engine.disk_segment_count() > count);
}

/// Changes a byte in the first block of a segment.
fn damage(engine: &Engine, position: usize) {
    let path = engine.shared.read_memory().disk()[position]
        .path()
        .to_owned();
    damage_block(&path, 0);
}

/// Returns the times that a query of all points of `cpu` says it lacks.
fn lacked(engine: &Engine) -> Vec<(i64, i64)> {
    let range = TimeRange::new(i64::MIN, i64::MAX).unwrap();
    let query = Query::new(key_selector("cpu"), range, Operation::Points).unwrap();
    let result = engine
        .query(&query, &Limits::default(), &Cancellation::new())
        .unwrap();
    let ranges = result.incomplete.iter();
    ranges
        .map(|lacked| (lacked.range.start(), lacked.range.end()))
        .collect()
}

/// Returns what the manifest of a database or backup requires.
fn required(directory: &Path) -> RequiredFiles {
    SegmentStore::read_required_files(&directory.join("segments")).unwrap()
}

/// A database whose notes fill `GAPS` already, with several segments that can't be read, one of them without the copy
/// of its index: the backup joins notes until they fit, keeps half of the room free, and says the same.
#[test]
fn a_backup_with_more_notes_than_fit_joins_them() {
    let places = Places::new();
    let setup = setup("forever");
    let engine = setup.open_with(&places.data(), keep_every_segment);
    for first in [10, 20, 30, 40] {
        write_segment(&engine, "cpu", &[first, first + 1, first + 2, first + 3]);
    }
    let disk = engine.shared.read_memory().disk().to_vec();
    for segment in &disk {
        wait_until("the copy of its index", || segment.has_index_copy());
    }
    let paths: Vec<_> = disk[1..3]
        .iter()
        .map(|segment| segment.path().to_owned())
        .collect();
    drop((disk, engine));
    for path in &paths {
        fs::remove_file(path).unwrap();
    }
    // Nothing says what the last of them had.
    fs::remove_file(paths[1].with_extension("index")).unwrap();
    // Notes of a database that this one was restored from, before it had a limit for them.
    let earlier: Vec<_> = (0..MAX_GAPS as u64)
        .map(|n| Gap {
            segment: 1_000_000 + n,
            block: None,
            fault: GapFault::Unusable,
            series: Some(SeriesKey::new(
                MetricName::new(format!("m{n}")).unwrap(),
                LabelSet::default(),
            )),
            start: 1_000 + i64::try_from(n).unwrap(),
            end: 1_000 + i64::try_from(n).unwrap(),
            points: 1,
            noticed_ms: 0,
            summary: None,
        })
        .collect();
    store_gaps(&places.data(), 1, &earlier).unwrap();
    let engine = setup.open(&places.data());
    assert_eq!(engine.status().unusable_segments, 2);

    let backup = engine.back_up(&places.backups(), None).unwrap();
    let checked = check_backup(&backup.path).unwrap();
    assert!(checked.is_intact(), "{:?}", checked.faults);
    assert!(checked.gaps <= MAX_WIDE, "{}", checked.gaps);
    try_restore(&setup, &backup.path, &places.restored()).unwrap();
    let restored = setup.open(&places.restored());
    assert_eq!(read(&restored, "cpu"), [10, 11, 12, 13, 40, 41, 42, 43]);
    let wide = restored.shared.gaps.wide();
    assert_eq!(wide.len(), checked.gaps);
    // Also when the segment without a copy of its index had points, which only the file with the times says.
    let lacks = lacked(&restored);
    for (first, last) in [(20, 23), (30, 33)] {
        let is_noted = |&(start, end): &(i64, i64)| start <= first && last <= end;
        assert!(lacks.iter().any(is_noted), "{lacks:?}");
    }
    assert!(!lacks.contains(&(i64::MIN, i64::MAX)));
    for note in [&earlier[0], &earlier[MAX_GAPS - 1]] {
        let series = note.series.as_ref().unwrap();
        let lacks = restored
            .shared
            .read_memory()
            .lost()
            .of(series, note.start, note.end)
            .count();
        assert!(lacks > 0, "{series}");
    }
}

/// A backup is written as earlier builds read it, unless it has to say that it lacks points.
#[test]
fn a_backup_without_lost_points_stays_one_of_version_1() {
    let places = Places::new();
    let setup = setup("forever");
    let engine = setup.open(&places.data());
    write_segment(&engine, "cpu", &[10, 11, 12, 13]);
    let backup = engine.back_up(&places.backups(), None).unwrap();
    assert!(!backup.contents.has_gaps());
    let bytes = fs::read(backup.path.join("BACKUP")).unwrap();
    assert_eq!(&bytes[..8], b"NVBK\x01\0\0\0");
    assert!(!backup.path.join("GAPS").exists());
    assert!(!required(&backup.path).contains(RequiredFiles::GAPS));
    let report = try_restore(&setup, &backup.path, &places.restored()).unwrap();
    assert_eq!(report.gaps, 0);
    assert!(!places.restored().join("GAPS").exists());
}

/// A segment that can't be read can't be in a backup either. Notes say what it had, which makes the backup one of
/// version 2, and its manifest requires them. Queries of the restored database say what they lack, as before.
#[test]
fn a_backup_notes_what_a_segment_had_that_it_lacks() {
    let places = Places::new();
    let setup = setup("forever");
    let engine = setup.open(&places.data());
    write_segment(&engine, "cpu", &[10, 11, 12, 13]);
    write_segment(&engine, "cpu", &[20, 21, 22, 23]);
    // The newest, whose number a new segment would get next.
    let segment = Arc::clone(&engine.shared.read_memory().disk()[1]);
    wait_until("the copy of its index", || segment.has_index_copy());
    let path = segment.path().to_owned();
    let number = segment_number(&segment).unwrap();
    drop((segment, engine));
    // The copy of its index still says what it had.
    fs::remove_file(&path).unwrap();
    let engine = setup.open(&places.data());
    assert_eq!(engine.status().unusable_segments, 1);
    assert_eq!(lacked(&engine), [(20, 23)]);

    let backup = engine.back_up(&places.backups(), None).unwrap();
    assert!(backup.contents.has_gaps());
    let bytes = fs::read(backup.path.join("BACKUP")).unwrap();
    assert_eq!(&bytes[..8], b"NVBK\x02\0\0\0");
    assert!(required(&backup.path).contains(RequiredFiles::GAPS));
    assert_eq!(backup.contents.left_out_segments, 1);
    let checked = check_backup(&backup.path).unwrap();
    assert!(checked.is_intact(), "{:?}", checked.faults);
    assert_eq!((checked.gaps, checked.segment_gaps), (1, 1));

    let report = try_restore(&setup, &backup.path, &places.restored()).unwrap();
    assert_eq!((report.gaps, report.segment_gaps), (1, 1));
    assert!(required(&places.restored()).contains(RequiredFiles::GAPS));
    let restored = setup.open(&places.restored());
    assert_eq!(restored.status().unusable_segments, 0);
    assert_eq!(read(&restored, "cpu"), [10, 11, 12, 13]);
    assert_eq!(lacked(&restored), [(20, 23)]);
    // New segments get other numbers than the one that it lacks, so the note never applies to them.
    write_segment(&restored, "cpu", &[30, 31, 32, 33]);
    let numbers: Vec<_> = restored
        .shared
        .read_memory()
        .disk()
        .iter()
        .map(|segment| segment_number(segment).unwrap())
        .collect();
    assert!(!numbers.contains(&number), "{numbers:?}");
    assert_eq!(lacked(&restored), [(20, 23)]);

    // A backup of it says so as well, but it left out no segment of its own: nothing could ever remove the note, so
    // every later backup would count it.
    let again = restored.back_up(&places.backups(), Some("again")).unwrap();
    assert_eq!(again.contents.left_out_segments, 0);
    let checked = check_backup(&again.path).unwrap();
    assert_eq!((checked.gaps, checked.segment_gaps), (1, 1));
    drop(restored);
    let restored = setup.open(&places.restored());
    assert_eq!(lacked(&restored), [(20, 23)]);

    // A note of points that have all expired isn't copied, as damaged blocks that have don't count. Points expire by
    // the newest one.
    restored
        .set_retention(key_selector("cpu"), "1d".parse().unwrap())
        .unwrap();
    write(&restored, "mem", [3 * DAY]);
    let expired = restored
        .back_up(&places.backups(), Some("expired"))
        .unwrap();
    assert!(!expired.contents.has_gaps());
    assert_eq!(check_backup(&expired.path).unwrap().gaps, 0);
}

#[test]
fn a_restored_database_is_like_the_one_before() {
    let places = Places::new();
    let setup = setup("forever");
    let engine = setup.open(&places.data());
    // On disk first. Otherwise the segment can leave out the deleted points, since it may be written after the deletion.
    write_segment(&engine, "cpu", &[0, 1, 2, 3, 4, 5]);
    engine.delete_series(key("cpu"), 1, 2).unwrap();
    engine
        .set_retention(key_selector("cpu"), "9000d".parse().unwrap())
        .unwrap();
    let description = Description {
        retention: None,
        labels: vec![("floor".into(), "2".into())],
    };
    engine
        .create_series(key("room"), description.clone())
        .unwrap();
    let backup = engine.back_up(&places.backups(), None).unwrap();

    let restored = places.restored().join("deep");
    let report = try_restore(&setup, &backup.path, &restored).unwrap();
    assert_eq!(report.backup, backup.contents);
    assert_eq!((report.points, report.expired, report.deleted), (6, 0, 0));
    assert_eq!((report.rules, report.descriptions), (1, 1));
    assert_eq!(report.still_expired, []);
    assert_eq!(report.default_retention, Retention::FOREVER);
    assert!(!restored.join("RESTORING").exists());

    // Nothing that it lost could go unnoticed.
    let required = SegmentStore::read_required_files(&restored.join("segments")).unwrap();
    let all = RequiredFiles::RULES.with(RequiredFiles::DELETIONS);
    assert_eq!(required, all.with(RequiredFiles::DESCRIPTIONS));

    let engine = setup.open(&restored);
    assert_eq!(read(&engine, "cpu"), [0, 3, 4, 5]);
    assert_eq!(engine.retention_rules().len(), 1);
    let found = engine.description(&key("room")).unwrap();
    assert_eq!(found.as_ref(), &description);
    // The deletion doesn't apply to what is written now.
    write(&engine, "cpu", [1]);
    drop(engine);
    let engine = setup.open(&restored);
    assert_eq!(read(&engine, "cpu"), [0, 1, 3, 4, 5]);
}

#[test]
fn an_empty_database_can_be_restored() {
    let places = Places::new();
    let setup = setup("forever");
    let engine = setup.open(&places.data());
    let backup = engine.back_up(&places.backups(), None).unwrap();
    // An empty directory is as good as none.
    fs::create_dir(places.restored()).unwrap();
    let report = try_restore(&setup, &backup.path, &places.restored()).unwrap();
    assert_eq!(report.points, 0);
    let engine = setup.open(&places.restored());
    assert_eq!(engine.series_count(), 0);
    write(&engine, "cpu", [1]);
}

#[test]
fn points_that_have_expired_do_not_come_back() {
    let places = Places::new();
    let setup = setup("1d");
    // Three segments of the same size would be merged into one, sooner or later, so that the backup could have
    // one or three.
    let engine = setup.open_with(&places.data(), keep_every_segment);
    let old = START - DAY;
    write_segment(&engine, "cpu", &[old, old + 1, old + 2, old + 3]);
    write_segment(&engine, "cpu", &[old + 4, old + 5, START, START + 1]);
    write_segment(
        &engine,
        "cpu",
        &[START + 2, START + 3, START + 4, START + 5],
    );
    engine.delete_series(key("cpu"), START, START).unwrap();
    let backup = engine.back_up(&places.backups(), None).unwrap();
    assert_eq!(files(&places.data()), 3);
    drop(engine);

    setup.clock.advance(10);
    let report = try_restore(&setup, &backup.path, &places.restored()).unwrap();
    // The newest point decides what has expired, as it is older than the time of the restore.
    assert_eq!((report.points, report.expired, report.deleted), (6, 5, 1));
    assert_eq!(report.still_expired, []);
    assert_eq!(report.default_retention, "1d".parse().unwrap());
    assert_eq!(files(&places.restored()), 2);

    let engine = open_with_limit(&setup, &places.restored(), "forever");
    let expected = [
        old + 5,
        START + 1,
        START + 2,
        START + 3,
        START + 4,
        START + 5,
    ];
    assert_eq!(read(&engine, "cpu"), expected);
    // What was deleted can be written again, also in the segment that was written without it.
    write(&engine, "cpu", [START]);
    assert_eq!(read(&engine, "cpu").len(), 7);
}

#[test]
fn every_kind_of_limit_decides() {
    let places = Places::new();
    let setup = setup("30d");
    let engine = setup.open(&places.data());
    engine
        .set_retention(key_selector("cpu"), "1d".parse().unwrap())
        .unwrap();
    let described = |retention: &str| Description {
        retention: Some(retention.parse().unwrap()),
        labels: Vec::new(),
    };
    engine.create_series(key("room"), described("2d")).unwrap();
    engine
        .create_series(key(r#"cpu{host="a"}"#), described("3d"))
        .unwrap();
    let times: Vec<_> = (0..5).map(|days| START - days * DAY - HOUR).collect();
    let names = ["cpu", "room", r#"cpu{host="a"}"#, "other"];
    for name in names {
        write(&engine, name, times.iter().copied());
    }
    write(&engine, "now", [START]);
    let backup = engine.back_up(&places.backups(), None).unwrap();

    let report = try_restore(&setup, &backup.path, &places.restored()).unwrap();
    assert_eq!(
        (report.points, report.expired),
        (1 + 2 + 3 + 5 + 1, 4 + 3 + 2)
    );
    let restored = open_with_limit(&setup, &places.restored(), "forever");
    for name in ["cpu", r#"cpu{host="a"}"#] {
        restored
            .set_retention(key_selector("cpu"), Retention::FOREVER)
            .unwrap();
        assert_eq!(read(&restored, name), read(&engine, name));
    }

    let kept = places.0.path().join("kept");
    let now = setup.clock.now().wall;
    let report = restore_at(now, &backup.path, &kept, KEEP, None, |_| Ok(())).unwrap();
    assert_eq!((report.points, report.expired), (21, 0));
    let mut still_expired = report.still_expired;
    still_expired.sort_by_key(|expired| expired.points);
    let first = START - 4 * DAY - HOUR;
    let expected = [
        // Two series have limits of their own, and 3 and 2 expired points.
        (AppliedLimit::Rule(key_selector("cpu")), 4),
        (AppliedLimit::Series, 5),
    ]
    .map(|(limit, points)| StillExpired {
        limit,
        points,
        first,
    });
    assert_eq!(still_expired, expected);
    let engine = open_with_limit(&setup, &kept, "30d");
    // They are hidden until somebody changes the rule.
    assert_eq!(read(&engine, "cpu").len(), 1);
    engine
        .set_retention(key_selector("cpu"), Retention::FOREVER)
        .unwrap();
    assert_eq!(read(&engine, "cpu").len(), 5);
}

/// Nothing tells which points a damaged block has. If newer values of them were left out, the older ones would count.
#[test]
fn values_that_damaged_blocks_may_have_too_stay_until_they_can_go_together() {
    let places = Places::new();
    let setup = setup("1d");
    let engine = setup.open_with(&places.data(), keep_every_segment);
    let old = START - DAY;
    // Not everything in it has expired, so its damage counts.
    write_segment(&engine, "cpu", &[old - 2, old - 1, old, START]);
    write_segment(&engine, "cpu", &[old - 1, START, START + 1, START + 2]);
    write_segment(&engine, "mem", &[old - 1, START, START + 1, START + 2]);
    damage(&engine, 0);
    let backup = engine.back_up(&places.backups(), None).unwrap();
    assert_eq!(backup.contents.damaged_blocks(), 1);
    setup.clock.advance(2);

    let report = try_restore(&setup, &backup.path, &places.restored()).unwrap();
    // The last two points of the damaged block haven't expired, but it can't be read.
    assert_eq!((report.points, report.expired), (4 + 4 + 3, 1));
    let expected = StillExpired {
        limit: AppliedLimit::Default,
        points: 4 + 1,
        first: old - 2,
    };
    assert_eq!(report.still_expired, [expected]);

    // It is as good as the original was, so a repair can save the rest.
    let inspection = inspect_segments(places.restored(), None).unwrap();
    let damaged = inspection.segments().iter().filter(|segment| {
        let result = segment.result.as_ref();
        result.unwrap().is_damaged()
    });
    assert_eq!(damaged.count(), 1);
}

#[test]
fn the_limit_before_applies_if_no_other_is_set() {
    let places = Places::new();
    let setup = setup("1d");
    let engine = setup.open(&places.data());
    write(&engine, "cpu", [START - HOUR, START]);
    let backup = engine.back_up(&places.backups(), Some("a")).unwrap();
    try_restore(&setup, &backup.path, &places.restored()).unwrap();

    let default = |directory: &Path, retention: Option<&str>| {
        let options = crate::EngineOptions {
            retention: retention.map(|retention| retention.parse().unwrap()),
            ..crate::EngineOptions::default()
        };
        let engine = Engine::open_with_options(directory, options).unwrap();
        (engine.default_retention().to_string(), engine)
    };
    let (found, engine) = default(&places.restored(), None);
    assert_eq!(found, "1d");
    // Other changes of the file don't lose it.
    let week = "1w".parse().unwrap();
    engine.set_retention(key_selector("cpu"), week).unwrap();
    engine.remove_retention(key_selector("cpu")).unwrap();
    drop(engine);
    assert_eq!(default(&places.restored(), None).0, "1d");
    // A setting counts more, but doesn't replace it. The next backup has what was in effect.
    let (found, engine) = default(&places.restored(), Some("2d"));
    assert_eq!(found, "2d");
    let next = engine.back_up(&places.backups(), Some("b")).unwrap();
    drop(engine);
    assert_eq!(default(&places.restored(), None).0, "1d");
    let again = places.0.path().join("again");
    let report = try_restore(&setup, &next.path, &again).unwrap();
    assert_eq!(report.default_retention, "2d".parse().unwrap());
    assert_eq!(default(&again, None).0, "2d");

    // Without the file, neither copy, it isn't known anymore.
    remove_both(&again.join("RULES"));
    let missing = find_missing(&again, LimitFile::Rules).unwrap().unwrap();
    assert_eq!(missing.default_retention(None).unwrap(), Retention::FOREVER);
}

/// An older build can open the result if it has no limit that this build wouldn't know.
#[test]
fn a_limit_is_only_stored_if_there_is_one() {
    let places = Places::new();
    let setup = setup("forever");
    let engine = setup.open(&places.data());
    let backup = engine.back_up(&places.backups(), None).unwrap();
    try_restore(&setup, &backup.path, &places.restored()).unwrap();
    assert!(!places.restored().join("RULES").exists());
    assert_eq!(load_rules(&places.restored()).unwrap().default_ms, None);
}

#[test]
fn an_interrupted_restore_is_never_opened() {
    let places = Places::new();
    let setup = setup("1d");
    let engine = setup.open_with(&places.data(), keep_every_segment);
    let old = START - DAY;
    write_segment(&engine, "cpu", &[old - 4, old - 3, old - 2, old - 1]);
    write_segment(&engine, "cpu", &[old - 1, START, START + 1, START + 2]);
    write_segment(&engine, "cpu", &[START, START + 1, START + 2, START + 3]);
    let backup = engine.back_up(&places.backups(), None).unwrap();
    let restored = places.restored();
    let now = setup.clock.now().wall;
    let steps = Cell::new(0);
    let attempt = |last: usize| {
        steps.set(0);
        restore_at(now, &backup.path, &restored, LEAVE_OUT, None, |step| {
            steps.set(steps.get() + 1);
            // Builds that don't know the marker need to see that something is missing.
            let has_manifest = restored.join("segments").join("MANIFEST").exists();
            assert_eq!(has_manifest, step == Step::Manifest);
            if steps.get() > last {
                return Err(io::Error::other("planned"));
            }
            Ok(())
        })
    };
    for last in 0..6 {
        assert_eq!(attempt(last).unwrap_err().code(), "IO");
        assert!(restored.join("RESTORING").exists());
        let error = Engine::open(&restored).err().unwrap();
        assert_eq!(error.code(), "UNFINISHED_RESTORE");
        // Not even by a second attempt.
        assert_eq!(attempt(9).unwrap_err().code(), "UNFINISHED_RESTORE");
        fs::remove_dir_all(&restored).unwrap();
    }
    attempt(6).unwrap();
    assert_eq!(steps.get(), 6);
    let reference = read(&engine, "cpu");
    assert_eq!(read(&setup.open(&restored), "cpu"), reference);
}

#[test]
fn nothing_is_written_if_the_backup_or_the_directory_is_wrong() {
    let places = Places::new();
    let setup = setup("forever");
    let engine = setup.open(&places.data());
    write(&engine, "cpu", 0..4);
    let backup = engine.back_up(&places.backups(), None).unwrap().path;
    let (restored, now) = (places.restored(), setup.clock.now().wall);
    let refused = |directory: &Path, options| {
        let error = restore_at(now, &backup, directory, options, None, |_| Ok(())).unwrap_err();
        assert!(!restored.exists());
        (error.code(), error.to_string())
    };

    // The database that is in use has files.
    let (code, message) = refused(&places.data(), LEAVE_OUT);
    assert_eq!(code, "RESTORE_REFUSED");
    assert!(message.contains("isn't empty"), "{message}");
    let (code, message) = refused(&backup.join("new").join("er"), LEAVE_OUT);
    assert_eq!(code, "RESTORE_REFUSED");
    assert!(message.contains("is in the backup"), "{message}");
    assert_eq!(refused(&backup, LEAVE_OUT).0, "IS_BACKUP");
    let no_room = RestoreOptions {
        disk: DiskLimits {
            min_free_bytes: Some(u64::MAX),
            ..UNLIMITED
        },
        ..LEAVE_OUT
    };
    let (code, message) = refused(&restored, no_room);
    assert_eq!(code, "RESTORE_REFUSED");
    assert!(message.contains("has only 0 bytes"), "{message}");
    // A copy for replicas is as good without the room: only the disk is full.
    let error = super::restore_with(now, &backup, &restored, no_room, None, |_| Ok(()), true);
    assert_eq!(error.unwrap_err().code(), "DISK_FULL");
    assert!(!restored.exists());

    // A server that gets the backup as its directory must not change it.
    let before = fs::read_dir(&backup).unwrap().count();
    assert_eq!(Engine::open(&backup).err().unwrap().code(), "IS_BACKUP");
    let error = inspect_segments(&backup, None).unwrap_err();
    assert_eq!(error.code(), "IS_BACKUP");
    assert_eq!(fs::read_dir(&backup).unwrap().count(), before);

    let segments = fs::read_dir(backup.join("segments")).unwrap();
    let mut paths = segments.map(|entry| entry.unwrap().path());
    let segment = paths.find(|path| path.extension().is_some()).unwrap();
    let mut bytes = fs::read(&segment).unwrap();
    bytes[14] ^= 1;
    fs::write(&segment, bytes).unwrap();
    let (code, message) = refused(&restored, LEAVE_OUT);
    assert_eq!(code, "DAMAGED_BACKUP");
    let name = segment.file_name().unwrap().to_str().unwrap();
    assert!(message.contains(name), "{message}");
}

/// The segments of a backup, oldest first.
fn backup_segments(backup: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(backup.join("segments")).unwrap();
    let mut paths: Vec<_> = entries
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "seg"))
        .collect();
    paths.sort();
    paths
}

fn flip_byte(path: &Path, position: usize) {
    let mut bytes = fs::read(path).unwrap();
    bytes[position] ^= 1;
    fs::write(path, bytes).unwrap();
}

/// Damage since the backup was made: a segment with a damaged block is copied as it is, and one that can't be opened is
/// left out, with a note that says that its points are missing.
#[test]
fn with_damage_allowed_what_is_left_is_restored() {
    let places = Places::new();
    let setup = setup("forever");
    let engine = setup.open_with(&places.data(), |stage| match stage {
        Stage::MergeWritten => Err(io::Error::other("this test keeps every segment")),
        _ => Ok(()),
    });
    write_segment(&engine, "cpu", &[0, 1, 2, 3]);
    write_segment(&engine, "mem", &[4, 5, 6, 7]);
    write_segment(&engine, "cpu", &[8, 9, 10, 11]);
    let backup = engine.back_up(&places.backups(), None).unwrap().path;
    drop(engine);
    let [_, damaged, unusable] = &backup_segments(&backup)[..] else {
        panic!("three segments");
    };
    damage_block(damaged, 0);
    let damaged_bytes = fs::read(damaged).unwrap();
    fs::write(unusable, b"not a segment").unwrap();
    let now = setup.clock.now().wall;
    let error = restore_at(
        now,
        &backup,
        &places.restored(),
        LEAVE_OUT,
        None,
        |_| Ok(()),
    )
    .unwrap_err();
    assert_eq!(error.code(), "DAMAGED_BACKUP");
    assert!(error.to_string().contains("--allow-damage"), "{error}");
    assert!(!places.restored().exists());

    let report = restore_at(now, &backup, &places.restored(), ALLOW_DAMAGE, None, |_| {
        Ok(())
    })
    .unwrap();
    let copied = places
        .restored()
        .join("segments")
        .join(damaged.file_name().unwrap());
    assert_eq!(report.damaged_segments, std::slice::from_ref(&copied));
    assert_eq!(fs::read(&copied).unwrap(), damaged_bytes);
    let [(path, _)] = &report.left_out[..] else {
        panic!("{:?}", report.left_out);
    };
    assert_eq!(path, unusable);
    assert_eq!((report.points, report.gaps, report.segment_gaps), (8, 1, 1));
    assert!(report.without.is_empty());
    assert!(required(&places.restored()).contains(RequiredFiles::GAPS));

    // Queries say what they miss, and repair finds the damaged block.
    let engine = setup.open(&places.restored());
    assert_eq!(read(&engine, "cpu"), [0, 1, 2, 3]);
    assert_eq!(lacked(&engine), [(8, 11)]);
    drop(engine);
    // Backups that earlier builds wrote don't say when the points of a segment were.
    fs::remove_file(backup.join("segments/TIMES")).unwrap();
    let elsewhere = places.restored().with_extension("again");
    restore_at(now, &backup, &elsewhere, ALLOW_DAMAGE, None, |_| Ok(())).unwrap();
    assert_eq!(lacked(&setup.open(&elsewhere)), [(i64::MIN, i64::MAX)]);
    let inspection = inspect_segments(places.restored(), None).unwrap();
    assert!(inspection.segments().iter().any(|checked| {
        checked
            .result
            .as_ref()
            .is_ok_and(nova_storage::SegmentCheck::is_damaged)
    }));
}

/// Without its limits, nothing can be said to have expired, and the file has to be named.
#[test]
fn a_lost_file_with_limits_has_to_be_named_and_then_no_point_expires() {
    let places = Places::new();
    let setup = setup("forever");
    let engine = setup.open(&places.data());
    let old = START - DAY;
    write_segment(&engine, "cpu", &[old, old + 1, old + 2, START]);
    engine
        .set_retention(key_selector("cpu"), "1h".parse().unwrap())
        .unwrap();
    let backup = engine.back_up(&places.backups(), None).unwrap().path;
    drop(engine);
    flip_byte(&backup.join("RULES"), 20);
    let now = setup.clock.now().wall;
    let error = restore_at(now, &backup, &places.restored(), ALLOW_DAMAGE, None, |_| {
        Ok(())
    })
    .unwrap_err();
    assert_eq!(error.code(), "RESTORE_REFUSED");
    assert!(error.to_string().contains("--without RULES"), "{error}");
    assert!(!places.restored().exists());

    let options = RestoreOptions {
        allow_damage: Some(AllowDamage {
            without_rules: true,
            without_descriptions: false,
        }),
        ..LEAVE_OUT
    };
    let report = restore_at(now, &backup, &places.restored(), options, None, |_| Ok(())).unwrap();
    assert_eq!(report.without, [LimitFile::Rules]);
    assert_eq!((report.points, report.expired), (4, 0));
    assert!(required(&places.restored()).contains(RequiredFiles::RULES));
    let engine = setup.open(&places.restored());
    assert!(engine.retention_rules().is_empty());
    assert_eq!(read(&engine, "cpu"), [old, old + 1, old + 2, START]);
}

/// Deleted points must never come back, so a damaged `DELETIONS` is refused all the same.
#[test]
fn damaged_deletions_are_refused_even_with_damage_allowed() {
    let places = Places::new();
    let setup = setup("forever");
    let engine = setup.open(&places.data());
    write_segment(&engine, "cpu", &[0, 1, 2, 3]);
    engine.delete_series(key("cpu"), 1, 2).unwrap();
    let backup = engine.back_up(&places.backups(), None).unwrap().path;
    drop(engine);
    flip_byte(&backup.join("DELETIONS"), 20);
    let now = setup.clock.now().wall;
    let error = restore_at(now, &backup, &places.restored(), ALLOW_DAMAGE, None, |_| {
        Ok(())
    })
    .unwrap_err();
    assert_eq!(error.code(), "RESTORE_REFUSED");
    assert!(
        error
            .to_string()
            .contains("deleted points would be visible again"),
        "{error}"
    );
    assert!(!places.restored().exists());
}

const SERIES: [&str; 3] = ["cpu", r#"cpu{host="a"}"#, "mem"];

#[derive(Clone, Debug)]
enum Change {
    Write(usize, Vec<i64>),
    Delete(usize, i64, i64),
}

fn change() -> impl Strategy<Value = Change> {
    let series = 0..SERIES.len();
    prop_oneof![
        4 => (series.clone(), vec(0_i64..50, 1..9)).prop_map(|(series, hours)| Change::Write(series, hours)),
        1 => (series, 0_i64..50, 0_i64..9).prop_map(|(series, first, more)| {
            Change::Delete(series, first, first + more)
        }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// Whatever the limits are, a restored database has every point that hadn't expired with its last value, and no
    /// other, also if nothing expires in it.
    #[test]
    fn restores_agree_with_a_model(
        changes in vec(change(), 1..16),
        limits in [select(vec!["5h", "1d", "forever"]), select(vec!["8h", "2d"]), select(vec!["3h", "forever"])],
        passed in 0_i64..60,
    ) {
        let places = Places::new();
        let setup = Setup { segment_points: 5, ..setup(limits[0]) };
        let engine = setup.open(&places.data());
        engine.set_retention(key_selector("mem"), limits[1].parse().unwrap()).unwrap();
        let own = Description { retention: Some(limits[2].parse().unwrap()), labels: Vec::new() };
        engine.create_series(key(SERIES[1]), own).unwrap();
        let mut model = BTreeMap::new();
        let mut value = 0.0;
        // So that the clock and not the newest point decides.
        let newest = START + 100 * HOUR;
        engine.write_batch([(key("newest"), Point::new(newest, 0.0))]).unwrap();
        for change in changes {
            match change {
                Change::Write(series, hours) => {
                    let mut records = Vec::new();
                    for hour in hours {
                        value += 1.0;
                        model.insert((series, START - hour * HOUR), value);
                        records.push((key(SERIES[series]), Point::new(START - hour * HOUR, value)));
                    }
                    engine.write_batch(records).unwrap();
                }
                Change::Delete(series, first, last) => {
                    let (start, end) = (START - last * HOUR, START - first * HOUR);
                    model.retain(|&(of, time), _| of != series || !(start..=end).contains(&time));
                    engine.delete_series(key(SERIES[series]), start, end).unwrap();
                }
            }
        }
        let backup = engine.back_up(&places.backups(), None).unwrap();
        setup.clock.advance(passed * HOUR);
        let now = setup.clock.now().wall;
        let report = try_restore(&setup, &backup.path, &places.restored()).unwrap();
        prop_assert!(report.still_expired.is_empty());
        let kept = places.0.path().join("kept");
        restore_at(now, &backup.path, &kept, KEEP, None, |_| Ok(())).unwrap();

        let limits: [Retention; 3] = [limits[0], limits[2], limits[1]].map(|limit| limit.parse().unwrap());
        for (directory, is_complete) in [(places.restored(), false), (kept, true)] {
            for round in 0..2 {
                let engine = open_with_limit(&setup, &directory, "forever");
                engine.set_retention(key_selector("mem"), Retention::FOREVER).unwrap();
                for (series, limit) in limits.iter().enumerate() {
                    // The limit of a single series can't be changed.
                    let cutoff = if is_complete && series != 1 { i64::MIN } else { limit.cutoff(now) };
                    let expected: Vec<_> = model
                        .range((series, cutoff)..=(series, i64::MAX))
                        .map(|(&(_, time), &value)| Point::new(time, value))
                        .collect();
                    let found = engine.range(&key(SERIES[series]), i64::MIN, i64::MAX).unwrap();
                    prop_assert_eq!(found, expected, "{} {}", SERIES[series], round);
                }
            }
        }
    }
}
