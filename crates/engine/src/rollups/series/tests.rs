use nova_types::{
    LabelSet, MAX_WRITTEN_SERIES_BYTES, Point, Retention, STORED_LABEL_BYTES, SeriesKey,
};
use tempfile::tempdir;

use crate::{
    Description, Engine, EngineError,
    retention::tests::{DAY, HOUR, START, read, write},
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
        ("a", "missing", "the key does not exist"),
        ("missing", "c", "the key does not exist"),
        (
            "a",
            "a",
            "the source key and destination key should be different",
        ),
        ("b", "c", "the source key already has a source rule"),
        ("c", "b", "the destination key already has a src rule"),
        ("c", "a", "the destination key already has a dst rule"),
        (
            "c",
            "d",
            &format!(
                "the destination has a point at {START}, and the source has none, so the rule would have values for \
                 all times"
            ),
        ),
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

#[test]
fn points_with_old_timestamps_count_if_the_source_was_empty() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let engine = setup.open(directory.path());
    create(&engine, "cpu", None);
    create(&engine, "cpu_sum", None);
    engine
        .create_rule(&key("cpu"), &key("cpu_sum"), RollupFunctions::SUM, MINUTE)
        .unwrap();
    // Twenty years ago, as an import or an example for Redis writes them.
    let old = START - 20 * 365 * 24 * HOUR;
    write_values(
        &engine,
        "cpu",
        [(old, 1.0), (old + 1, 2.0), (old + MINUTE, 4.0)],
    );
    write(&engine, "other", [START + HOUR]);
    settle(&setup, &engine);
    assert_eq!(
        values(&engine, "cpu_sum"),
        [(old, 3.0), (old + MINUTE, 4.0)]
    );
}

#[test]
fn the_period_of_the_newest_point_of_the_source_stays_out() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let engine = setup.open(directory.path());
    write_values(
        &engine,
        "cpu",
        [(START + 10, 1.0), (START + MINUTE + 5, 2.0)],
    );
    create(&engine, "cpu_count", None);
    engine
        .create_rule(
            &key("cpu"),
            &key("cpu_count"),
            RollupFunctions::COUNT,
            MINUTE,
        )
        .unwrap();
    let points = [
        // Older than the newest point, and in its period.
        (START + 20, 1.0),
        (START + MINUTE + 30, 1.0),
        (START + 2 * MINUTE + 1, 1.0),
        (START + 2 * MINUTE + 2, 1.0),
    ];
    write_values(&engine, "cpu", points);
    write(&engine, "other", [START + HOUR]);
    settle(&setup, &engine);
    assert_eq!(values(&engine, "cpu_count"), [(START + 2 * MINUTE, 2.0)]);
}

#[test]
fn a_rule_can_be_deleted_and_created_again_on_the_same_destination() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let engine = setup.open(directory.path());
    create(&engine, "cpu", None);
    create(&engine, "cpu_max", None);
    let (source, destination) = (key("cpu"), key("cpu_max"));
    engine
        .create_rule(&source, &destination, RollupFunctions::MAX, MINUTE)
        .unwrap();
    write_values(&engine, "cpu", [(START, 1.0), (START + MINUTE, 2.0)]);
    write(&engine, "other", [START + HOUR]);
    settle(&setup, &engine);
    assert_eq!(
        values(&engine, "cpu_max"),
        [(START, 1.0), (START + MINUTE, 2.0)]
    );
    // Its values are all older than the first value of the new rule, which starts after the newest point.
    engine.delete_rule(&source, &destination).unwrap();
    engine
        .create_rule(&source, &destination, RollupFunctions::AVG, MINUTE)
        .unwrap();
    write_values(
        &engine,
        "cpu",
        [(START + 2 * MINUTE, 3.0), (START + 2 * MINUTE + 1, 4.0)],
    );
    write(&engine, "other", [START + 2 * HOUR]);
    settle(&setup, &engine);
    let expected = [
        (START, 1.0),
        (START + MINUTE, 2.0),
        (START + 2 * MINUTE, 3.5),
    ];
    assert_eq!(values(&engine, "cpu_max"), expected);
    // A point that a value could replace is in the way.
    engine.delete_rule(&source, &destination).unwrap();
    engine
        .write(destination.clone(), &Point::new(START + DAY, 9.0))
        .unwrap();
    let refused = engine.create_rule(&source, &destination, RollupFunctions::MAX, MINUTE);
    assert_eq!(
        refusal(refused),
        format!(
            "INVALID_ROLLUP invalid rollup: the destination has a point at {}, and only points before the first \
             value of the rule, at {}, can stay",
            START + DAY,
            START + 3 * MINUTE
        )
    );
}

#[test]
fn the_start_of_a_rule_stays_after_a_restart() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let engine = setup.open(directory.path());
    write_values(&engine, "cpu", [(START + 5, 1.0)]);
    create(&engine, "cpu_min", None);
    engine
        .create_rule(&key("cpu"), &key("cpu_min"), RollupFunctions::MIN, MINUTE)
        .unwrap();
    // Newer points before the restart don't move the start.
    write_values(
        &engine,
        "cpu",
        [(START + MINUTE, 5.0), (START + 2 * MINUTE, 6.0)],
    );
    drop(engine);
    let engine = setup.open(directory.path());
    write_values(
        &engine,
        "cpu",
        [(START + 10, 0.0), (START + MINUTE + 1, 4.0)],
    );
    write(&engine, "other", [START + HOUR]);
    settle(&setup, &engine);
    assert_eq!(
        values(&engine, "cpu_min"),
        [(START + MINUTE, 4.0), (START + 2 * MINUTE, 6.0)]
    );
}

/// The longest key that a client may write, with names of labels that only mean themselves in quotes, and values
/// that are quotes, so that its text is twice as long.
fn longest(metric: &str) -> SeriesKey {
    let names = ["a=\"b\",c", "two\nlines", "x}", "plain"];
    let short = (names.len() - 1) * (1 + STORED_LABEL_BYTES);
    let name_bytes: usize = names.iter().map(|name| name.len()).sum();
    let rest = MAX_WRITTEN_SERIES_BYTES - metric.len() - name_bytes - short - STORED_LABEL_BYTES;
    let values = names.iter().enumerate().map(|(at, name)| {
        let length = if at == names.len() - 1 { rest } else { 1 };
        (*name, "\"".repeat(length))
    });
    let key = SeriesKey::new(key(metric).metric, LabelSet::new(values).unwrap());
    assert!(
        key.to_string().len() > 2 * 12_000,
        "{}",
        key.to_string().len()
    );
    key
}

/// A rule between two of the longest keys is kept in the file of rules, the log, and a replica, and listed after a
/// restart.
#[test]
fn a_rule_between_the_longest_keys_stays_after_a_restart_and_on_a_replica() {
    use crate::replication::tests::changes_after;

    let (primary_directory, replica_directory) = (tempdir().unwrap(), tempdir().unwrap());
    let (on_primary, on_replica) = (forever(), forever());
    let primary = on_primary.open_replicated(primary_directory.path());
    let replica = on_replica.open_replicated(replica_directory.path());
    let (source, destination) = (longest("cpu"), longest("cpu_min"));
    primary
        .write(source.clone(), &Point::new(START + 5, 2.0))
        .unwrap();
    let description = Description {
        retention: None,
        labels: Vec::new(),
    };
    primary
        .create_series(destination.clone(), description)
        .unwrap();
    primary
        .create_rule(&source, &destination, RollupFunctions::MIN, MINUTE)
        .unwrap();
    replica.apply_changes(&changes_after(&primary, 0)).unwrap();
    let check = |engine: &Engine| {
        let rules = engine.rules_of_series(&source);
        let destinations: Vec<_> = rules
            .destinations
            .iter()
            .map(|rule| &rule.destination)
            .collect();
        assert_eq!(destinations, [&destination]);
        assert_eq!(
            engine.rules_of_series(&destination).source,
            Some(source.clone())
        );
        let names: Vec<_> = engine
            .rollups()
            .into_iter()
            .map(|status| status.rollup.name)
            .collect();
        assert_eq!(names, [destination.to_string()]);
    };
    check(&primary);
    check(&replica);
    drop(primary);
    let primary = on_primary.open_replicated(primary_directory.path());
    check(&primary);
    primary
        .write(source.clone(), &Point::new(START + MINUTE + 1, 3.0))
        .unwrap();
    primary
        .write(source.clone(), &Point::new(START + 2 * MINUTE, 1.0))
        .unwrap();
    write(&primary, "other", [START + HOUR]);
    settle(&on_primary, &primary);
    let points = primary.range(&destination, i64::MIN, i64::MAX).unwrap();
    let values: Vec<_> = points
        .iter()
        .map(|point| (point.timestamp, point.value))
        .collect();
    assert_eq!(values, [(START + MINUTE, 3.0), (START + 2 * MINUTE, 1.0)]);
}
