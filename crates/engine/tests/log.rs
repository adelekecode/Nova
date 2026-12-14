//! What the engine logs in the background. The logger is for the whole process, so this is the only test here.

use std::{
    fs::{self, File},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use nova_engine::{Engine, EngineLimits};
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
    let started = Instant::now();
    let log = loop {
        let log = fs::read_to_string(&path).unwrap();
        if log.contains("merged segments") {
            break log;
        }
        assert!(started.elapsed() < Duration::from_secs(60), "{log}");
        thread::sleep(Duration::from_millis(5));
    };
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
}
