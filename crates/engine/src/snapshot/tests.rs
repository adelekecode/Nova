use std::{
    cell::Cell,
    collections::BTreeMap,
    ops::ControlFlow,
    sync::atomic::{AtomicI64, Ordering::Relaxed},
    thread,
};

use nova_query::{Cancellation, Execution, Limits, QueryError, SystemClock, TimeRange};
use nova_types::{NameKind, Point, SeriesKey};
use proptest::{collection::vec, prelude::*, sample::select};
use tempfile::{TempDir, tempdir};

use super::{Hint, MAX_LATE_SERIES, Reading, SeriesFilter, Snapshot};
use crate::{Description, Engine, EngineLimits, MemoryLimits, system_time};

const SERIES: [&str; 8] = [
    "cpu",
    r#"cpu{host="a"}"#,
    r#"cpu{host="a",rack="1"}"#,
    r#"cpu{host="b",rack="1"}"#,
    r#"disk{host="b"}"#,
    r#"disk{host="c",rack="2"}"#,
    r#"memory{host="a"}"#,
    r#"memory{rack="2"}"#,
];

type Points = BTreeMap<i64, f64>;

fn key(text: &str) -> SeriesKey {
    text.parse().unwrap()
}

fn engine(segment_points: usize) -> (Engine, TempDir) {
    let directory = tempdir().unwrap();
    let limits = EngineLimits {
        memory: MemoryLimits {
            segment_points,
            ..MemoryLimits::default()
        },
        ..EngineLimits::default()
    };
    let engine = Engine::open_with_limits(directory.path(), limits).unwrap();
    (engine, directory)
}

fn range(start: i64, end: i64) -> TimeRange {
    TimeRange::new(start, end).unwrap()
}

/// Finds and reads everything. The limits are the usual ones.
fn read(engine: &Engine, readings: &[Reading]) -> Vec<BTreeMap<String, Points>> {
    let (limits, cancellation) = (Limits::default(), Cancellation::new());
    let mut execution = Execution::new(&limits, &SystemClock, &cancellation);
    let snapshot = engine.snapshot(readings, &mut execution).unwrap();
    read_sets(&snapshot, readings.len(), &mut execution)
}

fn read_sets(
    snapshot: &Snapshot,
    sets: usize,
    execution: &mut Execution,
) -> Vec<BTreeMap<String, Points>> {
    let reader = snapshot.reader();
    let sets = (0..sets).map(|set| {
        let keys = snapshot.series(set);
        assert!(keys.is_sorted_by(|a, b| a < b), "each series is there once");
        let series = keys.iter().enumerate().map(|(number, key)| {
            let mut points = reader.points(set, number, execution).unwrap();
            let mut found = Points::new();
            while let Some(Point { timestamp, value }) = points.next(execution).unwrap() {
                assert!(found.insert(timestamp, value).is_none());
            }
            points.close(execution);
            (key.to_string(), found)
        });
        series.collect()
    });
    sets.collect()
}

/// A filter that tests can make at random, with all hints that are true for it.
#[derive(Clone, Debug)]
struct Wanted {
    metrics: Option<Vec<&'static str>>,
    hosts: Option<Vec<&'static str>>,
    /// Whether the engine learns about these.
    with_hints: (bool, bool, bool),
    range: (i64, i64),
}

impl Wanted {
    fn fits(&self, key: &SeriesKey) -> bool {
        self.fits_metric(key.metric.as_str())
            && self.hosts.as_ref().is_none_or(|hosts| {
                let host = key.labels.get("host");
                host.is_some_and(|host| hosts.contains(&host))
            })
    }

    fn fits_metric(&self, name: &str) -> bool {
        let metrics = self.metrics.as_ref();
        metrics.is_none_or(|metrics| metrics.contains(&name))
    }

    /// Calls a function with what the engine gets for this.
    fn with_filter<T>(&self, use_it: impl FnOnce(Reading) -> T) -> T {
        let fits = |key: &SeriesKey| self.fits(key);
        let fits_metric = |name: &str| self.fits_metric(name);
        let (metrics, hosts, names) = self.with_hints;
        let metrics = self.metrics.clone().filter(|_| metrics).map(Hint::Metrics);
        let hosts = self.hosts.clone().filter(|_| hosts);
        let hosts = hosts.map(|hosts| Hint::Label("host", hosts));
        let names = names.then_some(Hint::MetricNames(&fits_metric));
        let hints: Vec<_> = metrics.into_iter().chain(hosts).chain(names).collect();
        use_it(Reading {
            filter: SeriesFilter {
                hints: &hints,
                fits: &fits,
            },
            range: range(self.range.0, self.range.1),
        })
    }
}

fn wanted() -> impl Strategy<Value = Wanted> {
    let metrics = select(vec![
        None,
        Some(vec!["cpu"]),
        Some(vec!["memory", "cpu", "cpu"]),
        Some(vec!["other"]),
        Some(vec![]),
    ]);
    let hosts = select(vec![
        None,
        Some(vec!["a"]),
        Some(vec!["b", "a", "b"]),
        Some(vec!["x", "c"]),
    ]);
    (
        metrics,
        hosts,
        any::<(bool, bool, bool)>(),
        0_i64..40,
        0_i64..40,
    )
        .prop_map(|(metrics, hosts, with_hints, a, b)| Wanted {
            metrics,
            hosts,
            with_hints,
            range: (a.min(b), a.max(b)),
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Whatever the hints are and wherever the points are, each set has the series that fit, with their points in its
    /// own range.
    #[test]
    fn sets_agree_with_a_map(
        batches in vec(vec((0..SERIES.len(), 0_i64..40, -9_i32..9), 1..12), 1..10),
        segment_points in 3_usize..40,
        first in wanted(),
        second in wanted(),
    ) {
        let (engine, _directory) = engine(segment_points);
        let mut model: BTreeMap<SeriesKey, Points> = BTreeMap::new();
        for batch in &batches {
            let points = batch.iter().map(|&(series, time, value)| {
                let value = f64::from(value);
                model.entry(key(SERIES[series])).or_default().insert(time, value);
                (key(SERIES[series]), Point::new(time, value))
            });
            let points: Vec<_> = points.collect();
            engine.write_batch(points).unwrap();
        }
        let found = first.with_filter(|one| second.with_filter(|two| read(&engine, &[one, two])));
        for (found, wanted) in found.iter().zip([&first, &second]) {
            let fitting = model.iter().filter(|(key, _)| wanted.fits(key));
            let expected = fitting.map(|(key, points)| {
                let points = points.range(wanted.range.0..=wanted.range.1);
                (key.to_string(), points.map(|(time, value)| (*time, *value)).collect())
            });
            let expected: BTreeMap<String, Points> = expected.collect();
            prop_assert_eq!(found, &expected);
        }
    }
}

#[test]
fn hints_save_work() {
    let (engine, _directory) = engine(1_000);
    for series in SERIES {
        engine.write(key(series), &Point::new(1, 1.0)).unwrap();
    }
    for (hints, expected) in [
        (vec![], 8),
        (vec![Hint::Metrics(vec!["cpu"])], 4),
        (vec![Hint::Metrics(vec!["disk", "cpu", "other", "disk"])], 6),
        (vec![Hint::Label("host", vec!["c"])], 1),
        (vec![Hint::Label("host", vec![])], 0),
        (vec![Hint::Label("none", vec!["c"])], 0),
        (
            vec![Hint::Metrics(vec!["cpu"]), Hint::Label("rack", vec!["2"])],
            2,
        ),
        (
            vec![Hint::Label("host", vec!["a"]), Hint::Metrics(vec!["disk"])],
            2,
        ),
        (vec![Hint::MetricNames(&|name| name.ends_with('k'))], 2),
        (
            vec![
                Hint::MetricNames(&|name| name == "disk"),
                Hint::Label("host", vec!["a"]),
            ],
            3,
        ),
    ] {
        let compared = Cell::new(0);
        let filter = SeriesFilter {
            hints: &hints,
            fits: &|_| {
                compared.set(compared.get() + 1);
                true
            },
        };
        let found = read(
            &engine,
            &[Reading {
                filter,
                range: range(0, 9),
            }],
        );
        assert_eq!((found[0].len(), compared.get()), (expected, expected));
    }
}

/// The search takes time, and series can be created meanwhile. This creates some as soon as the first one is compared.
#[test]
fn series_that_are_created_during_the_search_are_found() {
    for created in [1, MAX_LATE_SERIES, MAX_LATE_SERIES + 1, 1_000] {
        let (engine, _directory) = engine(100_000);
        for series in SERIES {
            engine.write(key(series), &Point::new(1, 1.0)).unwrap();
        }
        let is_first = Cell::new(true);
        let all = |_: &SeriesKey| {
            if is_first.take() {
                let new = (0..created).map(|number| key(&format!("late{{n=\"{number}\"}}")));
                let points: Vec<_> = new.map(|key| (key, Point::new(2, 2.0))).collect();
                // One batch has to fit into a frame of the log.
                for part in points.chunks(200) {
                    engine.write_batch(part.to_vec()).unwrap();
                }
            }
            true
        };
        let only_late = |key: &SeriesKey| key.metric.as_str() == "late";
        let filters = [
            SeriesFilter {
                hints: &[],
                fits: &all,
            },
            SeriesFilter {
                hints: &[Hint::Metrics(vec!["late"])],
                fits: &only_late,
            },
            SeriesFilter {
                hints: &[Hint::Metrics(vec!["cpu"])],
                fits: &|key| key.metric.as_str() == "cpu",
            },
        ];
        let readings = filters.map(|filter| Reading {
            filter,
            range: range(0, 9),
        });
        let found = read(&engine, &readings);
        let created = usize::try_from(created).unwrap();
        let counts: Vec<_> = found.iter().map(BTreeMap::len).collect();
        assert_eq!(counts, [SERIES.len() + created, created, 4]);
        assert!(found[1].values().all(|points| points.len() == 1));
    }
}

/// Every batch writes the same to two metrics, so a difference would mean that they were read at different moments.
///
/// The writer goes on for a while in each round, but not until the round ends: every round would then have as much more
/// to read as the one before took, and on a slow machine that soon takes longer than a query may.
#[test]
fn all_sets_show_the_same_moment() {
    const BATCHES_PER_ROUND: i64 = 100;
    /// Lets the writer end, also when a round fails.
    struct Done<'a>(&'a AtomicI64);
    impl Drop for Done<'_> {
        fn drop(&mut self) {
            self.0.store(i64::MIN, Relaxed);
        }
    }

    let (engine, _directory) = engine(500);
    let allowed = AtomicI64::new(0);
    thread::scope(|scope| {
        scope.spawn(|| {
            for number in 0_i64.. {
                while (0..=number).contains(&allowed.load(Relaxed)) {
                    thread::yield_now();
                }
                if allowed.load(Relaxed) < 0 {
                    break;
                }
                let points = ["left", "right"].map(|metric| {
                    let key = key(&format!("{metric}{{n=\"{}\"}}", number % 700));
                    (key, Point::new(number, 1.0))
                });
                engine.write_batch(points).unwrap();
            }
        });
        let _done = Done(&allowed);
        for round in 0..60 {
            allowed.fetch_add(BATCHES_PER_ROUND, Relaxed);
            let fits = |metric: &'static str| move |key: &SeriesKey| key.metric.as_str() == metric;
            let (left, right) = (fits("left"), fits("right"));
            let range = range(i64::MIN, i64::MAX);
            let reading = |fits| Reading {
                filter: SeriesFilter { hints: &[], fits },
                range,
            };
            let found = read(&engine, &[reading(&left), reading(&right)]);
            let right = found[1].iter();
            let right =
                right.map(|(key, points)| (key.replacen("right", "left", 1), points.clone()));
            let right: BTreeMap<_, _> = right.collect();
            assert!(found[0] == right, "round {round}");
        }
    });
}

#[test]
fn the_limit_is_for_all_sets_together() {
    let (engine, _directory) = engine(1_000);
    for series in SERIES {
        engine.write(key(series), &Point::new(1, 1.0)).unwrap();
    }
    let reading = Reading {
        filter: SeriesFilter {
            hints: &[],
            fits: &|_| true,
        },
        range: range(0, 9),
    };
    for (max_series, is_enough) in [(16, true), (15, false), (7, false)] {
        let limits = Limits {
            max_series,
            ..Limits::default()
        };
        let cancellation = Cancellation::new();
        let mut execution = Execution::new(&limits, &SystemClock, &cancellation);
        let found = engine.snapshot(&[reading, reading], &mut execution);
        match found {
            Ok(_) => assert!(is_enough, "{max_series}"),
            Err(QueryError::SeriesLimit(limit)) => {
                assert_eq!((limit, is_enough), (max_series, false));
            }
            Err(error) => panic!("{error}"),
        }
    }
    let (limits, cancellation) = (Limits::default(), Cancellation::new());
    cancellation.cancel();
    let mut execution = Execution::new(&limits, &SystemClock, &cancellation);
    let found = engine.snapshot(&[reading], &mut execution);
    assert!(matches!(found.err(), Some(QueryError::Cancelled)));
}

#[test]
fn expired_and_deleted_points_are_left_out() {
    const HOUR: i64 = 60 * 60 * 1000;
    let (engine, _directory) = engine(1_000);
    let now = system_time();
    for series in ["cpu", "memory"] {
        for hours in [3, 2, 0] {
            let point = Point::new(now - hours * HOUR, 1.0);
            engine.write(key(series), &point).unwrap();
        }
    }
    let retention = "150m".parse().unwrap();
    engine
        .set_retention("cpu".parse().unwrap(), retention)
        .unwrap();
    let old = range(now - 4 * HOUR, now - 5 * HOUR / 2 - HOUR / 4);
    let all = range(now - 4 * HOUR, now);
    let filter = SeriesFilter {
        hints: &[],
        fits: &|_| true,
    };
    let readings = [old, all].map(|range| Reading { filter, range });
    let counts = |found: &BTreeMap<String, Points>| -> Vec<_> {
        let found = found.iter();
        found
            .map(|(key, points)| (key.clone(), points.len()))
            .collect()
    };
    let found = read(&engine, &readings);
    // Of the first range, nothing is left of one series. The other set shows it without what expired.
    assert_eq!(counts(&found[0]), [("memory".to_owned(), 1)]);
    assert_eq!(
        counts(&found[1]),
        [("cpu".to_owned(), 2), ("memory".to_owned(), 3)]
    );

    engine
        .delete_series(key("memory"), now - 3 * HOUR, now - HOUR)
        .unwrap();
    let found = read(&engine, &readings);
    assert_eq!(
        counts(&found[1]),
        [("cpu".to_owned(), 2), ("memory".to_owned(), 1)]
    );
}

#[test]
fn series_can_be_visited_until_there_are_enough() {
    let (engine, _directory) = engine(1_000);
    for series in SERIES {
        engine.write(key(series), &Point::new(1, 1.0)).unwrap();
    }
    let (limits, cancellation) = (Limits::default(), Cancellation::new());
    let execution = Execution::new(&limits, &SystemClock, &cancellation);
    for hints in [vec![], vec![Hint::Label("host", vec!["a", "b", "c"])]] {
        let filter = SeriesFilter {
            hints: &hints,
            fits: &|_| true,
        };
        for enough in [1, 5] {
            let mut visited = 0;
            let visit = engine.visit_series(&filter, &execution, |_| {
                visited += 1;
                Ok(if visited == enough {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                })
            });
            visit.unwrap();
            assert_eq!(visited, enough);
        }
    }
}

#[test]
fn only_names_of_series_with_points_are_stored_names() {
    let (engine, _directory) = engine(1_000);
    let description = Description {
        retention: None,
        labels: vec![("room".to_owned(), "kitchen".to_owned())],
    };
    engine
        .create_series(key(r#"empty{host="x"}"#), description.clone())
        .unwrap();
    engine
        .create_series(key(r#"cpu{host="a"}"#), description)
        .unwrap();
    for series in SERIES {
        engine.write(key(series), &Point::new(1, 1.0)).unwrap();
    }
    let names = |kind: NameKind, limit| {
        let found = engine.stored_names(&kind, limit, &Limits::default(), &Cancellation::new());
        let found = found.unwrap();
        (found.names, found.has_more)
    };
    let list = |names: &[&str]| {
        names
            .iter()
            .map(|&name| name.to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(NameKind::Metric, 9),
        (list(&["cpu", "disk", "memory"]), false)
    );
    assert_eq!(names(NameKind::Metric, 2), (list(&["cpu", "disk"]), true));
    assert_eq!(names(NameKind::Label, 9), (list(&["host", "rack"]), false));
    let hosts = NameKind::ValueOf("host".to_owned());
    assert_eq!(names(hosts, 3), (list(&["a", "b", "c"]), false));
    let rooms = NameKind::ValueOf("room".to_owned());
    assert_eq!(names(rooms, 9), (Vec::new(), false));
}
