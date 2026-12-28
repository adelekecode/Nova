//! Rollups while the clock is set forward and back, as when a person or a time server corrects a clock that was wrong.
//! The values of a rollup depend only on its points, so a clock that moves never makes one disappear, show twice or
//! change. Only what the points' limit hides depends on the clock.

use std::time::Duration;

use nova_types::Point;
use tempfile::tempdir;

use super::{NEWER, check_last_period, let_points_go_or_wait_a_day, with_a_last_period};
use crate::{
    Engine,
    retention::tests::{DAY, HOUR, START, Setup, key},
    rollups::tests::{MINUTE, roll, settle, write_values},
};

/// Points stay for three hours, and values forever. Points that expired stay on the disk for an hour of time that
/// passes, so that a clock that is set back right away finds them again.
fn with_short_retention_and_a_delay() -> Setup {
    Setup {
        retention: "3h",
        delay: Duration::from_secs(3_600),
        ..Setup::default()
    }
}

fn delete(engine: &Engine, from: i64, to: i64) {
    for series in ["a", "cpu"] {
        engine.delete_series(key(series), from, to).unwrap();
    }
}

#[test]
fn values_of_rollups_stay_while_the_clock_jumps_forward_and_back() {
    let directory = tempdir().unwrap();
    let setup = with_short_retention_and_a_delay();
    let mut engine = setup.open(directory.path());
    with_a_last_period(&setup, &engine);
    setup.clock.advance(HOUR);
    settle(&setup, &engine);
    let mut expected = vec![(START - HOUR, 1.0), (START, 6.0)];
    check_last_period(&engine, &expected, "stored");

    // An hour behind, a point of the period before counts, and so do the points that are in the future now.
    setup.clock.jump(-HOUR);
    for series in ["a", "cpu"] {
        write_values(&engine, series, [(START - HOUR + 5, 16.0)]);
    }
    expected[0] = (START - HOUR, 17.0);
    check_last_period(&engine, &expected, "written with the clock behind");
    settle(&setup, &engine);
    check_last_period(&engine, &expected, "after a round with the clock behind");
    setup.clock.jump(HOUR);
    check_last_period(&engine, &expected, "with the clock right again");
    settle(&setup, &engine);
    check_last_period(
        &engine,
        &expected,
        "after a round with the clock right again",
    );

    // Ahead by two days, the points are past their limit. Since no time passed, they are still on the disk.
    setup.clock.jump(2 * DAY);
    check_last_period(&engine, &expected, "with the clock ahead");
    roll(&engine);
    check_last_period(&engine, &expected, "after a round with the clock ahead");
    drop(engine);
    engine = setup.open(directory.path());
    check_last_period(&engine, &expected, "opened with the clock ahead");

    // Back again, a deletion counts as it would have before.
    setup.clock.jump(-2 * DAY);
    check_last_period(&engine, &expected, "with the clock set back");
    delete(&engine, START + MINUTE, START + MINUTE);
    expected[1] = (START, 2.0);
    check_last_period(&engine, &expected, "deleted");
    settle(&setup, &engine);
    check_last_period(&engine, &expected, "calculated again after the deletion");

    // Time passes, and all of these points go, while their values stay.
    setup.clock.advance(6 * HOUR);
    let batch = ["a", "cpu"].map(|series| (key(series), Point::new(NEWER.0, NEWER.1)));
    engine.write_batch(batch.to_vec()).unwrap();
    expected.push(NEWER);
    let_points_go_or_wait_a_day(&engine, &expected, Some(&setup));
    drop(engine);
    engine = setup.open(directory.path());
    check_last_period(&engine, &expected, "opened again");

    // As in Redis, deleting the points of whole periods deletes their values, also once the points are gone.
    delete(&engine, START - HOUR, START + HOUR - 1);
    expected.retain(|&(start, _)| start >= START + HOUR);
    check_last_period(&engine, &expected, "deleted when the points were gone");
    drop(engine);
    engine = setup.open(directory.path());
    check_last_period(&engine, &expected, "opened after the deletion");
}
