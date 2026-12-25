//! A restore with logs to a random moment agrees with a model of the database at exactly that moment.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    thread,
    time::Duration,
};

use nova_types::{Point, Retention, Selector, SeriesKey};
use proptest::{collection::vec, prelude::*};
use tempfile::tempdir;

use super::{RestoreLogs, Until};
use crate::{
    Durability, Engine, EngineOptions, ReplicationOptions, RestoreOptions, Rollup, RollupFunctions,
    RollupOutput, restore_with_logs, system_time,
};

const SERIES: [&str; 3] = ["cpu", "mem", "disk"];
const LIMITS: [&str; 3] = ["1d", "2d", "forever"];
const HOUR: i64 = 3_600_000;
const MINUTE: i64 = 60_000;

#[derive(Clone, Debug)]
enum Change {
    Write(usize, Vec<i64>),
    Delete(usize, i64, i64),
    SetLimit(usize, usize),
    RemoveLimit(usize),
    SetRollup(usize),
    RemoveRollup(usize),
    /// Moves the points to segments, so that some logs are kept ones.
    Flush,
    /// Stops the server and starts it again, which goes on with the same log.
    Restart,
}

fn change() -> impl Strategy<Value = Change> {
    prop_oneof![
        4 => (0..3_usize, vec(0..10_i64, 1..4)).prop_map(|(series, hours)| Change::Write(series, hours)),
        2 => (0..3_usize, 0..10_i64, 0..10_i64)
            .prop_map(|(series, a, b)| Change::Delete(series, a.min(b), a.max(b))),
        1 => (0..3_usize, 0..3_usize).prop_map(|(series, limit)| Change::SetLimit(series, limit)),
        1 => (0..3_usize).prop_map(Change::RemoveLimit),
        1 => (0..3_usize).prop_map(Change::SetRollup),
        1 => (0..3_usize).prop_map(Change::RemoveRollup),
        1 => Just(Change::Flush),
        1 => Just(Change::Restart),
    ]
}

/// What the database holds at a moment.
#[derive(Clone, Debug, Default, PartialEq)]
struct Model {
    points: BTreeMap<(usize, i64), f64>,
    limits: BTreeMap<String, Retention>,
    rollups: BTreeSet<String>,
}

fn key(series: usize) -> SeriesKey {
    SERIES[series].parse().unwrap()
}

fn selector(series: usize) -> Selector {
    SERIES[series].parse().unwrap()
}

fn limit_name(series: usize) -> String {
    selector(series).normalized().to_string()
}

fn rollup(series: usize) -> Rollup {
    let selector = selector(series);
    Rollup {
        name: Rollup::default_name(&selector.metric, MINUTE),
        selector,
        width_ms: MINUTE,
        functions: RollupFunctions::ALL,
        retention: Retention::FOREVER,
        output: RollupOutput::Named,
    }
}

fn options() -> EngineOptions {
    EngineOptions {
        durability: Durability::Always,
        retention: Some(Retention::FOREVER),
        replication: Some(ReplicationOptions {
            stream: [5; 16],
            term: (1, [6; 16]),
            start: 0,
            keep_log_bytes: 1 << 30,
        }),
        ..EngineOptions::default()
    }
}

/// Carries out a change in the database and in the model. A change that the database refuses changes neither.
fn apply(engine: &Engine, model: &mut Model, change: &Change, now: i64, value: &mut f64) {
    match change {
        Change::Write(series, hours) => {
            let mut records = Vec::new();
            for hour in hours {
                *value += 1.0;
                let time = now - hour * HOUR;
                model.points.insert((*series, time), *value);
                records.push((key(*series), Point::new(time, *value)));
            }
            engine.write_batch(records).unwrap();
        }
        Change::Delete(series, first, last) => {
            let (start, end) = (now - last * HOUR, now - first * HOUR);
            engine.delete_series(key(*series), start, end).unwrap();
            model
                .points
                .retain(|&(of, time), _| of != *series || !(start..=end).contains(&time));
        }
        Change::SetLimit(series, limit) => {
            let limit: Retention = LIMITS[*limit].parse().unwrap();
            engine.set_retention(selector(*series), limit).unwrap();
            model.limits.insert(limit_name(*series), limit);
        }
        Change::RemoveLimit(series) => {
            if engine.remove_retention(selector(*series)).unwrap() {
                model.limits.remove(&limit_name(*series));
            }
        }
        Change::SetRollup(series) => {
            let rollup = rollup(*series);
            let name = rollup.name.to_string();
            if engine.set_rollup(rollup).is_ok() {
                model.rollups.insert(name);
            }
        }
        Change::RemoveRollup(series) => {
            let name = rollup(*series).name.to_string();
            if engine.remove_rollup(&name).is_ok() {
                model.rollups.remove(&name);
            }
        }
        // The caller does it, since it needs the engine itself.
        Change::Restart => {}
        Change::Flush => {
            engine.move_logs_to_segments().unwrap();
            // A new log has no mark in front of its first change, so a restore can't tell on which side of a moment
            // that change is: the precision is the distance of marks. A point that no comparison reads keeps the model
            // exact.
            let tick = Point::new(now, *value);
            engine
                .write_batch([("tick".parse().unwrap(), tick)])
                .unwrap();
        }
    }
}

fn found(directory: &Path) -> Model {
    let engine = Engine::open_with_options(
        directory,
        EngineOptions {
            retention: Some(Retention::FOREVER),
            ..EngineOptions::default()
        },
    )
    .unwrap();
    let mut model = Model::default();
    for series in 0..SERIES.len() {
        let points = engine.range(&key(series), i64::MIN, i64::MAX).unwrap();
        for point in &points {
            model.points.insert((series, point.timestamp), point.value);
        }
    }
    // Outputs of rollups that were removed keep their limits as rules of their own, which aren't compared.
    let compared: BTreeSet<_> = (0..SERIES.len()).map(limit_name).collect();
    for rule in engine.retention_rules() {
        if !compared.contains(&rule.selector.to_string()) {
            continue;
        }
        model
            .limits
            .insert(rule.selector.to_string(), rule.retention);
    }
    for status in engine.rollups() {
        model.rollups.insert(status.rollup.name.to_string());
    }
    model
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(12))]

    /// A restore to the moment after a random change has every change before it and none after, also deletions,
    /// limits and rollups. One to the end has all of them.
    #[test]
    fn a_restore_to_a_random_moment_agrees_with_a_model(
        before in vec(change(), 0..4),
        after in vec(change(), 1..14),
        chosen in any::<prop::sample::Index>(),
    ) {
        let (old, backups, places) = (tempdir().unwrap(), tempdir().unwrap(), tempdir().unwrap());
        let mut engine = Engine::open_with_options(old.path(), options()).unwrap();
        let now = system_time();
        let (mut model, mut value) = (Model::default(), 0.0);
        for change in &before {
            apply(&engine, &mut model, change, now, &mut value);
        }
        let backup = engine.back_up(backups.path(), Some("a")).unwrap().path;
        // The logs after a backup begin with a new one.
        apply(&engine, &mut Model::default(), &Change::Flush, now, &mut value);
        // The moment after each change, with the model of that moment.
        let mut moments = vec![(system_time(), model.clone())];
        for change in &after {
            // Marks are in milliseconds.
            thread::sleep(Duration::from_millis(3));
            if matches!(change, Change::Restart) {
                drop(engine);
                engine = Engine::open_with_options(old.path(), options()).unwrap();
            }
            apply(&engine, &mut model, change, now, &mut value);
            moments.push((system_time(), model.clone()));
            thread::sleep(Duration::from_millis(3));
        }
        drop(engine);

        let (moment, expected) = chosen.get(&moments).clone();
        let logs = |until| RestoreLogs { directory: old.path().to_owned(), until };
        let restored = places.path().join("moment");
        restore_with_logs(&backup, &restored, RestoreOptions::default(), &logs(Until::Time(moment))).unwrap();
        prop_assert_eq!(found(&restored), expected);

        let restored = places.path().join("end");
        let report = restore_with_logs(&backup, &restored, RestoreOptions::default(), &logs(Until::End)).unwrap();
        prop_assert!(report.logs.unwrap().is_end);
        prop_assert_eq!(found(&restored), model);
    }
}
