//! Rollups while the clock is set. The values of a rollup depend only on its points, so none may miss a point that hadn't
//! expired when it arrived, whatever the clock was before or after that.

use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    time::Duration,
};

use nova_query::Function;
use nova_types::Point;
use tempfile::tempdir;

use super::{
    late::tests::aggregate,
    tests::{MINUTE, failing_at, roll, rollup, settle, write_values},
};
use crate::{
    Engine,
    checkpoint::Stage,
    replication::tests::changes_after,
    retention::tests::{DAY, HOUR, START, Setup, key, let_it_run, stored_before},
};

/// Points stay for three hours. Those that expired stay on the disk for an hour of time that passes, so that a clock that
/// is set back right away finds them again.
fn setup() -> Setup {
    Setup {
        retention: "3h",
        delay: Duration::from_secs(3_600),
        ..Setup::default()
    }
}

fn sums(engine: &Engine) -> Vec<String> {
    aggregate(engine, "cpu:1h", Function::Sum, HOUR)
}

fn expected(sums: &[(i64, f64)]) -> [String; 1] {
    let points = sums.iter();
    let points = points.map(|&(start, sum)| Point::new(start, sum));
    let points: Vec<_> = points.collect();
    [format!("{:?} {points:?}", key("cpu").labels)]
}

/// Writes points in two periods, and lets a round take them in by a clock that is two days ahead.
fn with_a_round_ahead(setup: &Setup, engine: &Engine) {
    engine.set_rollup(rollup("cpu", HOUR)).unwrap();
    setup.clock.advance(3 * MINUTE);
    let points = [(START - HOUR, 1.0), (START + 1, 2.0), (START + MINUTE, 4.0)];
    write_values(engine, "cpu", points);
    write_values(engine, "other", [(START + 2 * MINUTE, 0.0)]);
    setup.clock.advance(HOUR);
    setup.clock.jump(2 * DAY);
    roll(engine);
    let complete = engine.rollups()[0].complete.unwrap();
    assert!(complete > START + DAY, "{complete}");
    setup.clock.jump(-2 * DAY);
    let_it_run(engine);
}

/// Lets the points of the first periods expire, and enough time pass to remove them.
fn expire(setup: &Setup, engine: &Engine) {
    setup.clock.advance(6 * HOUR);
    write_values(engine, "other", [(setup.clock.now().wall, 0.0)]);
    for _ in 0..10 {
        settle(setup, engine);
    }
}

/// Holds the rounds of an engine that it opens for as long as the flag is set.
fn open(setup: &Setup, directory: &Path, is_held: &Arc<AtomicBool>) -> Engine {
    setup.open_with(directory, failing_at(Stage::RollupCalculated, is_held))
}

/// The points stay until a round has taken them in, however long that takes, also after a start.
#[test]
fn points_that_come_after_a_clock_was_ahead_wait_for_their_rollup() {
    for (when, is_restarted) in [
        ("late", false),
        ("late", true),
        ("behind", false),
        ("behind", true),
    ] {
        let case = format!("{when}, restarted: {is_restarted}");
        let (directory, setup) = (tempdir().unwrap(), setup());
        let is_held = Arc::new(AtomicBool::new(false));
        let mut engine = open(&setup, directory.path(), &is_held);
        with_a_round_ahead(&setup, &engine);
        is_held.store(true, SeqCst);
        let right = if when == "late" {
            write_values(&engine, "cpu", [(START - HOUR + 5, 16.0)]);
            vec![(START - HOUR, 17.0), (START, 6.0)]
        } else {
            // A clock that is a day behind takes a point of that day.
            setup.clock.jump(-DAY);
            write_values(&engine, "cpu", [(START - DAY + 5, 16.0)]);
            setup.clock.jump(DAY);
            vec![(START - DAY, 16.0), (START - HOUR, 1.0), (START, 6.0)]
        };
        let right = expected(&right);
        assert_eq!(sums(&engine), right, "{case}");
        if is_restarted {
            drop(engine);
            engine = open(&setup, directory.path(), &is_held);
        }

        expire(&setup, &engine);
        assert_eq!(sums(&engine), right, "{case}, without a round");
        let frozen = engine.rollups()[0].frozen;
        assert!(frozen.is_none_or(|frozen| frozen <= START - HOUR), "{case}");

        is_held.store(false, SeqCst);
        expire(&setup, &engine);
        assert_eq!(stored_before(&engine, "cpu", START + HOUR), 0, "{case}");
        assert_eq!(sums(&engine), right, "{case}, without the points");
    }
}

/// Once the clock is right again, rounds go on at once, and not only when the time comes at which it was wrong.
#[test]
fn rounds_go_on_at_once_after_a_clock_was_ahead() {
    for is_restarted in [false, true] {
        let (directory, setup) = (tempdir().unwrap(), setup());
        let mut engine = setup.open(directory.path());
        with_a_round_ahead(&setup, &engine);
        if is_restarted {
            drop(engine);
            engine = setup.open(directory.path());
        }
        write_values(&engine, "cpu", [(START - HOUR + 5, 16.0)]);
        settle(&setup, &engine);
        let stored = engine.range(&key("cpu:1h:sum"), START - HOUR, START - HOUR);
        let right = [Point::new(START - HOUR, 17.0)];
        assert_eq!(stored.unwrap(), right, "restarted: {is_restarted}");
    }
}

/// A replica goes by what its primary says, so it knows a time that is still to come as well.
#[test]
fn a_replica_keeps_points_that_come_after_the_clock_of_its_primary_was_ahead() {
    let (directories, setup) = ((tempdir().unwrap(), tempdir().unwrap()), setup());
    let is_held = Arc::new(AtomicBool::new(false));
    let hold = failing_at(Stage::RollupCalculated, &is_held);
    let primary = setup.open_replicated_with(directories.0.path(), hold);
    let replica = setup.open_following(directories.1.path());
    let send = || {
        replica.note_primary_time(setup.clock.now().wall);
        let changes = changes_after(&primary, replica.replication_position().unwrap());
        replica.apply_changes(&changes).unwrap();
    };
    with_a_round_ahead(&setup, &primary);
    send();
    roll(&replica);
    let complete = replica.rollups()[0].complete.unwrap();
    assert!(complete > START + DAY, "{complete}");

    is_held.store(true, SeqCst);
    write_values(&primary, "cpu", [(START - HOUR + 5, 16.0)]);
    send();
    setup.clock.advance(6 * HOUR);
    write_values(&primary, "other", [(setup.clock.now().wall, 0.0)]);
    send();
    for _ in 0..10 {
        settle(&setup, &replica);
        replica.note_primary_time(setup.clock.now().wall);
    }
    let right = expected(&[(START - HOUR, 17.0), (START, 6.0)]);
    assert_eq!(sums(&replica), right);

    // It becomes the primary before the value has come.
    replica.set_following(false);
    expire(&setup, &replica);
    assert_eq!(stored_before(&replica, "cpu", START + HOUR), 0);
    assert_eq!(sums(&replica), right, "as the primary");
}
