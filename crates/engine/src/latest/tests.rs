use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use nova_query::{Cancellation, Limits, Operation, Query, QueryError, Selection, TimeRange};
use nova_types::{LabelFilter, Point, STALE_MARKER, SeriesKey};
use proptest::{collection::vec, prelude::*, sample::select};
use tempfile::tempdir;

use super::{Look, Newest};
use crate::{
    Description, Engine, EngineOptions, Hook,
    checkpoint::{
        Stage,
        tests::{damage_block, hook, limits},
    },
    retention::tests::{DAY, START, TestClock, wait_until},
};

const ENDED: f64 = f64::from_bits(STALE_MARKER);

fn key(text: &str) -> SeriesKey {
    text.parse().unwrap()
}

fn open(directory: &Path, segment_points: usize) -> Engine {
    Engine::open_with_limits(directory, limits(segment_points)).unwrap()
}

/// Opens an engine that keeps sealed segments in memory while `held` is set.
fn open_held(directory: &Path, segment_points: usize, held: &Arc<AtomicBool>) -> Engine {
    let held = Arc::clone(held);
    let hook = hook(move |stage| {
        while stage == Stage::SegmentWritten && held.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    });
    let options = EngineOptions {
        limits: limits(segment_points),
        ..EngineOptions::default()
    };
    Engine::open_with_hook(directory, options, hook).unwrap()
}

fn write(engine: &Engine, series: &str, points: &[(i64, f64)]) {
    let points = points.iter();
    let points = points.map(|&(time, value)| (key(series), Point::new(time, value)));
    engine.write_batch(points.collect::<Vec<_>>()).unwrap();
}

fn wait_until_idle(engine: &Engine) {
    while !engine.shared.signals.is_idle() {
        thread::sleep(Duration::from_millis(1));
    }
}

/// Waits until no sealed segment is in memory. The background thread is never idle while points can expire or
/// wait to be deleted.
fn wait_until_on_disk(engine: &Engine) {
    wait_until("sealed segments on disk", || {
        engine.shared.read_memory().sealed_count() == 0
    });
}

/// Makes a point comparable, also if its value is NaN.
fn bits(point: Option<Point>) -> Option<(i64, u64)> {
    point.map(|point| (point.timestamp, point.value.to_bits()))
}

/// What a query for the last point returns, as `TS.GET` used to ask.
fn queried(engine: &Engine, series: &SeriesKey) -> Option<Point> {
    let range = TimeRange::new(i64::MIN, i64::MAX).unwrap();
    let selection = Selection::Series(vec![series.clone()]);
    let query = Query::new(selection, range, Operation::Last(1)).unwrap();
    let result = engine.query(&query, &Limits::default(), &Cancellation::new());
    let mut series = result.unwrap().series;
    series.pop().and_then(|mut series| series.points.pop())
}

fn latest(engine: &Engine, series: &SeriesKey) -> Option<Point> {
    let read = engine.latest(series, &Limits::default(), &Cancellation::new());
    read.unwrap().latest
}

/// What is known without a query.
fn looked(engine: &Engine, series: &str) -> Newest {
    let cutoffs = engine.shared.visible();
    let memory = engine.shared.read_memory();
    let deletions = memory.deletions();
    let id = memory.index.id(&key(series)).unwrap();
    Look::new(&memory, &cutoffs, &deletions).newest(&key(series), id)
}

/// Checks that the answer is the one that a query gives, and returns it.
fn check(engine: &Engine, series: &str) -> Option<(i64, u64)> {
    let series = key(series);
    let expected = bits(queried(engine, &series));
    assert_eq!(bits(latest(engine, &series)), expected, "{series}");
    expected
}

fn point(time: i64, value: f64) -> Newest {
    Newest::Point(Point::new(time, value))
}

#[test]
fn late_and_replaced_points_in_memory_need_no_query() {
    let directory = tempdir().unwrap();
    let engine = open(directory.path(), 1000);
    write(&engine, "cpu", &[(1, 1.0), (5, 2.0), (3, 3.0)]);
    assert_eq!(looked(&engine, "cpu"), point(5, 2.0));
    // A late point that is newer than the others in order, and replaced values.
    write(&engine, "cpu", &[(9, 4.0), (7, 5.0), (8, 6.0), (5, 7.0)]);
    assert_eq!(looked(&engine, "cpu"), point(9, 4.0));
    write(&engine, "cpu", &[(9, 8.0)]);
    assert_eq!(looked(&engine, "cpu"), point(9, 8.0));
    assert_eq!(check(&engine, "cpu"), Some((9, 8.0_f64.to_bits())));
    // Extremes of time.
    write(&engine, "cpu", &[(i64::MAX, 1.5), (i64::MIN, 2.5)]);
    assert_eq!(looked(&engine, "cpu"), point(i64::MAX, 1.5));
    check(&engine, "cpu");
    // Unknown series, and one that only has a description.
    assert_eq!(latest(&engine, &key("mem")), None);
    let description = Description {
        retention: None,
        labels: Vec::new(),
    };
    engine.create_series(key("disk"), description).unwrap();
    assert_eq!(check(&engine, "disk"), None);
}

#[test]
fn a_note_that_the_series_ended_needs_a_query() {
    let directory = tempdir().unwrap();
    let engine = open(directory.path(), 4);
    write(&engine, "cpu", &[(1, 1.0), (2, 2.0), (3, ENDED)]);
    assert_eq!(looked(&engine, "cpu"), Newest::Unsure);
    assert_eq!(check(&engine, "cpu"), Some((2, 2.0_f64.to_bits())));
    // On disk, the index says that the last value is one.
    write(&engine, "cpu", &[(4, 4.0), (5, 5.0), (6, 6.0), (7, ENDED)]);
    wait_until_idle(&engine);
    assert_eq!(engine.shared.read_memory().active().newest(), None);
    assert_eq!(looked(&engine, "cpu"), Newest::Unsure);
    assert_eq!(check(&engine, "cpu"), Some((6, 6.0_f64.to_bits())));
    // A series with nothing else has no point.
    write(&engine, "mem", &[(1, ENDED)]);
    assert_eq!(check(&engine, "mem"), None);
}

#[test]
fn points_only_on_disk_are_answered_from_the_index() {
    let directory = tempdir().unwrap();
    let engine = open(directory.path(), 4);
    write(&engine, "cpu", &[(1, 1.0), (2, 2.0), (3, 3.0), (4, 4.0)]);
    write(&engine, "cpu", &[(5, 5.0), (6, 6.0), (7, 7.0), (8, 8.0)]);
    wait_until_idle(&engine);
    assert!(engine.disk_segment_count() > 0);
    assert_eq!(looked(&engine, "cpu"), point(8, 8.0));
    check(&engine, "cpu");
    drop(engine);
    let engine = open(directory.path(), 4);
    assert_eq!(looked(&engine, "cpu"), point(8, 8.0));
    check(&engine, "cpu");

    // A later point in memory hides those on disk.
    write(&engine, "cpu", &[(9, 9.0)]);
    assert_eq!(looked(&engine, "cpu"), point(9, 9.0));
    // A point in memory at the same time replaces the one on disk.
    write(&engine, "mem", &[(1, 1.0), (2, 2.0), (3, 3.0), (4, 4.0)]);
    wait_until_idle(&engine);
    write(&engine, "mem", &[(4, 40.0)]);
    assert_eq!(looked(&engine, "mem"), point(4, 40.0));
    check(&engine, "mem");
}

#[test]
fn points_that_overlap_the_newest_block_need_a_query() {
    let block = [(10, 1.0), (20, 2.0), (30, 3.0), (40, 4.0)];
    let directory = tempdir().unwrap();
    let engine = open(directory.path(), 4);
    write(&engine, "cpu", &block);
    wait_until_idle(&engine);
    // Earlier than the whole block, so the index still answers.
    write(&engine, "cpu", &[(5, 5.0)]);
    assert_eq!(looked(&engine, "cpu"), point(40, 4.0));
    check(&engine, "cpu");
    // Within the time of the block.
    write(&engine, "cpu", &[(25, 6.0)]);
    assert_eq!(looked(&engine, "cpu"), Newest::Unsure);
    assert_eq!(check(&engine, "cpu"), Some((40, 4.0_f64.to_bits())));

    // Another file, whose points are all earlier than the block, or some of them within its time. There are too
    // few files to be merged.
    for (later, expected) in [(4, point(40, 4.0)), (35, Newest::Unsure)] {
        let directory = tempdir().unwrap();
        let engine = open(directory.path(), 4);
        write(&engine, "cpu", &block);
        wait_until_idle(&engine);
        write(
            &engine,
            "cpu",
            &[(1, 1.0), (2, 2.0), (3, 3.0), (later, 5.0)],
        );
        wait_until_idle(&engine);
        assert_eq!(engine.disk_segment_count(), 2);
        assert_eq!(engine.shared.read_memory().active().newest(), None);
        assert_eq!(looked(&engine, "cpu"), expected);
        assert_eq!(check(&engine, "cpu"), Some((40, 4.0_f64.to_bits())));
    }
}

#[test]
fn sealed_segments_count_like_the_others() {
    let directory = tempdir().unwrap();
    let held = Arc::new(AtomicBool::new(true));
    let engine = open_held(directory.path(), 4, &held);
    write(
        &engine,
        "cpu",
        &[(10, 1.0), (20, 2.0), (30, 3.0), (40, 4.0)],
    );
    write(&engine, "cpu", &[(1, 5.0)]);
    assert_eq!(looked(&engine, "cpu"), point(40, 4.0));
    write(&engine, "mem", &[(1, 1.0), (2, 2.0), (3, 3.0), (4, 4.0)]);
    write(&engine, "mem", &[(4, 5.0), (5, 6.0), (6, 7.0), (7, 8.0)]);
    write(&engine, "mem", &[(2, 9.0)]);
    assert!(engine.shared.read_memory().sealed_count() >= 2);
    assert_eq!(looked(&engine, "mem"), point(7, 8.0));
    // A deletion seals the points before it, and only matters for those.
    engine.delete_series(key("mem"), 7, 7).unwrap();
    assert_eq!(looked(&engine, "mem"), Newest::Unsure);
    assert_eq!(check(&engine, "mem"), Some((6, 7.0_f64.to_bits())));
    write(&engine, "mem", &[(1, 10.0)]);
    assert_eq!(looked(&engine, "mem"), Newest::Unsure);
    write(&engine, "mem", &[(8, 11.0)]);
    assert_eq!(looked(&engine, "mem"), point(8, 11.0));
    for series in ["cpu", "mem"] {
        check(&engine, series);
    }
    held.store(false, Ordering::Relaxed);
}

#[test]
fn deleted_points_need_a_query_where_they_matter() {
    let directory = tempdir().unwrap();
    let engine = open(directory.path(), 4);
    for series in ["cpu", "mem"] {
        write(&engine, series, &[(1, 1.0), (2, 2.0), (3, 3.0), (4, 4.0)]);
    }
    wait_until_idle(&engine);
    engine.delete_series(key("cpu"), 3, 4).unwrap();
    assert_eq!(looked(&engine, "cpu"), Newest::Unsure);
    assert_eq!(looked(&engine, "mem"), point(4, 4.0));
    assert_eq!(check(&engine, "cpu"), Some((2, 2.0_f64.to_bits())));
    // Deleted points that are earlier than a new one don't matter.
    write(&engine, "cpu", &[(5, 5.0)]);
    assert_eq!(looked(&engine, "cpu"), point(5, 5.0));
    check(&engine, "cpu");
    engine.delete_series(key("mem"), 1, 10).unwrap();
    assert_eq!(check(&engine, "mem"), None);
}

#[test]
fn damaged_blocks_are_left_out_as_a_query_does() {
    let directory = tempdir().unwrap();
    let engine = open(directory.path(), 8);
    let points: Vec<_> = (1..=8).map(|time| (time * 10, 1.0)).collect();
    write(&engine, "cpu", &points);
    wait_until_idle(&engine);
    let path = engine.shared.read_memory().disk_segments()[0]
        .path()
        .to_owned();
    drop(engine);
    damage_block(&path, 0);
    let engine = open(directory.path(), 8);
    // The index answers, without reading the block.
    assert_eq!(looked(&engine, "cpu"), point(80, 1.0));
    check(&engine, "cpu");
    let read =
        |engine: &Engine| engine.latest(&key("cpu"), &Limits::default(), &Cancellation::new());
    let sure = read(&engine).unwrap();
    assert_eq!((sure.incomplete.len(), sure.points_scanned), (0, 0));
    // A query reads it once another point is within its time, and goes on without it.
    write(&engine, "cpu", &[(35, 2.0)]);
    assert_eq!(looked(&engine, "cpu"), Newest::Unsure);
    assert_eq!(check(&engine, "cpu"), Some((35, 2.0_f64.to_bits())));
    // What the query lacked is said, as a query says it.
    let unsure = read(&engine).unwrap();
    let [missing] = &unsure.incomplete[..] else {
        panic!("{unsure:?}");
    };
    assert_eq!((missing.range.start(), missing.range.end()), (10, 80));
    assert!(unsure.points_scanned > 0);
}

/// Opens an engine that keeps points for a day by a clock that only moves when a test says so. Expired points
/// stay in the files.
fn open_with_clock(directory: &Path, clock: &TestClock) -> Engine {
    let clock = clock.clone();
    let hook = Hook {
        clock: Some(Box::new(move || clock.now())),
        removal_period: Some(Duration::from_secs(60 * 60)),
        ..Hook::default()
    };
    let options = EngineOptions {
        limits: limits(4),
        retention: Some("1d".parse().unwrap()),
        ..EngineOptions::default()
    };
    Engine::open_with_hook(directory, options, hook).unwrap()
}

#[test]
fn expired_points_are_left_out() {
    let directory = tempdir().unwrap();
    let clock = TestClock::new();
    let engine = open_with_clock(directory.path(), &clock);
    write(
        &engine,
        "cpu",
        &[(START - 2 * DAY, 1.0), (START - DAY / 2, 2.0)],
    );
    write(&engine, "mem", &[(START - 2 * DAY, 1.0)]);
    assert_eq!(looked(&engine, "cpu"), point(START - DAY / 2, 2.0));
    assert_eq!(looked(&engine, "mem"), Newest::Nothing);
    clock.advance(DAY / 4);
    assert_eq!(looked(&engine, "cpu"), point(START - DAY / 2, 2.0));
    clock.advance(DAY / 4 + 1);
    assert_eq!(looked(&engine, "cpu"), Newest::Nothing);
    for series in ["cpu", "mem"] {
        assert_eq!(check(&engine, series), None);
    }

    // A block on disk whose oldest points expired is read.
    let now = clock.now().wall;
    let points = [3, 2, 1, 0].map(|sixths| (now - sixths * DAY / 6, 1.0));
    write(&engine, "disk", &points);
    wait_until_on_disk(&engine);
    assert_eq!(looked(&engine, "disk"), point(now, 1.0));
    clock.advance(DAY * 2 / 3);
    assert_eq!(looked(&engine, "disk"), Newest::Unsure);
    assert_eq!(check(&engine, "disk"), Some((now, 1.0_f64.to_bits())));
}

fn filter(name: &str, values: &[&str]) -> LabelFilter {
    LabelFilter {
        name: name.to_owned(),
        values: values.iter().map(|&value| value.to_owned()).collect(),
        is_negated: false,
    }
}

#[test]
fn series_that_match_are_found_with_their_newest_points() {
    let directory = tempdir().unwrap();
    let engine = open(directory.path(), 4);
    let described = |region: &str| Description {
        retention: None,
        labels: vec![("region".to_owned(), region.to_owned())],
    };
    for (series, region) in [("temp:2", "eu"), ("temp:1", "eu"), ("temp:3", "us")] {
        engine
            .create_series(key(series), described(region))
            .unwrap();
    }
    write(&engine, "temp:1", &[(1, 1.0), (2, ENDED)]);
    write(&engine, "temp:3", &[(1, 3.0)]);
    for series in [r#"cpu{region="eu"}"#, r#"cpu{region="us"}"#] {
        write(&engine, series, &[(5, 5.0)]);
    }
    engine
        .create_series(key(r#"mem{region="eu"}"#), Description::default())
        .unwrap();
    write(&engine, r#"mem{region="eu"}"#, &[(7, 7.0)]);

    let found = |filters: &[LabelFilter], limits: &Limits| {
        let latest = engine.latest_matching(filters, limits, &Cancellation::new());
        let latest = latest?.latest.into_iter();
        let latest = latest.map(|latest| (latest.series.to_string(), bits(latest.point)));
        Ok::<_, QueryError>(latest.collect::<Vec<_>>())
    };
    let eu = [filter("region", &["eu"])];
    let expected = [
        (r#"cpu{region="eu"}"#, Some((5, 5.0_f64.to_bits()))),
        (r#"mem{region="eu"}"#, Some((7, 7.0_f64.to_bits()))),
        ("temp:1", Some((1, 1.0_f64.to_bits()))),
        ("temp:2", None),
    ];
    let expected: Vec<_> = expected
        .iter()
        .map(|(series, point)| ((*series).to_owned(), *point))
        .collect();
    assert_eq!(found(&eu, &Limits::default()).unwrap(), expected);
    let keys: Vec<_> = expected.iter().map(|(series, _)| key(series)).collect();
    assert_eq!(engine.find_series(&eu, usize::MAX), keys);
    for (series, _) in &expected {
        check(&engine, series);
    }

    let both = [filter("region", &["eu", "us"])];
    assert_eq!(found(&both, &Limits::default()).unwrap().len(), 6);
    let limits = Limits {
        max_series: 5,
        ..Limits::default()
    };
    assert!(matches!(
        found(&both, &limits),
        Err(QueryError::SeriesLimit(5))
    ));
    assert_eq!(engine.find_series(&both, 5).len(), 5);
    assert!(found(&[], &Limits::default()).unwrap().is_empty());
}

/// Series that some of the steps write to, with and without labels.
const SERIES: [&str; 4] = [
    "cpu",
    r#"cpu{host="a"}"#,
    r#"cpu{host="b"}"#,
    r#"mem{host="a"}"#,
];

#[derive(Clone, Debug)]
enum Step {
    Write(Vec<(usize, i64, f64)>),
    Delete(usize, i64, i64),
    WaitUntilOnDisk,
    Restart,
}

fn step() -> impl Strategy<Value = Step> {
    let time = prop_oneof![8 => 0_i64..40, 1 => Just(i64::MIN), 1 => Just(i64::MAX)];
    let value = prop_oneof![
        9 => (-50_i32..50).prop_map(f64::from),
        1 => select(vec![f64::NAN, ENDED]),
    ];
    let points = vec((0..SERIES.len(), time, value), 1..10);
    prop_oneof![
        8 => points.prop_map(Step::Write),
        1 => (0..SERIES.len(), 0_i64..40, 0_i64..10)
            .prop_map(|(series, start, length)| Step::Delete(series, start, start + length)),
        2 => Just(Step::WaitUntilOnDisk),
        1 => Just(Step::Restart),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    /// However points were written, deleted, and moved, each series and all that match a filter get the
    /// same newest point as from a query.
    #[test]
    fn newest_points_agree_with_a_query(
        steps in vec(step(), 1..24),
        segment_points in 3_usize..20,
    ) {
        let directory = tempdir().unwrap();
        let mut engine = open(directory.path(), segment_points);
        for step in steps {
            match step {
                Step::Write(points) => {
                    let points = points.iter();
                    let points = points.map(|&(series, time, value)| {
                        (key(SERIES[series]), Point::new(time, value))
                    });
                    engine.write_batch(points.collect::<Vec<_>>()).unwrap();
                }
                Step::Delete(series, start, end) => {
                    engine.delete_series(key(SERIES[series]), start, end).unwrap();
                }
                Step::WaitUntilOnDisk => wait_until_on_disk(&engine),
                Step::Restart => {
                    drop(engine);
                    engine = open(directory.path(), segment_points);
                }
            }
            for series in SERIES {
                check(&engine, series);
            }
            let filters = [filter("host", &["a", "b"])];
            let found = engine.latest_matching(&filters, &Limits::default(), &Cancellation::new());
            for latest in found.unwrap().latest {
                prop_assert_eq!(bits(latest.point), bits(queried(&engine, &latest.series)));
            }
        }
    }
}
