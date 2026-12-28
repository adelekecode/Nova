use std::{
    collections::BTreeMap,
    fs, io,
    path::Path,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use nova_storage::{MAX_BLOCK_POINTS, SegmentStore};
use nova_types::{Point, Retention, STALE_MARKER, SeriesKey};
use proptest::{collection::vec, prelude::*, sample::select};
use tempfile::{TempDir, tempdir};

use super::{
    MAX_ROLLUPS, Rollup, RollupFunctions, RollupRule, RollupStatus, late::tests::check_model,
    roller::SEGMENTS_PER_ROUND, round::Halt,
};
use crate::{
    Durability, Engine, EngineError, EngineLimits, EngineOptions, IndexLimits, LimitFile, Origin,
    PreparedWrite, RestoreOptions, Shared,
    checkpoint::{
        Stage,
        tests::{copy_at_one_moment, remove_both},
    },
    disk::tests::LIMITS,
    find_missing,
    merge_policy::FAN_OUT,
    retention::tests::{
        DAY, HOUR, START, Setup, files, key, key_selector, let_it_run, read, wait_until, write,
    },
};

pub(super) const MINUTE: i64 = 60_000;
const ALL: (i64, i64) = (i64::MIN, i64::MAX);

pub(super) fn rollup(selector: &str, width_ms: i64) -> Rollup {
    let selector = key_selector(selector);
    Rollup {
        name: Rollup::default_name(&selector.metric, width_ms),
        selector,
        width_ms,
        functions: RollupFunctions::ALL,
        retention: Retention::FOREVER,
        output: super::RollupOutput::Named,
    }
}

pub(super) fn forever() -> Setup {
    Setup {
        retention: "forever",
        ..Setup::default()
    }
}

/// Waits until the rollups have everything that they can have now.
pub(super) fn roll(engine: &Engine) {
    // Values take the same way as other writes, which can lead to more segments and merges.
    for _ in 0..3 {
        let_it_run(engine);
        let signals = &engine.shared.rollup_signals;
        signals.request();
        wait_until("the rollups", || signals.is_idle());
    }
}

/// Lets enough time pass for all points to move to disk, and then to the rollups.
pub(super) fn settle(setup: &Setup, engine: &Engine) {
    let_it_run(engine);
    setup.clock.advance(10 * MINUTE);
    roll(engine);
}

pub(super) fn write_values(
    engine: &Engine,
    series: &str,
    points: impl IntoIterator<Item = (i64, f64)>,
) {
    let points = points.into_iter();
    let points = points.map(|(time, value)| (key(series), Point::new(time, value)));
    engine.write_batch(points.collect::<Vec<_>>()).unwrap();
}

fn values(engine: &Engine, series: &str) -> Vec<(i64, f64)> {
    let points = engine.range(&key(series), ALL.0, ALL.1).unwrap();
    let points = points.iter().map(|point| (point.timestamp, point.value));
    points.collect()
}

/// Returns all four values for each period of `cpu:1m` with some labels.
fn minutes(engine: &Engine, labels: &str) -> Vec<(i64, [f64; 4])> {
    let of = |function| values(engine, &format!("cpu:1m:{function}{labels}"));
    let (min, max, sum, count) = (of("min"), of("max"), of("sum"), of("count"));
    assert!(
        [&max, &sum, &count]
            .iter()
            .all(|other| other.len() == min.len())
    );
    let periods = min.iter().zip(max).zip(sum).zip(count);
    periods
        .map(|(((min, max), sum), count)| {
            assert!([max.0, sum.0, count.0].iter().all(|time| *time == min.0));
            (min.0, [min.1, max.1, sum.1, count.1])
        })
        .collect()
}

fn status(engine: &Engine) -> RollupStatus {
    let mut rollups = engine.rollups();
    assert_eq!(rollups.len(), 1);
    rollups.remove(0)
}

#[test]
fn periods_are_aligned_to_zero_and_never_leave_the_possible_times() {
    let rule = RollupRule::new(rollup("cpu", MINUTE), 0).unwrap();
    for (time, start, end) in [
        (0, 0, MINUTE - 1),
        (MINUTE - 1, 0, MINUTE - 1),
        (MINUTE, MINUTE, 2 * MINUTE - 1),
        (-1, -MINUTE, -1),
        (-MINUTE, -MINUTE, -1),
    ] {
        assert_eq!((rule.period(time), rule.period_end(time)), (start, end));
        let whole = if time == start { start } else { end + 1 };
        assert_eq!(rule.first_whole_period(time), whole);
    }
    assert_eq!(rule.period(i64::MIN), i64::MIN);
    assert_eq!(rule.period_end(i64::MAX), i64::MAX);
    assert_eq!(rule.first_whole_period(i64::MIN), i64::MIN);
}

#[test]
fn values_are_those_of_whole_periods() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let engine = setup.open(directory.path());
    // Some points are there before the rollup.
    write_values(&engine, "cpu", [(START, 3.0), (START + 10, 5.0)]);
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    assert!(minutes(&engine, "").is_empty());
    write_values(&engine, "cpu", [(START + 20, 1.0), (START + MINUTE, 7.0)]);
    let late = START + 2 * MINUTE;
    write_values(&engine, r#"cpu{host="a"}"#, [(START + 1, 2.0), (late, 4.0)]);
    write_values(&engine, "other", [(START + 9, 1.0), (late + MINUTE, 1.0)]);
    settle(&setup, &engine);

    let first = (START, [1.0, 5.0, 9.0, 3.0]);
    let second = (START + MINUTE, [7.0, 7.0, 7.0, 1.0]);
    assert_eq!(minutes(&engine, ""), [first, second]);
    let labeled = [(START, [2.0, 2.0, 2.0, 1.0]), (late, [4.0, 4.0, 4.0, 1.0])];
    assert_eq!(minutes(&engine, r#"{host="a"}"#), labeled);
    assert!(read(&engine, "other:1m:min").is_empty());
    let status = status(&engine);
    assert_eq!((status.frozen, status.waiting_segments), (None, 0));
    assert_eq!(status.complete, Some(setup.clock.now().wall));
    assert_eq!(engine.status().rollup_failure, None);
}

#[test]
fn a_period_is_hidden_until_it_is_complete() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let engine = setup.open(directory.path());
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    write_values(&engine, "cpu", [(START, 1.0), (START + MINUTE, 1.0)]);
    settle(&setup, &engine);
    // Nobody knows whether the last one has ended, because nothing is newer.
    assert_eq!(minutes(&engine, "").len(), 1);
    assert!(engine.point_count() >= 2 + 2 * 4);
    write(&engine, "other", [START + 2 * MINUTE]);
    settle(&setup, &engine);
    assert_eq!(minutes(&engine, "").len(), 2);
}

/// The background thread moves a rollup's points to disk once they have been in memory for long, counted from when it
/// first saw them. That holds also if a write held the log's lock then, which on a busy machine it can at every look.
#[test]
fn points_move_to_disk_for_a_rollup_although_the_log_was_busy_when_they_arrived() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let engine = setup.open(directory.path());
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    write_values(&engine, "cpu", [(START, 1.0), (START + MINUTE, 1.0)]);
    let log = engine.shared.lock_log();
    let_it_run(&engine);
    setup.clock.advance(10 * MINUTE);
    drop(log);
    roll(&engine);
    assert_ne!(
        engine.disk_segment_count(),
        0,
        "the points stayed in memory"
    );
    assert_eq!(minutes(&engine, "").len(), 1);
}

/// Points that are due to move to disk while a write holds the log move with the next write that holds it, so that a log
/// that is busy at every look can't keep them in memory.
#[test]
fn the_next_write_moves_points_that_are_due_while_the_log_is_busy() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let engine = setup.open(directory.path());
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    write_values(&engine, "cpu", [(START, 1.0), (START + MINUTE, 1.0)]);
    let_it_run(&engine);
    let mut log = engine.shared.lock_log();
    setup.clock.advance(10 * MINUTE);
    wait_until("a look while the log is busy", || {
        engine.shared.is_move_wanted(&log)
    });
    let number = log.number;
    // A series that the rollup doesn't read, so that its periods stay as they are.
    let write = PreparedWrite::batch([(key("other"), Point::new(START, 1.0))]).unwrap();
    let stored = engine
        .shared
        .store_writes(&mut log, vec![write], Origin::Client);
    assert!(stored.unwrap().iter().all(Result::is_ok));
    assert_ne!(log.number, number, "the write left the points in memory");
    drop(log);
    roll(&engine);
    assert_eq!(minutes(&engine, "").len(), 1);
}

#[test]
fn a_late_or_replaced_point_corrects_its_period() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let engine = setup.open(directory.path());
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    write_values(&engine, "cpu", [(START, 1.0), (START + 5, 2.0)]);
    write(&engine, "other", [START + HOUR]);
    settle(&setup, &engine);
    assert_eq!(minutes(&engine, ""), [(START, [1.0, 2.0, 3.0, 2.0])]);
    write_values(&engine, "cpu", [(START + 5, 9.0)]);
    settle(&setup, &engine);
    assert_eq!(minutes(&engine, ""), [(START, [1.0, 9.0, 10.0, 2.0])]);
    write_values(&engine, "cpu", [(START + 3, 0.0)]);
    settle(&setup, &engine);
    assert_eq!(minutes(&engine, ""), [(START, [0.0, 9.0, 10.0, 3.0])]);
    assert_eq!(engine.metrics().rollup_late_points.get(), 0);
}

#[test]
fn points_expire_only_once_they_are_in_the_rollup() {
    let directory = tempdir().unwrap();
    let setup = Setup::default();
    let engine = setup.open(directory.path());
    engine.set_rollup(rollup("cpu", HOUR)).unwrap();
    write_values(
        &engine,
        "cpu",
        (0..8).map(|point| (START + point * HOUR / 2, 1.0)),
    );
    settle(&setup, &engine);
    setup.clock.advance(DAY);
    write(&engine, "other", [setup.clock.now().wall]);
    settle(&setup, &engine);
    // The limit is in the first period, from which nothing is removed yet.
    let expired = read(&engine, "cpu").len();
    assert!(expired < 8);
    let sums = |engine: &Engine| values(engine, "cpu:1h:sum");
    let expected: Vec<_> = (0..4).map(|hour| (START + hour * HOUR, 2.0)).collect();
    assert_eq!(sums(&engine), expected);

    setup.clock.advance(DAY);
    write(&engine, "other", [setup.clock.now().wall]);
    settle(&setup, &engine);
    wait_until("the points to go", || {
        let_it_run(&engine);
        let segments = engine.shared.lock_files().store.segments().to_vec();
        segments
            .iter()
            .all(|segment| segment.get(&key("cpu")).is_none())
    });
    assert_eq!(sums(&engine), expected);
    let frozen = status(&engine).frozen.unwrap();
    assert!(frozen >= START + 4 * HOUR, "{frozen}");
    assert_eq!(frozen % HOUR, 0);

    // It is too late for this one.
    write_values(&engine, "cpu", [(START + 1, 100.0)]);
    settle(&setup, &engine);
    assert_eq!(sums(&engine), expected);
    assert_eq!(engine.metrics().rollup_late_points.get(), 1);

    // This stays so after a restart.
    drop(engine);
    let engine = setup.open(directory.path());
    roll(&engine);
    assert_eq!(sums(&engine), expected);
}

/// Holds up the thread at a stage while this is set.
pub(super) fn failing_at(
    stage: Stage,
    is_failing: &Arc<AtomicBool>,
) -> impl Fn(Stage) -> io::Result<()> + use<> {
    let is_failing = Arc::clone(is_failing);
    move |reached| {
        if reached == stage && is_failing.load(Ordering::SeqCst) {
            return Err(io::Error::other("held up"));
        }
        Ok(())
    }
}

#[test]
fn points_wait_while_the_rollup_is_held_up() {
    let directory = tempdir().unwrap();
    let setup = Setup::default();
    let is_failing = Arc::new(AtomicBool::new(true));
    let call = failing_at(Stage::RollupWritten, &is_failing);
    let engine = setup.open_with(directory.path(), call);
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    write(&engine, "cpu", (0..4).map(|point| START + point));
    write(&engine, "other", (0..4).map(|point| START + point));
    settle(&setup, &engine);
    setup.clock.advance(3 * DAY);
    write(&engine, "other", [setup.clock.now().wall]);
    settle(&setup, &engine);
    let has = |series: &str| {
        let segments = engine.shared.lock_files().store.segments().to_vec();
        segments.iter().any(|segment| {
            segment
                .get(&key(series))
                .is_some_and(|series| series.blocks(START, START + 3).len() > 0)
        })
    };
    wait_until("the other points to go", || !has("other"));
    assert!(has("cpu"));
    assert!(engine.status().rollup_failure.unwrap().contains("held up"));
    assert_eq!(status(&engine).frozen, None);

    is_failing.store(false, Ordering::SeqCst);
    engine.shared.rollup_signals.request();
    wait_until("the points to go", || !has("cpu"));
    assert_eq!(values(&engine, "cpu:1m:count"), [(START, 4.0)]);
    roll(&engine);
    assert_eq!(engine.status().rollup_failure, None);
}

/// The disk can take long to make values durable. Writes don't wait for that, since a round doesn't hold the log then.
#[test]
fn a_round_makes_its_values_durable_while_writes_go_on() {
    let directory = tempdir().unwrap();
    let setup = Setup {
        durability: Durability::Fast,
        ..forever()
    };
    let shared = Arc::new(OnceLock::<Weak<Shared>>::new());
    let (free, held) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let call = {
        let (shared, free, held) = (Arc::clone(&shared), Arc::clone(&free), Arc::clone(&held));
        move |stage| {
            let is_rollup = std::thread::current().name() == Some("nova-rollup");
            if stage == Stage::LogSync
                && is_rollup
                && let Some(shared) = shared.get().and_then(Weak::upgrade)
            {
                // Others can hold the log for a moment.
                let is_free = (0..1_000).any(|_| {
                    let is_free = shared.try_lock_log().is_some();
                    if !is_free {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    is_free
                });
                let count = if is_free { &free } else { &held };
                count.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        }
    };
    let engine = setup.open_with(directory.path(), call);
    shared.set(Arc::downgrade(&engine.shared)).unwrap();
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    // The thread that synchronizes the log can be faster now and then, but not each time.
    for _ in 0..5 {
        let now = setup.clock.now().wall;
        write(&engine, "cpu", (0..4).map(|point| now + point));
        settle(&setup, &engine);
    }
    assert!(!values(&engine, "cpu:1m:count").is_empty());
    assert!(free.load(Ordering::SeqCst) > 0);
    assert_eq!(held.load(Ordering::SeqCst), 0);
}

/// A round that finds the disk failing refuses the next write, as if that write had found it.
#[test]
fn writes_are_refused_after_a_round_found_the_disk_failing() {
    let directory = tempdir().unwrap();
    let setup = Setup {
        durability: Durability::Fast,
        ..forever()
    };
    let (is_armed, is_broken) = (
        Arc::new(AtomicBool::new(true)),
        Arc::new(AtomicBool::new(false)),
    );
    let call = {
        let (is_armed, is_broken) = (Arc::clone(&is_armed), Arc::clone(&is_broken));
        move |stage| {
            let is_rollup = std::thread::current().name() == Some("nova-rollup");
            if stage == Stage::LogSync && is_rollup && is_armed.load(Ordering::SeqCst) {
                is_broken.store(true, Ordering::SeqCst);
            }
            // From then on for everyone, also for the new log that writes need after the failure.
            if matches!(stage, Stage::LogSync | Stage::LogCreating)
                && is_broken.load(Ordering::SeqCst)
            {
                return Err(io::Error::other("the disk fails"));
            }
            Ok(())
        }
    };
    let engine = setup.open_with(directory.path(), call);
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    let mut points = 0;
    // The thread that synchronizes the log can be faster than a round, which then has nothing to do.
    while !is_broken.load(Ordering::SeqCst) {
        assert!(points < 200);
        let now = setup.clock.now().wall;
        write(&engine, "cpu", (0..4).map(|point| now + point));
        points += 4;
        settle(&setup, &engine);
    }
    let late = (key("cpu"), Point::new(setup.clock.now().wall, 1.0));
    let refused = engine.write_batch([late.clone()]).unwrap_err();
    assert!(refused.to_string().contains("the disk fails"), "{refused}");

    is_armed.store(false, Ordering::SeqCst);
    is_broken.store(false, Ordering::SeqCst);
    engine.write_batch([late]).unwrap();
    // The period of the newest point stays hidden, since more points can come. So one in a later period shows this one.
    setup.clock.advance(2 * MINUTE);
    write(&engine, "cpu", [setup.clock.now().wall]);
    settle(&setup, &engine);
    let counts = values(&engine, "cpu:1m:count");
    let counted: f64 = counts.iter().map(|(_, count)| count).sum();
    assert!(
        (counted - f64::from(points + 1)).abs() < 0.5,
        "{points} and 1 points: {counts:?}"
    );
}

/// After a failure, the system can report success although it dropped values. A round counts them only once the points of
/// that log are in segments, also after a new log took the place of that one.
#[test]
fn values_in_a_log_that_failed_count_only_once_they_are_in_segments() {
    let directory = tempdir().unwrap();
    let setup = Setup {
        durability: Durability::Fast,
        ..forever()
    };
    let failing: Arc<Mutex<Vec<Stage>>> = Arc::default();
    let call = {
        let failing = Arc::clone(&failing);
        move |stage| {
            if failing.lock().unwrap().contains(&stage) {
                return Err(io::Error::other("the disk fails"));
            }
            Ok(())
        }
    };
    let engine = setup.open_with(directory.path(), call);
    let shared = &engine.shared;
    let is_refused = |because: &str| match shared.sync_values() {
        Err(Halt::Failed(failure)) => assert!(failure.contains(because), "{failure}"),
        other => panic!("{other:?}"),
    };
    write(&engine, "cpu", [1]);
    *failing.lock().unwrap() = vec![Stage::LogSync, Stage::SegmentBegins];
    is_refused("the disk fails");
    // The log is replaced now, but its points can't move to a segment.
    *failing.lock().unwrap() = vec![Stage::SegmentBegins];
    is_refused("in segments");
    let is_replaced =
        |log: &crate::ActiveLog| !log.is_suspect && (log.number, log.doubted_before) == (1, 1);
    assert!(is_replaced(&shared.lock_log()));
    is_refused("in segments");

    failing.lock().unwrap().clear();
    wait_until("the segment", || shared.sync_values().is_ok());
    assert_eq!(engine.disk_segment_count(), 1);
}

#[test]
fn clients_cannot_change_values() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let engine = setup.open(directory.path());
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    write(&engine, "cpu", [START]);
    write(&engine, "cpu", [START + HOUR]);
    settle(&setup, &engine);
    let series = key("cpu:1m:max");
    let is_refused = |result: Result<(), EngineError>| {
        assert_eq!(result.unwrap_err().code(), "ROLLUP_OUTPUT");
    };
    is_refused(engine.write(series.clone(), &Point::new(1, 1.0)));
    let both = [
        (key("a"), Point::new(1, 1.0)),
        (series.clone(), Point::new(1, 1.0)),
    ];
    is_refused(engine.write_batch(both));
    assert!(read(&engine, "a").is_empty());
    is_refused(engine.delete_series(series.clone(), ALL.0, ALL.1));
    is_refused(engine.delete_matching(key_selector("cpu:1m:max"), ALL.0, ALL.1));
    is_refused(engine.set_retention(key_selector("cpu:1m:max"), Retention::FOREVER));
    assert_eq!(minutes(&engine, "").len(), 1);
    // Others with similar names are nobody's values.
    write(&engine, "cpu:1m:avg", [1]);
    write(&engine, "cpu:5m:max", [1]);

    engine.remove_rollup("cpu:1m").unwrap();
    write(&engine, "cpu:1m:max", [1]);
    assert_eq!(read(&engine, "cpu:1m:max"), [1, START, START + HOUR]);
}

/// The manifest knows the rollups too. A start would take the empty file for one from another time if it still did.
#[test]
fn rollups_are_given_up_with_the_lost_rules() {
    let directory = tempdir().unwrap();
    let directory = directory.path();
    let setup = forever();
    let engine = setup.open(directory);
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    write_values(&engine, "cpu", [(START, 1.0), (START + MINUTE, 2.0)]);
    write(&engine, "other", [START + HOUR]);
    settle(&setup, &engine);
    let values = minutes(&engine, "");
    assert_eq!(values.len(), 2);
    drop(engine);

    let segments = directory.join("segments");
    let find = || find_missing(directory, LimitFile::Rules).unwrap().unwrap();
    let is_refused = || {
        // Never without the limits, however far the attempt before came.
        let error = Engine::open_with_options(directory, EngineOptions::default()).err();
        assert_eq!(error.unwrap().code(), "MISSING_RULES");
    };
    remove_both(&directory.join("RULES"));
    is_refused();
    assert_eq!(find().rollups().unwrap(), 1);
    // The first attempt ended after one copy of the manifest, and the next one after both.
    let second = segments.join("MANIFEST.2");
    let old = fs::read(&second).unwrap();
    SegmentStore::forget_rollups(&segments).unwrap();
    assert_ne!(fs::read(&second).unwrap(), old);
    fs::write(&second, old).unwrap();
    is_refused();
    SegmentStore::forget_rollups(&segments).unwrap();
    is_refused();
    assert_eq!(find().rollups().unwrap(), 0);
    find().give_up().unwrap();
    // And the last one after one copy of the empty file.
    fs::remove_file(directory.join("RULES.2")).unwrap();

    for _ in 0..2 {
        let engine = setup.open(directory);
        assert!(engine.rollups().is_empty());
        assert_eq!(minutes(&engine, ""), values);
        assert_eq!(read(&engine, "cpu"), [START, START + MINUTE]);
    }
    let engine = setup.open(directory);
    let error = engine.set_rollup(rollup("cpu", MINUTE)).unwrap_err();
    assert_eq!(error.code(), "ROLLUP_NAME", "the values have the name");
    let again = Rollup {
        name: "again".to_owned(),
        ..rollup("cpu", MINUTE)
    };
    engine.set_rollup(again).unwrap();
    settle(&setup, &engine);
    assert_eq!(read(&engine, "again:max"), [START, START + MINUTE]);
}

#[test]
fn points_that_waited_for_a_rollup_expire_once_it_is_given_up() {
    let directory = tempdir().unwrap();
    let directory = directory.path();
    let setup = Setup::default();
    let is_failing = Arc::new(AtomicBool::new(true));
    let engine = setup.open_with(directory, failing_at(Stage::RollupWritten, &is_failing));
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    for series in ["cpu", "other"] {
        write(&engine, series, (0..4).map(|point| START + point));
    }
    settle(&setup, &engine);
    setup.clock.advance(3 * DAY);
    write(&engine, "other", [setup.clock.now().wall]);
    settle(&setup, &engine);
    let has = |engine: &Engine, series: &str| {
        let segments = engine.shared.lock_files().store.segments().to_vec();
        segments.iter().any(|segment| {
            segment
                .get(&key(series))
                .is_some_and(|series| series.blocks(START, START + 3).len() > 0)
        })
    };
    wait_until("the other points to go", || !has(&engine, "other"));
    assert!(has(&engine, "cpu"));
    drop(engine);

    remove_both(&directory.join("RULES"));
    let missing = find_missing(directory, LimitFile::Rules).unwrap().unwrap();
    missing.give_up().unwrap();
    let engine = setup.open(directory);
    setup.clock.advance(DAY);
    write(&engine, "other", [setup.clock.now().wall]);
    settle(&setup, &engine);
    wait_until("the points to go", || !has(&engine, "cpu"));
}

#[test]
fn a_removed_rollup_keeps_its_values_and_their_limit() {
    let directory = tempdir().unwrap();
    let setup = Setup::default();
    let engine = setup.open(directory.path());
    let rule = Rollup {
        retention: "3d".parse().unwrap(),
        ..rollup("cpu", MINUTE)
    };
    engine.set_rollup(rule).unwrap();
    write(&engine, "cpu", [START, START + HOUR]);
    settle(&setup, &engine);
    setup.clock.advance(2 * DAY);
    roll(&engine);
    assert!(read(&engine, "cpu").is_empty());
    assert_eq!(minutes(&engine, "").len(), 1);

    engine.remove_rollup("cpu:1m").unwrap();
    assert_eq!(
        engine.remove_rollup("cpu:1m").unwrap_err().code(),
        "UNKNOWN_ROLLUP"
    );
    assert!(engine.rollups().is_empty());
    let limits = engine.retention_rules();
    assert_eq!(limits.len(), 4);
    assert!(
        limits
            .iter()
            .all(|limit| limit.retention == "3d".parse().unwrap())
    );
    let left = || read(&engine, "cpu:1m:sum");
    assert_eq!(left(), [START, START + HOUR]);
    // It doesn't come back for new points.
    write(
        &engine,
        "cpu",
        [setup.clock.now().wall, setup.clock.now().wall + HOUR],
    );
    settle(&setup, &engine);
    assert_eq!(left(), [START, START + HOUR]);
    assert!(engine.shared.lock_files().store.rollups().is_empty());
    // The second value is an hour younger.
    setup.clock.advance(DAY + HOUR);
    assert!(left().is_empty());
}

#[test]
fn rollups_that_make_no_sense_or_have_no_room_are_refused() {
    let directory = tempdir().unwrap();
    let engine = forever().open(directory.path());
    let code = |rollup: Rollup| engine.set_rollup(rollup).unwrap_err().code();
    let cpu = || rollup("cpu", MINUTE);
    for width_ms in [0, -1, 999, 31 * DAY + 1] {
        let rule = Rollup { width_ms, ..cpu() };
        assert_eq!(code(rule), "INVALID_ROLLUP");
    }
    let nothing = Rollup {
        functions: RollupFunctions::default(),
        ..cpu()
    };
    assert_eq!(code(nothing), "INVALID_ROLLUP");
    let name = |name: &str| Rollup {
        name: name.to_owned(),
        ..cpu()
    };
    // With `:count`, a name can have 512 bytes more than the metric.
    let longest = "cpu".len() + 512 - ":count".len();
    for invalid in ["", "a b", &"a".repeat(longest + 1)] {
        assert_eq!(code(name(invalid)), "ROLLUP_NAME", "{invalid}");
    }
    let longest = "a".repeat(longest);
    engine.set_rollup(name(&longest)).unwrap();
    engine.remove_rollup(&longest).unwrap();
    write(&engine, "taken:sum", [1]);
    assert_eq!(code(name("taken")), "ROLLUP_NAME");

    engine.set_rollup(cpu()).unwrap();
    engine.set_rollup(cpu()).unwrap();
    assert_eq!(engine.rollups().len(), 1);
    let other = Rollup {
        selector: key_selector(r#"cpu{a="b"}"#),
        ..cpu()
    };
    assert_eq!(code(other), "ROLLUP_EXISTS");
    let fewer = Rollup {
        functions: RollupFunctions::MAX,
        ..cpu()
    };
    assert_eq!(code(fewer), "ROLLUP_EXISTS");
    let limited = Rollup {
        retention: "30d".parse().unwrap(),
        ..cpu()
    };
    engine.set_rollup(limited.clone()).unwrap();
    assert_eq!(status(&engine).rollup, limited);
    // Values can't have a rollup of their own.
    assert_ne!(code(rollup("cpu:1m:max", HOUR)), "");

    for number in 1..MAX_ROLLUPS {
        engine
            .set_rollup(rollup(&format!("m{number}"), MINUTE))
            .unwrap();
    }
    assert_eq!(code(rollup("more", MINUTE)), "RULE_LIMIT");
}

#[test]
fn values_without_room_in_the_index_hold_up_only_their_own_points() {
    let directory = tempdir().unwrap();
    let setup = Setup::default();
    let open = |series: usize| {
        let options = EngineOptions {
            limits: EngineLimits {
                series: IndexLimits {
                    series,
                    ..IndexLimits::default()
                },
                ..crate::checkpoint::tests::limits(4)
            },
            retention: Some("1d".parse().unwrap()),
            expiry_delay: Duration::ZERO,
            ..EngineOptions::default()
        };
        let clock = setup.clock.clone();
        let hook = crate::Hook {
            clock: Some(Box::new(move || clock.now())),
            ..crate::Hook::default()
        };
        Engine::open_with_hook(directory.path(), options, hook).unwrap()
    };
    let engine = open(8);
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    write(&engine, r#"cpu{n="1"}"#, [START, START + HOUR]);
    write(&engine, r#"cpu{n="2"}"#, [START, START + HOUR]);
    settle(&setup, &engine);
    // There is room for four more series and the two, which is one less than the other needs.
    let (first, second) = (
        minutes(&engine, r#"{n="1"}"#),
        minutes(&engine, r#"{n="2"}"#),
    );
    assert_eq!((first.len(), second.len()), (1, 0));
    let failure = engine.status().rollup_failure.unwrap();
    assert!(
        failure.contains("1 series") && failure.contains("cpu:1m"),
        "{failure}"
    );
    // It was set before the points arrived, and stays there while values are missing.
    assert!(
        status(&engine)
            .complete
            .is_none_or(|complete| complete <= START)
    );
    setup.clock.advance(3 * DAY);
    roll(&engine);
    assert!(files(directory.path()) > 0);
    let (done, has_points) = {
        let store = &engine.shared.lock_files().store;
        let mut series = store.segments().iter().flat_map(|segment| segment.series());
        let has_points = series.any(|series| series.key().metric.as_str() == "cpu");
        (store.rollups()[0].done_segments, has_points)
    };
    assert_eq!((done, has_points), (0, true));
    drop(engine);

    let engine = open(100);
    roll(&engine);
    let of = |n: u8| values(&engine, &format!(r#"cpu:1m:count{{n="{n}"}}"#)).len();
    assert_eq!((of(1), of(2)), (1, 1));
    assert_eq!(engine.status().rollup_failure, None);
    // Points expire relative to the newest one.
    write(&engine, "other", [setup.clock.now().wall]);
    wait_until("the points to go", || {
        let_it_run(&engine);
        let segments = engine.shared.lock_files().store.segments().to_vec();
        let mut series = segments.iter().flat_map(|segment| segment.series());
        !series.any(|series| series.key().metric.as_str() == "cpu")
    });
}

#[test]
fn a_full_disk_recovers_although_points_wait_for_a_rollup() {
    let directory = tempdir().unwrap();
    let setup = Setup::default();
    let engine = setup.open(directory.path());
    // The period is much longer than the limit.
    engine.set_rollup(rollup("cpu", 31 * DAY)).unwrap();
    for hour in 0..48 {
        write(
            &engine,
            "cpu",
            (0..4).map(|point| START + hour * HOUR + point),
        );
        setup.clock.advance(HOUR);
    }
    let_it_run(&engine);
    let points = engine.point_count();
    // Too little for writes, but enough for values.
    // The engine looks at the disk from time to time.
    let set_free = |free: u64| {
        setup.disk.set_free(free);
        wait_until("a look at the disk", || {
            engine.status().disk.unwrap().free_bytes == free
        });
    };
    set_free(LIMITS.min_free_bytes.unwrap() - 1);
    let mut refused = engine.write(key("cpu"), &Point::new(setup.clock.now().wall, 1.0));
    assert_eq!(refused.unwrap_err().code(), "DISK_FULL");
    setup.clock.advance(31 * DAY);
    refused = engine.write(key("cpu"), &Point::new(setup.clock.now().wall, 1.0));
    assert_eq!(refused.unwrap_err().code(), "DISK_FULL");
    wait_until("points to go", || {
        roll(&engine);
        engine.point_count() < points / 2
    });
    set_free(u64::MAX);
    write(&engine, "cpu", [setup.clock.now().wall]);
}

fn delete(engine: &Engine, range: (i64, i64)) -> Result<(), EngineError> {
    engine.delete_series(key("cpu"), range.0, range.1)
}

/// A replica checks a primary's change against what it has itself. A rollup whose names its own series use already, and
/// a deletion that cuts a period whose points are gone here, can never be stored, but a new copy, which has the change,
/// helps.
#[test]
fn a_replica_needs_a_copy_for_a_rollup_that_its_own_series_refuse_but_not_for_a_deletion() {
    use crate::replication::tests::changes_after;

    let (primary_directory, replica_directory) = (tempdir().unwrap(), tempdir().unwrap());
    let (on_primary, on_replica) = (Setup::default(), Setup::default());
    let primary = on_primary.open_replicated(primary_directory.path());
    let replica = on_replica.open_replicated(replica_directory.path());

    // Series on the replica have the name of the rollup's values.
    write(&replica, "cpu:1h:sum", [START]);
    let before = primary.replication_position().unwrap();
    primary.set_rollup(rollup("cpu", HOUR)).unwrap();
    let error = replica
        .apply_changes(&changes_after(&primary, before))
        .unwrap_err();
    assert_eq!(error.code(), "ROLLUP_NAME", "{error}");
    assert!(error.needs_copy());

    // The points of the replica are gone, while the primary has them still.
    let (primary_directory, replica_directory) = (tempdir().unwrap(), tempdir().unwrap());
    let (on_primary, on_replica) = (Setup::default(), Setup::default());
    let primary = on_primary.open_replicated(primary_directory.path());
    let replica = on_replica.open_replicated(replica_directory.path());
    for (setup, engine) in [(&on_primary, &primary), (&on_replica, &replica)] {
        engine.set_rollup(rollup("cpu", HOUR)).unwrap();
        let day = Rollup {
            name: "daily".into(),
            ..rollup("cpu", 2 * HOUR)
        };
        engine.set_rollup(day).unwrap();
        write(engine, "cpu", (0..8).map(|point| START + point * HOUR / 2));
        settle(setup, engine);
    }
    on_replica.clock.advance(3 * DAY);
    write(&replica, "other", [on_replica.clock.now().wall]);
    wait_until("the points to go", || {
        roll(&replica);
        replica
            .rollups()
            .iter()
            .all(|rollup| rollup.frozen.is_some())
    });
    let before = primary.replication_position().unwrap();
    delete(&primary, (START + HOUR, START + 2 * HOUR)).unwrap();
    replica
        .apply_changes(&changes_after(&primary, before))
        .unwrap();
    // It accepts none like it from a client.
    let error = delete(&replica, (START, START + HOUR)).unwrap_err();
    assert_eq!(error.code(), "ROLLUP_FROZEN", "{error}");

    // A failing disk is no reason for a copy.
    assert!(!EngineError::DiskFull(0).needs_copy());
}

#[test]
fn deleted_points_leave_the_values_too() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let engine = setup.open(directory.path());
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    let half = MINUTE / 2;
    write_values(
        &engine,
        "cpu",
        (0..8_i32).map(|n| (START + i64::from(n) * half, f64::from(n))),
    );
    write_values(
        &engine,
        r#"cpu{host="a"}"#,
        (0..8).map(|n| (START + n * half, 1.0)),
    );
    write(&engine, "other", [START + HOUR]);
    settle(&setup, &engine);
    let sums = || values(&engine, "cpu:1m:sum");
    let at = |minute: i64| START + minute * MINUTE;
    assert_eq!(
        sums(),
        [(at(0), 1.0), (at(1), 5.0), (at(2), 9.0), (at(3), 13.0)]
    );

    // The end of the first period, the second, and the start of the third.
    delete(&engine, (at(0) + 1, at(2))).unwrap();
    assert!(
        sums()
            .iter()
            .all(|(time, _)| *time == at(3) || *time == at(0) || *time == at(2))
    );
    roll(&engine);
    assert_eq!(sums(), [(at(0), 0.0), (at(2), 5.0), (at(3), 13.0)]);
    assert_eq!(values(&engine, "cpu:1m:count").len(), 3);
    assert_eq!(values(&engine, r#"cpu:1m:sum{host="a"}"#).len(), 4);
    assert!(engine.shared.deletions().waiting().next().is_none());

    // A part of one period.
    delete(&engine, (at(3) + 1, at(3) + half)).unwrap();
    roll(&engine);
    assert_eq!(sums(), [(at(0), 0.0), (at(2), 5.0), (at(3), 6.0)]);
    // Everything that is left in one.
    delete(&engine, (at(3), at(3))).unwrap();
    roll(&engine);
    assert_eq!(sums(), [(at(0), 0.0), (at(2), 5.0)]);

    engine
        .delete_matching(key_selector(r#"cpu{host="a"}"#), ALL.0, ALL.1)
        .unwrap();
    assert!(read(&engine, r#"cpu:1m:sum{host="a"}"#).is_empty());
    assert_eq!(sums(), [(at(0), 0.0), (at(2), 5.0)]);

    // It stays so, and the values go from the files as well.
    drop(engine);
    let engine = setup.open(directory.path());
    roll(&engine);
    setup.clock.advance(DAY);
    wait_until("the deletions to be finished", || {
        roll(&engine);
        engine.shared.deletions().is_empty()
    });
    assert_eq!(values(&engine, "cpu:1m:sum"), [(at(0), 0.0), (at(2), 5.0)]);
    assert!(read(&engine, r#"cpu:1m:sum{host="a"}"#).is_empty());
}

#[test]
fn a_deletion_that_cuts_a_frozen_period_is_refused() {
    let directory = tempdir().unwrap();
    let setup = Setup::default();
    let engine = setup.open(directory.path());
    engine.set_rollup(rollup("cpu", HOUR)).unwrap();
    let day = Rollup {
        name: "daily".into(),
        ..rollup("cpu", 2 * HOUR)
    };
    engine.set_rollup(day).unwrap();
    write(&engine, "cpu", (0..8).map(|point| START + point * HOUR / 2));
    settle(&setup, &engine);
    setup.clock.advance(3 * DAY);
    write(&engine, "other", [setup.clock.now().wall]);
    wait_until("the points to go", || {
        roll(&engine);
        engine
            .rollups()
            .iter()
            .all(|rollup| rollup.frozen.is_some())
    });

    let before = values(&engine, "cpu:1h:sum");
    assert_eq!(before.len(), 4);
    let error = delete(&engine, (START + HOUR, START + 2 * HOUR)).unwrap_err();
    assert_eq!(error.code(), "ROLLUP_FROZEN");
    let EngineError::RollupFrozen { range, .. } = error else {
        panic!("another error");
    };
    assert_eq!(range, Some((START, START + 4 * HOUR - 1)));
    assert_eq!(values(&engine, "cpu:1h:sum"), before);
    delete(&engine, range.unwrap()).unwrap();
    assert!(read(&engine, "cpu:1h:sum").is_empty());
    assert!(read(&engine, "daily:sum").is_empty());
    // All of it always works.
    delete(&engine, ALL).unwrap();
}

#[test]
fn a_deletion_while_values_are_calculated_applies_to_them() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let engine = Arc::new(Mutex::new(None::<Arc<Engine>>));
    let calls = Arc::new(AtomicUsize::new(0));
    // The values of the first round are in the log, and the segment isn't done yet.
    let call = {
        let (engine, calls) = (Arc::clone(&engine), Arc::clone(&calls));
        move |stage| {
            if stage == Stage::RollupWritten && calls.fetch_add(1, Ordering::SeqCst) == 0 {
                let engine = engine.lock().unwrap().clone().unwrap();
                delete(&engine, (START, START + 1)).unwrap();
            }
            Ok(())
        }
    };
    let opened = Arc::new(setup.open_with(directory.path(), call));
    *engine.lock().unwrap() = Some(Arc::clone(&opened));
    opened.set_rollup(rollup("cpu", MINUTE)).unwrap();
    write(&opened, "cpu", (0..4).map(|point| START + point));
    write(&opened, "other", [START + HOUR]);
    settle(&setup, &opened);
    assert!(calls.load(Ordering::SeqCst) > 0);
    assert_eq!(minutes(&opened, ""), [(START, [1.0, 1.0, 2.0, 2.0])]);
    engine.lock().unwrap().take();
}

/// Returns whether the only segment being written again is the one with the points of `cpu`.
fn is_removing_cpu(engine: &Engine) -> bool {
    let files = engine.shared.lock_files();
    let segments = files.store.segments().iter();
    let inputs: Vec<_> = segments
        .filter(|segment| files.notes.is_in_merge(segment))
        .collect();
    inputs.len() == 1 && inputs[0].get(&key("cpu")).is_some()
}

/// A deletion that arrives while expired points are removed makes a rollup need more of them than the removal knew.
/// The removal is given up, and done again once the rollup has calculated its values again.
#[test]
fn a_deletion_during_a_removal_gives_the_removal_up() {
    remove_with_a_deletion(false);
}

/// A removal that was given up is planned again from what is true now, so it doesn't wait for the rollup. Otherwise,
/// the segment would be written again and again for as long as the rollup can't calculate its values.
#[test]
fn a_removal_that_was_given_up_is_planned_again() {
    remove_with_a_deletion(true);
}

/// Removes an expired block of `cpu`, while a deletion arrives during the first attempt. The rollup can't calculate
/// values again for the deletion until the next merge, or with `is_held` until the block is gone.
fn remove_with_a_deletion(is_held: bool) {
    let directory = tempdir().unwrap();
    let setup = Setup {
        segment_points: 2 * MAX_BLOCK_POINTS,
        ..Setup::default()
    };
    // Two periods of an hour, both over.
    let first = START - 2 * HOUR;
    let engine = Arc::new(Mutex::new(None::<Arc<Engine>>));
    let is_armed = Arc::new(AtomicBool::new(false));
    // While set, the rollup can't calculate values again for the deletion.
    let is_holding = Arc::new(AtomicBool::new(false));
    // How often the segment of `cpu` was written again, after the deletion was armed.
    let rewrites = Arc::new(AtomicUsize::new(0));
    let call = {
        let engine = Arc::clone(&engine);
        let (is_armed, is_holding) = (Arc::clone(&is_armed), Arc::clone(&is_holding));
        let rewrites = Arc::clone(&rewrites);
        move |stage| {
            let is_rollup = std::thread::current().name() == Some("nova-rollup");
            if stage == Stage::Append && is_rollup && is_holding.load(Ordering::SeqCst) {
                return Err(io::Error::other("held up"));
            }
            if stage == Stage::MergeWritten {
                // Any later merge comes after the removal that the deletion arrived in was given up.
                if !is_held {
                    is_holding.store(false, Ordering::SeqCst);
                }
                let engine = engine.lock().unwrap().clone();
                if let Some(engine) = engine.filter(|engine| is_removing_cpu(engine)) {
                    rewrites.fetch_add(1, Ordering::SeqCst);
                    if is_armed.swap(false, Ordering::SeqCst) {
                        is_holding.store(true, Ordering::SeqCst);
                        // The period that it cuts keeps a point, so its values have to be calculated again.
                        let last = first + 75 * MINUTE;
                        delete(&engine, (last, last)).unwrap();
                    }
                }
            }
            Ok(())
        }
    };
    let opened = Arc::new(setup.open_with(directory.path(), call));
    *engine.lock().unwrap() = Some(Arc::clone(&opened));
    opened.set_rollup(rollup("cpu", HOUR)).unwrap();
    // One segment, with a full block in the first period, and two points in the second that are the next block.
    let block = i64::try_from(MAX_BLOCK_POINTS).unwrap();
    let sum = f64::from(u32::try_from(MAX_BLOCK_POINTS).unwrap());
    for start in (0..block).step_by(1024) {
        write(
            &opened,
            "cpu",
            (start..start + 1024).map(|point| first + point),
        );
    }
    write(&opened, "cpu", [first + HOUR, first + 75 * MINUTE]);
    // A round of the rollup is due after an hour.
    setup.clock.advance(HOUR);
    settle(&setup, &opened);
    assert_eq!(values(&opened, "cpu:1h:sum"), [(first, sum)]);

    // The block of the first period expires once the rollup is done with a newer point.
    rewrites.store(0, Ordering::SeqCst);
    is_armed.store(true, Ordering::SeqCst);
    setup.clock.advance(DAY - 2 * HOUR);
    let now = setup.clock.now().wall;
    write(&opened, "cpu", [now]);
    settle(&setup, &opened);
    let has_expired = || {
        let segments = opened.shared.lock_files().store.segments().to_vec();
        segments.iter().any(|segment| {
            let series = segment.get(&key("cpu"));
            series.is_some_and(|series| series.blocks(first, first + HOUR - 1).len() > 0)
        })
    };
    wait_until("the expired points to go", || {
        roll(&opened);
        !has_expired()
    });
    assert!(!is_armed.load(Ordering::SeqCst));
    // Once given up, and once done.
    assert_eq!(rewrites.load(Ordering::SeqCst), 2);
    assert_eq!(is_holding.load(Ordering::SeqCst), is_held);
    roll(&opened);
    assert_eq!(rewrites.load(Ordering::SeqCst), 2);

    // The values follow once the rollup can go on.
    is_holding.store(false, Ordering::SeqCst);
    // The thread also counts as idle after an attempt that failed, or while a merge holds the segments, so one look
    // can be too early. If the value never comes, it was lost, and this fails.
    wait_until("the value of the period that the deletion cut", || {
        roll(&opened);
        values(&opened, "cpu:1h:sum").len() > 1
    });
    assert_eq!(
        values(&opened, "cpu:1h:sum"),
        [(first, sum), (first + HOUR, 1.0)]
    );
    assert_eq!(opened.status().rollup_failure, None);
    engine.lock().unwrap().take();
}

/// While expired points are removed, a segment that was written again for a deletion can still have some of them,
/// because an older segment has them too. It must not be written again and again when a newer segment waits for it.
#[test]
fn a_segment_written_again_for_a_deletion_does_not_hold_the_removal_up() {
    let directory = tempdir().unwrap();
    let setup = Setup {
        segment_points: 64,
        ..Setup::default()
    };
    let engine = setup.open(directory.path());
    // Values that hardly get smaller, so that the number of points decides how large a segment is.
    let points = |start: i64, count: i32| {
        (0..count).map(move |point| (start + i64::from(point), f64::from(point + 1).sin()))
    };
    let (expiring, kept, deleted) = (
        key(r#"cpu{n="expiring"}"#),
        key(r#"cpu{n="kept"}"#),
        key(r#"cpu{n="deleted"}"#),
    );
    let of = |key: &SeriesKey, points: &mut dyn Iterator<Item = (i64, f64)>| {
        let points = points.map(|(time, value)| (key.clone(), Point::new(time, value)));
        points.collect::<Vec<_>>()
    };
    let later = START + 20 * HOUR;
    // Three segments. All of them have points that expire, at the same times, so the older ones have to go first. The
    // second one is by far the largest, which also keeps them from being merged.
    for batch in [
        [
            of(&expiring, &mut points(START, 2)),
            of(&kept, &mut points(later, 100)),
        ],
        [
            of(&expiring, &mut points(START, 2)),
            of(&deleted, &mut points(later, 1000)),
        ],
        [of(&expiring, &mut points(START, 200)), Vec::new()],
    ] {
        engine.write_batch(batch.concat()).unwrap();
    }
    engine.set_rollup(rollup("cpu", HOUR)).unwrap();
    settle(&setup, &engine);
    setup.clock.advance(DAY + 2 * HOUR);
    write(&engine, "other", [setup.clock.now().wall]);
    settle(&setup, &engine);
    let segments_with = |key: &SeriesKey| {
        let segments = engine.shared.lock_files().store.segments().to_vec();
        let with = segments.iter().filter(|segment| segment.get(key).is_some());
        with.count()
    };
    // They have expired, but the second segment has too much else to be written again for them.
    assert_eq!(segments_with(&expiring), 3);
    let sums = values(&engine, r#"cpu:1h:sum{n="expiring"}"#);
    assert_eq!(sums.len(), 1);

    // Now it is worthwhile. A pass that never ends fails here.
    engine
        .delete_series(deleted.clone(), later, later + HOUR - 1)
        .unwrap();
    wait_until("the expired and deleted points to go", || {
        let_it_run(&engine);
        segments_with(&expiring) == 0 && segments_with(&deleted) == 0
    });
    roll(&engine);
    assert_eq!(engine.status().rollup_failure, None);
    assert_eq!(values(&engine, r#"cpu:1h:sum{n="expiring"}"#), sums);
    assert_eq!(values(&engine, r#"cpu{n="kept"}"#).len(), 100);
    assert!(values(&engine, r#"cpu:1h:sum{n="deleted"}"#).is_empty());
}

#[test]
fn a_restart_goes_on_where_the_rollup_was() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let engine = setup.open(directory.path());
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    write(&engine, "cpu", (0..8).map(|point| START + point * MINUTE));
    settle(&setup, &engine);
    let before = (minutes(&engine, ""), status(&engine).rollup);
    assert_eq!(before.0.len(), 7);
    let written = engine.metrics().rollup_points.get();
    assert!(written >= 8 * 4);
    drop(engine);
    let engine = setup.open(directory.path());
    roll(&engine);
    assert_eq!((minutes(&engine, ""), status(&engine).rollup), before);
    assert_eq!(engine.metrics().rollup_points.get(), 0);
}

/// The newest points of a database in use are in memory again after a restart, and nothing says yet when the segments
/// were closed. The values that were stored before are there all the same, from the first read on.
#[test]
fn a_restart_hides_no_stored_values_while_new_points_are_in_memory() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let engine = setup.open(directory.path());
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    write(&engine, "cpu", (0..8).map(|point| START + point * MINUTE));
    settle(&setup, &engine);
    let before = minutes(&engine, "");
    assert_eq!(before.len(), 7);
    // Another round, so that the manifest knows how far the rollup is.
    write(&engine, "cpu", [START + 20 * MINUTE]);
    settle(&setup, &engine);
    assert_eq!(minutes(&engine, "")[..7], before);
    write(&engine, "cpu", [START + 30 * MINUTE]);
    drop(engine);

    let engine = setup.open(directory.path());
    assert_eq!(minutes(&engine, "")[..7], before);
    let signals = &engine.shared.rollup_signals;
    signals.request();
    wait_until("the rollups", || signals.is_idle());
    assert_eq!(minutes(&engine, "")[..7], before);
}

#[test]
fn a_restored_backup_goes_on_with_its_rollups() {
    let (directory, backups, restored) =
        (tempdir().unwrap(), tempdir().unwrap(), tempdir().unwrap());
    let setup = Setup::default();
    let engine = setup.open(directory.path());
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    write(&engine, "cpu", (0..8).map(|point| START + point * MINUTE));
    settle(&setup, &engine);
    let values = minutes(&engine, "");
    engine.back_up(backups.path(), Some("now")).unwrap();
    drop(engine);
    let target = restored.path().join("data");
    crate::restore(
        &backups.path().join("now"),
        &target,
        RestoreOptions::default(),
    )
    .unwrap();
    let engine = setup.open(&target);
    roll(&engine);
    assert_eq!(minutes(&engine, ""), values);
    write(&engine, "cpu", [START + 20 * MINUTE, START + 21 * MINUTE]);
    // Periods after the clock could still get points.
    setup.clock.advance(HOUR);
    settle(&setup, &engine);
    assert_eq!(minutes(&engine, "").len(), values.len() + 2);
}

/// What a crash at some stage would leave.
struct Image {
    stage: Stage,
    directory: TempDir,
}

#[test]
fn a_crash_at_any_step_leads_to_the_same_values() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let images = Arc::new(Mutex::new(Vec::new()));
    let call = {
        let (images, path) = (Arc::clone(&images), directory.path().to_owned());
        move |stage| {
            if matches!(stage, Stage::RollupWritten | Stage::RollupRecorded) {
                let directory = copy_files(&path);
                images.lock().unwrap().push(Image { stage, directory });
            }
            Ok(())
        }
    };
    let engine = setup.open_with(directory.path(), call);
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    for round in 0..4 {
        // So that the points of each round are in the past.
        setup.clock.advance(HOUR);
        let points = (0..6).map(|point| START + round * HOUR + point * MINUTE / 2);
        write(&engine, "cpu", points);
        // A point that changes an earlier period.
        write_values(&engine, "cpu", [(START + round * 7, 5.0)]);
        if round == 2 {
            delete(&engine, (START + MINUTE / 2, START + HOUR)).unwrap();
        }
        settle(&setup, &engine);
    }
    write(&engine, "other", [START + DAY]);
    settle(&setup, &engine);
    let points = |engine: &Engine| values(engine, "cpu");
    drop(engine);
    let images = std::mem::take(&mut *images.lock().unwrap());
    assert!(
        images
            .iter()
            .any(|image| image.stage == Stage::RollupRecorded)
    );
    assert!(images.len() >= 8);
    for Image { stage, directory } in images {
        let engine = setup.open(directory.path());
        write(&engine, "other", [START + 2 * DAY]);
        settle(&setup, &engine);
        let expected = summarize(&points(&engine), MINUTE);
        assert_eq!(minutes(&engine, ""), expected, "after {stage:?}");
    }
}

fn copy_files(from: &Path) -> TempDir {
    let copy = copy_at_one_moment(from);
    // The reserve is only there for a disk that gets full.
    let _ = fs::remove_file(copy.path().join("RESERVE"));
    copy
}

/// Returns what a rollup must have for some points.
fn summarize(points: &[(i64, f64)], width: i64) -> Vec<(i64, [f64; 4])> {
    let mut periods = BTreeMap::<i64, Vec<f64>>::new();
    for (time, value) in points {
        let start = time - time.rem_euclid(width);
        periods.entry(start).or_default().push(*value);
    }
    let summary = |values: Vec<f64>| {
        let min = values.iter().copied().fold(f64::INFINITY, f64::min);
        let max = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let count = f64::from(u32::try_from(values.len()).unwrap());
        [min, max, values.iter().sum(), count]
    };
    let periods = periods.into_iter();
    periods
        .map(|(start, values)| (start, summary(values)))
        .collect()
}

#[derive(Clone, Debug)]
enum Step {
    /// Points of a series that are some milliseconds old, with a small number as their value.
    Write(u8, Vec<(i64, u8)>),
    /// From and to so many milliseconds ago. Some of it can have expired.
    Delete(Option<u8>, i64, i64),
    Advance(i64),
    /// The clock is wrong by some milliseconds for a moment. Meanwhile, points arrive as in `Write`, with the right
    /// times, and perhaps a round runs before or after them.
    WrongClock(i64, u8, Vec<(i64, u8)>, [bool; 2]),
    Settle,
    Reopen,
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let age = || 0..3 * HOUR;
    let points = || vec((age(), any::<u8>()), 1..6);
    let wrong_by = select(vec![
        2 * DAY,
        5 * HOUR,
        2 * MINUTE,
        -2 * MINUTE,
        -2 * HOUR,
        -DAY,
    ]);
    let step = prop_oneof![
        8 => (0_u8..3, points()).prop_map(|(series, points)| Step::Write(series, points)),
        2 => (wrong_by, 0_u8..3, points(), any::<[bool; 2]>())
            .prop_map(|(millis, series, points, rounds)| Step::WrongClock(millis, series, points, rounds)),
        2 => (prop::option::of(0_u8..3), 0..9 * HOUR, 0..4 * HOUR)
            .prop_map(|(series, end, length)| Step::Delete(series, end + length, end)),
        2 => select(vec![MINUTE, 20 * MINUTE, 2 * HOUR]).prop_map(Step::Advance),
        3 => Just(Step::Settle),
        1 => Just(Step::Reopen),
    ];
    vec(step, 1..40)
}

/// Notes the end of a thread, also if it fails.
struct Done<'a>(&'a AtomicBool);

impl Drop for Done<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// The model keeps every point forever. A period must have the values that they give, also long after they have
    /// expired in the database.
    #[test]
    fn agrees_with_a_model(steps in steps(), width in select(vec![MINUTE, 7 * MINUTE, HOUR])) {
        let directory = tempdir().unwrap();
        // Nothing is removed by a clock that is wrong for a moment.
        let delay = Duration::from_secs(600);
        let setup = Setup { retention: "3h", delay, ..Setup::default() };
        let mut engine = setup.open(directory.path());
        let rule = Rollup { name: "r".into(), ..rollup("cpu", width) };
        engine.set_rollup(rule).unwrap();
        let description = crate::Description {
            retention: Some(Retention::FOREVER),
            labels: Vec::new(),
        };
        engine.create_series(key(r#"cpu{n="0"}"#), crate::Description::default()).unwrap();
        engine.create_series(key("d"), description).unwrap();
        engine
            .create_rule(&key(r#"cpu{n="0"}"#), &key("d"), RollupFunctions::SUM, width)
            .unwrap();
        let series = |index: u8| format!(r#"cpu{{n="{index}"}}"#);
        let mut model = vec![BTreeMap::<i64, f64>::new(); 3];
        for step in steps.into_iter().chain([Step::Settle]) {
            let now = setup.clock.now().wall;
            let done = format!("{step:?}");
            match step {
                Step::Write(index, points) => {
                    let points = points.iter().map(|&(age, value)| (now - age, f64::from(value)));
                    let points: Vec<_> = points.collect();
                    write_values(&engine, &series(index), points.clone());
                    model[usize::from(index)].extend(points);
                }
                Step::Delete(index, from, to) => {
                    let delete = |(start, end)| match index {
                        Some(index) => engine.delete_series(key(&series(index)), start, end),
                        None => engine.delete_matching(key_selector("cpu"), start, end),
                    };
                    let mut range = (now - from, now - to);
                    match delete(range) {
                        Err(EngineError::RollupFrozen { range: suggested, .. }) => {
                            // Only for periods that aren't entirely within the limit.
                            prop_assert!(now - from < now - 3 * HOUR);
                            range = suggested.unwrap();
                            prop_assert!(range.0 <= now - from && range.1 >= now - to);
                            delete(range).unwrap();
                        }
                        result => result.unwrap(),
                    }
                    for (number, points) in (0_u8..).zip(&mut model) {
                        if index.is_none_or(|index| index == number) {
                            points.retain(|time, _| !(range.0..=range.1).contains(time));
                        }
                    }
                }
                Step::Advance(millis) => setup.clock.advance(millis),
                Step::WrongClock(millis, index, points, rounds) => {
                    let points = points.iter().map(|&(age, value)| (now - age, f64::from(value)));
                    let points: Vec<_> = points.collect();
                    setup.clock.jump(millis);
                    if rounds[0] {
                        roll(&engine);
                    }
                    write_values(&engine, &series(index), points.clone());
                    model[usize::from(index)].extend(points);
                    if rounds[1] {
                        roll(&engine);
                    }
                    setup.clock.jump(-millis);
                }
                Step::Reopen => {
                    drop(engine);
                    engine = setup.open(directory.path());
                }
                Step::Settle => {
                    // So that every earlier period is over.
                    write(&engine, "other", [now]);
                    // A late point corrects its period in the next round, which can be a period later.
                    // Whoever reads in the meantime finds the same all the time.
                    let is_settled = AtomicBool::new(false);
                    std::thread::scope(|scope| {
                        scope.spawn(|| {
                            let _done = Done(&is_settled);
                            setup.clock.advance(width);
                            settle(&setup, &engine);
                        });
                        while !is_settled.load(Ordering::Acquire) {
                            check_model(&engine, &model, width, now - 3 * HOUR + width, "during a round");
                        }
                    });
                    prop_assert_eq!(engine.status().rollup_failure, None);
                    let last = now - now.rem_euclid(width);
                    for (index, points) in (0_u8..).zip(&model) {
                        let points: Vec<_> = points.iter().map(|(time, value)| (*time, *value)).collect();
                        let expected = summarize(&points, width);
                        let expected: Vec<_> = expected.into_iter().filter(|period| period.0 < last).collect();
                        for (position, function) in ["min", "max", "sum", "count"].iter().enumerate() {
                            let found = values(&engine, &format!(r#"r:{function}{{n="{index}"}}"#));
                            let found: Vec<_> = found.into_iter().filter(|value| value.0 < last).collect();
                            let expected: Vec<_> = expected
                                .iter()
                                .map(|(start, values)| (*start, values[position]))
                                .collect();
                            prop_assert_eq!(&found, &expected, "{} of {}", function, index);
                        }
                    }
                }
            }
            let now = setup.clock.now().wall;
            check_model(&engine, &model, width, now - 3 * HOUR, &format!("after {done}"));
        }
    }
}

#[test]
fn merges_keep_segments_apart_that_a_rollup_has_not_done() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let is_failing = Arc::new(AtomicBool::new(true));
    let call = failing_at(Stage::RollupWritten, &is_failing);
    let engine = setup.open_with(directory.path(), call);
    let write_segments = |from: i64, count: i64| {
        for segment in from..from + count {
            write(
                &engine,
                "cpu",
                (0..4).map(|point| START + (segment * 4 + point) * MINUTE),
            );
        }
        let_it_run(&engine);
    };
    let count = i64::try_from(FAN_OUT).unwrap() - 1;
    write_segments(0, count);
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    is_failing.store(false, Ordering::SeqCst);
    settle(&setup, &engine);
    let done = |engine: &Engine| engine.shared.lock_files().store.rollups()[0].done_segments;
    assert!(done(&engine) > 0);
    write_segments(count, 3 * count);
    settle(&setup, &engine);
    write(&engine, "other", [START + DAY]);
    // Periods after the clock could still get points.
    setup.clock.advance(HOUR);
    settle(&setup, &engine);
    let (done, live) = (done(&engine), engine.disk_segment_count());
    // Those with only values, or other points, wait for more before the manifest records them.
    assert!(
        live as u64 - done < SEGMENTS_PER_ROUND as u64,
        "{done} of {live}"
    );
    assert!(live < usize::try_from(4 * count).unwrap(), "{live}");
    let points = usize::try_from(16 * count).unwrap();
    assert_eq!(read(&engine, "cpu").len(), points);
    assert_eq!(minutes(&engine, "").len(), points);
}

#[test]
fn segments_that_a_merge_holds_are_recorded_once_it_is_over() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let is_failing = Arc::new(AtomicBool::new(true));
    let shared: Arc<OnceLock<Weak<Shared>>> = Arc::default();
    let call = {
        let (is_failing, shared) = (Arc::clone(&is_failing), Arc::clone(&shared));
        move |reached| {
            if reached == Stage::RollupWritten && is_failing.load(Ordering::SeqCst) {
                return Err(io::Error::other("held up"));
            }
            // The segments that the rollup is done with are merged with the one of its values. While that merge isn't
            // over yet, the rollup tries again to record them.
            if reached == Stage::MergeWritten && is_failing.swap(false, Ordering::SeqCst) {
                let shared = shared.get().and_then(Weak::upgrade).unwrap();
                let signals = &shared.rollup_signals;
                signals.request();
                wait_until("the rollups", || signals.is_idle());
            }
            Ok(())
        }
    };
    let engine = setup.open_with(directory.path(), call);
    shared.set(Arc::downgrade(&engine.shared)).unwrap();
    for segment in 0..2 {
        write(
            &engine,
            "cpu",
            (0..4).map(|point| START + (segment * 4 + point) * MINUTE),
        );
    }
    let_it_run(&engine);
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    wait_until("the merge", || !is_failing.load(Ordering::SeqCst));
    settle(&setup, &engine);
    let store = &engine.shared.lock_files().store;
    assert_eq!(store.rollups()[0].done_segments, 1);
    assert_eq!(store.segments().len(), 1);
}

#[test]
fn nothing_is_shown_before_all_points_are_in_a_new_rollup() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let is_failing = Arc::new(AtomicBool::new(true));
    let call = failing_at(Stage::RollupWritten, &is_failing);
    let engine = setup.open_with(directory.path(), call);
    for segment in 0..12 {
        write(
            &engine,
            "cpu",
            (0..4).map(|point| START + (segment * 4 + point) * MINUTE),
        );
    }
    let_it_run(&engine);
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    wait_until("the first values", || {
        engine.metrics().rollup_points.get() > 0
    });
    assert!(minutes(&engine, "").is_empty());
    assert_eq!(status(&engine).complete, None);
    is_failing.store(false, Ordering::SeqCst);
    // Periods after the clock could still get points.
    setup.clock.advance(HOUR);
    settle(&setup, &engine);
    assert_eq!(minutes(&engine, "").len(), 47);
}

#[test]
fn a_damaged_block_leaves_out_only_the_periods_that_need_it() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let engine = setup.open(directory.path());
    // The damaged block spans two minutes, so its values have to be read. The first minute also has points in the
    // other segment.
    write(
        &engine,
        "cpu",
        [START, START + 1, START + MINUTE, START + MINUTE + 1],
    );
    wait_until("a segment", || engine.disk_segment_count() == 1);
    write(
        &engine,
        "cpu",
        [
            START + 2,
            START + 3,
            START + 5 * MINUTE,
            START + 5 * MINUTE + 1,
        ],
    );
    wait_until("two segments", || engine.disk_segment_count() == 2);
    let path = engine.shared.read_memory().disk()[0].path().to_owned();
    crate::checkpoint::tests::damage_block(&path, 0);
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    // So that the last minute is over.
    write(&engine, "other", [START + HOUR]);
    setup.clock.advance(HOUR);
    settle(&setup, &engine);
    // The first two minutes would miss points, whether a query fails on the block or leaves it out and says so.
    assert_eq!(
        minutes(&engine, ""),
        [(START + 5 * MINUTE, [1.0, 1.0, 2.0, 2.0])]
    );
    assert!(engine.metrics().rollup_skipped_periods.get() >= 2);
    assert_eq!(engine.status().rollup_failure, None);
}

#[test]
fn markers_dont_count() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let engine = setup.open(directory.path());
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    let end = f64::from_bits(STALE_MARKER);
    write_values(
        &engine,
        "cpu",
        [
            (START, 2.0),
            (START + MINUTE, 3.0),
            (START + MINUTE + 1, end),
            (START + 2 * MINUTE, end),
            (START + 3 * MINUTE, 4.0),
        ],
    );
    // So that the last minute is over.
    write(&engine, "other", [START + HOUR]);
    setup.clock.advance(HOUR);
    settle(&setup, &engine);
    let before = minutes(&engine, "");
    assert_eq!(
        before,
        [
            (START, [2.0, 2.0, 2.0, 1.0]),
            (START + MINUTE, [3.0, 3.0, 3.0, 1.0]),
            (START + 3 * MINUTE, [4.0, 4.0, 4.0, 1.0]),
        ]
    );

    // A marker replaces the only point of the first minute, which then has no value anymore.
    write_values(&engine, "cpu", [(START, end)]);
    settle(&setup, &engine);
    assert_eq!(minutes(&engine, ""), before[1..]);
}

#[test]
fn a_follower_gets_rollups_series_and_values_from_its_primary_and_calculates_nothing() {
    let (primary_directory, replica_directory) = (tempdir().unwrap(), tempdir().unwrap());
    let setup = forever();
    let primary = setup.open_replicated(primary_directory.path());
    let replica = setup.open_following(replica_directory.path());
    let description = crate::Description {
        retention: None,
        labels: vec![("team".into(), "web".into())],
    };
    primary
        .create_series(key("cpu"), description.clone())
        .unwrap();
    primary.set_rollup(rollup("cpu", MINUTE)).unwrap();
    write_values(&primary, "cpu", [(START, 3.0), (START + 10, 5.0)]);
    write_values(
        &primary,
        "cpu",
        [(START + MINUTE, 7.0), (START + 2 * MINUTE, 1.0)],
    );

    // The points alone give the follower no values.
    let points = crate::replication::tests::changes_after(&primary, 0);
    replica.apply_changes(&points).unwrap();
    settle(&setup, &replica);
    assert!(minutes(&replica, "").is_empty());
    // It wrote nothing of its own.
    assert_eq!(replica.replication_position(), Some(points.len() as u64));
    assert_eq!(replica.rollups()[0].rollup, primary.rollups()[0].rollup);
    assert_eq!(
        replica.description(&key("cpu")).as_deref(),
        Some(&description)
    );

    settle(&setup, &primary);
    let expected = minutes(&primary, "");
    assert_eq!(expected.len(), 2);
    // A round can come before the clock moves on. How complete the values are after that goes into the log with the next
    // points.
    write_values(&primary, "cpu", [(START + 2 * MINUTE + 10, 1.0)]);
    let after = replica.replication_position().unwrap();
    let values = crate::replication::tests::changes_after(&primary, after);
    replica.apply_changes(&values).unwrap();
    roll(&replica);
    assert_eq!(minutes(&replica, ""), expected);
    assert_eq!(
        replica.replication_position(),
        primary.replication_position()
    );

    primary.remove_rollup("cpu:1m").unwrap();
    let after = replica.replication_position().unwrap();
    let removal = crate::replication::tests::changes_after(&primary, after);
    replica.apply_changes(&removal).unwrap();
    assert!(replica.rollups().is_empty());
}

/// Returns a primary, and the directory of a follower that has its points in a segment, but none of the values.
fn follower_without_values(setup: &Setup, directory: &Path) -> (tempfile::TempDir, Engine) {
    let primary_directory = tempdir().unwrap();
    let primary = setup.open_replicated(primary_directory.path());
    let follower = setup.open_following(directory);
    primary.set_rollup(rollup("cpu", MINUTE)).unwrap();
    write_values(&primary, "cpu", [(START, 3.0), (START + MINUTE, 5.0)]);
    write_values(
        &primary,
        "cpu",
        [(START + 2 * MINUTE, 7.0), (START + 3 * MINUTE, 1.0)],
    );
    let points = crate::replication::tests::changes_after(&primary, 0);
    follower.apply_changes(&points).unwrap();
    settle(setup, &follower);
    assert!(follower.disk_segment_count() > 0);
    drop(follower);
    (primary_directory, primary)
}

/// Its own values would take the places of its primary's next changes, which it would then never ask for.
#[test]
fn a_follower_that_starts_again_calculates_nothing() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let (_primary_directory, primary) = follower_without_values(&setup, directory.path());
    let follower = setup.open_following(directory.path());
    let position = follower.replication_position();
    settle(&setup, &follower);
    assert_eq!(follower.replication_position(), position);
    assert!(minutes(&follower, "").is_empty());

    write_values(&primary, "cpu", [(START + 10 * MINUTE, 9.0)]);
    settle(&setup, &primary);
    let changes = crate::replication::tests::changes_after(&primary, position.unwrap());
    follower.apply_changes(&changes).unwrap();
    settle(&setup, &follower);
    assert_eq!(minutes(&follower, ""), minutes(&primary, ""));
    assert_eq!(values(&follower, "cpu"), values(&primary, "cpu"));
}

/// A server can begin to follow another one while it calculates values.
#[test]
fn a_round_that_goes_on_stores_nothing_once_the_server_follows_another_one() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let (_primary_directory, _primary) = follower_without_values(&setup, directory.path());
    let follower = setup.open_following(directory.path());
    let position = follower.replication_position();
    let shared = &follower.shared;
    let segments = shared.lock_files().store.segments().to_vec();
    let rules = shared.rules.get();
    let rule = rules.rollups().active().next().unwrap();
    let mut round = super::round::Round::new(shared, rule, false);
    let result = round.calculate(&segments, None);
    assert!(matches!(result, Err(super::round::Halt::Changed)));
    assert_eq!(follower.replication_position(), position);

    // The other way around: once it is the primary, it calculates what is missing.
    follower.set_following(false);
    settle(&setup, &follower);
    assert_eq!(minutes(&follower, "").len(), 3);
    assert!(follower.replication_position() > position);
    let after = follower.replication_position();
    follower.set_following(true);
    settle(&setup, &follower);
    assert_eq!(follower.replication_position(), after);
}

/// Whatever a follower finds at its start, only its primary's changes move its position.
#[test]
fn only_the_primary_moves_the_position_of_a_follower() {
    let directories = (tempdir().unwrap(), tempdir().unwrap());
    let setup = Setup::default();
    let primary = setup.open_replicated(directories.0.path());
    let mut follower = setup.open_following(directories.1.path());
    let old = START - 2 * DAY;
    let points = |from: i64| (0..6).map(move |minute| (from + minute * MINUTE, 1.0));
    write_values(&primary, "cpu", points(old));
    write_values(&primary, "a", points(old));
    let mut expected = 0;
    for step in 0..6 {
        match step {
            0 => primary.set_rollup(rollup("cpu", MINUTE)).unwrap(),
            1 => {
                primary
                    .create_series(key("b"), crate::Description::default())
                    .unwrap();
                primary
                    .create_rule(&key("a"), &key("b"), RollupFunctions::SUM, MINUTE)
                    .unwrap();
            }
            2 => primary
                .delete_series(key("cpu"), START + 1, START + MINUTE)
                .unwrap(),
            3 => primary
                .set_retention(key_selector("a"), "2h".parse().unwrap())
                .unwrap(),
            4 => primary
                .delete_series(key("a"), START, START + 2 * MINUTE)
                .unwrap(),
            _ => settle(&setup, &primary),
        }
        write_values(&primary, "cpu", points(START + step * HOUR));
        write_values(&primary, "a", points(START + step * HOUR));
        let changes = crate::replication::tests::changes_after(&primary, expected);
        expected = follower.apply_changes(&changes).unwrap();
        // Everything that waits for time can happen: rounds, points that expire, and merges.
        for start in 0..3 {
            follower.note_primary_time(setup.clock.now().wall);
            settle(&setup, &follower);
            assert_eq!(
                follower.replication_position(),
                Some(expected),
                "step {step}, start {start}"
            );
            drop(follower);
            follower = setup.open_following(directories.1.path());
        }
        setup.clock.advance(HOUR);
    }
    settle(&setup, &primary);
    let changes = crate::replication::tests::changes_after(&primary, expected);
    follower.apply_changes(&changes).unwrap();
    assert_eq!(
        follower.replication_position(),
        primary.replication_position()
    );
}

#[test]
fn a_follower_removes_old_points_by_its_primarys_clock() {
    let (primary_directory, replica_directory) = (tempdir().unwrap(), tempdir().unwrap());
    let setup = Setup::default();
    let primary = setup.open_replicated(primary_directory.path());
    let replica = setup.open_following(replica_directory.path());
    write(
        &primary,
        "cpu",
        [
            START - 2 * DAY,
            START - 2 * DAY + 1,
            START - DAY - 2,
            START - DAY - 1,
        ],
    );
    write(&primary, "cpu", [START, START + 1, START + 2, START + 3]);
    let changes = crate::replication::tests::changes_after(&primary, 0);
    replica.apply_changes(&changes).unwrap();
    wait_until("two segments", || replica.disk_segment_count() == 2);

    // Without the primary's time, nothing goes.
    let_it_run(&replica);
    assert_eq!(replica.point_count(), 8);
    replica.note_primary_time(setup.clock.now().wall);
    wait_until("the old points to go", || replica.point_count() == 4);
}
