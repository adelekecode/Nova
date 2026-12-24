//! `migrate`: every file of a closed database in the newest format at once, with the same points, and nothing changed
//! when a file is damaged or the disk is too full.

use std::{
    fs,
    path::{Path, PathBuf},
};

use nova_engine::{
    DiskLimits, Engine, EngineOptions, MigrationStep, NEWEST_SEGMENT_VERSION, ReplicationOptions,
    migrate, plan_migration,
};
use nova_types::Point;
use tempfile::{TempDir, tempdir};

/// A database whose only segment has the first format, from the golden files of the storage.
fn first_format() -> TempDir {
    let directory = tempdir().unwrap();
    let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("../storage/tests/golden/v1");
    let segments = directory.path().join("segments");
    fs::create_dir(&segments).unwrap();
    for entry in fs::read_dir(golden).unwrap() {
        let path = entry.unwrap().path();
        fs::copy(&path, segments.join(path.file_name().unwrap())).unwrap();
    }
    directory
}

fn segment_files(directory: &Path) -> Vec<PathBuf> {
    let mut found: Vec<_> = fs::read_dir(directory.join("segments"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "seg"))
        .collect();
    found.sort();
    found
}

/// Every point of the golden series, as text, so that NaN equals itself.
fn points(directory: &Path) -> Vec<String> {
    let engine = Engine::open(directory).unwrap();
    let series = ["cpu.usage", r#"cpu.usage{host="web-01",region="lagos"}"#];
    let found = series.iter().flat_map(|series| {
        let points = engine
            .range(&series.parse().unwrap(), i64::MIN, i64::MAX)
            .unwrap();
        points
            .into_iter()
            .map(move |point| format!("{series} {} {:x}", point.timestamp, point.value.to_bits()))
    });
    found.collect()
}

fn plan(directory: &Path) -> nova_engine::MigrationPlan {
    plan_migration(directory, None, |_| 0, &[]).unwrap()
}

#[test]
fn old_segments_are_written_again_with_the_same_points() {
    // Two of its series, with six of its eight points.
    let expected = points(first_format().path());
    assert_eq!(expected.len(), 6, "{expected:?}");

    let database = first_format();
    let directory = database.path();
    let before = plan(directory);
    assert_eq!(before.segments.len(), 1);
    assert_eq!(before.segments[0].version, 1);
    assert!(!before.is_done());
    assert_eq!(before.most_bytes(), before.segments[0].bytes);
    let mut steps = Vec::new();
    migrate(directory, EngineOptions::default(), &[], |step| {
        steps.push(step);
    })
    .unwrap();
    assert!(
        matches!(
            &steps[..],
            [MigrationStep::Segment {
                points: 8,
                deleted: 0,
                ..
            }]
        ),
        "{steps:?}"
    );
    let after = plan(directory);
    assert!(after.is_done(), "{after:?}");
    assert_eq!(after.segments[0].version, NEWEST_SEGMENT_VERSION);
    // The old file is gone.
    assert_eq!(segment_files(directory), [after.segments[0].path.clone()]);
    assert_eq!(points(directory), expected);

    // Again, there is nothing to do.
    let mut steps = Vec::new();
    migrate(directory, EngineOptions::default(), &[], |step| {
        steps.push(step);
    })
    .unwrap();
    assert!(steps.is_empty(), "{steps:?}");
}

#[test]
fn points_in_logs_move_to_segments() {
    let database = tempdir().unwrap();
    let directory = database.path();
    let engine = Engine::open(directory).unwrap();
    engine
        .write("cpu".parse().unwrap(), &Point::new(1, 2.0))
        .unwrap();
    drop(engine);
    let before = plan(directory);
    assert_eq!(before.logs.0, 1);
    let mut steps = Vec::new();
    migrate(directory, EngineOptions::default(), &[], |step| {
        steps.push(step);
    })
    .unwrap();
    assert_eq!(steps, [MigrationStep::LogsMoved]);
    let after = plan(directory);
    assert_eq!(after.logs.0, 0, "{after:?}");
    assert_eq!(after.segments.len(), 1);
    assert_eq!(after.segments[0].version, NEWEST_SEGMENT_VERSION);
    let engine = Engine::open(directory).unwrap();
    assert_eq!(
        engine.range(&"cpu".parse().unwrap(), 0, 10).unwrap(),
        [Point::new(1, 2.0)]
    );
}

#[test]
fn nothing_is_changed_if_a_segment_is_damaged() {
    let database = first_format();
    let directory = database.path();
    let [segment] = &segment_files(directory)[..] else {
        panic!("one segment");
    };
    let mut bytes = fs::read(segment).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0xFF;
    fs::write(segment, &bytes).unwrap();
    let error = migrate(directory, EngineOptions::default(), &[], |_| {}).unwrap_err();
    assert_eq!(error.code(), "NOT_MIGRATED");
    assert!(error.to_string().contains("nova-server repair"), "{error}");
    assert_eq!(fs::read(segment).unwrap(), bytes);
    assert_eq!(segment_files(directory).len(), 1);
}

#[test]
fn it_stops_before_the_disk_has_less_free_space_than_the_limit() {
    let database = first_format();
    let directory = database.path();
    let before = fs::read(&segment_files(directory)[0]).unwrap();
    let options = EngineOptions {
        disk: DiskLimits {
            min_free_bytes: Some(u64::MAX),
            ..DiskLimits::default()
        },
        ..EngineOptions::default()
    };
    let error = migrate(directory, options, &[], |_| {}).unwrap_err();
    assert_eq!(error.code(), "NOT_MIGRATED");
    assert!(error.to_string().contains("limit of free space"), "{error}");
    assert_eq!(segment_files(directory).len(), 1);
    assert_eq!(fs::read(&segment_files(directory)[0]).unwrap(), before);
}

/// Every file below a directory, with its contents, but not segments, the manifest, and the lock.
fn logs_and_more(directory: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut found = std::collections::BTreeMap::new();
    let mut waiting = vec![directory.to_owned()];
    while let Some(next) = waiting.pop() {
        for entry in fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if path.is_dir() {
                if name != "segments" {
                    waiting.push(path);
                }
            } else if name != "nova.lock" {
                found.insert(path.clone(), fs::read(&path).unwrap());
            }
        }
    }
    found
}

/// A database that replicates, or did, keeps its logs: moving their points would start a log without a position in the
/// stream, and give up the logs kept for replicas. Its segments are written again all the same.
#[test]
fn the_logs_of_a_database_that_replicates_stay_as_they_are() {
    let database = first_format();
    let directory = database.path();
    let engine = Engine::open(directory).unwrap();
    engine
        .write("mem".parse().unwrap(), &Point::new(1, 2.0))
        .unwrap();
    drop(engine);
    fs::write(directory.join("REPLICATION"), b"as replication writes it").unwrap();
    let before = logs_and_more(directory);
    let found = plan_migration(directory, None, |_| 0, &["REPLICATION", "VOTES"]).unwrap();
    assert!(found.replicates);
    assert_eq!(found.logs.0, 1);
    assert_eq!(found.most_bytes(), found.segments[0].bytes);

    let mut steps = Vec::new();
    let options = EngineOptions::default();
    migrate(directory, options, &["REPLICATION", "VOTES"], |step| {
        steps.push(step);
    })
    .unwrap();
    assert!(
        matches!(&steps[..], [MigrationStep::Segment { points: 8, .. }]),
        "{steps:?}"
    );
    assert_eq!(logs_and_more(directory), before);
    let after = plan_migration(directory, None, |_| 0, &["REPLICATION"]).unwrap();
    assert!(after.is_done(), "{after:?}");
    assert_eq!(after.logs.0, 1);
}

/// Positions and kept logs say the same without the files of replication.
#[test]
fn a_log_with_a_position_or_kept_logs_keep_the_logs() {
    let database = tempdir().unwrap();
    let directory = database.path();
    let options = EngineOptions {
        replication: Some(ReplicationOptions {
            stream: [7; 16],
            term: (1, [8; 16]),
            start: 0,
            keep_log_bytes: 1 << 30,
        }),
        ..EngineOptions::default()
    };
    let engine = Engine::open_with_options(directory, options).unwrap();
    engine
        .write("cpu".parse().unwrap(), &Point::new(1, 2.0))
        .unwrap();
    engine.move_logs_to_segments().unwrap();
    engine
        .write("cpu".parse().unwrap(), &Point::new(2, 3.0))
        .unwrap();
    drop(engine);
    assert!(directory.join("kept-logs").exists());
    let before = logs_and_more(directory);
    assert!(plan(directory).replicates);
    let mut steps = Vec::new();
    migrate(directory, EngineOptions::default(), &[], |step| {
        steps.push(step);
    })
    .unwrap();
    assert!(steps.is_empty(), "{steps:?}");
    assert_eq!(logs_and_more(directory), before);

    // Only the position of a live log, after the kept ones are gone.
    fs::remove_dir_all(directory.join("kept-logs")).unwrap();
    assert!(plan(directory).replicates);
}
