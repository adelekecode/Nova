use std::{
    borrow::Cow,
    cell::Cell,
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use nova_metrics::Counter;
use nova_query::{
    Aggregation, Cancellation, ChunkInfo, Columns, Contents, Execution, Function, Limits,
    Operation, Query, QueryError, Selection, SeriesResult, Source, SourceError, SystemClock,
    TimeRange, execute,
};
use nova_storage::Segment;
use nova_types::{LabelMatcher, MatchKind, Point, Selector, SeriesKey, is_stale_marker};
use proptest::{collection::vec, option, prelude::*, sample::select};
use tempfile::tempdir;

use super::View;
use crate::{Engine, EngineLimits, MemoryLimits, checkpoint::tests::damage_block};

const SERIES: [&str; 7] = [
    "cpu",
    r#"cpu{host="a"}"#,
    r#"cpu{host="a",rack="1"}"#,
    r#"cpu{host="b",rack="1"}"#,
    r#"cpu{host="b",rack="2"}"#,
    r#"cpu{rack="2"}"#,
    r#"mem{host="a"}"#,
];

/// What Prometheus sends when a series ends. Queries leave it out, but no other NaN.
const STALE_MARKER: f64 = f64::from_bits(nova_types::STALE_MARKER);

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

/// Checks an answer against the model. Only `SUM` and `AVG` may differ, and only by what adding up each
/// block first can explain: one rounding for each block, and two for each of the results.
fn check_answer(engine: &Engine, model: &Model, query: &Query) {
    let (found, expected_answer) = (run(engine, query), expected(model, query));
    let Operation::Aggregate(Aggregation {
        function: Function::Sum | Function::Avg,
        ..
    }) = query.operation()
    else {
        assert_eq!(format!("{found:?}"), format!("{expected_answer:?}"));
        return;
    };
    // The same query over absolute values gives the largest total that can be rounded.
    let mut absolute = model.clone();
    let values = absolute.values_mut().flat_map(BTreeMap::values_mut);
    values.for_each(|value| *value = value.abs());
    let largest = expected(&absolute, query);

    let without_values = |answer: &[SeriesResult]| {
        let mut answer = answer.to_vec();
        let points = answer.iter_mut().flat_map(|series| &mut series.points);
        points.for_each(|point| point.value = 0.0);
        format!("{answer:?}")
    };
    assert_eq!(without_values(&found), without_values(&expected_answer));
    let values = |answer: &[SeriesResult]| -> Vec<f64> {
        let points = answer.iter().flat_map(|series| &series.points);
        points.map(|point| point.value).collect()
    };
    let (found, expected_answer, largest) =
        (values(&found), values(&expected_answer), values(&largest));
    for ((found, expected), largest) in found.into_iter().zip(expected_answer).zip(largest) {
        let is_close =
            expected.is_finite() && (found - expected).abs() <= 3.0 * f64::EPSILON * largest;
        assert!(
            is_close || found.to_bits() == expected.to_bits(),
            "{found:e} instead of {expected:e}: {query:?}"
        );
    }
}

/// Checks that the newest point of each series is the latest in the model that doesn't say that the series ended.
fn check_latest(engine: &Engine, model: &Model) {
    for (series, points) in model {
        let newest = points
            .iter()
            .rev()
            .find(|(_, value)| !is_stale_marker(**value));
        let expected = newest.map(|(&time, &value)| Point::new(time, value));
        let latest = engine.latest(series, &Limits::default(), &Cancellation::new());
        assert_eq!(
            format!("{:?}", latest.unwrap().latest),
            format!("{expected:?}")
        );
    }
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

    fn most_series(&self, _selection: &Selection, _limit: usize) -> usize {
        self.0.len()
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

    fn read_runs(&self, series: &SeriesKey) -> Result<Contents<'_>, SourceError> {
        self.read(series).map(Contents::Columns)
    }

    fn recycle(&self, columns: Columns<'_>) {
        drop(columns);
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
        1 => select(vec![f64::NAN, f64::INFINITY, -0.0, STALE_MARKER]),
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
            check_answer(&engine, &model, &queries[number]);
            check_latest(&engine, &model);
        }
        wait_until_idle(&engine);
        for query in &queries {
            check_answer(&engine, &model, query);
        }
        check_latest(&engine, &model);
    }
}

/// A note that a series ended is stored and kept like any point, but Nova's own functions leave it out.
#[test]
fn series_that_ended_have_no_value_there() {
    let end = STALE_MARKER;
    let directory = tempdir().unwrap();
    let engine = Engine::open_with_limits(directory.path(), limits(4)).unwrap();
    let check = |engine: &Engine| {
        let all = (0, i64::MAX);
        let rows = |operation| {
            let found = run(engine, &query("cpu", all, operation));
            let points = found.into_iter().flat_map(|series| series.points);
            points
                .map(|point| (point.timestamp, point.value))
                .collect::<Vec<_>>()
        };
        let points = [(0, 1.0), (1, 2.0), (7, 3.0)];
        assert_eq!(rows(Operation::Points), points);
        assert_eq!(rows(Operation::Last(1)), points[2..]);
        for (function, value) in [
            (Function::Min, 1.0),
            (Function::Max, 3.0),
            (Function::Sum, 6.0),
            (Function::Avg, 2.0),
        ] {
            let operation = Operation::Aggregate(Aggregation {
                function,
                bucket_width: None,
                group_by: None,
            });
            assert_eq!(rows(operation), [(0, value)], "{function:?}");
        }
        // This has nothing else, so it is as if nobody had ever written to it.
        let only = query("mem", all, aggregation(Function::Min, None, &[]));
        assert!(run(engine, &only).is_empty());
        let range = engine.range(&key("cpu"), 0, 9).unwrap();
        let range: Vec<_> = range.iter().map(|point| point.timestamp).collect();
        assert_eq!(range, [0, 1, 7]);
        assert!(engine.range(&key("mem"), 0, 9).unwrap().is_empty());
        assert!(engine.has_series(&key("mem")));
    };
    let write = |points: &[(&str, i64, f64)]| {
        let points = points.iter();
        let points = points.map(|&(name, time, value)| (key(name), Point::new(time, value)));
        engine.write_batch(points).unwrap();
    };
    write(&[("cpu", 0, 1.0), ("cpu", 1, 2.0), ("cpu", 2, 9.0)]);
    // It replaces the value that was there, also if that is in a file already.
    write(&[("cpu", 2, end), ("mem", 1, end), ("cpu", 5, end)]);
    write(&[("cpu", 7, 3.0), ("cpu", 8, end), ("mem", 2, end)]);
    check(&engine);
    wait_until_idle(&engine);
    assert!(engine.disk_segment_count() > 0);
    check(&engine);
    drop(engine);
    check(&Engine::open_with_limits(directory.path(), limits(4)).unwrap());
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
    // The query's time runs from here, through all the writes below, which take long on a busy machine.
    let limits = Limits {
        timeout: Duration::from_secs(3600),
        ..Limits::default()
    };
    let cancellation = Cancellation::new();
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
    let is_replaced =
        |used: &&Arc<Segment>| live.iter().all(|segment| segment.path() != used.path());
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
    for function in [Function::Sum, Function::Avg] {
        assert_eq!(explain(all, aggregation(function, None, &[])), (5, 1, 100));
    }
    assert_eq!(
        explain(all, aggregation(Function::Rate, None, &[])),
        (0, 6, 20_100)
    );
    assert_eq!(explain(all, Operation::Last(1)), (0, 1, 1));
    assert_eq!(explain(all, Operation::Last(100)), (0, 1, 100));
    assert_eq!(explain(all, Operation::Last(101)), (0, 2, 3_716));
    assert_eq!(explain((0, 19_999), Operation::Last(1)), (1, 0, 0));
    assert_eq!(explain((0, 19_998), Operation::Last(1)), (0, 1, 3_616));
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

/// What the index finds, the series that are kept, and the entries of the view count before they are made, also with
/// a regular expression. A view that is refused holds nothing.
#[test]
fn the_lists_of_a_view_count_before_they_are_made() {
    let directory = tempdir().unwrap();
    let engine = Engine::open(directory.path()).unwrap();
    for host in 0..1_000 {
        let series = key(&format!(r#"cpu{{host="{host}"}}"#));
        engine.write(series, &Point::new(1, 1.0)).unwrap();
    }
    let cancellation = Cancellation::new();
    let open = |selector: &str, limits: &Limits| {
        let query = query(selector, (0, 9), Operation::Last(1));
        let mut execution = Execution::new(limits, &SystemClock, &cancellation);
        let view = View::open(
            &query,
            &mut execution,
            &engine.shared.visible(),
            &engine.shared.deletions(),
            || engine.shared.read_memory(),
        );
        (view.map(|_| ()), execution.explain().peak_memory_bytes)
    };
    // While the view is captured, it holds its entries and the series that were found.
    let entries = size_of::<super::VisibleSeries>()
        + size_of::<(nova_types::SeriesId, Arc<SeriesKey>, super::Visible)>();
    let limits = Limits {
        max_series: 1_000,
        ..Limits::default()
    };
    for selector in ["cpu", r#"cpu{host=~".+"}"#] {
        let (opened, peak) = open(selector, &limits);
        opened.unwrap();
        assert!(peak >= 1_000 * entries as u64, "{selector}: {peak}");
        assert_eq!(cancellation.memory_bytes(), 0);

        let less = Limits {
            max_memory_bytes: peak - 1,
            ..limits
        };
        let (refused, _) = open(selector, &less);
        assert_eq!(refused.unwrap_err().code(), "MEMORY_LIMIT", "{selector}");
        assert_eq!(cancellation.memory_bytes(), 0);
    }
}

/// A regular expression that finds a few of many series holds little more than their identifiers, so it is answered
/// with the memory that a query has on a machine with 1 GiB, 32 MiB, as it was before the lists counted.
#[test]
fn a_pattern_that_finds_few_of_many_series_holds_little() {
    const MANY: usize = 250_000;
    let directory = tempdir().unwrap();
    let limits = EngineLimits {
        series: crate::IndexLimits::NONE,
        ..EngineLimits::default()
    };
    let engine = Engine::open_with_limits(directory.path(), limits).unwrap();
    let hosts: Vec<usize> = (0..MANY).collect();
    for part in hosts.chunks(500) {
        let records = part.iter().map(|host| {
            let series = key(&format!(r#"cpu{{host="web-{host}"}}"#));
            (series, Point::new(1, 1.0))
        });
        let written = engine.commit(vec![crate::PreparedWrite::batch(records).unwrap()]);
        assert_eq!(written.unwrap()[0].as_ref().unwrap(), &part.len());
    }
    let query = query(r#"cpu{host=~"web-12345[0-9]"}"#, (0, 9), Operation::Last(1));
    let limits = Limits {
        max_memory_bytes: 32 << 20,
        ..Limits::default()
    };
    let result = engine.query(&query, &limits, &Cancellation::new()).unwrap();
    assert_eq!(result.series.len(), 10);
    // The identifiers, and as much again while the index finds them.
    let peak = result.explain.peak_memory_bytes;
    assert!(peak <= 3 * 8 * MANY as u64 + (1 << 20), "{peak}");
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
fn damage_leaves_out_only_the_damaged_block_where_it_is_needed() {
    let directory = tempdir().unwrap();
    let engine = one_file_and_recent_points(directory.path());
    let path = engine.shared.read_memory().disk()[0].path().to_owned();
    damage_block(&path, 0);

    let all = (0, i64::MAX);
    let rate = query("cpu", all, aggregation(Function::Rate, None, &[]));
    let result = engine
        .query(&rate, &Limits::default(), &Cancellation::new())
        .unwrap();
    assert_eq!(
        (result.explain.chunks_lost, result.incomplete.len()),
        (1, 1)
    );
    let missing = result.incomplete[0].points.unwrap();
    // The statistics of the block don't answer for it anymore once a read found it damaged, and its points count as
    // missing. Each of them on disk has the value 2.
    #[expect(clippy::cast_precision_loss, reason = "a block has few points")]
    let gone = missing as f64;
    for (function, expected) in [
        (Function::Count, 20_100.0 - gone),
        (Function::Sum, 40_300.0 - 2.0 * gone),
    ] {
        let query = query("cpu", all, aggregation(function, None, &[]));
        let result = engine
            .query(&query, &Limits::default(), &Cancellation::new())
            .unwrap();
        assert_eq!(result.incomplete.len(), 1, "{function:?}");
        assert_eq!(result.incomplete[0].points, Some(missing));
        assert_eq!(result.series[0].points, [Point::new(0, expected)]);
    }
    let last = query("cpu", all, Operation::Last(200));
    assert_eq!(run(&engine, &last)[0].points.len(), 200);
}

/// Blocks stored as runs give the answers that the same points give in memory, where they are read one by one, to the
/// last bit.
#[test]
fn blocks_of_runs_give_the_answers_of_their_points() {
    let points = || {
        // Values that change every 300 points, at a regular interval, with sums that round.
        (0..20_000_i32).map(|time| {
            (
                key("cpu"),
                Point::new(i64::from(time) * 10, f64::from(time / 300) * 0.1),
            )
        })
    };
    let (on_disk, in_memory) = (tempdir().unwrap(), tempdir().unwrap());
    let disk = Engine::open_with_limits(on_disk.path(), limits(20_000)).unwrap();
    let memory = Engine::open_with_limits(in_memory.path(), limits(1_000_000)).unwrap();
    for engine in [&disk, &memory] {
        let points: Vec<_> = points().collect();
        for batch in points.chunks(500) {
            engine.write_batch(batch.iter().cloned()).unwrap();
        }
    }
    wait_until_idle(&disk);
    assert_eq!(
        (disk.disk_segment_count(), memory.disk_segment_count()),
        (1, 0)
    );

    let functions = [
        Function::Min,
        Function::Max,
        Function::Sum,
        Function::Count,
        Function::Avg,
        Function::Rate,
    ];
    // No block lies within one bucket, so none is answered from its statistics.
    for (function, width) in functions
        .into_iter()
        .flat_map(|function| [(function, 70), (function, 9_990)])
    {
        let query = query(
            "cpu",
            (15, 150_000),
            aggregation(function, Some(width), &[]),
        );
        let [from_disk, from_memory] =
            [&disk, &memory].map(|engine| format!("{:?}", run(engine, &query)));
        assert_eq!(from_disk, from_memory, "{function:?} by {width}");
    }
}

/// Copies a store whose only segment has version 1, and returns where that is.
fn copy_first_version(directory: &Path) -> PathBuf {
    let golden = concat!(env!("CARGO_MANIFEST_DIR"), "/../storage/tests/golden/v1");
    let segments = directory.join("segments");
    fs::create_dir(&segments).unwrap();
    for file in fs::read_dir(golden).unwrap() {
        let file = file.unwrap();
        fs::copy(file.path(), segments.join(file.file_name())).unwrap();
    }
    // The manifest names this log as the first one to replay.
    fs::write(directory.join("nova-00000000000000000042.wal"), []).unwrap();
    segments.join("00000000000000000001.seg")
}

/// Returns a segment of version 1 whose only series is `cpu`, with these blocks. Nothing writes that any more.
/// The header and the last four bytes are the same in all such files, so they come from another one.
fn first_version(other: &[u8], blocks: &[&[(i64, f64)]]) -> Vec<u8> {
    let number = |len: usize| u32::try_from(len).unwrap().to_le_bytes();
    let mut file = other[..12].to_vec();
    let mut index = [&[3, 0][..], b"cpu", &[0, 0], &number(blocks.len())].concat();
    for points in blocks {
        // A zero byte says that everything after it is not compressed.
        let [mut times, mut values] = [vec![0], vec![0]];
        for (time, value) in *points {
            times.extend(time.to_le_bytes());
            values.extend(value.to_bits().to_le_bytes());
        }
        let mut numbers: Vec<_> = points.iter().map(|(_, value)| *value).collect();
        numbers.retain(|value| !value.is_nan());
        numbers.sort_by(f64::total_cmp);
        for (time, _) in [points[0], points[points.len() - 1]] {
            index.extend(time.to_le_bytes());
        }
        index.extend(number(points.len()));
        for bound in [numbers.first(), numbers.last()] {
            index.extend(bound.unwrap_or(&f64::NAN).to_bits().to_le_bytes());
        }
        index.extend([number(times.len()), number(values.len())].concat());
        let block = [times, values].concat();
        index.extend(crc32fast::hash(&block).to_le_bytes());
        file.extend(block);
    }
    let mut footer = [number(index.len()), crc32fast::hash(&index).to_le_bytes()].concat();
    footer.extend(crc32fast::hash(&footer).to_le_bytes());
    footer.extend(&other[other.len() - 4..]);
    [file, index, footer].concat()
}

/// Segments of version 1 have no sums, so their points are read until a merge writes them again.
#[test]
fn files_of_the_first_version_are_read_and_upgraded() {
    let directory = tempdir().unwrap();
    copy_first_version(directory.path());
    let engine = Engine::open_with_limits(directory.path(), limits(1)).unwrap();
    let versions = || -> Vec<u8> {
        let live = engine.shared.read_memory().disk();
        let version = |segment: &Arc<Segment>| fs::read(segment.path()).unwrap()[4];
        live.iter().map(version).collect()
    };
    let range = (i64::MIN, i64::MAX);
    let sum = query("mem.used", range, aggregation(Function::Sum, None, &[]));
    let last = query("mem.used", range, Operation::Last(1));
    let answers = || {
        [&sum, &last].map(|query| {
            let result = engine.query(query, &Limits::default(), &Cancellation::new());
            let result = result.unwrap();
            let value = result.series[0].points[0].value;
            (value, result.explain.chunks_read)
        })
    };
    assert_eq!(versions(), [1]);
    assert_eq!(answers(), [(999_999_997.5, 1), (-2.5, 1)]);

    // Each batch is written to a file of its own, which is about as large as the old one. Files of similar
    // sizes are merged.
    for time in 0..8 {
        let points = (0..6).map(|series| {
            let value = f64::from(series) / 3.0;
            (key(&format!("cpu.{series}")), Point::new(time, value))
        });
        engine.write_batch(points).unwrap();
        wait_until_idle(&engine);
    }
    assert!(versions().iter().all(|version| *version == 2));
    assert_eq!(answers(), [(999_999_997.5, 0), (-2.5, 0)]);
}

/// Memory, segments of version 2, which say how many stale markers a block has, and those of version 1, which don't.
#[test]
fn stale_markers_are_left_out_wherever_they_are() {
    let points: Vec<_> = (0..300_i32)
        .map(|time| {
            let value = match time {
                // The third block has numbers and markers, and the fifth one nothing but markers.
                110 | 149 | 200..250 | 299 => STALE_MARKER,
                // This is a value like any other.
                160 => f64::NAN,
                _ => f64::from(time),
            };
            (i64::from(time), value)
        })
        .collect();
    let batch: Batch = points
        .iter()
        .map(|(time, value)| (0, *time, *value))
        .collect();
    let mut model = Model::new();
    let directories = [(); 3].map(|()| tempdir().unwrap());
    let [memory, newest] = [(0, 1_000_000), (1, 1)].map(|(index, segment_points)| {
        let path = directories[index].path();
        let engine = Engine::open_with_limits(path, limits(segment_points)).unwrap();
        write(&engine, &mut model, &batch);
        wait_until_idle(&engine);
        engine
    });
    let file = copy_first_version(directories[2].path());
    let blocks: Vec<_> = points.chunks(50).collect();
    let bytes = first_version(&fs::read(&file).unwrap(), &blocks);
    fs::write(&file, bytes).unwrap();
    let first = Engine::open(directories[2].path()).unwrap();

    let versions = [&memory, &newest, &first].map(|engine| -> Vec<u8> {
        let segments = engine.shared.read_memory().disk();
        let version = |segment: &Arc<Segment>| fs::read(segment.path()).unwrap()[4];
        segments.iter().map(version).collect()
    });
    assert_eq!(versions, [vec![], vec![2], vec![1]]);
    let all = (0, i64::MAX);
    for engine in [&memory, &newest, &first] {
        for function in [
            Function::Sum,
            Function::Avg,
            Function::Count,
            Function::Min,
            Function::Max,
            Function::Rate,
        ] {
            for width in [None, Some(50), Some(100)] {
                let query = query("cpu", all, aggregation(function, width, &[]));
                check_answer(engine, &model, &query);
            }
        }
        for operation in [
            Operation::Points,
            Operation::First(120),
            Operation::Last(60),
        ] {
            check_answer(engine, &model, &query("cpu", all, operation));
        }
        // The numbers themselves, in case both sides make the same mistake.
        let count = query("cpu", all, aggregation(Function::Count, None, &[]));
        assert_eq!(run(engine, &count)[0].points, [Point::new(0, 247.0)]);
        let last = run(engine, &query("cpu", all, Operation::Last(1)));
        assert_eq!(last[0].points, [Point::new(298, 298.0)]);
    }
    let read = |engine: &Engine, function| {
        let query = query("cpu", all, aggregation(function, None, &[]));
        let result = engine.query(&query, &Limits::default(), &Cancellation::new());
        result.unwrap().explain.chunks_read
    };
    for (function, blocks) in [
        (Function::Sum, 6),
        (Function::Count, 6),
        // A block with any number is enough for these, whatever else it has.
        (Function::Min, 1),
        (Function::Max, 1),
    ] {
        assert_eq!(read(&newest, function), 0, "{function:?}");
        assert_eq!(read(&first, function), blocks, "{function:?}");
    }
}

/// Adding up parts first can only change how the result is rounded, wherever the points are.
#[test]
fn stored_sums_agree_with_reading_every_point() {
    let value = |time: i64| (f64::from(i32::try_from(time).unwrap()) * 0.7).sin() * 1e3 + 0.1;
    let queries = [Function::Sum, Function::Avg].map(|function| {
        [None, Some(7_000)].map(|width| {
            let operation = aggregation(function, width, &[]);
            query("cpu", (0, i64::MAX), operation)
        })
    });
    // Everything stays in memory, or most of it moves to disk and is merged.
    for (segment_points, on_disk) in [(1_000_000, false), (3_000, true)] {
        let directory = tempdir().unwrap();
        let limits = limits(segment_points);
        let engine = Engine::open_with_limits(directory.path(), limits).unwrap();
        let mut model = Model::new();
        for start in (0..60_000).step_by(500) {
            let batch = (start..start + 500).map(|time| (0, time, value(time)));
            write(&engine, &mut model, &batch.collect());
        }
        wait_until_idle(&engine);
        assert_eq!(!engine.shared.read_memory().disk().is_empty(), on_disk);
        for query in queries.iter().flatten() {
            check_answer(&engine, &model, query);
        }
    }
}

/// A query whose block the disk can't read once, as over a loose cable, reads it again and misses nothing. One whose
/// sector is gone leaves out only that block, and says which points are missing: none are left out silently.
#[cfg(unix)]
#[test]
fn a_block_the_disk_cant_read_is_read_again_or_said_to_be_missing() {
    use nova_storage::read_faults::{Failing, fail_reads};

    let directory = tempdir().unwrap();
    let engine = one_file_and_recent_points(directory.path());
    let path = engine.shared.read_memory().disk()[0].path().to_owned();
    let block = {
        let segment = Segment::open(&path).unwrap();
        let series = segment.series().next().unwrap();
        series
            .blocks(i64::MIN, i64::MAX)
            .next()
            .unwrap()
            .file_range()
    };
    let points = query("cpu", (0, i64::MAX), Operation::Points);
    let answer = || {
        let result = engine.query(&points, &Limits::default(), &Cancellation::new());
        let result = result.unwrap();
        (result.series[0].points.len() as u64, result.incomplete)
    };

    let once = fail_reads(&path, block.clone(), Failing::Once);
    let (found, incomplete) = answer();
    assert_eq!((found, incomplete.len(), once.failed()), (20_100, 0, 1));
    drop(once);

    let _always = fail_reads(&path, block, Failing::Always);
    let (found, incomplete) = answer();
    assert_eq!(incomplete.len(), 1);
    let missing = incomplete[0].points.unwrap();
    assert!(missing > 0);
    assert_eq!(found, 20_100 - missing);
}
