//! Recovers databases from logs that were cut short or damaged at every possible byte.
//!
//! A cut log stands for a crash partway through an append: every complete frame must survive. A
//! damaged log stands for storage corruption: the database must start with every intact write, and
//! keep the damaged log as it is unless the damage is after its last synchronization.

use std::{fs, path::Path};

use nova_engine::{Engine, EngineError, EngineLimits, MemoryLimits};
use nova_types::{Point, SeriesKey};
use nova_wal::{Wal, to_earlier_format};
use tempfile::tempdir;

/// The length of a mark in a log, with its header.
const MARK_FRAME_BYTES: usize = 12 + 19;

/// Bytes of a log without writes. Only a complete one gets its name, so no crash leaves less.
const EMPTY: usize = 4108;

/// The visible points of each series in [`SERIES`].
type State = Vec<Vec<Point>>;

const SERIES: [&str; 3] = ["cpu", "mem.used", r#"cpu{host="web 1"}"#];

const OPERATIONS: [&[(&str, i64, f64)]; 7] = [
    &[("cpu", 100, 1.5)],
    &[("cpu", 200, 2.5), ("mem.used", 100, 80.0)],
    &[("cpu", 100, 9.5)],
    &[("mem.used", 50, 70.0), ("cpu", 200, 8.5), ("cpu", 300, 3.5)],
    &[("mem.used", 200, 90.0)],
    &[(r#"cpu{host="web 1"}"#, 100, 4.5)],
    &[("cpu", 400, 5.5), (r#"cpu{host="web 1"}"#, 100, 6.5)],
];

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

/// Returns the log and the lengths of it as an earlier version of Nova would have written them, which had no marks.
fn earlier(log: &[u8], checkpoints: &[(usize, State)]) -> (Vec<u8>, Vec<(usize, State)>) {
    let checkpoints = checkpoints.iter().cloned();
    let checkpoints = checkpoints.map(|(len, state)| (to_earlier_format(&log[..len]).len(), state));
    (to_earlier_format(log), checkpoints.collect())
}

/// Builds a log of single writes, batches, and an overwrite. Returns its bytes, along with the log
/// length and visible state after each operation, starting from an empty database.
fn build_log() -> (Vec<u8>, Vec<(usize, State)>) {
    let directory = tempdir().unwrap();
    let engine = Engine::open(directory.path()).unwrap();
    let mut checkpoints = vec![(EMPTY, state(&engine))];
    for operation in OPERATIONS {
        apply(&engine, operation);
        let len = fs::read(engine.wal_path()).unwrap().len();
        checkpoints.push((len, state(&engine)));
    }

    (fs::read(engine.wal_path()).unwrap(), checkpoints)
}

fn apply(engine: &Engine, operation: &[(&str, i64, f64)]) {
    if let [(name, timestamp, value)] = *operation {
        engine
            .write(series(name), &Point::new(timestamp, value))
            .unwrap();
    } else {
        engine
            .write_batch(
                operation
                    .iter()
                    .map(|&(name, timestamp, value)| (series(name), Point::new(timestamp, value))),
            )
            .unwrap();
    }
}

/// The state after all operations but one. Damage in that one may lose it, and nothing else.
fn without(left_out: Option<usize>) -> State {
    let directory = tempdir().unwrap();
    let engine = Engine::open(directory.path()).unwrap();
    for (number, operation) in OPERATIONS.iter().enumerate() {
        if Some(number) != left_out {
            apply(&engine, operation);
        }
    }
    state(&engine)
}

fn open_with_log(directory: &Path, log: &[u8]) -> Result<Engine, EngineError> {
    fs::write(directory.join("nova.wal"), log).unwrap();
    Engine::open(directory)
}

/// Returns the log that a start kept, if it is still there. Soon after the start, its points are moved to a segment in
/// the background. Then the log is renamed, and `nova.wal` becomes a marker that says it was moved.
fn kept_log(directory: &Path) -> Option<Vec<u8>> {
    let active = directory.join("nova.wal");
    let found = fs::read(&active);
    // Asked after reading, so that a log moved in between is read under its new name. Neither is there for a moment,
    // after the log was renamed and before the marker is written.
    let is_moved = Wal::is_moved(&active).unwrap_or(true);
    if is_moved {
        fs::read(directory.join("nova.wal.damaged-1")).ok()
    } else {
        found.ok()
    }
}

#[test]
fn log_cut_at_every_byte_recovers_all_complete_writes() {
    let (log, checkpoints) = build_log();
    check_cuts(EMPTY, &log, &checkpoints, true);
    let (log, checkpoints) = earlier(&log, &checkpoints);
    check_cuts(0, &log, &checkpoints, false);
}

fn check_cuts(start: usize, log: &[u8], checkpoints: &[(usize, State)], goes_on: bool) {
    for cut in start..=log.len() {
        let directory = tempdir().unwrap();
        let (complete_len, expected) = checkpoints.iter().rfind(|(len, _)| *len <= cut).unwrap();

        let engine = open_with_log(directory.path(), &log[..cut])
            .unwrap_or_else(|error| panic!("cut at {cut}: {error}"));
        assert_eq!(&state(&engine), expected, "cut at {cut}");
        let active = fs::read(engine.wal_path()).unwrap();
        if goes_on {
            // After the complete writes, the mark in front of the unfinished one can be left, and a start notes in
            // another that what it found is synchronized.
            let (found, marked) = active.split_at(*complete_len);
            assert_eq!(found, &log[..*complete_len], "cut at {cut}");
            assert!(
                [0, MARK_FRAME_BYTES, 2 * MARK_FRAME_BYTES].contains(&marked.len()),
                "cut at {cut}"
            );
        } else {
            assert_eq!(active.len(), EMPTY, "cut at {cut}");
        }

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
fn a_log_damaged_at_any_bit_starts_with_every_other_write() {
    let (log, checkpoints) = build_log();
    let ends: Vec<usize> = checkpoints.iter().map(|(len, _)| *len).collect();
    // Nearly all of the start are zeros that look the same.
    check_damage(
        &log,
        &ends,
        (0..30).chain(2000..2002).chain(4090..log.len()),
    );
    let (log, checkpoints) = earlier(&log, &checkpoints);
    let ends: Vec<usize> = checkpoints.iter().map(|(len, _)| *len).collect();
    check_damage(&log, &ends, 0..log.len());
}

/// A crash never leaves such a log, but a copy can be cut short. Nothing in it can be read then.
#[test]
fn a_log_that_was_cut_in_its_start_is_kept_as_it_is() {
    let (log, _) = build_log();
    for cut in [1, 12, 13, 14, 24, 100, 4095, 4096, EMPTY - 1] {
        let directory = tempdir().unwrap();
        let engine = open_with_log(directory.path(), &log[..cut])
            .unwrap_or_else(|error| panic!("cut at {cut}: {error}"));
        assert!(state(&engine).iter().all(Vec::is_empty), "cut at {cut}");
        // That is how long it takes to see that it's a start.
        if cut >= 14 {
            let found = kept_log(directory.path());
            assert_eq!(found.as_deref(), Some(&log[..cut]), "cut at {cut}");
            assert_eq!(engine.status().damaged_logs.len(), 1, "cut at {cut}");
        }
    }
}

/// `ends` are the lengths of the log after each operation, starting with none.
fn check_damage(log: &[u8], ends: &[usize], bytes: impl Iterator<Item = usize>) {
    let full = without(None);
    let without: Vec<State> = (0..OPERATIONS.len())
        .map(|number| without(Some(number)))
        .collect();
    let mut wrong = Vec::new();

    for byte in bytes {
        // The operation whose bytes these are, together with a mark in front of them.
        let operation = ends
            .iter()
            .position(|end| byte < *end)
            .and_then(|after| after.checked_sub(1));
        // Each start takes a while, so one bit per byte. Over all bytes, it is each bit of a byte.
        for bit in [byte % 8] {
            let directory = tempdir().unwrap();
            let mut damaged = log.to_vec();
            damaged[byte] ^= 1 << bit;
            let engine = match open_with_log(directory.path(), &damaged) {
                Ok(engine) => engine,
                Err(error) => {
                    wrong.push(format!("({byte}, {bit}): {error}"));
                    continue;
                }
            };
            let found = state(&engine);
            let lost = found != full;
            if lost && operation.is_none_or(|operation| found != without[operation]) {
                wrong.push(format!(
                    "({byte}, {bit}): more is missing, or something new is there"
                ));
            }
            // The log is kept as it is, or cut where the damage is, with a mark after it.
            let Some(after) = kept_log(directory.path()) else {
                wrong.push(format!("({byte}, {bit}): the log is gone"));
                continue;
            };
            let kept = [0, MARK_FRAME_BYTES].into_iter().find_map(|marks| {
                let kept = after.len().checked_sub(marks)?;
                (kept <= damaged.len() && after[..kept] == damaged[..kept]).then_some(kept)
            });
            let Some(kept) = kept else {
                wrong.push(format!("({byte}, {bit}): the log was changed"));
                continue;
            };
            // What is missing is said, unless it was never synchronized.
            let said = !engine.status().damaged_logs.is_empty();
            if lost && !said && kept == damaged.len() {
                wrong.push(format!(
                    "({byte}, {bit}): writes are missing, and nothing says so"
                ));
            }
        }
    }

    assert!(wrong.is_empty(), "{} wrong: {wrong:#?}", wrong.len());
}
