//! What the engine logs in the background. The logger is for the whole process, so this is the only test here.

use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use nova_engine::{Engine, EngineLimits, EngineOptions};
use nova_types::Point;
use tempfile::tempdir;

/// `scripts/slow_disk.sh` saves these lines, to compare them with the waits of clients.
#[test]
fn segments_and_merges_are_logged_with_their_size_and_time() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("log.txt");
    tracing_subscriber::fmt()
        .with_max_level(tracing_subscriber::filter::LevelFilter::DEBUG)
        .with_ansi(false)
        .with_writer(Arc::new(File::create(&path).unwrap()))
        .init();

    let mut limits = EngineLimits::default();
    limits.memory.segment_points = 100;
    let engine = Engine::open_with_limits(directory.path().join("data"), limits).unwrap();
    for start in 0..10 {
        let points = (start * 100..(start + 1) * 100)
            .map(|time| ("cpu".parse().unwrap(), Point::new(time, 1.0)));
        engine.write_batch(points).unwrap();
    }
    // Merging waits while segments are written.
    let log = wait_for(&path, "merged segments", 1);
    let line = |message| log.lines().find(|line| line.contains(message)).unwrap();
    for (message, fields) in [
        (
            "wrote a segment",
            &["points=100", "bytes=", "waited=", "took="][..],
        ),
        ("merged segments", &["bytes=", "inputs=", "took="]),
    ] {
        let line = line(message);
        for field in fields {
            assert!(line.contains(field), "{field} is missing in {line}");
        }
    }

    drop(engine);
    copies_of_indexes_are_logged(&directory.path().join("copies"), &path);
}

/// Waits until the log has so many lines with `message`, and returns it.
fn wait_for(path: &Path, message: &str, count: usize) -> String {
    let started = Instant::now();
    loop {
        let log = fs::read_to_string(path).unwrap();
        if log.matches(message).count() >= count {
            return log;
        }
        assert!(started.elapsed() < Duration::from_secs(60), "{log}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// Returns the copies of the indexes of a database's segments, in order.
fn copies(data: &Path) -> Vec<PathBuf> {
    let files = fs::read_dir(data.join("segments")).into_iter().flatten();
    let mut copies: Vec<_> = files
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|kind| kind == "index"))
        .collect();
    copies.sort();
    copies
}

/// What a start finds wrong with the copies of indexes: one that is written again, two that can't be, of which only one
/// brings a warning, and those that a disk has no room for.
fn copies_of_indexes_are_logged(data: &Path, path: &Path) {
    let mut limits = EngineLimits::default();
    limits.memory.segment_points = 100;
    let engine = Engine::open_with_limits(data, limits).unwrap();
    // So few aren't merged.
    for start in 0..3 {
        let points = (start * 100..(start + 1) * 100)
            .map(|time| ("cpu".parse().unwrap(), Point::new(time, 1.0)));
        engine.write_batch(points).unwrap();
    }
    let started = Instant::now();
    while copies(data).len() < 3 {
        assert!(started.elapsed() < Duration::from_secs(60));
        thread::sleep(Duration::from_millis(5));
    }
    drop(engine);
    let found = copies(data);
    fs::write(&found[0], "damaged").unwrap();
    for copy in &found[1..] {
        // No file can take the place of a folder with something in it.
        fs::remove_file(copy).unwrap();
        fs::create_dir(copy).unwrap();
        fs::write(copy.join("file"), "").unwrap();
    }

    let engine = Engine::open_with_limits(data, limits).unwrap();
    let failed = "failed to check the copy of an index or to write it again";
    wait_for(path, failed, 2);
    let repaired = "the copy of a segment's index was of no use";
    let log = wait_for(path, repaired, 1);
    drop(engine);
    let warnings = |message: &str| {
        let lines = log.lines().filter(|line| line.contains(message));
        lines.filter(|line| line.contains("WARN")).count()
    };
    assert_eq!(warnings(failed), 1, "{log}");
    assert_eq!(warnings(repaired), 1, "{log}");
    let line = log.lines().find(|line| line.contains(repaired)).unwrap();
    let segment = found[0].with_extension("seg");
    for field in [
        segment.file_name().unwrap().to_str().unwrap(),
        "fault=it is damaged, or of another segment",
    ] {
        assert!(line.contains(field), "{field} is missing in {line}");
    }

    // More than any disk has.
    let mut options = EngineOptions {
        limits,
        ..EngineOptions::default()
    };
    options.disk.min_free_bytes = Some(1 << 60);
    let engine = Engine::open_with_options(data, options).unwrap();
    wait_for(path, "the disk has no room for the copy", 2);
    drop(engine);
}
