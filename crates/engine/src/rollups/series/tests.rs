use nova_types::{Point, Retention, SeriesKey};
use tempfile::tempdir;

use crate::{
    Description, Engine, EngineError,
    retention::tests::{HOUR, START, read, write},
    rollups::{
        RollupFunctions,
        tests::{MINUTE, forever, settle, write_values},
    },
};

fn key(text: &str) -> SeriesKey {
    text.parse().unwrap()
}

fn create(engine: &Engine, series: &str, retention: Option<Retention>) {
    let description = Description {
        retention,
        labels: Vec::new(),
    };
    engine.create_series(key(series), description).unwrap();
}

fn values(engine: &Engine, series: &str) -> Vec<(i64, f64)> {
    let points = engine.range(&key(series), i64::MIN, i64::MAX).unwrap();
    points
        .iter()
        .map(|point| (point.timestamp, point.value))
        .collect()
}

fn refusal(result: Result<(), EngineError>) -> String {
    let error = result.unwrap_err();
    format!("{} {error}", error.code())
}

#[test]
fn a_rule_keeps_one_value_per_period_from_the_first_period_after_it() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let engine = setup.open(directory.path());
    // The period in which the rule is created had points before it.
    write_values(&engine, r#"cpu{host="a"}"#, [(START + 10, 9.0)]);
    create(&engine, "cpu_avg", None);
    let source = key(r#"cpu{host="a"}"#);
    engine
        .create_rule(&source, &key("cpu_avg"), RollupFunctions::AVG, MINUTE)
        .unwrap();
    let points = [
        (START + 20, 5.0),
        (START + MINUTE, 1.0),
        (START + MINUTE + 1, 2.0),
        (START + 2 * MINUTE, 4.0),
    ];
    write_values(&engine, r#"cpu{host="a"}"#, points);
    // Another series of the metric has nothing to do with it.
    write_values(&engine, r#"cpu{host="b"}"#, [(START + MINUTE, 100.0)]);
    write(&engine, "other", [START + HOUR]);
    settle(&setup, &engine);
    assert_eq!(
        values(&engine, "cpu_avg"),
        [(START + MINUTE, 1.5), (START + 2 * MINUTE, 4.0)]
    );
    let refused = engine.write(key("cpu_avg"), &Point::new(START, 1.0));
    assert!(refusal(refused).starts_with("ROLLUP_OUTPUT "));

    // The values stay, and the destination is an ordinary series again.
    engine.delete_rule(&source, &key("cpu_avg")).unwrap();
    engine
        .write(key("cpu_avg"), &Point::new(START, 1.0))
        .unwrap();
    assert_eq!(values(&engine, "cpu_avg").len(), 3);
    let again = engine.delete_rule(&source, &key("cpu_avg"));
    assert!(refusal(again).starts_with("UNKNOWN_ROLLUP "));
}

#[test]
fn a_rule_survives_a_restart_and_keeps_values_as_long_as_its_destination() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let engine = setup.open(directory.path());
    create(&engine, "cpu", None);
    create(
        &engine,
        "cpu_max",
        Some(Retention::from_millis(30 * 24 * 3_600_000)),
    );
    engine
        .create_rule(&key("cpu"), &key("cpu_max"), RollupFunctions::MAX, MINUTE)
        .unwrap();
    drop(engine);
    let engine = setup.open(directory.path());
    let status = engine.rollups();
    assert_eq!(status.len(), 1);
    assert_eq!(status[0].rollup.name, "cpu_max");
    assert_eq!(
        status[0].rollup.retention,
        Retention::from_millis(30 * 24 * 3_600_000)
    );
    write_values(
        &engine,
        "cpu",
        [(START + MINUTE, 3.0), (START + MINUTE + 5, 7.0)],
    );
    write(&engine, "other", [START + HOUR]);
    settle(&setup, &engine);
    assert_eq!(values(&engine, "cpu_max"), [(START + MINUTE, 7.0)]);
    assert!(read(&engine, "cpu").len() == 2);
}

#[test]
fn rules_that_redis_refuses_are_refused() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let engine = setup.open(directory.path());
    for series in ["a", "b", "c", "d"] {
        create(&engine, series, None);
    }
    write(&engine, "d", [START]);
    let rule = |source: &str, destination: &str| {
        engine.create_rule(
            &key(source),
            &key(destination),
            RollupFunctions::SUM,
            MINUTE,
        )
    };
    rule("a", "b").unwrap();
    for (source, destination, reason) in [
        ("a", "missing", "the destination doesn't exist"),
        ("missing", "c", "the source doesn't exist"),
        (
            "a",
            "a",
            "the source and the destination are the same series",
        ),
        ("b", "c", "the source has the values of a rule"),
        (
            "c",
            "b",
            "the destination is already the source or the destination of a rule",
        ),
        (
            "c",
            "a",
            "the destination is already the source or the destination of a rule",
        ),
        ("c", "d", "the destination has points"),
    ] {
        let found = refusal(rule(source, destination));
        assert_eq!(
            found,
            format!("INVALID_ROLLUP invalid rollup: {reason}"),
            "{source} {destination}"
        );
    }
    // A source can have several rules, as in Redis.
    rule("a", "c").unwrap();
    assert_eq!(engine.rollups().len(), 2);
}
