use nova_query::{
    Aggregation, Cancellation, Function, Limits, Operation, Query, QueryError, QueryResult,
    TimeRange,
};
use nova_types::{MetricName, SeriesKey};
use tempfile::tempdir;

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use crate::{
    Engine,
    checkpoint::Stage,
    retention::tests::{DAY, HOUR, START, Setup, key_selector, write},
    rollups::{
        Rollup, RollupFunctions,
        tests::{MINUTE, failing_at, forever, roll, rollup, settle, write_values},
    },
};

const FUNCTIONS: [Function; 5] = [
    Function::Min,
    Function::Max,
    Function::Sum,
    Function::Count,
    Function::Avg,
];

fn ask(
    engine: &Engine,
    selector: &str,
    (start, end): (i64, i64),
    function: Function,
    every: Option<i64>,
    by: Option<&[&str]>,
) -> Result<QueryResult, QueryError> {
    let operation = Operation::Aggregate(Aggregation {
        function,
        bucket_width: every,
        group_by: by.map(|names| names.iter().map(|name| (*name).to_owned()).collect()),
    });
    let range = TimeRange::new(start, end).unwrap();
    let query = Query::new(key_selector(selector), range, operation).unwrap();
    engine.query(&query, &Limits::default(), &Cancellation::new())
}

/// Returns each series with the bits of its values, and with another metric.
fn answer(result: QueryResult, metric: &str) -> Vec<(SeriesKey, Vec<(i64, u64)>)> {
    let metric = MetricName::new(metric).unwrap();
    let series = result.series.into_iter().map(|series| {
        let points = series.points.iter();
        let points = points.map(|point| (point.timestamp, point.value.to_bits()));
        let key = SeriesKey::new(metric.clone(), series.key.labels);
        (key, points.collect())
    });
    series.collect()
}

/// Numbers that look random, and are the same in every run.
struct Numbers(u64);

impl Numbers {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % limit
    }
}

/// Writes points at random times into some series, from `start` for `minutes`. Their values are whole numbers, so that
/// every sum is exact, and a few are NaN.
fn write_random(engine: &Engine, numbers: &mut Numbers, start: i64, minutes: i64) {
    for series in [
        r#"cpu{host="a",region="eu"}"#,
        r#"cpu{host="b",region="eu"}"#,
        r#"cpu{host="c",region="us"}"#,
        // The rollup doesn't select this one.
        r#"cpu{env="test",host="d",region="eu"}"#,
    ] {
        let mut time = start;
        let mut points = Vec::new();
        while time < start + minutes * MINUTE {
            let value = match numbers.below(50) {
                0 => f64::NAN,
                value => f64::from(u32::try_from(value).unwrap()) - 25.0,
            };
            points.push((time, value));
            time += 1 + i64::try_from(numbers.below(20_000)).unwrap();
        }
        write_values(engine, series, points);
    }
}

#[test]
fn a_query_by_name_agrees_with_a_query_over_the_points() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let engine = setup.open(directory.path());
    engine
        .set_rollup(rollup(r#"cpu{env!="test"}"#, MINUTE))
        .unwrap();
    let mut numbers = Numbers(17);
    write_random(&engine, &mut numbers, START, 30);
    setup.clock.advance(30 * MINUTE);
    settle(&setup, &engine);
    // These are later than the clock, so that no round can have them yet, also one that starts by itself.
    write_random(&engine, &mut numbers, START + 40 * MINUTE, 10);
    let rules = engine.shared.rules.get();
    let rule = rules.rollups().active().next().unwrap();
    let boundary = rule.times.last_visible() + 1;
    assert!(
        (START + 20 * MINUTE..=START + 40 * MINUTE).contains(&boundary),
        "{boundary}"
    );

    let selectors = [
        ("cpu:1m", r#"cpu{env!="test"}"#),
        (r#"cpu:1m{region="eu"}"#, r#"cpu{env!="test",region="eu"}"#),
        (r#"cpu:1m{host=~"a|c"}"#, r#"cpu{env!="test",host=~"a|c"}"#),
    ];
    let ranges = [
        (START - HOUR, START + HOUR - 1),
        (START + 5 * MINUTE, START + 33 * MINUTE - 1),
        (START + 25 * MINUTE, START + 47 * MINUTE - 1),
    ];
    let groupings: [Option<&[&str]>; 3] = [None, Some(&[]), Some(&["region"])];
    for (by_name, over_points) in selectors {
        for range in ranges {
            for function in FUNCTIONS {
                for every in [None, Some(MINUTE), Some(5 * MINUTE), Some(HOUR)] {
                    for by in groupings {
                        let rolled = ask(&engine, by_name, range, function, every, by).unwrap();
                        let points = ask(&engine, over_points, range, function, every, by).unwrap();
                        assert!(!points.series.is_empty());
                        assert_eq!(
                            answer(rolled, "cpu:1m"),
                            answer(points, "cpu:1m"),
                            "{by_name} {range:?} {function:?} {every:?} {by:?}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn a_period_counts_as_a_whole_if_it_starts_in_the_range() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let engine = setup.open(directory.path());
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    let points = [
        (START + 10_000, 1.0),
        (START + 50_000, 2.0),
        (START + 70_000, 4.0),
    ];
    write_values(&engine, "cpu", points);
    let range = (START + 30_000, START + MINUTE);
    let sums = |engine: &Engine| {
        let result = ask(engine, "cpu:1m", range, Function::Sum, None, None).unwrap();
        answer(result, "cpu:1m")
    };
    // Before the rollup has the period, and after.
    let expected = vec![(key("cpu:1m"), vec![(range.0, 4.0_f64.to_bits())])];
    assert_eq!(sums(&engine), expected);
    write(&engine, "other", [START + HOUR]);
    settle(&setup, &engine);
    assert!(
        engine
            .shared
            .rules
            .get()
            .rollups()
            .active()
            .next()
            .unwrap()
            .times
            .last_visible()
            > START + MINUTE
    );
    assert_eq!(sums(&engine), expected);
}

fn key(text: &str) -> SeriesKey {
    text.parse().unwrap()
}

#[test]
fn values_can_be_read_by_name_after_their_points_are_gone() {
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
    for _ in 0..2 {
        setup.clock.advance(DAY);
        write(&engine, "other", [setup.clock.now().wall]);
        settle(&setup, &engine);
    }
    let all = (START - DAY, START + DAY);
    let points = ask(&engine, "cpu", all, Function::Sum, Some(HOUR), None).unwrap();
    assert!(points.series.is_empty());
    let sums = ask(&engine, "cpu:1h", all, Function::Sum, Some(HOUR), None).unwrap();
    let expected = (0..4).map(|hour| (START + hour * HOUR, 2.0_f64.to_bits()));
    assert_eq!(
        answer(sums, "cpu:1h"),
        [(key("cpu:1h"), expected.collect())]
    );
}

#[test]
fn points_that_expired_before_the_rollup_has_them_still_count() {
    let directory = tempdir().unwrap();
    let setup = Setup::default();
    let is_failing = Arc::new(AtomicBool::new(true));
    let engine = setup.open_with(
        directory.path(),
        failing_at(Stage::RollupWritten, &is_failing),
    );
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    write_values(&engine, "cpu", (1..=4).map(|point| (START + point, 1.0)));
    write(&engine, "other", [START + HOUR]);
    settle(&setup, &engine);
    // The points have expired, but the rollup that is held up keeps them.
    setup.clock.advance(3 * DAY);
    write(&engine, "other", [setup.clock.now().wall]);
    settle(&setup, &engine);
    let all = (START - DAY, START + DAY);
    let points = ask(&engine, "cpu", all, Function::Count, None, None).unwrap();
    assert!(points.series.is_empty());
    let expected = [(key("cpu:1m"), vec![(START - DAY, 4.0_f64.to_bits())])];
    let counted = ask(&engine, "cpu:1m", all, Function::Count, None, None).unwrap();
    assert_eq!(answer(counted, "cpu:1m"), expected);
    // Once the rollup has them, the same comes from what it stored.
    is_failing.store(false, Ordering::SeqCst);
    roll(&engine);
    let counted = ask(&engine, "cpu:1m", all, Function::Count, None, None).unwrap();
    assert_eq!(answer(counted, "cpu:1m"), expected);
}

#[test]
fn what_a_rollup_cannot_answer_is_refused() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let engine = setup.open(directory.path());
    let only_max = Rollup {
        functions: RollupFunctions::MAX,
        ..rollup("cpu", MINUTE)
    };
    engine.set_rollup(only_max).unwrap();
    write_values(&engine, "cpu", [(START, 1.0)]);
    let range = (START, START + HOUR);
    let refused = |function, every| {
        let error = ask(&engine, "cpu:1m", range, function, every, None).unwrap_err();
        (error.code(), error.to_string())
    };
    for function in [
        Function::Avg,
        Function::Sum,
        Function::Count,
        Function::Min,
        Function::Rate,
    ] {
        let (code, message) = refused(function, None);
        assert_eq!(code, "NOT_IN_ROLLUP", "{function:?}");
        assert!(
            message.contains("`cpu:1m` keeps MAX for each period"),
            "{message}"
        );
    }
    let (code, message) = refused(Function::Max, Some(90_000));
    assert_eq!(code, "INVALID_BUCKET");
    assert!(message.contains("multiple of 60000"), "{message}");
    for operation in [Operation::Points, Operation::Last(1)] {
        let range = TimeRange::new(range.0, range.1).unwrap();
        let query = Query::new(key_selector("cpu:1m"), range, operation).unwrap();
        let error = engine
            .query(&query, &Limits::default(), &Cancellation::new())
            .unwrap_err();
        assert_eq!(error.code(), "NOT_IN_ROLLUP");
    }
    let answer = ask(
        &engine,
        "cpu:1m",
        range,
        Function::Max,
        Some(2 * MINUTE),
        None,
    )
    .unwrap();
    assert_eq!(
        answer.series[0].points[0].value.to_bits(),
        1.0_f64.to_bits()
    );
    // The values of a function are still ordinary series.
    let points = Query::new(
        key_selector("cpu:1m:max"),
        TimeRange::new(range.0, range.1).unwrap(),
        Operation::Points,
    );
    engine
        .query(&points.unwrap(), &Limits::default(), &Cancellation::new())
        .unwrap();
}

#[test]
fn a_name_without_a_colon_is_read_and_protected_too() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let engine = setup.open(directory.path());
    let plain = Rollup {
        name: "cpu_minutely".to_owned(),
        ..rollup("cpu", MINUTE)
    };
    engine.set_rollup(plain).unwrap();
    write_values(&engine, "cpu", [(START, 1.0), (START + 1, 2.0)]);
    let error = engine
        .write(key("cpu_minutely"), &nova_types::Point::new(START, 1.0))
        .unwrap_err();
    assert_eq!(error.code(), "ROLLUP_OUTPUT");
    let sums = ask(
        &engine,
        "cpu_minutely",
        (START, START + HOUR),
        Function::Sum,
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        answer(sums, "cpu_minutely"),
        [(key("cpu_minutely"), vec![(START, 3.0_f64.to_bits())])]
    );
}
