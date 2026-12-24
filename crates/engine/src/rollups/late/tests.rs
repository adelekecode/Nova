use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicUsize, Ordering},
    thread,
};

use nova_query::{Aggregation, Cancellation, Function, Limits, Operation, Query, TimeRange};
use nova_types::{Point, Retention, SeriesKey};
use tempfile::tempdir;

use crate::{
    Description, Engine,
    retention::tests::{DAY, HOUR, START, Setup, key, key_selector, let_it_run, write},
    rollups::{
        RollupFunctions,
        tests::{MINUTE, forever, roll, rollup, settle, write_values},
    },
};

const EVERYTHING: (i64, i64) = (i64::MIN, i64::MAX);

fn create(engine: &Engine, series: &str) {
    let description = Description {
        retention: None,
        labels: Vec::new(),
    };
    engine.create_series(key(series), description).unwrap();
}

/// Reads the destination of a rule as `TS.RANGE` does.
fn destination(engine: &Engine, series: &str, latest: bool) -> Vec<(i64, f64)> {
    let result = engine
        .query_destination(
            &key(series),
            TimeRange::new(EVERYTHING.0, EVERYTHING.1).unwrap(),
            &Operation::Points,
            latest,
            &Limits::default(),
            &Cancellation::new(),
        )
        .unwrap()
        .expect("a destination");
    assert!(result.incomplete.is_empty());
    let series = result.series.into_iter().flat_map(|series| series.points);
    series.map(|point| (point.timestamp, point.value)).collect()
}

/// Reads its newest value as `TS.GET` does.
fn newest(engine: &Engine, series: &str, latest: bool) -> Option<(i64, f64)> {
    let (point, incomplete) = engine
        .latest_of_destination(
            &key(series),
            latest,
            &Limits::default(),
            &Cancellation::new(),
        )
        .unwrap()
        .expect("a destination");
    assert!(incomplete.is_empty());
    point.map(|point: Point| (point.timestamp, point.value))
}

/// The points of one series, and what a rule makes of them.
#[derive(Default)]
struct Model(BTreeMap<i64, f64>);

impl Model {
    fn write(&mut self, engine: &Engine, series: &str, points: &[(i64, f64)]) {
        write_values(engine, series, points.iter().copied());
        self.0.extend(points.iter().copied());
    }

    fn sums(&self, width: i64) -> Vec<(i64, f64)> {
        let mut sums = BTreeMap::new();
        for (time, value) in &self.0 {
            *sums.entry(time - time.rem_euclid(width)).or_insert(0.0) += value;
        }
        sums.into_iter().collect()
    }

    /// Checks everything that a client of Redis can read of a rule with sums.
    fn check(&self, engine: &Engine, series: &str, width: i64, when: &str) {
        let expected = self.sums(width);
        let ended = &expected[..expected.len().saturating_sub(1)];
        assert_eq!(destination(engine, series, true), expected, "LATEST {when}");
        assert_eq!(destination(engine, series, false), ended, "{when}");
        assert_eq!(
            newest(engine, series, true),
            expected.last().copied(),
            "{when}"
        );
        assert_eq!(
            newest(engine, series, false),
            ended.last().copied(),
            "{when}"
        );
    }
}

fn aggregate(engine: &Engine, selector: &str, function: Function, width: i64) -> Vec<String> {
    let operation = Operation::Aggregate(Aggregation {
        function,
        bucket_width: Some(width),
        group_by: None,
    });
    let range = TimeRange::new(START - 30 * DAY, START + 30 * DAY - 1).unwrap();
    let query = Query::new(key_selector(selector), range, operation).unwrap();
    let result = engine.query(&query, &Limits::default(), &Cancellation::new());
    let result = result.unwrap();
    assert!(result.incomplete.is_empty());
    let mut found: Vec<_> = result
        .series
        .into_iter()
        .map(|series| format!("{:?} {:?}", series.key.labels, series.points))
        .collect();
    found.sort();
    found
}

/// Checks that a query by the name of a rollup agrees with one over the points.
fn check_name(engine: &Engine, name: &str, width: i64, when: &str) {
    for function in [
        Function::Min,
        Function::Max,
        Function::Sum,
        Function::Count,
        Function::Avg,
    ] {
        for every in [width, 4 * width] {
            assert_eq!(
                aggregate(engine, name, function, every),
                aggregate(engine, "cpu", function, every),
                "{function:?} every {every} {when}"
            );
        }
    }
}

#[test]
fn old_points_after_newer_ones_of_another_series_count_for_a_rule_at_once() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let engine = setup.open(directory.path());
    create(&engine, "a");
    create(&engine, "b");
    engine
        .create_rule(&key("a"), &key("b"), RollupFunctions::AVG, MINUTE)
        .unwrap();
    // The rule is done with everything up to these.
    let others = START + 30 * DAY;
    write(&engine, "other", others..others + 4);
    settle(&setup, &engine);
    let complete = engine.rollups()[0].complete;
    assert!(
        complete.is_some_and(|time| time > START + 2 * MINUTE),
        "{complete:?}"
    );
    write_values(
        &engine,
        "a",
        [
            (START, 20.0),
            (START + 30_000, 22.0),
            (START + MINUTE, 30.0),
        ],
    );
    assert_eq!(destination(&engine, "b", false), [(START, 21.0)]);
    let both = [(START, 21.0), (START + MINUTE, 30.0)];
    assert_eq!(destination(&engine, "b", true), both);
    settle(&setup, &engine);
    assert_eq!(destination(&engine, "b", false), [(START, 21.0)]);
    assert_eq!(destination(&engine, "b", true), both);
}

fn a_rule_follows_its_source(width: i64) {
    let directory = tempdir().unwrap();
    let setup = forever();
    let mut engine = setup.open(directory.path());
    write(&engine, "other", [START + 20 * DAY]);
    create(&engine, "a");
    create(&engine, "b");
    engine
        .create_rule(&key("a"), &key("b"), RollupFunctions::SUM, width)
        .unwrap();
    let mut model = Model::default();
    model.check(&engine, "b", width, "without points");
    let step = width / 3;
    for round in 0..6 {
        // Each time some days later than the last ones, and always before the point of the other series.
        let base = START + round * DAY;
        for index in 0..7 {
            model.write(&engine, "a", &[(base + index * step, 1.0)]);
            model.check(&engine, "b", width, &format!("{round} {index}"));
        }
        if round % 2 == 0 {
            settle(&setup, &engine);
            model.check(&engine, "b", width, &format!("settled {round}"));
        }
        // Into periods that have values, and one between them that has none.
        let late = [
            (base + 1, 100.0),
            (base - 5 * width, 7.0),
            (START + 2, 1000.0),
        ];
        for point in late {
            model.write(&engine, "a", &[point]);
            model.check(&engine, "b", width, &format!("late {round}"));
        }
        drop(engine);
        engine = setup.open(directory.path());
        model.check(&engine, "b", width, &format!("opened again {round}"));
        setup.clock.advance(width);
        roll(&engine);
        model.check(&engine, "b", width, &format!("after a round {round}"));
    }
}

#[test]
fn a_rule_of_a_minute_follows_its_source_at_every_step() {
    a_rule_follows_its_source(MINUTE);
}

#[test]
fn a_rule_of_an_hour_follows_its_source_at_every_step() {
    a_rule_follows_its_source(HOUR);
}

fn a_rollup_agrees_with_the_points(width: i64, name: &str) {
    let directory = tempdir().unwrap();
    let setup = forever();
    let mut engine = setup.open(directory.path());
    write(&engine, "other", [START + 20 * DAY]);
    engine.set_rollup(rollup("cpu", width)).unwrap();
    let step = width / 3;
    for round in 0..4 {
        for (host, offset) in [("a", 0), ("b", -2 * DAY), ("c", 5 * width)] {
            let series = format!(r#"cpu{{host="{host}"}}"#);
            let base = START + round * DAY + offset;
            for index in 0..5 {
                #[expect(clippy::cast_precision_loss, reason = "small numbers")]
                let value = (index * 3 - round) as f64;
                write_values(&engine, &series, [(base + index * step, value)]);
            }
            check_name(&engine, name, width, &format!("{round} {host}"));
        }
        if round % 2 == 0 {
            settle(&setup, &engine);
            check_name(&engine, name, width, &format!("settled {round}"));
        }
        write_values(
            &engine,
            r#"cpu{host="a"}"#,
            [(START + 1, 100.0), (START - 7 * width, 5.0)],
        );
        check_name(&engine, name, width, &format!("late {round}"));
        drop(engine);
        engine = setup.open(directory.path());
        check_name(&engine, name, width, &format!("opened again {round}"));
        setup.clock.advance(width);
        roll(&engine);
        check_name(&engine, name, width, &format!("after a round {round}"));
    }
}

#[test]
fn a_rollup_of_a_minute_has_old_points_of_every_series_at_once() {
    a_rollup_agrees_with_the_points(MINUTE, "cpu:1m");
}

#[test]
fn a_rollup_of_an_hour_has_old_points_of_every_series_at_once() {
    a_rollup_agrees_with_the_points(HOUR, "cpu:1h");
}

#[test]
fn a_damaged_block_leaves_a_stored_value_as_it_is() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let engine = setup.open(directory.path());
    create(&engine, "a");
    create(&engine, "b");
    engine
        .create_rule(&key("a"), &key("b"), RollupFunctions::SUM, MINUTE)
        .unwrap();
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    for series in ["a", r#"cpu{host="a"}"#] {
        write(&engine, series, [START, START + 1, START + 2, START + 3]);
        settle(&setup, &engine);
    }
    // In the middle of the block, so that its summary isn't enough.
    let late = [(START + 2, 5.0), (START + MINUTE, 1.0)];
    write(&engine, "other", [START + HOUR]);
    settle(&setup, &engine);
    let segments = engine.shared.read_memory().disk();
    let mut damaged = 0;
    for segment in segments.iter() {
        // The points, not the values.
        for series in ["a", r#"cpu{host="a"}"#] {
            let blocks = segment.get(&key(series)).into_iter();
            for block in blocks.flat_map(|series| series.blocks(i64::MIN, i64::MAX)) {
                let position = usize::try_from(block.file_range().start).unwrap();
                let mut bytes = std::fs::read(segment.path()).unwrap();
                bytes[position] ^= 1;
                std::fs::write(segment.path(), bytes).unwrap();
                damaged += 1;
            }
        }
    }
    assert_eq!(damaged, 2);
    write_values(&engine, "a", late);
    write_values(&engine, r#"cpu{host="a"}"#, late);
    let result = engine
        .query_destination(
            &key("b"),
            TimeRange::new(EVERYTHING.0, EVERYTHING.1).unwrap(),
            &Operation::Points,
            true,
            &Limits::default(),
            &Cancellation::new(),
        )
        .unwrap()
        .unwrap();
    let points = result.series.iter().flat_map(|series| &series.points);
    let points: Vec<_> = points.map(|point| (point.timestamp, point.value)).collect();
    assert_eq!(points, [(START, 4.0), (START + MINUTE, 1.0)]);
    let gaps = result.incomplete.iter().map(|gap| gap.range.start());
    assert_eq!(gaps.collect::<Vec<_>>(), [START]);
}

type Summary = fn(&[f64]) -> f64;

/// Compares every way to read a rule from `cpu{n="0"}` into `d` and the rollup `r` with series of `cpu` that have some
/// points. Whether the last period has ended can't be known once its points are older than `kept`.
pub(in crate::rollups) fn check_model(
    engine: &Engine,
    model: &[BTreeMap<i64, f64>],
    width: i64,
    kept: i64,
    when: &str,
) {
    let period = |time: i64| time - time.rem_euclid(width);
    let functions: [(Function, Summary); 4] = [
        (Function::Min, |values| {
            values.iter().copied().fold(f64::INFINITY, f64::min)
        }),
        (Function::Max, |values| {
            values.iter().copied().fold(f64::NEG_INFINITY, f64::max)
        }),
        (Function::Sum, |values| values.iter().sum()),
        (Function::Count, |values| {
            f64::from(u32::try_from(values.len()).unwrap())
        }),
    ];
    let mut periods = Vec::new();
    for points in model {
        let mut found = BTreeMap::<i64, Vec<f64>>::new();
        for (time, value) in points {
            found.entry(period(*time)).or_default().push(*value);
        }
        periods.push(found);
    }
    for (function, of) in functions {
        let series = (0..).zip(&periods);
        let series = series.filter(|(_, periods)| !periods.is_empty());
        let expected: Vec<_> = series
            .map(|(index, periods)| {
                let points = periods.iter();
                let points = points.map(|(start, values)| Point::new(*start, of(values)));
                let labels = key(&format!(r#"cpu{{n="{index}"}}"#)).labels;
                format!("{labels:?} {:?}", points.collect::<Vec<_>>())
            })
            .collect();
        assert_eq!(
            aggregate(engine, "r", function, width),
            expected,
            "{function:?} {when}"
        );
    }

    let sums = periods[0].iter();
    let sums: Vec<(i64, f64)> = sums
        .map(|(start, values)| (*start, values.iter().sum()))
        .collect();
    assert_eq!(destination(engine, "d", true), sums, "LATEST {when}");
    let found = destination(engine, "d", false);
    let (last, ended) = sums
        .split_last()
        .map_or((None, &[][..]), |(last, ended)| (Some(last), ended));
    let is_old = last.is_some_and(|(start, _)| *start < kept);
    assert!(
        found == ended || (is_old && found == sums),
        "{found:?} {when}"
    );
    // A round between the two reads can let the last points expire.
    let latest = newest(engine, "d", false);
    let is_right = latest == ended.last().copied() || (is_old && latest == last.copied());
    assert!(is_right, "{latest:?} {when}");
    assert_eq!(newest(engine, "d", true), last.copied(), "{when}");
}

#[test]
fn stored_values_stay_after_their_points_expired_and_old_ones_came() {
    let directory = tempdir().unwrap();
    // Points stay for a day.
    let setup = Setup::default();
    let mut engine = setup.open(directory.path());
    write(&engine, "other", [START]);
    create(&engine, "a");
    // The values stay longer than the points.
    let description = Description {
        retention: Some(Retention::FOREVER),
        labels: Vec::new(),
    };
    engine.create_series(key("b"), description).unwrap();
    engine
        .create_rule(&key("a"), &key("b"), RollupFunctions::SUM, MINUTE)
        .unwrap();
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    let first = START - 20 * HOUR;
    let points = [
        (first, 1.0),
        (first + 1, 2.0),
        (first + MINUTE, 4.0),
        (first + 2 * MINUTE, 8.0),
    ];
    write_values(&engine, "a", points);
    write_values(&engine, r#"cpu{host="a"}"#, points);
    let ended = [(first, 3.0), (first + MINUTE, 4.0)];
    let sums = |engine: &Engine| aggregate(engine, "cpu:1m", Function::Sum, MINUTE);
    let expected = sums(&engine);
    assert_eq!(destination(&engine, "b", false), ended);
    settle(&setup, &engine);
    assert_eq!(destination(&engine, "b", false), ended);
    assert_eq!(sums(&engine), expected);

    // The points expire, and are removed.
    setup.clock.advance(5 * HOUR);
    write(&engine, "other", [START + 5 * HOUR]);
    assert_eq!(destination(&engine, "b", false), ended);
    assert_eq!(sums(&engine), expected);
    settle(&setup, &engine);
    let_it_run(&engine);
    let all = [ended[0], ended[1], (first + 2 * MINUTE, 8.0)];
    let is_there = |engine: &Engine, when: &str| {
        let found = destination(engine, "b", false);
        assert!(
            ended.iter().all(|value| found.contains(value)),
            "{found:?} {when}"
        );
        assert_eq!(destination(engine, "b", true), all, "{when}");
        assert_eq!(sums(engine), expected, "{when}");
    };
    is_there(&engine, "removed");
    // A point for a period whose others are gone can't correct its value, nor hide it.
    write_values(&engine, "a", [(first + 2, 100.0)]);
    write_values(&engine, r#"cpu{host="a"}"#, [(first + 2, 100.0)]);
    is_there(&engine, "late");
    drop(engine);
    engine = setup.open(directory.path());
    is_there(&engine, "opened again");
    settle(&setup, &engine);
    is_there(&engine, "settled");
}

#[test]
fn values_never_disappear_or_show_twice_while_rounds_go_on() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let engine = setup.open(directory.path());
    write(&engine, "other", [START + 20 * DAY]);
    create(&engine, "a");
    create(&engine, "b");
    engine
        .create_rule(&key("a"), &key("b"), RollupFunctions::COUNT, MINUTE)
        .unwrap();
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    let cpu: SeriesKey = key(r#"cpu{host="a"}"#);
    let written = AtomicUsize::new(0);
    let periods = 400;
    thread::scope(|scope| {
        scope.spawn(|| {
            for period in 0..periods {
                let base = START + i64::try_from(period).unwrap() * MINUTE;
                let points = [0, 1].map(|index| Point::new(base + index, 1.0));
                let of_a = points.iter().map(|point| (key("a"), point.clone()));
                let of_cpu = points.iter().map(|point| (cpu.clone(), point.clone()));
                engine
                    .write_batch(of_a.chain(of_cpu).collect::<Vec<_>>())
                    .unwrap();
                written.store(period + 1, Ordering::Release);
                setup.clock.advance(MINUTE / 4);
                engine.shared.rollup_signals.request();
            }
        });
        loop {
            let before = written.load(Ordering::Acquire);
            let found = destination(&engine, "b", true);
            assert!(found.len() >= before, "{} of {before}", found.len());
            for (at, value) in found.iter().enumerate() {
                let start = START + i64::try_from(at).unwrap() * MINUTE;
                assert_eq!(*value, (start, 2.0));
            }
            let counts = aggregate(&engine, "cpu:1m", Function::Count, 60 * DAY);
            let points = aggregate(&engine, "cpu", Function::Count, 60 * DAY);
            if before == periods {
                assert_eq!(counts, points);
                break;
            }
        }
    });
}
