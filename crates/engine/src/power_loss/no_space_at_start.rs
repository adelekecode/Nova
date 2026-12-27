//! Starts that find no space for one of the files that they make durable. Each synchronization of a start that has
//! something to write fails as on a full disk, one after the other, also those of the background thread until it rests
//! for the first time: once, or from then on until the start has gone on or refused. A start has to go on with all
//! points, or refuse for one of a few reasons, and after that everything goes on without another start.
//!
//! Only synchronizations fail, see [`nova_wal::no_space`]. A real full disk can also refuse to create or write a file;
//! the test of the real program on a full disk stands for those.

use std::{
    fmt::Write as _,
    fs,
    io::{Read as _, Seek as _, SeekFrom, Write as _},
    path::Path,
    thread,
    time::{Duration, Instant},
};

use nova_types::{Point, SeriesKey};
use nova_wal::no_space::{Fault, NoSpace};
use tempfile::{TempDir, tempdir};

use super::wait_until_idle;
use crate::{DiskLimits, Engine, EngineOptions, ReplicationOptions, checkpoint::tests::limits};

const SERIES: [&str; 3] = ["cpu", "mem.used", r#"cpu{host="web 1"}"#];
/// Enough for several segments of each series.
const POINTS: i64 = 12;

fn key(name: &str) -> SeriesKey {
    name.parse().unwrap()
}

fn options(replication: bool) -> EngineOptions {
    EngineOptions {
        limits: limits(4),
        // Writes are refused on a disk that is almost full, but no disk that runs tests is that full.
        disk: DiskLimits {
            warn_free_bytes: Some(2 << 20),
            min_free_bytes: Some(1 << 20),
        },
        replication: replication.then_some(ReplicationOptions {
            stream: [6; 16],
            term: (1, [2; 16]),
            start: 0,
            keep_log_bytes: 1 << 30,
        }),
        ..EngineOptions::default()
    }
}

fn write_all(engine: &Engine, timestamps: std::ops::Range<i64>) {
    for name in SERIES {
        for timestamp in timestamps.clone() {
            engine
                .write(key(name), &Point::new(timestamp, 1.0))
                .unwrap();
        }
    }
}

fn read_all(engine: &Engine) -> Vec<Vec<i64>> {
    SERIES
        .iter()
        .map(|name| {
            let points = engine.range(&key(name), i64::MIN, i64::MAX).unwrap();
            points.iter().map(|point| point.timestamp).collect()
        })
        .collect()
}

/// Returns the number of the newest log in a data directory.
fn newest_log(directory: &Path) -> u64 {
    let names = fs::read_dir(directory).unwrap().filter_map(|entry| {
        let name = entry.ok()?.file_name().into_string().ok()?;
        name.strip_prefix("nova-")?
            .strip_suffix(".wal")?
            .parse()
            .ok()
    });
    names.max().unwrap()
}

/// A database to start from, with points in segments and in the log.
struct Template {
    directory: TempDir,
    options: EngineOptions,
    /// The timestamps of each series.
    expected: Vec<Vec<i64>>,
}

impl Template {
    fn new(replication: bool) -> Self {
        let directory = tempdir().unwrap();
        let options = options(replication);
        let engine = Engine::open_with_options(directory.path(), options).unwrap();
        write_all(&engine, 1..POINTS + 1);
        wait_until_idle(&engine);
        write_all(&engine, POINTS + 1..POINTS + 3);
        engine.flush().unwrap();
        let expected = read_all(&engine);
        drop(engine);
        Self {
            directory,
            options,
            expected,
        }
    }

    /// Returns a directory with the same files.
    fn copy(&self) -> TempDir {
        let directory = tempdir().unwrap();
        copy_all(self.directory.path(), directory.path());
        directory
    }
}

fn copy_all(from: &Path, to: &Path) {
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            fs::create_dir(&target).unwrap();
            copy_all(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// What became of a start on a disk without space.
enum Outcome {
    /// Everything went on.
    Fine,
    /// The start refused, with this error.
    Refused(String),
    /// The start went on, but something is wrong.
    Wrong(String),
}

/// Starts in a copy of the template on a disk that has no space as `fault` says. Returns the outcome, what failed
/// first, and how many synchronizations needed space before the start was over.
fn start_once(template: &Template, fault: Fault) -> (Outcome, Option<String>, usize) {
    let directory = template.copy();
    let (no_space, watch) = NoSpace::watch(directory.path(), fault);
    let opened = Engine::open_with_options(directory.path(), template.options);
    // A full disk stays full until the start has gone on or refused.
    if matches!(fault, Fault::From(_)) {
        no_space.make_room();
    }
    let (outcome, count) = match opened {
        Err(error) => (Outcome::Refused(error.to_string()), no_space.count()),
        Ok(engine) => {
            // What the background thread does before it rests belongs to the start too, but not what the check does.
            wait_until_idle(&engine);
            no_space.stop();
            let count = no_space.count();
            (check(template, &engine), count)
        }
    };
    drop(watch);
    (outcome, all_failures(&no_space), count)
}

/// Checks that a start went on with all points, and that writes go on once there is space again, which there is by
/// now.
fn check(template: &Template, engine: &Engine) -> Outcome {
    let found = read_all(engine);
    if found != template.expected {
        return Outcome::Wrong(format!(
            "the points after the start are {found:?}, not {:?}",
            template.expected
        ));
    }
    let started = Instant::now();
    let timestamp = 1_000;
    loop {
        match engine.write(key(SERIES[0]), &Point::new(timestamp, 1.0)) {
            Ok(()) => break,
            Err(error) if started.elapsed() > Duration::from_secs(10) => {
                return Outcome::Wrong(format!("writes are still refused after 10 s: {error}"));
            }
            Err(_) => thread::sleep(Duration::from_millis(10)),
        }
    }
    let has_failure = || {
        let status = engine.status();
        status.checkpoint_failure.or(status.merge_failure)
    };
    while let Some(failure) = has_failure() {
        if started.elapsed() > Duration::from_secs(10) {
            return Outcome::Wrong(format!(
                "the background thread still fails after 10 s: {failure}"
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
    wait_until_idle(engine);
    if let Err(error) = engine.flush() {
        return Outcome::Wrong(format!("the log can't be synchronized: {error}"));
    }
    let mut expected = template.expected.clone();
    expected[0].push(timestamp);
    let found = read_all(engine);
    if found != expected {
        return Outcome::Wrong(format!("the points are {found:?}, not {expected:?}"));
    }
    Outcome::Fine
}

/// Starts with each synchronization failing as `fault` says, and returns what went wrong, one line each.
fn failures(replication: bool, fault: fn(usize) -> Fault) -> Vec<String> {
    let template = Template::new(replication);
    let (outcome, _, mut count) = start_once(&template, Fault::Never);
    assert!(matches!(outcome, Outcome::Fine), "a start without failures");
    let name = format!("{:?}", fault(0)).replace("(0)", "");
    let mut found = Vec::new();
    let mut number = 0;
    // A start can make more durable after a failure, or less.
    while number < count {
        let (outcome, failed, seen) = start_once(&template, fault(number));
        count = count.max(seen);
        let failed = failed.unwrap_or_else(|| format!("nothing (only {seen} this time)"));
        match outcome {
            Outcome::Fine => {}
            Outcome::Refused(error) => {
                found.push(format!(
                    "{name} #{number}: refused: {error}; failed: {failed}"
                ));
            }
            Outcome::Wrong(error) => {
                found.push(format!("{name} #{number}: {error}; failed: {failed}"));
            }
        }
        number += 1;
    }
    let mut text = format!(
        "replication {replication}, {name}: {count} synchronizations, {} went wrong",
        found.len()
    );
    for line in &found {
        let _ = write!(text, "\n  {line}");
    }
    println!("{text}");
    found
}

#[test]
fn a_start_without_replication_goes_on_without_space_for_a_file() {
    let found = failures(false, Fault::Once);
    assert!(found.is_empty(), "{found:#?}");
}

#[test]
fn a_start_without_replication_goes_on_after_the_disk_was_full() {
    let found = failures(false, Fault::From);
    assert!(found.is_empty(), "{found:#?}");
}

#[test]
fn a_primary_goes_on_without_space_for_a_file() {
    let found = failures(true, Fault::Once);
    assert!(found.is_empty(), "{found:#?}");
}

#[test]
fn a_primary_goes_on_after_the_disk_was_full() {
    let found = failures(true, Fault::From);
    assert!(found.is_empty(), "{found:#?}");
}

/// A start of a new term begins a new log. If the disk has no space for its name then, the start goes on all the same,
/// and writes wait until the new log exists, which the next write tries again: nothing may go into the log before under
/// the new term.
#[test]
fn a_start_of_a_new_term_goes_on_without_space_for_the_new_log() {
    let template = Template::new(true);
    let directory = template.copy();
    let mut options = options(true);
    let replication = options.replication.as_mut().unwrap();
    replication.term = (replication.term.0 + 1, replication.term.1);
    // The thread that synchronizes can try it again at any time after the start, so the log before is the template's.
    let before = newest_log(template.directory.path());
    let (no_space, watch) = NoSpace::watch(directory.path(), Fault::Never);
    no_space.fail_next_where(|what, callers| {
        what == "directory ."
            && callers
                .iter()
                .any(|name| name.ends_with("::start_positions"))
    });
    let engine = Engine::open_with_options(directory.path(), options)
        .unwrap_or_else(|error| panic!("refused: {error}; failed: {:?}", no_space.failed()));
    let failed = no_space.failed();
    assert!(
        failed.is_some(),
        "no synchronization failed: {:?}",
        no_space.seen()
    );
    let timestamp = 1_000;
    engine
        .write(key(SERIES[0]), &Point::new(timestamp, 1.0))
        .unwrap();
    // It went into the new log.
    assert!(engine.shared.lock_log().number > before);
    let mut expected = template.expected.clone();
    expected[0].push(timestamp);
    assert_eq!(read_all(&engine), expected);
    drop(engine);
    drop(watch);
    let engine = Engine::open_with_options(directory.path(), options).unwrap();
    assert_eq!(
        read_all(&engine),
        expected,
        "after the next start; failed: {failed:?}"
    );
}

/// A stop soon after a synchronization of the log failed for lack of space, once the disk has room again. Every point
/// that was confirmed is there at the next start, and the stop makes the log durable instead of saying that the log
/// before couldn't be synchronized: there is room for that now.
#[test]
fn a_stop_after_the_disk_was_full_makes_the_points_durable() {
    let template = Template::new(false);
    let directory = template.copy();
    let engine = Engine::open_with_options(directory.path(), template.options).unwrap();
    wait_until_idle(&engine);
    let (no_space, watch) = NoSpace::watch(directory.path(), Fault::Never);
    // The next synchronization fails, whoever asks for it.
    no_space.fail_next();
    let timestamp = 1_000;
    let written = engine.write(key(SERIES[0]), &Point::new(timestamp, 1.0));
    let flushed = engine.flush();
    let what = no_space.failed();
    // The disk has room again, and the server stops.
    let stopped = engine.flush();
    drop(engine);
    drop(watch);
    assert!(
        what.is_some(),
        "no synchronization failed: {:?}",
        no_space.seen()
    );
    let engine = Engine::open_with_options(directory.path(), template.options).unwrap();
    let mut expected = template.expected.clone();
    if written.is_ok() {
        expected[0].push(timestamp);
    }
    assert_eq!(
        read_all(&engine),
        expected,
        "after the next start; written: {written:?}, flushed: {flushed:?}, stopped: {stopped:?}, failed: {what:?}"
    );
    if let Err(error) = stopped {
        panic!(
            "the stop reports a past failure: {error}; written: {written:?}, flushed: {flushed:?}, failed: {what:?}"
        );
    }
}

/// A stop right after the first start with replication, in which one synchronization failed for lack of space. That
/// start begins a new log, so the one before has to be made durable too. Every point is there at the next start, and
/// the stop makes the logs durable instead of saying that the log before couldn't be synchronized: there is room again.
#[test]
fn a_stop_right_after_the_first_start_with_replication_makes_the_points_durable() {
    let template = Template::new(false);
    let options = options(true);
    let count = {
        let directory = template.copy();
        let (no_space, _watch) = NoSpace::watch(directory.path(), Fault::Never);
        let engine = Engine::open_with_options(directory.path(), options).unwrap();
        wait_until_idle(&engine);
        no_space.count()
    };
    let mut found = Vec::new();
    for number in 0..count {
        let directory = template.copy();
        let (no_space, watch) = NoSpace::watch(directory.path(), Fault::Once(number));
        // A start that refuses is started again once there is room, see the other tests.
        let Ok(engine) = Engine::open_with_options(directory.path(), options) else {
            continue;
        };
        // Only a failure before the stop is past. One of the stop itself is right to report.
        let what = no_space.failed();
        let stopped = engine.flush();
        no_space.stop();
        drop(engine);
        drop(watch);
        let engine = Engine::open_with_options(directory.path(), options).unwrap();
        let points = read_all(&engine);
        if points != template.expected {
            found.push(format!(
                "#{number}: the points after the next start are {points:?}; failed: {what:?}"
            ));
        }
        if let Err(error) = stopped
            && what.is_some()
        {
            found.push(format!(
                "#{number}: the stop reports a past failure: {error}; failed: {what:?}"
            ));
        }
    }
    assert!(found.is_empty(), "of {count}: {found:#?}");
}

/// Returns every synchronization that failed, in order, or nothing if none did. The first is often of the background
/// thread, and what refused comes later, while the disk stays full.
fn all_failures(no_space: &NoSpace) -> Option<String> {
    let failures = no_space.failures();
    (!failures.is_empty()).then(|| failures.join("; then "))
}

/// What a start finds of the last log.
#[derive(Clone, Copy, Debug)]
enum Last {
    /// The log as the template left it.
    AsItIs,
    /// The log with a torn end, which the start cuts.
    Torn,
    /// More points in the log than a segment in memory takes, so that the start moves some to disk on the way and begins
    /// a new log.
    Split,
}

/// Starts in a copy of the template on a disk that is full from the moment the start makes the last log durable, when
/// the background thread can already be at work, as in a slow start. From then on, everything needs space, as if all of
/// it had changed in the meantime. Returns the outcome once there is room again, and what failed.
fn start_full_from_replay(replication: bool, last: Last) -> (Outcome, Vec<String>) {
    let template = Template::new(replication);
    let directory = template.copy();
    let mut options = template.options;
    match last {
        Last::AsItIs => {}
        Last::Torn => {
            let name = format!("nova-{:020}.wal", newest_log(directory.path()));
            let mut log = fs::OpenOptions::new()
                .read(true)
                .append(true)
                .open(directory.path().join(name))
                .unwrap();
            // Part of a write that the system didn't keep in full.
            let mut end = [0; 20];
            log.seek(SeekFrom::End(-20)).unwrap();
            log.read_exact(&mut end).unwrap();
            log.write_all(&end).unwrap();
        }
        Last::Split => options.limits = limits(1),
    }
    let (no_space, watch) = NoSpace::watch(directory.path(), Fault::From(0));
    let starting = thread::current().id();
    let full = std::sync::Arc::clone(&no_space);
    let hook = crate::checkpoint::tests::hook(move |stage| {
        if matches!(stage, crate::checkpoint::Stage::LogSync) && thread::current().id() == starting
        {
            full.take_nothing_as_durable();
        }
        Ok(())
    });
    let opened = Engine::open_with_hook(directory.path(), options, hook);
    no_space.make_room();
    let outcome = match opened {
        Err(error) => Outcome::Refused(error.to_string()),
        Ok(engine) => check(&template, &engine),
    };
    drop(watch);
    (outcome, no_space.failures())
}

/// Asserts that starts with and without replication go on when `last` finds no space, and that `step` was among what
/// failed, so that the test didn't miss it.
fn assert_goes_on(last: Last, step: &str) {
    for replication in [false, true] {
        let (outcome, failures) = start_full_from_replay(replication, last);
        let case = format!("{last:?}, replication {replication}");
        match outcome {
            Outcome::Fine => {}
            Outcome::Refused(error) => panic!("{case}: refused: {error}; failed: {failures:#?}"),
            Outcome::Wrong(error) => panic!("{case}: {error}; failed: {failures:#?}"),
        }
        assert!(
            failures.iter().any(|failure| failure.contains(step)),
            "{case}: nothing of {step} failed: {failures:#?}"
        );
    }
}

/// The start can't make the last log durable. It goes on with it all the same, and before the next write is added, the
/// log is synchronized and a new one begins.
#[test]
fn a_start_goes_on_when_its_last_log_finds_no_space() {
    // How the type before it is written depends on the build.
    assert_goes_on(Last::AsItIs, "::replay");
}

/// The start can't make the cut of a torn last log durable. It goes on as with any last log that it couldn't make durable.
#[test]
fn a_start_goes_on_when_the_cut_of_its_torn_last_log_finds_no_space() {
    assert_goes_on(Last::Torn, "cut_log");
}

/// The start moves points to disk on the way, and can't begin the new log after the last one.
#[test]
fn a_start_that_splits_its_last_log_goes_on_without_space() {
    assert_goes_on(Last::Split, "replace_log");
}
