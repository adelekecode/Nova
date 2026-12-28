use std::{
    collections::BTreeMap,
    io,
    path::Path,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use nova_query::{
    Aggregation, Cancellation, Function, Limits, Operation, Query, QueryError, TimeRange,
};
use nova_storage::Segment;
use nova_types::{Point, Retention, SeriesKey};
use tempfile::tempdir;

use crate::{
    Description, Engine, Shared,
    checkpoint::Stage,
    removal_policy::MAX_OVERDUE_MS,
    retention::tests::{
        DAY, HOUR, START, Setup, key, key_selector, let_it_run, read, stored_before, wait_until,
        write,
    },
    rollups::{
        RollupFunctions,
        destination::boundary,
        read::ATTEMPTS_BETWEEN_ROUNDS as ATTEMPTS,
        tests::{MINUTE, forever, roll, rollup, settle, write_values},
    },
};

mod clock;

const EVERYTHING: (i64, i64) = (i64::MIN, i64::MAX);

pub fn create(engine: &Engine, series: &str) {
    let description = Description {
        retention: None,
        labels: Vec::new(),
    };
    engine.create_series(key(series), description).unwrap();
}

/// Returns whether a read of a rule looks for old points in all of its source.
fn looks_for_old_points(engine: &Engine, series: &str) -> bool {
    let rules = engine.shared.rules.get();
    let rule = rules.rollups().output_of(&key(series)).unwrap();
    assert!(rule.times.last_visible() > i64::MIN);
    engine.shared.may_have_late(rule, boundary(rule))
}

/// Reads the destination of a rule as `TS.RANGE` does.
pub fn destination(engine: &Engine, series: &str, latest: bool) -> Vec<(i64, f64)> {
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

pub fn aggregate(engine: &Engine, selector: &str, function: Function, width: i64) -> Vec<String> {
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
pub fn check_name(engine: &Engine, name: &str, width: i64, when: &str) {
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

/// Other reads show what the rollup has stored, as `docs/COMMANDS.md` says.
#[test]
fn only_reads_of_a_destination_calculate_what_the_rollup_lacks() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let engine = setup.open(directory.path());
    for series in ["a", "b"] {
        create(&engine, series);
    }
    engine
        .create_rule(&key("a"), &key("b"), RollupFunctions::SUM, MINUTE)
        .unwrap();
    let range = |engine: &Engine| {
        let points = engine.range(&key("b"), i64::MIN, i64::MAX).unwrap();
        let points = points.iter().map(|point| (point.timestamp, point.value));
        points.collect::<Vec<_>>()
    };
    let points = [(START, 1.0), (START + 1, 2.0), (START + MINUTE, 4.0)];
    write_values(&engine, "a", points);
    assert_eq!(destination(&engine, "b", false), [(START, 3.0)]);
    assert!(range(&engine).is_empty());
    settle(&setup, &engine);
    assert_eq!(destination(&engine, "b", false), [(START, 3.0)]);
    assert_eq!(range(&engine), [(START, 3.0)]);

    write_values(&engine, "a", [(START + 2, 10.0)]);
    assert_eq!(destination(&engine, "b", false), [(START, 13.0)]);
    assert_eq!(range(&engine), [(START, 3.0)]);
    settle(&setup, &engine);
    assert_eq!(range(&engine), [(START, 13.0)]);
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

/// Points stay for three hours, and values forever.
fn with_short_retention() -> Setup {
    Setup {
        retention: "3h",
        ..Setup::default()
    }
}

/// Adds the rollup `cpu:1h`, and a rule from `a` into `b`, with points in two periods for both. That of the newest point
/// is hidden among the stored values, because it may not have ended. Another rule from `c` into `d` has no points yet.
fn with_a_last_period(setup: &Setup, engine: &Engine) {
    engine.set_rollup(rollup("cpu", HOUR)).unwrap();
    for (source, destination) in [("a", "b"), ("c", "d")] {
        create(engine, source);
        let description = Description {
            retention: Some(Retention::FOREVER),
            labels: Vec::new(),
        };
        engine.create_series(key(destination), description).unwrap();
        engine
            .create_rule(&key(source), &key(destination), RollupFunctions::SUM, HOUR)
            .unwrap();
    }
    setup.clock.advance(3 * MINUTE);
    let points = [(START - HOUR, 1.0), (START + 1, 2.0), (START + MINUTE, 4.0)];
    write_values(engine, "a", points);
    write_values(engine, "cpu", points);
    write(engine, "other", [START + 2 * MINUTE]);
}

fn check_last_period(engine: &Engine, expected: &[(i64, f64)], when: &str) {
    let points = expected
        .iter()
        .map(|&(start, sum)| Point::new(start, sum))
        .collect::<Vec<_>>();
    let labels = key("cpu").labels;
    assert_eq!(
        aggregate(engine, "cpu:1h", Function::Sum, HOUR),
        [format!("{labels:?} {points:?}")],
        "{when}"
    );
    assert_eq!(destination(engine, "b", true), expected, "{when}");
    assert_eq!(
        newest(engine, "b", true),
        expected.last().copied(),
        "{when}"
    );
}

/// The first point after a while without any.
const NEWER: (i64, f64) = (START + 7 * HOUR, 8.0);

/// Reads all the time until points from before `NEWER` are gone. A wait of more than 20 seconds shows once a second what
/// keeps the points, so that a test that stops there says why.
fn let_points_go(engine: &Engine, expected: &[(i64, f64)]) {
    let_points_go_or_wait_a_day(engine, expected, None);
}

/// Does the same, but if the points share a segment with others that stay, lets as much time pass as a server would
/// wait before it writes such a segment again, and then writes a point of another series. That depends on whether a
/// merge joined them, which happens or doesn't depending on how fast the background thread is. The points of `NEWER`
/// expire then too.
fn let_points_go_or_wait_a_day(engine: &Engine, expected: &[(i64, f64)], setup: Option<&Setup>) {
    engine.shared.signals.request();
    let started = Instant::now();
    let mut shown = started + Duration::from_secs(20);
    let mut has_waited = false;
    wait_until("the points to be removed", || {
        let rollups = engine.rollups();
        let mut kept = rollups.iter().filter(|rollup| rollup.rollup.name != "d");
        let has_removed =
            kept.all(|rollup| rollup.frozen.is_some_and(|frozen| frozen > START - HOUR));
        if let Some(setup) = setup.filter(|_| !has_removed && !has_waited)
            && shares_a_segment(engine)
        {
            has_waited = true;
            eprintln!("The old points share a segment with others that stay: a day passes.");
            setup.clock.advance(MAX_OVERDUE_MS + HOUR);
            write(engine, "other", [setup.clock.now().wall]);
            engine.shared.signals.request();
        }
        check_last_period(engine, expected, "while points are removed");
        if !has_removed && Instant::now() >= shown {
            shown = Instant::now() + Duration::from_secs(1);
            eprintln!(
                "after {:?}: {}",
                started.elapsed(),
                describe_removal(engine)
            );
        }
        has_removed
    });
    let_it_run(engine);
    check_last_period(engine, expected, "without the points");
    for series in ["a", "cpu"] {
        assert_eq!(stored_before(engine, series, NEWER.0), 0, "{series}");
        let left = engine.range(&key(series), i64::MIN, i64::MAX).unwrap();
        assert_eq!(left.len(), usize::from(!has_waited), "{series}");
    }
}

/// Returns whether points of `a` or `cpu` from before `NEWER` are in a segment with points that never expire. Taking
/// them out isn't worthwhile then until they are long overdue.
fn shares_a_segment(engine: &Engine) -> bool {
    let files = engine.shared.lock_files();
    let is_old = |segment: &Segment, series: &str| {
        let found = segment.get(&key(series));
        found.is_some_and(|found| found.blocks(i64::MIN, NEWER.0 - 1).next().is_some())
    };
    let stays = |segment: &Segment| {
        let mut series = segment.series();
        series.any(|series| engine.retention_of(series.key()) == Retention::FOREVER)
    };
    let mut segments = files.store.segments().iter();
    segments.any(|segment| (is_old(segment, "a") || is_old(segment, "cpu")) && stays(segment))
}

/// What decides whether old points are removed: the background thread, failed merges, a round of a rollup that holds
/// segments, how far each rollup is, and the points that are left.
fn describe_removal(engine: &Engine) -> String {
    let files = engine.shared.lock_files();
    let in_round = files.notes.in_round().len();
    // Which segment has which series, and how many of them each rollup is done with.
    let segments: Vec<_> = files
        .store
        .segments()
        .iter()
        .map(|segment| {
            let series = segment.series().map(|series| series.key().to_string());
            let series: Vec<_> = series.collect();
            let number = nova_storage::segment_number(segment);
            format!("{number:?} {}", series.join(" "))
        })
        .collect();
    let done: Vec<_> = files
        .store
        .rollups()
        .iter()
        .map(|progress| format!("{} done {}", progress.number, progress.done_segments))
        .collect();
    drop(files);
    let rollups: Vec<_> = engine
        .rollups()
        .iter()
        .map(|rollup| {
            format!(
                "{} complete {:?} frozen {:?} waiting {}",
                rollup.rollup.name, rollup.complete, rollup.frozen, rollup.waiting_segments
            )
        })
        .collect();
    let left = ["a", "cpu"].map(|series| read(engine, series).len());
    format!(
        "{}; failed merges {} ({:?}); segments in a round {in_round} of {} on disk; {}; points that reads show in a and cpu {left:?}; segments [{}]; rollups by number [{}]",
        engine.shared.signals.describe(),
        engine.metrics().merge_failures.get(),
        engine.status().merge_failure,
        engine.disk_segment_count(),
        rollups.join("; "),
        segments.join(", "),
        done.join(", "),
    )
}

/// A disk that is full until the file of a segment is gone.
#[derive(Default)]
struct FullDisk {
    is_full: AtomicBool,
    /// How many files went before the manifest changed, to make room for it.
    released: AtomicUsize,
    /// Keeps the manifest from changing after that, so that a test can look.
    is_held: Arc<AtomicBool>,
    /// Whether it is kept from that now.
    is_waiting: AtomicBool,
}

impl FullDisk {
    fn call(&self, stage: Stage) -> io::Result<()> {
        if stage == Stage::FileReleased {
            self.is_full.store(false, Ordering::SeqCst);
            self.released.fetch_add(1, Ordering::SeqCst);
        }
        if stage == Stage::SpaceNeeded {
            if self.is_full.load(Ordering::SeqCst) {
                return Err(io::ErrorKind::StorageFull.into());
            }
            while self.is_held.load(Ordering::SeqCst) {
                self.is_waiting.store(true, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(())
    }
}

/// Starts the engine again after a while without writes, for longer than points are kept, and writes a point. So the old
/// ones can go at once, while the rollups are held up and show no more values. The disk is full by then if `fills_up`.
fn go_on_after_a_while(
    setup: &Setup,
    directory: &Path,
    engine: Engine,
    expected: &[(i64, f64)],
    fills_up: bool,
) -> (Engine, Vec<(i64, f64)>) {
    drop(engine);
    let disk = Arc::new(FullDisk::default());
    let (is_held, has_stopped) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let hold = {
        let (is_held, has_stopped) = (Arc::clone(&is_held), Arc::clone(&has_stopped));
        let disk = Arc::clone(&disk);
        move |stage| {
            while stage == Stage::RollupWritten && is_held.load(Ordering::SeqCst) {
                has_stopped.store(true, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(1));
            }
            disk.call(stage)
        }
    };
    let engine = setup.open_with(directory, hold);
    setup.clock.advance(6 * HOUR);
    roll(&engine);
    check_last_period(&engine, expected, "after a while");

    // The thread stops with the values of the third one.
    let _held = Held(Arc::clone(&is_held));
    is_held.store(true, Ordering::SeqCst);
    setup.clock.advance(HOUR);
    write(&engine, "c", START - HOUR..START - HOUR + 4);
    wait_until("a round of the other rule", || {
        has_stopped.load(Ordering::SeqCst)
    });
    // Without the space that is kept for this, only deleting a file makes room.
    assert!(!directory.join("RESERVE").exists());
    let _held = Held(Arc::clone(&disk.is_held));
    // In this order, so that nothing waits before a file is gone.
    disk.is_full.store(fills_up, Ordering::SeqCst);
    disk.is_held.store(fills_up, Ordering::SeqCst);
    let batch = ["a", "cpu"].map(|series| (key(series), Point::new(NEWER.0, NEWER.1)));
    engine.write_batch(batch.to_vec()).unwrap();
    let mut expected = expected.to_vec();
    expected.push(NEWER);
    if fills_up {
        engine.shared.signals.request();
        wait_until("only the file to be gone", || {
            disk.is_waiting.load(Ordering::SeqCst)
        });
        check_last_period(&engine, &expected, "with only the file gone");
        disk.is_held.store(false, Ordering::SeqCst);
    }
    let_points_go_or_wait_a_day(&engine, &expected, Some(setup));
    assert_eq!(disk.released.load(Ordering::SeqCst), usize::from(fills_up));
    (engine, expected)
}

#[test]
fn the_last_period_stays_if_its_points_expire_while_nothing_is_written() {
    the_last_period_stays(false);
}

/// On a disk without room for the manifest, the file of the points goes first.
#[test]
fn the_last_period_stays_if_the_file_of_its_points_makes_room_on_a_full_disk() {
    the_last_period_stays(true);
}

fn the_last_period_stays(on_a_full_disk: bool) {
    let directory = tempdir().unwrap();
    let setup = with_short_retention();
    let engine = setup.open(directory.path());
    with_a_last_period(&setup, &engine);
    let all = [(START - HOUR, 1.0), (START, 6.0)];
    check_last_period(&engine, &all, "written");
    setup.clock.advance(HOUR);
    settle(&setup, &engine);
    check_last_period(&engine, &all, "stored");
    let (mut engine, expected) =
        go_on_after_a_while(&setup, directory.path(), engine, &all, on_a_full_disk);
    assert_eq!(destination(&engine, "b", false), all);
    for _ in 0..2 {
        drop(engine);
        engine = setup.open(directory.path());
        check_last_period(&engine, &expected, "opened again");
    }

    // One that comes for this period now can't change its value, neither at once nor in the next round.
    for series in ["a", "cpu"] {
        write_values(&engine, series, [(START + 2, 100.0)]);
    }
    check_last_period(&engine, &expected, "with a late point");
    settle(&setup, &engine);
    check_last_period(&engine, &expected, "after its round");
    drop(engine);
    engine = setup.open(directory.path());
    check_last_period(&engine, &expected, "opened with a late point");
}

#[test]
fn deletions_of_the_last_points_count_after_the_others_have_expired() {
    // All points of the last period, one of them, and one right before nothing is written anymore.
    for (range, settles, last) in [
        ((START, START + HOUR - 1), true, None),
        ((START + MINUTE, START + MINUTE), true, Some(2.0)),
        ((START, START + 1), false, Some(4.0)),
    ] {
        let directory = tempdir().unwrap();
        let setup = with_short_retention();
        let engine = setup.open(directory.path());
        with_a_last_period(&setup, &engine);
        setup.clock.advance(HOUR);
        settle(&setup, &engine);
        for series in ["a", "cpu"] {
            engine.delete_series(key(series), range.0, range.1).unwrap();
        }
        let mut expected = vec![(START - HOUR, 1.0)];
        expected.extend(last.map(|last| (START, last)));
        check_last_period(&engine, &expected, "deleted");
        if settles {
            setup.clock.advance(HOUR);
            settle(&setup, &engine);
            check_last_period(&engine, &expected, "calculated again");
        }
        let (engine, expected) =
            go_on_after_a_while(&setup, directory.path(), engine, &expected, false);
        settle(&setup, &engine);
        check_last_period(&engine, &expected, "after the next round");
        drop(engine);
        let engine = setup.open(directory.path());
        check_last_period(&engine, &expected, "opened again");
    }
}

/// The values that a read may use are known before it keeps the points for all others. If these go in between, it has to
/// start again.
#[test]
fn a_read_starts_again_if_points_go_before_it_has_them() {
    let by_name: fn(&Engine) -> bool = |engine| {
        let found = aggregate(engine, "cpu:1h", Function::Sum, HOUR);
        found.len() == 1 && found[0].contains("value: 6.0")
    };
    let of_rule: fn(&Engine) -> bool =
        |engine| destination(engine, "b", true).contains(&(START, 6.0));
    for (read, name) in [(by_name, "cpu:1h"), (of_rule, "b")] {
        let directory = tempdir().unwrap();
        let setup = with_short_retention();
        let is_held = Arc::new(AtomicBool::new(false));
        let attempts = Arc::new(AtomicUsize::new(0));
        let hold = {
            let (is_held, attempts) = (Arc::clone(&is_held), Arc::clone(&attempts));
            move |stage| {
                if stage == Stage::RollupRead {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    while is_held.load(Ordering::SeqCst) {
                        thread::sleep(Duration::from_millis(1));
                    }
                }
                Ok(())
            }
        };
        let engine = setup.open_with(directory.path(), hold);
        with_a_last_period(&setup, &engine);
        setup.clock.advance(HOUR);
        settle(&setup, &engine);
        setup.clock.advance(6 * HOUR);
        roll(&engine);
        assert!(read(&engine), "{name} before");

        attempts.store(0, Ordering::SeqCst);
        is_held.store(true, Ordering::SeqCst);
        thread::scope(|scope| {
            let _held = Held(Arc::clone(&is_held));
            let reader = scope.spawn(|| read(&engine));
            wait_until("the read", || attempts.load(Ordering::SeqCst) == 1);
            let batch = ["a", "cpu"].map(|series| (key(series), Point::new(NEWER.0, NEWER.1)));
            engine.write_batch(batch.to_vec()).unwrap();
            engine.shared.signals.request();
            wait_until("the points to be removed", || {
                let left = |series| {
                    engine
                        .range(&key(series), i64::MIN, i64::MAX)
                        .unwrap()
                        .len()
                };
                let rollups = engine.rollups();
                let mut rollups = rollups.iter().filter(|rollup| rollup.rollup.name != "d");
                left("a") == 1
                    && left("cpu") == 1
                    && rollups.all(|rollup| rollup.frozen.is_some_and(|frozen| frozen > START))
            });
            let_it_run(&engine);
            is_held.store(false, Ordering::SeqCst);
            assert!(reader.join().unwrap(), "{name} lacks a period");
        });
        assert_eq!(attempts.load(Ordering::SeqCst), 2, "{name}");
    }
}

/// The first values of a series are in series of their own, which a read by the name of a rollup finds before it looks
/// at points that the rollup lacks. A round that writes them and records them in between leaves the read without either,
/// so it has to start again. A series gets new value series if it had none, or if all its values were deleted. One that
/// has values already gets new ones in the same round.
#[test]
fn a_read_starts_again_if_a_round_records_new_values_meanwhile() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let is_held = Arc::new(AtomicBool::new(false));
    let attempts = Arc::new(AtomicUsize::new(0));
    let hold = {
        let (is_held, attempts) = (Arc::clone(&is_held), Arc::clone(&attempts));
        move |stage| {
            if stage == Stage::RollupRead {
                attempts.fetch_add(1, Ordering::SeqCst);
                while is_held.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            Ok(())
        }
    };
    let engine = setup.open_with(directory.path(), hold);
    engine.set_rollup(rollup("cpu", HOUR)).unwrap();
    let series = |n: &str| format!(r#"cpu{{n="{n}"}}"#);
    let sum = |n: &str, value: f64| {
        let labels = key(&series(n)).labels;
        format!("{labels:?} {:?}", [Point::new(START, value)])
    };
    write_values(&engine, &series("0"), [(START, 1.0)]);
    write_values(&engine, &series("2"), [(START, 3.0)]);
    // The period ends with the first point after it.
    write(&engine, "other", [START + HOUR]);
    setup.clock.advance(2 * HOUR);
    settle(&setup, &engine);
    let sums = |engine: &Engine| aggregate(engine, "cpu:1h", Function::Sum, HOUR);
    assert_eq!(sums(&engine), [sum("0", 1.0), sum("2", 3.0)]);
    engine
        .delete_series(key(&series("2")), i64::MIN, i64::MAX)
        .unwrap();
    let values = key(r#"cpu:1h:sum{n="2"}"#);
    wait_until("the values to go", || {
        settle(&setup, &engine);
        engine.shared.read_memory().index.id(&values).is_none()
    });
    assert_eq!(sums(&engine), [sum("0", 1.0)]);
    // Late points in a period that the rollup is done with.
    write_values(&engine, &series("0"), [(START + MINUTE, 4.0)]);
    write_values(&engine, &series("1"), [(START + MINUTE, 2.0)]);
    write_values(&engine, &series("2"), [(START + MINUTE, 6.0)]);
    let expected = vec![sum("0", 5.0), sum("1", 2.0), sum("2", 6.0)];

    attempts.store(0, Ordering::SeqCst);
    is_held.store(true, Ordering::SeqCst);
    thread::scope(|scope| {
        let _held = Held(Arc::clone(&is_held));
        let reader = scope.spawn(|| sums(&engine));
        wait_until("the read", || attempts.load(Ordering::SeqCst) == 1);
        // A round writes the first values of two series and records that it is done with their points.
        wait_until("the round", || {
            setup.clock.advance(HOUR);
            settle(&setup, &engine);
            let memory = engine.shared.read_memory();
            memory.index.id(&key(r#"cpu:1h:sum{n="1"}"#)).is_some()
        });
        is_held.store(false, Ordering::SeqCst);
        assert_eq!(reader.join().unwrap(), expected, "during the round");
    });
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(sums(&engine), expected, "after the round");
}

/// A deletion that cuts a period removes its values until they are calculated again. Its points stay until then, also if
/// they have expired, but those of other series go. The rollup keeps one time for all series before which nothing changes
/// anymore, and that can pass the period then.
#[test]
fn a_period_that_waits_after_a_deletion_is_read_while_points_of_others_go() {
    let directory = tempdir().unwrap();
    let setup = Setup {
        retention: "3h",
        segment_points: 1000,
        ..Setup::default()
    };
    let is_held = Arc::new(AtomicBool::new(false));
    let hold = {
        let is_held = Arc::clone(&is_held);
        move |stage| {
            while stage == Stage::RollupRecalculation && is_held.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        }
    };
    let engine = setup.open_with(directory.path(), hold);
    engine.set_rollup(rollup("cpu", HOUR)).unwrap();
    setup.clock.advance(11 * HOUR);
    write_values(&engine, r#"cpu{n="0"}"#, [(START, 1.0)]);
    let points = [(START, 2.0), (START + 30 * MINUTE, 3.0)];
    write_values(&engine, r#"cpu{n="1"}"#, points);
    // Enough points that stay, so that the segment isn't written again only because the first ones have expired.
    write(
        &engine,
        r#"cpu{n="2"}"#,
        (0..60).map(|minute| START + 10 * HOUR + minute * MINUTE),
    );
    write(&engine, "other", [START + 11 * HOUR]);
    // A round can wait for as long as a period.
    setup.clock.advance(HOUR);
    settle(&setup, &engine);
    let status = &engine.rollups()[0];
    assert_eq!(status.waiting_segments, 0, "{status:?}");
    let check = |engine: &Engine, second: f64, when: &str| {
        for (n, sum) in [("0", 1.0), ("1", second)] {
            let labels = key(&format!(r#"cpu{{n="{n}"}}"#)).labels;
            assert_eq!(
                aggregate(
                    engine,
                    &format!(r#"cpu:1h{{n="{n}"}}"#),
                    Function::Sum,
                    HOUR
                ),
                [format!("{labels:?} {:?}", [Point::new(START, sum)])],
                "{n} {when}"
            );
        }
    };
    check(&engine, 5.0, "before the deletion");
    let frozen = || engine.rollups()[0].frozen;
    assert_eq!(frozen(), None);

    let recalculation = Held(Arc::clone(&is_held));
    is_held.store(true, Ordering::SeqCst);
    let cut = (START + 30 * MINUTE, START + 31 * MINUTE);
    engine
        .delete_series(key(r#"cpu{n="1"}"#), cut.0, cut.1)
        .unwrap();
    check(&engine, 2.0, "after the deletion");
    // Points that have expired for so long go, however few they are.
    setup.clock.advance(MAX_OVERDUE_MS + HOUR);
    write(&engine, "other", [setup.clock.now().wall]);
    wait_until("the points of the other series", || {
        let_it_run(&engine);
        frozen().is_some_and(|frozen| frozen > START)
    });
    check(&engine, 2.0, "while its values wait");

    drop(recalculation);
    settle(&setup, &engine);
    check(&engine, 2.0, "once its values are calculated again");
    drop(engine);
    let engine = setup.open(directory.path());
    check(&engine, 2.0, "after a restart");
}

/// A deletion that cuts a period removes its values, and the series with them if there are no others. The rollup
/// calculates them again afterwards, as a round would. A read that finds the series with values before that, and looks
/// at what waits for the rollup only afterwards, has to start again.
#[test]
fn a_read_starts_again_if_values_are_calculated_again_meanwhile() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let is_held = Arc::new(AtomicBool::new(false));
    let is_recalculation_held = Arc::new(AtomicBool::new(false));
    let attempts = Arc::new(AtomicUsize::new(0));
    let hold = {
        let (is_held, attempts) = (Arc::clone(&is_held), Arc::clone(&attempts));
        let is_recalculation_held = Arc::clone(&is_recalculation_held);
        move |stage| {
            let held = match stage {
                Stage::RollupRead => {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    &is_held
                }
                Stage::RollupRecalculation => &is_recalculation_held,
                _ => return Ok(()),
            };
            while held.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        }
    };
    let engine = setup.open_with(directory.path(), hold);
    engine.set_rollup(rollup("cpu", HOUR)).unwrap();
    let series = |n: &str| format!(r#"cpu{{n="{n}"}}"#);
    let sum = |n: &str, value: f64| {
        let labels = key(&series(n)).labels;
        format!("{labels:?} {:?}", [Point::new(START, value)])
    };
    write_values(&engine, &series("0"), [(START, 1.0)]);
    write_values(
        &engine,
        &series("1"),
        [(START, 2.0), (START + 30 * MINUTE, 3.0)],
    );
    // The period ends with the first point after it.
    write(&engine, "other", [START + HOUR]);
    setup.clock.advance(2 * HOUR);
    settle(&setup, &engine);
    let sums = |engine: &Engine| aggregate(engine, "cpu:1h", Function::Sum, HOUR);
    assert_eq!(sums(&engine), [sum("0", 1.0), sum("1", 5.0)]);

    let _recalculation_held = Held(Arc::clone(&is_recalculation_held));
    is_recalculation_held.store(true, Ordering::SeqCst);
    engine
        .delete_series(key(&series("1")), START, START + MINUTE)
        .unwrap();
    let values = key(r#"cpu:1h:sum{n="1"}"#);
    let has_values = |engine: &Engine| engine.shared.read_memory().index.id(&values).is_some();
    wait_until("the values to go", || {
        setup.clock.advance(10 * MINUTE);
        let_it_run(&engine);
        !has_values(&engine)
    });
    let expected = vec![sum("0", 1.0), sum("1", 3.0)];

    attempts.store(0, Ordering::SeqCst);
    is_held.store(true, Ordering::SeqCst);
    thread::scope(|scope| {
        let _held = Held(Arc::clone(&is_held));
        let reader = scope.spawn(|| sums(&engine));
        wait_until("the read", || attempts.load(Ordering::SeqCst) == 1);
        is_recalculation_held.store(false, Ordering::SeqCst);
        wait_until("the values again", || {
            let deletions = engine.shared.deletions();
            has_values(&engine) && deletions.waiting().next().is_none()
        });
        is_held.store(false, Ordering::SeqCst);
        assert_eq!(reader.join().unwrap(), expected, "during the recalculation");
    });
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(sums(&engine), expected, "afterwards");
}

/// A read that had to start again a few times because rounds were recorded meanwhile keeps the next one from being
/// recorded until it has found its series. The round waits for it, with the files locked, and goes on afterwards, also
/// while the background thread wants the files.
#[test]
fn a_read_keeps_rounds_from_being_recorded_after_a_few_attempts() {
    type Waiting = Mutex<Vec<thread::JoinHandle<()>>>;
    let directory = tempdir().unwrap();
    let setup = forever();
    let shared: Arc<OnceLock<Weak<Shared>>> = Arc::default();
    let is_armed = Arc::new(AtomicBool::new(false));
    let attempts = Arc::new(AtomicUsize::new(0));
    let waiting: Arc<Waiting> = Arc::default();
    let hold = {
        let (shared, is_armed) = (Arc::clone(&shared), Arc::clone(&is_armed));
        let (attempts, waiting) = (Arc::clone(&attempts), Arc::clone(&waiting));
        move |stage| {
            if stage != Stage::RollupRead || !is_armed.load(Ordering::SeqCst) {
                return Ok(());
            }
            let attempt = attempts.fetch_add(1, Ordering::SeqCst) + 1;
            let shared = shared.get().and_then(Weak::upgrade).unwrap();
            let number = shared.rules.get().rollups().active().next().unwrap().number;
            // As a round records how far it is.
            let record = thread::spawn(move || {
                let files = shared.lock_files();
                let recording = shared.round_records.write().unwrap();
                shared.write_memory().count_round(number);
                drop(recording);
                drop(files);
            });
            if attempt <= ATTEMPTS {
                record.join().unwrap();
            } else {
                // It can't be recorded before the read has its view.
                thread::sleep(Duration::from_millis(100));
                assert!(!record.is_finished(), "recorded during attempt {attempt}");
                waiting.lock().unwrap().push(record);
            }
            Ok(())
        }
    };
    let engine = setup.open_with(directory.path(), hold);
    shared.set(Arc::downgrade(&engine.shared)).unwrap();
    engine.set_rollup(rollup("cpu", HOUR)).unwrap();
    write_values(&engine, "cpu", [(START, 1.0)]);
    write(&engine, "other", [START + HOUR]);
    setup.clock.advance(2 * HOUR);
    settle(&setup, &engine);
    let sums = |engine: &Engine| aggregate(engine, "cpu:1h", Function::Sum, HOUR);
    let expected = [format!(
        "{:?} {:?}",
        key("cpu").labels,
        [Point::new(START, 1.0)]
    )];
    assert_eq!(sums(&engine), expected);
    let rounds = |engine: &Engine| {
        let memory = engine.shared.read_memory();
        memory.recorded_rounds().values().sum::<u64>()
    };
    let before = rounds(&engine);

    is_armed.store(true, Ordering::SeqCst);
    thread::scope(|scope| {
        let reader = scope.spawn(|| sums(&engine));
        wait_until("the last attempt", || {
            attempts.load(Ordering::SeqCst) == ATTEMPTS + 1
        });
        // The background thread wants the files that the round holds while it waits.
        let checkpoint = scope.spawn(|| drop(engine.shared.lock_files()));
        engine.shared.signals.request();
        assert_eq!(reader.join().unwrap(), expected);
        checkpoint.join().unwrap();
    });
    is_armed.store(false, Ordering::SeqCst);
    for record in waiting.lock().unwrap().drain(..) {
        record.join().unwrap();
    }
    assert_eq!(attempts.load(Ordering::SeqCst), ATTEMPTS + 1);
    assert_eq!(rounds(&engine), before + ATTEMPTS as u64 + 1);
    let_it_run(&engine);
    assert_eq!(sums(&engine), expected, "afterwards");
}

/// A replica removes points by itself once its primary has said that the rollups have them. Until then, and afterwards,
/// it has to show their values.
#[test]
fn the_last_period_stays_on_a_replica_whose_points_expire() {
    use crate::replication::tests::changes_after;

    let directories = (tempdir().unwrap(), tempdir().unwrap());
    let setup = with_short_retention();
    let primary = setup.open_replicated(directories.0.path());
    let mut replica = setup.open_following(directories.1.path());
    with_a_last_period(&setup, &primary);
    setup.clock.advance(HOUR);
    settle(&setup, &primary);
    replica.apply_changes(&changes_after(&primary, 0)).unwrap();
    settle(&setup, &replica);
    let mut expected = vec![(START - HOUR, 1.0), (START, 6.0)];
    check_last_period(&replica, &expected, "stored");

    setup.clock.advance(6 * HOUR);
    let before = primary.replication_position().unwrap();
    for series in ["a", "cpu"] {
        write_values(&primary, series, [NEWER]);
    }
    replica
        .apply_changes(&changes_after(&primary, before))
        .unwrap();
    replica.note_primary_time(setup.clock.now().wall);
    expected.push(NEWER);
    settle(&setup, &replica);
    check_last_period(&replica, &expected, "before the record");
    settle(&setup, &primary);
    let after = replica.replication_position().unwrap();
    replica
        .apply_changes(&changes_after(&primary, after))
        .unwrap();
    let_points_go(&replica, &expected);
    drop(replica);
    replica = setup.open_following(directories.1.path());
    check_last_period(&replica, &expected, "opened again");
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

/// Holds up the thread that calculates rollups until it is dropped.
pub(in crate::rollups) struct Held(pub Arc<AtomicBool>);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Old points with gaps between them make as many runs of periods. All of them share the limits of the query, and each
/// point is read once for all, not once for each run.
fn many_separate_old_points_share_the_limits(is_on_disk: bool) {
    const RUNS: i64 = 3_000;
    let directory = tempdir().unwrap();
    let mut setup = forever();
    let engine = setup.open(directory.path());
    for (source, destination) in [("a", "b"), ("c", "d")] {
        create(&engine, source);
        create(&engine, destination);
        engine
            .create_rule(
                &key(source),
                &key(destination),
                RollupFunctions::SUM,
                MINUTE,
            )
            .unwrap();
    }
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    // Both have values for every period, and others are newer.
    let write_all = |engine: &Engine, step: i64, value: f64| {
        let times = (0..2 * RUNS / step).map(|index| START + index * step * MINUTE + step);
        let points: Vec<_> = times.map(|time| (time, value)).collect();
        for series in ["a", "cpu"] {
            for points in points.chunks(1_000) {
                write_values(engine, series, points.iter().copied());
            }
        }
    };
    write_all(&engine, 1, 1.0);
    let others = START + 30 * DAY;
    write(&engine, "other", others..others + 4);
    setup.clock.advance(31 * DAY);
    settle(&setup, &engine);
    let rollups = engine.rollups();
    let mut complete = rollups.iter().filter_map(|rollup| rollup.complete);
    assert_eq!(complete.clone().count(), 3);
    assert!(complete.all(|time| time > START + 2 * RUNS * MINUTE));
    drop(engine);

    // From here on, no rollup gets the points: they stay in memory, or the thread is busy with another one.
    let is_held = Arc::new(AtomicBool::new(true));
    let hold = {
        let is_held = Arc::clone(&is_held);
        move |stage| {
            while is_on_disk && stage == Stage::RollupWritten && is_held.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        }
    };
    if !is_on_disk {
        setup.segment_points = 1_000_000;
    }
    let engine = setup.open_with(directory.path(), hold);
    let _held = Held(is_held);
    if is_on_disk {
        write(&engine, "c", others + 10..others + 14);
        let_it_run(&engine);
    }
    write_all(&engine, 2, 2.0);
    let_it_run(&engine);
    let late = |engine: &Engine| {
        let memory = engine.shared.read_memory();
        let segments = memory.disk_segments().iter();
        let late = segments.filter_map(|segment| segment.get(&key("cpu")));
        let blocks = late.flat_map(|series| series.blocks(START, others).collect::<Vec<_>>());
        blocks
            .map(|block| i64::from(block.stats().count))
            .sum::<i64>()
    };
    let expected = if is_on_disk { 3 * RUNS } else { 2 * RUNS };
    assert_eq!(late(&engine), expected);

    let all = TimeRange::new(START, others).unwrap();
    let sum = Operation::Aggregate(Aggregation {
        function: Function::Sum,
        bucket_width: None,
        group_by: None,
    });
    let by_name = Query::new(key_selector("cpu:1m"), all, sum.clone()).unwrap();
    let read_name = |limits: &Limits| engine.query(&by_name, limits, &Cancellation::new());
    let read_rule = |limits: &Limits| {
        let cancellation = Cancellation::new();
        let found = engine.query_destination(&key("b"), all, &sum, true, limits, &cancellation);
        found.map(|found| found.expect("a destination"))
    };
    // The points and the stored values of all periods once, and for a rule also what was calculated for it.
    let points = 3 * RUNS + 2 * RUNS;
    for (scanned, read) in [
        (points, &read_name as &dyn Fn(&Limits) -> _),
        (points + RUNS, &read_rule),
    ] {
        let limits = |max_points_scanned: i64, max_memory_bytes| Limits {
            max_points_scanned: max_points_scanned.unsigned_abs(),
            max_memory_bytes,
            ..Limits::default()
        };
        let result = read(&limits(scanned, 16 << 20)).unwrap();
        // One from each of the 6,000 periods, and two from every second one.
        assert_eq!(result.series[0].points, [Point::new(START, 12_000.0)]);
        // One run takes far less than this.
        let error = read(&limits(scanned, 150_000)).unwrap_err();
        assert!(matches!(error, QueryError::MemoryLimit(_)), "{error}");
    }
}

#[test]
fn many_separate_old_points_in_memory_share_the_limits_of_a_query() {
    many_separate_old_points_share_the_limits(false);
}

#[test]
fn many_separate_old_points_on_disk_share_the_limits_of_a_query() {
    many_separate_old_points_share_the_limits(true);
}

/// The values of a round are older than the time up to which they are complete, and stay in memory for a while. Neither
/// they nor the old points of other series make a read of a rule go through all of its source.
#[test]
fn a_rule_looks_only_for_old_points_of_its_source() {
    let directory = tempdir().unwrap();
    let mut setup = forever();
    setup.segment_points = 1_000;
    let engine = setup.open(directory.path());
    for series in ["a", "b"] {
        create(&engine, series);
    }
    engine
        .create_rule(&key("a"), &key("b"), RollupFunctions::SUM, MINUTE)
        .unwrap();
    let mut model = Model::default();
    let points = (0..20).map(|index| (START + i64::from(index) * 30_000, f64::from(index)));
    model.write(&engine, "a", &points.collect::<Vec<_>>());
    write(&engine, "other", [START + 10 * MINUTE]);
    settle(&setup, &engine);

    // Something must be there that would mislead a read that looks at whole segments.
    let has_values = |engine: &Engine| {
        let rules = engine.shared.rules.get();
        let rule = rules.rollups().output_of(&key("b")).unwrap();
        let memory = engine.shared.read_memory();
        memory.has_late_points(rule.number, boundary(rule), None)
    };
    assert!(has_values(&engine));
    assert!(!looks_for_old_points(&engine, "b"));
    model.check(&engine, "b", MINUTE, "after a round");

    write(&engine, "other", [START]);
    assert!(!looks_for_old_points(&engine, "b"));
    model.check(&engine, "b", MINUTE, "with an old point of another series");

    model.write(&engine, "a", &[(START + 1, 100.0)]);
    assert!(looks_for_old_points(&engine, "b"));
    model.check(&engine, "b", MINUTE, "with an old point");
}

/// Points that come after many newer ones are kept apart from the others of their series.
#[test]
fn a_rule_finds_an_old_point_after_many_newer_ones_in_memory() {
    let directory = tempdir().unwrap();
    let mut setup = forever();
    setup.segment_points = 1_000;
    let engine = setup.open(directory.path());
    for series in ["a", "b"] {
        create(&engine, series);
    }
    engine
        .create_rule(&key("a"), &key("b"), RollupFunctions::SUM, MINUTE)
        .unwrap();
    let mut model = Model::default();
    model.write(&engine, "a", &[(START, 1.0), (START + MINUTE, 2.0)]);
    write(&engine, "other", [START + 10 * MINUTE]);
    settle(&setup, &engine);

    let newer = (0..100).map(|index| (START + 11 * MINUTE + index, 1.0));
    model.write(&engine, "a", &newer.collect::<Vec<_>>());
    assert!(!looks_for_old_points(&engine, "b"));
    model.write(&engine, "a", &[(START + 1, 100.0)]);
    {
        let memory = engine.shared.read_memory();
        let id = memory.index.id(&key("a")).unwrap();
        let (in_order, _) = memory.active().in_order(id, i64::MIN, i64::MAX);
        assert_eq!(in_order.len(), 100);
        assert_eq!(memory.active().late(id, i64::MIN, i64::MAX).count(), 1);
    }
    assert!(looks_for_old_points(&engine, "b"));
    model.check(&engine, "b", MINUTE, "with one old point");
}

#[test]
fn a_rule_finds_an_old_point_that_is_only_on_disk() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let (is_held, has_stopped) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let hold = {
        let (is_held, has_stopped) = (Arc::clone(&is_held), Arc::clone(&has_stopped));
        move |stage| {
            while stage == Stage::RollupWritten && is_held.load(Ordering::SeqCst) {
                has_stopped.store(true, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        }
    };
    let engine = setup.open_with(directory.path(), hold);
    for (source, destination) in [("a", "b"), ("c", "d")] {
        create(&engine, source);
        create(&engine, destination);
        engine
            .create_rule(
                &key(source),
                &key(destination),
                RollupFunctions::SUM,
                MINUTE,
            )
            .unwrap();
    }
    let mut model = Model::default();
    let points = (0..8).map(|index| (START + i64::from(index) * MINUTE, f64::from(index)));
    model.write(&engine, "a", &points.collect::<Vec<_>>());
    write(&engine, "other", [START + 10 * MINUTE]);
    settle(&setup, &engine);

    // The thread stops with the values of the other rule, so this one doesn't get the old points.
    let _held = Held(Arc::clone(&is_held));
    is_held.store(true, Ordering::SeqCst);
    setup.clock.advance(2 * MINUTE);
    let others = START + 12 * MINUTE;
    write(&engine, "c", others..others + 4);
    wait_until("a round of the other rule", || {
        has_stopped.load(Ordering::SeqCst)
    });
    assert!(!looks_for_old_points(&engine, "b"));
    let old = [1, 2, 3, 4].map(|index| (START + index, 100.0));
    model.write(&engine, "a", &old);
    wait_until("the old points on disk", || {
        let memory = engine.shared.read_memory();
        let id = memory.index.id(&key("a")).unwrap();
        let is_in = |segment: &crate::memory::Segment| {
            let mut points = Vec::new();
            segment.read(id, i64::MIN, i64::MAX, &mut points);
            !points.is_empty()
        };
        !is_in(memory.active()) && !memory.sealed().iter().any(|segment| is_in(segment))
    });
    assert!(looks_for_old_points(&engine, "b"));
    model.check(&engine, "b", MINUTE, "with old points on disk");
}

/// A round while the clock is ahead takes the rollup for complete until a time that is still to come. A point that a clock
/// a day behind then takes has expired once the clock is right again, but it counted when it was written, so its value
/// stays after the points are gone.
#[test]
fn a_value_stays_that_came_by_a_clock_that_was_ahead_and_then_behind() {
    let directory = tempdir().unwrap();
    // Points that expired stay on the disk for an hour of time that passes, so none goes while the clock is ahead.
    let setup = Setup {
        retention: "3h",
        delay: Duration::from_secs(3_600),
        ..Setup::default()
    };
    let mut engine = setup.open(directory.path());
    with_a_last_period(&setup, &engine);
    setup.clock.advance(HOUR);
    settle(&setup, &engine);
    let mut expected = vec![(START - HOUR, 1.0), (START, 6.0)];
    check_last_period(&engine, &expected, "stored");
    setup.clock.jump(2 * DAY);
    roll(&engine);
    drop(engine);
    engine = setup.open(directory.path());
    check_last_period(&engine, &expected, "opened with the clock ahead");
    setup.clock.jump(-2 * DAY);
    for series in ["a", "cpu"] {
        engine
            .delete_series(key(series), START + MINUTE, START + MINUTE)
            .unwrap();
    }
    expected[1] = (START, 2.0);
    settle(&setup, &engine);
    check_last_period(&engine, &expected, "calculated again after a deletion");

    setup.clock.jump(-DAY);
    for series in ["a", "cpu"] {
        write_values(&engine, series, [(START - DAY + 5, 16.0)]);
    }
    expected.insert(0, (START - DAY, 16.0));
    check_last_period(&engine, &expected, "written with the clock behind");
    settle(&setup, &engine);
    setup.clock.jump(DAY);
    check_last_period(&engine, &expected, "with the clock right again");
    settle(&setup, &engine);
    check_last_period(&engine, &expected, "after a round");

    setup.clock.advance(6 * HOUR);
    let batch = ["a", "cpu"].map(|series| (key(series), Point::new(NEWER.0, NEWER.1)));
    engine.write_batch(batch.to_vec()).unwrap();
    expected.push(NEWER);
    let_points_go_or_wait_a_day(&engine, &expected, Some(&setup));
    drop(engine);
    engine = setup.open(directory.path());
    check_last_period(&engine, &expected, "opened again");
}
