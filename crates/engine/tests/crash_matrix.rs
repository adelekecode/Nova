//! Recovers databases from logs that were cut short or damaged at every possible byte.
//!
//! A cut log stands for a crash partway through an append: every complete frame must survive. A
//! damaged log stands for storage corruption: opening it must fail without altering the file.

use std::{fs, path::Path};

use nova_engine::{Engine, EngineError, EngineLimits, MemoryLimits};
use nova_types::{Point, SeriesKey};
use tempfile::tempdir;

/// The visible points of each series in [`SERIES`].
type State = Vec<Vec<Point>>;

const SERIES: [&str; 3] = ["cpu", "mem.used", r#"cpu{host="web 1"}"#];

/// Opens an engine with segments so small that replaying the log moves most points to disk.
fn open_with_small_segments(directory: &Path) -> Result<Engine, EngineError> {
    let memory = MemoryLimits {
        segment_points: 2,
        ..MemoryLimits::default()
    };
    let limits = EngineLimits {
        memory,
        ..EngineLimits::default()
    };
    Engine::open_with_limits(directory, limits)
}

fn series(name: &str) -> SeriesKey {
    name.parse().unwrap()
}

fn state(engine: &Engine) -> State {
    SERIES
        .iter()
        .map(|name| engine.range(&series(name), i64::MIN, i64::MAX).unwrap())
        .collect()
}

/// Builds a log of single writes, batches, and an overwrite. Returns its bytes, along with the log
/// length and visible state after each operation, starting from an empty database.
fn build_log() -> (Vec<u8>, Vec<(usize, State)>) {
    let directory = tempdir().unwrap();
    let engine = Engine::open(directory.path()).unwrap();
    let mut checkpoints = vec![(0, state(&engine))];
    let operations: [&[(&str, i64, f64)]; 7] = [
        &[("cpu", 100, 1.5)],
        &[("cpu", 200, 2.5), ("mem.used", 100, 80.0)],
        &[("cpu", 100, 9.5)],
        &[("mem.used", 50, 70.0), ("cpu", 200, 8.5), ("cpu", 300, 3.5)],
        &[("mem.used", 200, 90.0)],
        &[(r#"cpu{host="web 1"}"#, 100, 4.5)],
        &[("cpu", 400, 5.5), (r#"cpu{host="web 1"}"#, 100, 6.5)],
    ];

    for operation in operations {
        if let [(name, timestamp, value)] = *operation {
            engine
                .write(series(name), &Point::new(timestamp, value))
                .unwrap();
        } else {
            engine
                .write_batch(
                    operation.iter().map(|&(name, timestamp, value)| {
                        (series(name), Point::new(timestamp, value))
                    }),
                )
                .unwrap();
        }
        let len = fs::read(engine.wal_path()).unwrap().len();
        checkpoints.push((len, state(&engine)));
    }

    (fs::read(engine.wal_path()).unwrap(), checkpoints)
}

fn open_with_log(directory: &Path, log: &[u8]) -> Result<Engine, EngineError> {
    fs::write(directory.join("nova.wal"), log).unwrap();
    Engine::open(directory)
}

#[test]
fn log_cut_at_every_byte_recovers_all_complete_writes() {
    let (log, checkpoints) = build_log();

    for cut in 0..=log.len() {
        let directory = tempdir().unwrap();
        let (complete_len, expected) = checkpoints.iter().rfind(|(len, _)| *len <= cut).unwrap();

        let engine = open_with_log(directory.path(), &log[..cut])
            .unwrap_or_else(|error| panic!("cut at {cut}: {error}"));
        assert_eq!(&state(&engine), expected, "cut at {cut}");
        assert_eq!(
            fs::read(engine.wal_path()).unwrap(),
            log[..*complete_len],
            "cut at {cut}"
        );

        let small = tempdir().unwrap();
        fs::write(small.path().join("nova.wal"), &log[..cut]).unwrap();
        for _ in 0..2 {
            let engine = open_with_small_segments(small.path()).unwrap();
            assert_eq!(&state(&engine), expected, "cut at {cut}");
        }

        // The recovered log must accept writes that survive the next restart too.
        engine.write(series("cpu"), &Point::new(999, 1.0)).unwrap();
        let after_write = state(&engine);
        drop(engine);
        let reopened = Engine::open(directory.path()).unwrap();
        assert_eq!(state(&reopened), after_write, "cut at {cut}");
    }
}

#[test]
fn log_damaged_at_any_bit_is_refused_and_left_untouched() {
    let (log, _) = build_log();
    let directory = tempdir().unwrap();
    let mut undetected = Vec::new();

    for byte in 0..log.len() {
        for bit in 0..8 {
            let mut damaged = log.clone();
            damaged[byte] ^= 1 << bit;
            let refused = match open_with_log(directory.path(), &damaged) {
                Ok(_) => false,
                Err(error) => error.code() == "CORRUPT",
            };
            let untouched = fs::read(directory.path().join("nova.wal")).unwrap() == damaged;
            if !(refused && untouched) {
                undetected.push((byte, bit));
            }
        }
    }

    assert!(
        undetected.is_empty(),
        "damage accepted or log altered at (byte, bit): {undetected:?}"
    );
}
