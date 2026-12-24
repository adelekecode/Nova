//! `migrate` killed at every step, and at moments in between: the database opens as it is with every point, and
//! running `migrate` again finishes the work with every point too.
//!
//! The work runs in a child process, this test binary started again, which the test kills with `SIGKILL`: either right
//! after a step ended, which the child reports and then waits, or after a delay, which can fall inside a step. Every
//! database that a kill left is opened twice: as it is, the way an earlier build would, and after `migrate` ran again.

use std::{
    env, fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use nova_engine::{Engine, EngineOptions, NEWEST_SEGMENT_VERSION, migrate, plan_migration};
use nova_types::Point;
use tempfile::{TempDir, tempdir};

/// Set in the child: the database that it migrates.
const DIRECTORY: &str = "NOVA_MIGRATE_KILLS_DIRECTORY";
/// Set in the child: after how many steps it waits to be killed. Without it, it runs to the end.
const WAIT_AFTER: &str = "NOVA_MIGRATE_KILLS_WAIT_AFTER";
/// What the child prints after each step, and before it waits.
const STEP: &str = "STEP";
const WAITING: &str = "WAITING";
const DONE: &str = "DONE";
/// What the harness of the child prints before the test begins.
const RUNNING: &str = "running 1 test";

/// The series of the golden segment, and those that only the logs have.
const SERIES: [&str; 4] = [
    "cpu.usage",
    r#"cpu.usage{host="web-01",region="lagos"}"#,
    "mem",
    r#"disk{mount="/var",host="b"}"#,
];

/// A database with a segment in the first format, from the golden files of the storage, points in logs, and a deletion
/// of a point in that segment, so that `migrate` notes what is needed, moves the logs, and writes the segment again
/// without the deleted point.
fn old_database() -> TempDir {
    let directory = tempdir().unwrap();
    let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("../storage/tests/golden/v1");
    let segments = directory.path().join("segments");
    fs::create_dir(&segments).unwrap();
    for entry in fs::read_dir(golden).unwrap() {
        let path = entry.unwrap().path();
        fs::copy(&path, segments.join(path.file_name().unwrap())).unwrap();
    }
    let engine = Engine::open(directory.path()).unwrap();
    let golden_points = engine
        .range(&SERIES[0].parse().unwrap(), i64::MIN, i64::MAX)
        .unwrap();
    let deleted = golden_points[1].timestamp;
    engine
        .delete_series(SERIES[0].parse().unwrap(), deleted, deleted)
        .unwrap();
    let later = golden_points.last().unwrap().timestamp + 1_000;
    for (index, series) in (0_u32..).zip(SERIES) {
        for step in 0_u32..40 {
            let point = Point::new(
                later + i64::from(step) * 1_000,
                f64::from(index * 100 + step),
            );
            engine.write(series.parse().unwrap(), &point).unwrap();
        }
    }
    drop(engine);
    directory
}

/// Every point of every series, as text, so that NaN equals itself.
fn points(directory: &Path) -> Vec<String> {
    let engine = Engine::open(directory).unwrap_or_else(|error| panic!("{error}"));
    let found = SERIES.iter().flat_map(|series| {
        let points = engine
            .range(&series.parse().unwrap(), i64::MIN, i64::MAX)
            .unwrap();
        points
            .into_iter()
            .map(move |point| format!("{series} {} {:x}", point.timestamp, point.value.to_bits()))
    });
    found.collect()
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// Starts this test binary again to migrate `directory`, waiting after `wait_after` steps if given.
fn start_child(directory: &Path, wait_after: Option<usize>) -> Child {
    let mut command = Command::new(env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "child",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(DIRECTORY, directory)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(steps) = wait_after {
        command.env(WAIT_AFTER, steps.to_string());
    }
    command.spawn().unwrap()
}

/// Reads what the child prints until `until` or its end. Returns the lines.
fn read_until(child: &mut Child, until: &str) -> Vec<String> {
    let reader = BufReader::new(child.stdout.as_mut().unwrap());
    let mut lines = Vec::new();
    for line in reader.lines() {
        let line = line.unwrap();
        let is_end = line.contains(until);
        lines.push(line);
        if is_end {
            break;
        }
    }
    lines
}

/// Opens what a kill left as it is, then migrates it to the end and opens it again. Both must have every point.
fn check_both_ways(killed: &Path, expected: &[String], when: &str) {
    let places = tempdir().unwrap();
    let (as_it_is, migrated) = (
        places.path().join("as-it-is"),
        places.path().join("migrated"),
    );
    copy_tree(killed, &as_it_is);
    copy_tree(killed, &migrated);
    assert_eq!(points(&as_it_is), expected, "{when}, opened as it is");
    migrate(&migrated, EngineOptions::default(), &[], |_| {})
        .unwrap_or_else(|error| panic!("{when}, migrated again: {error}"));
    let plan = plan_migration(&migrated, None, |_| 0, &[]).unwrap();
    assert!(plan.is_done(), "{when}: {plan:?}");
    assert!(
        plan.segments
            .iter()
            .all(|segment| segment.version == NEWEST_SEGMENT_VERSION),
        "{when}: {plan:?}"
    );
    assert_eq!(points(&migrated), expected, "{when}, migrated again");
}

/// The child: migrates the database that the parent named, and reports each step.
#[test]
#[ignore = "runs only as the child of `migrate_killed_at_every_step_loses_nothing`"]
fn child() {
    let directory = PathBuf::from(env::var_os(DIRECTORY).expect("started by the parent"));
    let wait_after: Option<usize> = env::var(WAIT_AFTER).ok().map(|text| text.parse().unwrap());
    let mut steps = 0;
    migrate(&directory, EngineOptions::default(), &[], |step| {
        steps += 1;
        println!("{STEP} {steps} {step:?}");
        if wait_after == Some(steps) {
            println!("{WAITING}");
            // Until the parent kills it.
            loop {
                thread::sleep(Duration::from_secs(1));
            }
        }
    })
    .unwrap();
    println!("{DONE}");
}

#[test]
fn migrate_killed_at_every_step_loses_nothing() {
    let original = old_database();
    let plan = plan_migration(original.path(), None, |_| 0, &[]).unwrap();
    assert!(
        plan.segments.iter().any(|segment| segment.version == 1) && plan.logs.0 > 0,
        "the database has nothing old to migrate: {plan:?}"
    );
    let copy = tempdir().unwrap();
    copy_tree(original.path(), copy.path());
    let expected = points(copy.path());
    assert_eq!(expected.len(), 6 - 1 + SERIES.len() * 40, "{expected:?}");

    // A whole run, to count the steps and to see how long the work takes once the harness of the child runs.
    let whole = tempdir().unwrap();
    copy_tree(original.path(), whole.path());
    let mut child = start_child(whole.path(), None);
    let mut lines = read_until(&mut child, RUNNING);
    let started = Instant::now();
    lines.extend(read_until(&mut child, DONE));
    let took = started.elapsed();
    assert!(child.wait().unwrap().success(), "{lines:?}");
    // The first line of a step can follow what the harness prints.
    let steps = lines.iter().filter(|line| line.contains(STEP)).count();
    // NEEDS is noted, the logs are moved, and the segment is written again.
    assert!(steps >= 2, "{lines:?}");
    check_both_ways(whole.path(), &expected, "after a whole run");

    // Killed right after each step.
    for wait_after in 1..=steps {
        let killed = tempdir().unwrap();
        copy_tree(original.path(), killed.path());
        let mut child = start_child(killed.path(), Some(wait_after));
        let lines = read_until(&mut child, WAITING);
        assert_eq!(lines.last().map(String::as_str), Some(WAITING), "{lines:?}");
        child.kill().unwrap();
        child.wait().unwrap();
        check_both_ways(
            killed.path(),
            &expected,
            &format!("killed after step {wait_after}"),
        );
    }

    // Killed after delays spread over the work, so that most fall inside a step. How many steps had ended is noted.
    let rounds: u32 = 40;
    let mut reached = vec![0; steps + 2];
    for round in 0..rounds {
        let killed = tempdir().unwrap();
        copy_tree(original.path(), killed.path());
        let delay = took * round / rounds;
        let mut child = start_child(killed.path(), None);
        read_until(&mut child, RUNNING);
        thread::sleep(delay);
        let _ = child.kill();
        let rest = read_until(&mut child, DONE);
        child.wait().unwrap();
        let ended = rest.iter().filter(|line| line.contains(STEP)).count();
        let finished = rest.iter().any(|line| line.contains(DONE));
        reached[if finished { steps + 1 } else { ended }] += 1;
        check_both_ways(killed.path(), &expected, &format!("killed after {delay:?}"));
    }
    eprintln!(
        "kills by the number of steps that had ended, the last for a finished run: {reached:?}"
    );
}
