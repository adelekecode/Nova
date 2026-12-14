use std::{
    borrow::Cow,
    cell::Cell,
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{Seek, SeekFrom, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use nova_metrics::Counter;
use nova_query::{
    Aggregation, Cancellation, ChunkInfo, Columns, Execution, Function, Limits, Operation, Query,
    QueryError, Selection, SeriesResult, Source, SourceError, SystemClock, TimeRange, execute,
};
use nova_types::{LabelMatcher, MatchKind, Point, Selector, SeriesKey};
use proptest::{collection::vec, option, prelude::*, sample::select};
use tempfile::tempdir;

use super::View;
use crate::{Engine, EngineLimits, MemoryLimits};

const SERIES: [&str; 7] = [
    "cpu",
    r#"cpu{host="a"}"#,
    r#"cpu{host="a",rack="1"}"#,
    r#"cpu{host="b",rack="1"}"#,
    r#"cpu{host="b",rack="2"}"#,
    r#"cpu{rack="2"}"#,
    r#"mem{host="a"}"#,
];

/// What an ordered map per series would hold.
type Model = BTreeMap<SeriesKey, BTreeMap<i64, f64>>;
type Batch = Vec<(usize, i64, f64)>;

fn key(text: &str) -> SeriesKey {
    text.parse().unwrap()
}

fn limits(segment_points: usize) -> EngineLimits {
    EngineLimits {
        memory: MemoryLimits {
            segment_points,
            ..MemoryLimits::default()
        },
        ..EngineLimits::default()
    }
}

fn query(selector: &str, (start, end): (i64, i64), operation: Operation) -> Query {
    let range = TimeRange::new(start, end).unwrap();
    Query::new(selector.parse::<Selector>().unwrap(), range, operation).unwrap()
}

fn aggregation(function: Function, bucket_width: Option<i64>, group_by: &[&str]) -> Operation {
    Operation::Aggregate(Aggregation {
        function,
        bucket_width,
        group_by: Some(group_by.iter().map(|&name| name.to_owned()).collect()),
    })
}

fn run(engine: &Engine, query: &Query) -> Vec<SeriesResult> {
    let limits = Limits::default();
    let result = engine.query(query, &limits, &Cancellation::new());
    result.unwrap().series
}

fn wait_until_idle(engine: &Engine) {
    while !engine.shared.signals.is_idle() {
        thread::sleep(Duration::from_millis(1));
    }
}

fn write(engine: &Engine, model: &mut Model, batch: &Batch) {
    let records = batch
        .iter()
        .map(|&(series, time, value)| (key(SERIES[series]), Point::new(time, value)));
    engine.write_batch(records).unwrap();
    for &(series, time, value) in batch {
        let points = model.entry(key(SERIES[series])).or_default();
        points.insert(time, value);
    }
}

/// Reads a model as one chunk per series, without statistics. The query engine has its own tests,
/// so this is what a view has to agree with.
struct Reference<'a>(&'a Model);

fn expected(model: &Model, query: &Query) -> Vec<SeriesResult> {
    let (limits, cancellation) = (Limits::default(), Cancellation::new());
    let result = execute(
        query,
        &Reference(model),
        &limits,
        &SystemClock,
        &cancellation,
    );
    result.unwrap().series
}

impl Source for Reference<'_> {
    type Series = SeriesKey;
    type Chunk = SeriesKey;

    fn find_series(
        &self,
        selection: &Selection,
        _limit: usize,
    ) -> Result<Vec<(SeriesKey, SeriesKey)>, SourceError> {
        let is_selected = |key: &&SeriesKey| match selection {
            Selection::Matching(selector) => {
                let mut matchers = selector.matchers.iter();
                key.metric == selector.metric && matchers.all(|matcher| satisfies(key, matcher))
            }
            Selection::Series(series) => series.contains(key),
        };
        let found = self.0.keys().filter(is_selected);
        Ok(found.map(|key| (key.clone(), key.clone())).collect())
    }

    fn chunks(
        &self,
        series: &SeriesKey,
        _range: TimeRange,
    ) -> Result<Vec<ChunkInfo<SeriesKey>>, SourceError> {
        let points = &self.0[series];
        Ok(vec![ChunkInfo {
            chunk: series.clone(),
            first_timestamp: *points.first_key_value().unwrap().0,
            last_timestamp: *points.last_key_value().unwrap().0,
            count: points.len() as u64,
            statistics: None,
        }])
    }

    fn read(&self, series: &SeriesKey) -> Result<Columns<'_>, SourceError> {
        let (timestamps, values): (Vec<i64>, Vec<f64>) = self.0[series].iter().unzip();
        Ok(Columns {
            timestamps: Cow::Owned(timestamps),
            values: Cow::Owned(values),
        })
    }
}

fn satisfies(key: &SeriesKey, matcher: &LabelMatcher) -> bool {
    let value = key.labels.get(&matcher.name);
    // The only expressions used here are lists of alternatives.
    let is_listed = value.is_some_and(|value| matcher.value.split('|').any(|one| one == value));
    match matcher.kind {
        MatchKind::Equal => value == Some(&matcher.value),
        MatchKind::NotEqual => value != Some(&matcher.value),
        MatchKind::Regex => is_listed,
        MatchKind::NotRegex => !is_listed,
        MatchKind::Exists => value.is_some(),
        MatchKind::Missing => value.is_none(),
    }
}

fn batch() -> impl Strategy<Value = Batch> {
    let time = prop_oneof![8 => 0_i64..40, 1 => Just(i64::MIN), 1 => Just(i64::MAX)];
    let value = prop_oneof![
        9 => (-50_i32..50).prop_map(|value| f64::from(value) / 7.0),
        1 => select(vec![f64::NAN, f64::INFINITY, -0.0]),
    ];
    vec((0..SERIES.len(), time, value), 1..12)
}

fn any_query() -> impl Strategy<Value = Query> {
    let matcher = (
        select(vec!["host", "rack", "other"]),
        select(vec![
            MatchKind::Equal,
            MatchKind::NotEqual,
            MatchKind::Regex,
            MatchKind::NotRegex,
            MatchKind::Exists,
            MatchKind::Missing,
        ]),
        select(vec!["a", "b", "1", "a|b", "2|a"]),
    )
        .prop_map(|(name, kind, value)| LabelMatcher {
            name: name.to_owned(),
            kind,
            value: value.to_owned(),
        });
    let function = select(vec![
        Function::Min,
        Function::Max,
        Function::Sum,
        Function::Count,
        Function::Avg,
        Function::Rate,
    ]);
    let group_by = select(vec![vec![], vec!["host"], vec!["rack", "host"]])
        .prop_map(|names| names.into_iter().map(str::to_owned).collect::<Vec<_>>());
    let aggregation = (
        function,
        option::of(select(vec![1, 7, 100])),
        option::of(group_by),
    );
    let operation = prop_oneof![
        Just(Operation::Points),
        (1_usize..20).prop_map(Operation::First),
        (1_usize..20).prop_map(Operation::Last),
        aggregation.prop_map(|(function, bucket_width, group_by)| {
            Operation::Aggregate(Aggregation {
                function,
                bucket_width,
                group_by,
            })
        }),
    ];
    let time = || prop_oneof![8 => 0_i64..40, 1 => Just(i64::MIN), 1 => Just(i64::MAX)];
    (vec(matcher, 0..3), time(), time(), operation).prop_map(|(matchers, a, b, operation)| {
        let selector = Selector {
            metric: key("cpu").metric,
            matchers,
        };
        let range = TimeRange::new(a.min(b), a.max(b)).unwrap();
        Query::new(selector, range, operation).unwrap()
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// However the points are spread over memory, sealed segments, files, and merged files, queries
    /// return what they would for one ordered map per series.
    #[test]
    fn queries_agree_with_an_ordered_map(
        batches in vec(batch(), 1..14),
        segment_points in 3_usize..40,
        idle_after in 0_usize..14,
        queries in vec(any_query(), 30),
    ) {
        let directory = tempdir().unwrap();
        let engine = Engine::open_with_limits(directory.path(), limits(segment_points)).unwrap();
        let mut model = Model::new();
        for (number, batch) in batches.iter().enumerate() {
            write(&engine, &mut model, batch);
            if number == idle_after {
                wait_until_idle(&engine);
            }
            // Others run while points are moving to disk.
            let query = &queries[number];
            prop_assert_eq!(
                format!("{:?}", run(&engine, query)),
                format!("{:?}", expected(&model, query))
            );
        }
        wait_until_idle(&engine);
        for query in &queries {
            prop_assert_eq!(
                format!("{:?}", run(&engine, query)),
                format!("{:?}", expected(&model, query))
            );
        }
    }
}

#[test]
fn a_view_does_not_change_while_points_are_written_moved_and_merged() {
    let directory = tempdir().unwrap();
    let engine = Engine::open_with_limits(directory.path(), limits(8)).unwrap();
    let mut model = Model::new();
    let round = |round: i64| -> Batch {
        let value = f64::from(i32::try_from(round).unwrap());
        (0..5).map(|step| (1, round + step, value)).collect()
    };
    for number in 0..5 {
        write(&engine, &mut model, &round(number));
    }
    wait_until_idle(&engine);
    write(&engine, &mut model, &round(5));

    let query = query("cpu{host}", (0, 100), Operation::Points);
    let before = run(&engine, &query);
    let (limits, cancellation) = (Limits::default(), Cancellation::new());
    let mut execution = Execution::new(&limits, &SystemClock, &cancellation);
    let view = View::open(
        &query,
        &mut execution,
        &engine.shared.visible(),
        &engine.shared.deletions(),
        || engine.shared.read_memory(),
    )
    .unwrap();
    assert!(!view.disk.is_empty() && view.memory.iter().any(|segment| !segment.is_empty()));

    for number in 0..40 {
        write(&engine, &mut model, &round(number));
        write(&engine, &mut model, &vec![(2, number, 1.0)]);
    }
    wait_until_idle(&engine);
    let live = engine.shared.read_memory().disk();
    let is_replaced = |used: &&std::sync::Arc<nova_storage::Segment>| {
        live.iter().all(|segment| segment.path() != used.path())
    };
    assert!(view.disk.iter().any(|used| is_replaced(&used)));
    let blocks_read = Counter::default();

    assert_eq!(
        execution
            .run(&query, &view.reader(&blocks_read))
            .unwrap()
            .series,
        before
    );
    assert!(blocks_read.get() > 0);
    assert_ne!(run(&engine, &query), before);
}

#[test]
fn queries_see_each_batch_completely_or_not_at_all() {
    const BATCHES: i64 = 400;
    /// The writer doesn't get further ahead, so that queries run between writes on any machine.
    const BATCHES_PER_QUERY: i64 = 20;
    let directory = tempdir().unwrap();
    let engine = Engine::open_with_limits(directory.path(), limits(50)).unwrap();
    let is_done = AtomicBool::new(false);
    let (checked, checks) = mpsc::channel();
    thread::scope(|scope| {
        let (engine, is_done) = (&engine, &is_done);
        scope.spawn(move || {
            for time in 0..BATCHES {
                if time > 0 && time % BATCHES_PER_QUERY == 0 {
                    // Fails if the queries have, which must not block this thread.
                    let _ = checks.recv();
                }
                // Each batch has two points of old series and one of a new series. It also moves a
                // value from one of the old series to the other.
                let moved = f64::from(i32::try_from(time).unwrap());
                engine
                    .write_batch([
                        (key(r#"cpu{host="a"}"#), Point::new(0, -moved)),
                        (key(r#"cpu{host="b"}"#), Point::new(0, moved)),
                        (
                            key(&format!(r#"cpu{{host="new-{time}"}}"#)),
                            Point::new(time + 1, 0.0),
                        ),
                    ])
                    .unwrap();
            }
            is_done.store(true, Ordering::Relaxed);
        });
        // Conditions that are checked with and without the lock.
        let selectors = ["cpu{host}", r#"cpu{host=~"a|b|new-.*"}"#];
        let sum = selectors.map(|selector| {
            query(
                selector,
                (0, BATCHES),
                aggregation(Function::Sum, None, &[]),
            )
        });
        let points =
            selectors.map(|selector| query(selector, (0, BATCHES), Operation::Last(usize::MAX)));
        while !is_done.load(Ordering::Relaxed) {
            for (sum, points) in sum.iter().zip(&points) {
                for result in run(engine, sum) {
                    assert_eq!(result.points, [Point::new(0, 0.0)]);
                }
                let found = run(engine, points);
                let value = |host: &str| {
                    let series = found
                        .iter()
                        .find(|series| series.key.labels.get("host") == Some(host));
                    series.map(|series| series.points[0].value)
                };
                if let Some(moved) = value("b") {
                    assert_eq!(value("a"), Some(-moved));
                    let new = i32::try_from(found.len() - 2).unwrap();
                    assert_eq!(value("b"), Some(f64::from(new - 1)));
                    let _ = checked.send(());
                }
            }
        }
        // Moves the sender into this closure, so that a failure above ends the writer's wait.
        drop(checked);
    });
    assert!(engine.disk_segment_count() > 0);
}

#[test]
fn series_created_after_matching_expressions_are_still_found() {
    let directory = tempdir().unwrap();
    let engine = Engine::open(directory.path()).unwrap();
    let mut model = Model::new();
    write(&engine, &mut model, &vec![(0, 1, 1.0), (1, 1, 1.0)]);

    let query = query(r#"cpu{host=~"a|c"}"#, (0, 9), Operation::Points);
    let (limits, cancellation) = (Limits::default(), Cancellation::new());
    let mut execution = Execution::new(&limits, &SystemClock, &cancellation);
    let locked = Cell::new(0);
    let view = View::open(
        &query,
        &mut execution,
        &engine.shared.visible(),
        &engine.shared.deletions(),
        || {
            locked.set(locked.get() + 1);
            if locked.get() == 2 {
                let created: Batch = vec![(1, 2, 2.0), (2, 2, 2.0), (3, 2, 2.0)];
                let records = created
                    .iter()
                    .map(|&(series, time, value)| (key(SERIES[series]), Point::new(time, value)));
                engine.write_batch(records).unwrap();
            }
            engine.shared.read_memory()
        },
    );
    let found = execution
        .run(&query, &view.unwrap().reader(&Counter::default()))
        .unwrap()
        .series;
    assert_eq!(locked.get(), 2);
    let found: Vec<_> = found
        .iter()
        .map(|series| (series.key.to_string(), series.points.len()))
        .collect();
    assert_eq!(
        found,
        [(SERIES[1].to_owned(), 2), (SERIES[2].to_owned(), 1)]
    );
}

/// Fills an engine with one file of 20,000 points and 100 later ones in memory.
fn one_file_and_recent_points(directory: &std::path::Path) -> Engine {
    let engine = Engine::open_with_limits(directory, limits(20_000)).unwrap();
    for start in (0..20_000).step_by(500) {
        let points = (start..start + 500).map(|time| (key("cpu"), Point::new(time, 2.0)));
        engine.write_batch(points).unwrap();
    }
    wait_until_idle(&engine);
    let points = (20_000..20_100).map(|time| (key("cpu"), Point::new(time, 3.0)));
    engine.write_batch(points).unwrap();
    assert_eq!(engine.disk_segment_count(), 1);
    engine
}

#[test]
fn only_blocks_that_are_needed_are_read() {
    let directory = tempdir().unwrap();
    let engine = one_file_and_recent_points(directory.path());
    let explain = |range, operation| {
        let query = query("cpu", range, operation);
        let result = engine.query(&query, &Limits::default(), &Cancellation::new());
        let explain = result.unwrap().explain;
        (
            explain.chunks_from_statistics,
            explain.chunks_read,
            explain.points_scanned,
        )
    };
    let all = (0, i64::MAX);
    let count = || aggregation(Function::Count, None, &[]);
    // The file has five blocks, and memory counts as one.
    assert_eq!(explain(all, count()), (5, 1, 100));
    assert_eq!(explain((5, i64::MAX), count()), (4, 2, 4_196));
    assert_eq!(explain((5_000, 5_010), count()), (0, 1, 4_096));
    assert_eq!(
        explain(all, aggregation(Function::Avg, None, &[])),
        (0, 6, 20_100)
    );
    assert_eq!(explain(all, Operation::Last(1)), (0, 1, 1));
    assert_eq!(explain(all, Operation::Last(100)), (0, 1, 100));
    assert_eq!(explain(all, Operation::Last(101)), (0, 2, 3_716));
    assert_eq!(explain((30_000, 40_000), Operation::Points), (0, 0, 0));
}

fn refused(engine: &Engine, query: &Query, limits: &Limits) -> &'static str {
    let result = engine.query(query, limits, &Cancellation::new());
    result.unwrap_err().code()
}

#[test]
fn limits_apply_before_and_while_reading() {
    let directory = tempdir().unwrap();
    let engine = one_file_and_recent_points(directory.path());
    let points = query("cpu", (0, i64::MAX), Operation::Points);
    let limits = Limits::default();

    let max_series = Limits {
        max_series: 1,
        ..limits
    };
    engine.write(key(SERIES[1]), &Point::new(1, 1.0)).unwrap();
    assert_eq!(refused(&engine, &points, &max_series), "SERIES_LIMIT");
    let one = query("cpu{!host}", (0, 9), Operation::Points);
    assert!(
        engine
            .query(&one, &max_series, &Cancellation::new())
            .is_ok()
    );

    let max_points_scanned = Limits {
        max_points_scanned: 20_099,
        ..limits
    };
    assert_eq!(refused(&engine, &points, &max_points_scanned), "SCAN_LIMIT");
    let timeout = Limits {
        timeout: Duration::ZERO,
        ..limits
    };
    assert_eq!(refused(&engine, &points, &timeout), "DEADLINE_EXCEEDED");
    let cancellation = Cancellation::new();
    cancellation.cancel();
    assert!(matches!(
        engine.query(&points, &limits, &cancellation),
        Err(QueryError::Cancelled)
    ));

    // The copy of the 100 points in memory counts by itself, and only if it is needed.
    let max_memory_bytes = Limits {
        max_memory_bytes: 1_600,
        ..limits
    };
    let (cancellation, recent) = (Cancellation::new(), (20_000, i64::MAX));
    let open = |operation| {
        let query = query("cpu{!host}", recent, operation);
        let mut execution = Execution::new(&max_memory_bytes, &SystemClock, &cancellation);
        View::open(
            &query,
            &mut execution,
            &engine.shared.visible(),
            &engine.shared.deletions(),
            || engine.shared.read_memory(),
        )
        .map(|_| ())
    };
    assert_eq!(open(Operation::Points).unwrap_err().code(), "MEMORY_LIMIT");
    open(Operation::Last(10)).unwrap();
}

#[test]
fn matching_expressions_stops_at_the_time_limit() {
    let directory = tempdir().unwrap();
    let engine = Engine::open(directory.path()).unwrap();
    let series = (0..200).map(|host| key(&format!(r#"cpu{{host="{host}"}}"#)));
    engine
        .write_batch(series.map(|series| (series, Point::new(1, 1.0))))
        .unwrap();

    let limits = Limits::default();
    let cancellation = Cancellation::new();
    let query = query(r#"cpu{host=~".*"}"#, (0, 9), Operation::Points);
    let mut execution = Execution::new(&limits, &SystemClock, &cancellation);
    let locked = Cell::new(0);
    let view = View::open(
        &query,
        &mut execution,
        &engine.shared.visible(),
        &engine.shared.deletions(),
        || {
            // Cancelled after the only check that comes earlier.
            cancellation.cancel();
            locked.set(locked.get() + 1);
            engine.shared.read_memory()
        },
    );
    assert_eq!(view.err().unwrap().code(), "CANCELLED");
    assert_eq!(locked.get(), 1);
}

#[test]
fn invalid_expressions_are_refused() {
    let directory = tempdir().unwrap();
    let engine = Engine::open(directory.path()).unwrap();
    let invalid = query(r#"cpu{host=~"("}"#, (0, 9), Operation::Points);
    assert_eq!(
        refused(&engine, &invalid, &Limits::default()),
        "INVALID_REGEX"
    );
}

#[test]
fn damage_fails_only_queries_that_need_the_damaged_block() {
    let directory = tempdir().unwrap();
    let engine = one_file_and_recent_points(directory.path());
    let path = engine.shared.read_memory().disk()[0].path().to_owned();
    let length = fs::metadata(&path).unwrap().len();
    let mut file = OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::Start(40)).unwrap();
    assert!(length > 40);
    file.write_all(&[0xA5; 4]).unwrap();

    let all = (0, i64::MAX);
    let sum = query("cpu", all, aggregation(Function::Sum, None, &[]));
    assert_eq!(refused(&engine, &sum, &Limits::default()), "CORRUPT");
    let count = query("cpu", all, aggregation(Function::Count, None, &[]));
    assert_eq!(run(&engine, &count)[0].points, [Point::new(0, 20_100.0)]);
    let last = query("cpu", all, Operation::Last(200));
    assert_eq!(run(&engine, &last)[0].points.len(), 200);
}
