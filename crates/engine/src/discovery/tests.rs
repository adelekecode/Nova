use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashSet},
    thread,
};

use nova_query::{Cancellation, Limits};
use nova_types::{Counted, Listed, NameKind, Point, Selector, SeriesKey};
use proptest::{collection::vec, option, prelude::*, sample::select};
use tempfile::{TempDir, tempdir};

use super::{MemoryUse, Names, PER_PART};
use crate::{Description, Engine, EngineLimits, MemoryLimits, PreparedWrite};

fn engine() -> (Engine, TempDir) {
    let directory = tempdir().unwrap();
    (Engine::open(directory.path()).unwrap(), directory)
}

fn key(text: &str) -> SeriesKey {
    text.parse().unwrap()
}

fn selector(text: &str) -> Selector {
    text.parse().unwrap()
}

fn describe(labels: &[(&str, &str)]) -> Description {
    let labels = labels.iter();
    let labels = labels.map(|(name, value)| ((*name).to_owned(), (*value).to_owned()));
    Description {
        retention: None,
        labels: labels.collect(),
    }
}

fn list(engine: &Engine, listed: &Listed, after: Option<&str>, limit: usize) -> Names {
    let (limits, cancellation) = (Limits::default(), Cancellation::new());
    let names = engine.list(listed, after, limit, &limits, &cancellation);
    names.unwrap()
}

fn all(engine: &Engine, listed: &Listed) -> Vec<String> {
    let found = list(engine, listed, None, usize::MAX);
    assert!(!found.has_more);
    found.names
}

fn values(label: &str, matching: Option<&str>) -> Listed {
    Listed::Values {
        label: label.to_owned(),
        selector: matching.map(selector),
    }
}

#[test]
fn labels_of_both_kinds_are_listed() {
    let (engine, _directory) = engine();
    let point = Point::new(1, 1.0);
    engine
        .write(key(r#"cpu{host="b",region="eu"}"#), &point)
        .unwrap();
    engine.write(key("mem"), &point).unwrap();
    for (series, labels) in [
        ("room.1", &[("sensor id", "7"), ("type", "heat")][..]),
        (r#"cpu{host="a"}"#, &[("type", "core")]),
        ("mem", &[]),
    ] {
        let created = engine.create_series(key(series), describe(labels));
        assert_eq!(created.is_ok(), series != "mem");
    }
    // This one has points, labels in its key, and a description.
    engine.write(key(r#"cpu{host="a"}"#), &point).unwrap();

    let check = |listed, expected: &[&str]| assert_eq!(all(&engine, &listed), expected);
    let (a, b) = (r#"cpu{host="a"}"#, r#"cpu{host="b",region="eu"}"#);
    check(Listed::Metrics, &["cpu", "mem", "room.1"]);
    check(
        Listed::Labels(None),
        &["host", "region", "sensor id", "type"],
    );
    check(
        Listed::Labels(Some(selector("cpu"))),
        &["host", "region", "type"],
    );
    check(
        Listed::Labels(Some(selector("cpu{region}"))),
        &["host", "region"],
    );
    check(Listed::Labels(Some(selector("mem"))), &[]);
    check(Listed::Labels(Some(selector("none"))), &[]);
    check(values("type", None), &["core", "heat"]);
    check(values("type", Some("cpu")), &["core"]);
    check(values("host", Some(r#"cpu{type="core"}"#)), &["a"]);
    check(values("sensor id", None), &["7"]);
    check(values("none", None), &[]);
    check(Listed::Series(selector("cpu")), &[a, b]);
    check(Listed::Series(selector(r#"cpu{type=~"c.*"}"#)), &[a]);
    check(Listed::Series(selector("cpu{!type}")), &[b]);
    check(Listed::Series(selector("room.1")), &["room.1"]);
    // Equal labels of another metric don't matter.
    check(Listed::Series(selector(r#"mem{type="core"}"#)), &[]);
}

#[test]
fn lists_of_any_length_can_be_read_in_parts() {
    let (engine, _directory) = engine();
    let count = 3 * PER_PART;
    let series = |number: usize| key(&format!(r#"m{:04}{{n="{number:04}"}}"#, number / 2));
    for numbers in (0..count).collect::<Vec<_>>().chunks(100) {
        let points = numbers.iter();
        let points = points.map(|number| (series(*number), Point::new(1, 1.0)));
        let write = PreparedWrite::batch(points).unwrap();
        engine.commit(vec![write]).unwrap();
    }
    for number in 0..10 {
        let labels = describe(&[("n", &format!("0{number}x"))]);
        engine
            .create_series(key(&format!("x{number}")), labels)
            .unwrap();
    }

    for (listed, total) in [
        (Listed::Metrics, count / 2 + 10),
        (values("n", None), count + 10),
        (values("n", Some("m0000")), 2),
    ] {
        let complete = all(&engine, &listed);
        assert_eq!(complete.len(), total);
        assert!(complete.is_sorted());
        for limit in [1, PER_PART - 1, PER_PART, PER_PART + 1, total, total + 1] {
            let mut found = Vec::new();
            loop {
                let after = found.last().map(String::as_str);
                let part = list(&engine, &listed, after, limit);
                assert!(part.names.len() <= limit);
                found.extend(part.names);
                assert_eq!(part.has_more, found.len() < total);
                if !part.has_more || limit == 1 {
                    break;
                }
            }
            assert_eq!(found, complete[..found.len()]);
        }
    }
}

#[test]
fn the_limits_of_queries_apply() {
    let (engine, _directory) = engine();
    for host in ["a", "b"] {
        let series = key(&format!(r#"cpu{{host="{host}"}}"#));
        engine.write(series, &Point::new(1, 1.0)).unwrap();
    }
    let code = |listed: &Listed, max_memory_bytes, cancellation: &Cancellation| {
        let limits = Limits {
            max_memory_bytes,
            ..Limits::default()
        };
        let found = engine.list(listed, None, 10, &limits, cancellation);
        found.map_err(|error| error.code())
    };
    let (running, stopped) = (Cancellation::new(), Cancellation::new());
    stopped.cancel();
    let largest = |max_memory_bytes| {
        let limits = Limits {
            max_memory_bytes,
            ..Limits::default()
        };
        let kind = NameKind::ValueOf("host".to_owned());
        let found = engine.largest(&kind, 10, &limits, &running);
        found.map_err(|error| error.code())
    };
    assert_eq!(largest(1_000).map(|names: Vec<Counted>| names.len()), Ok(2));
    assert_eq!(largest(60), Err("MEMORY_LIMIT"));
    for listed in [values("host", None), Listed::Series(selector("cpu"))] {
        assert!(code(&listed, 1_000, &running).is_ok());
        assert_eq!(code(&listed, 40, &running), Err("MEMORY_LIMIT"));
        assert_eq!(code(&listed, 1_000, &stopped), Err("CANCELLED"));
    }
    let broken = Listed::Labels(Some(selector(r#"cpu{host=~"("}"#)));
    assert_eq!(code(&broken, 1_000, &running), Err("INVALID_REGEX"));
}

fn largest(engine: &Engine, kind: &NameKind, limit: usize) -> Vec<(String, usize, usize)> {
    let found = engine.largest(kind, limit, &Limits::default(), &Cancellation::new());
    let found = found.unwrap().into_iter();
    let found = found.map(|name| (name.name, name.series, name.values));
    found.collect()
}

#[test]
fn the_largest_names_come_first() {
    let (engine, _directory) = engine();
    // `m0` has one series, `m1` two, and so on. That is more than one part of everything.
    let count = PER_PART + 20;
    for metric in 0..count {
        let points = (0..=metric).map(|pod| {
            let series = format!(r#"m{metric}{{pod="{pod}",zone="z{}"}}"#, pod % 3);
            (key(&series), Point::new(1, 1.0))
        });
        for points in points.collect::<Vec<_>>().chunks(100) {
            let write = PreparedWrite::batch(points.iter().cloned()).unwrap();
            engine.commit(vec![write]).unwrap();
        }
    }
    for series in ["m0", "x", "y"] {
        let labels = describe(&[("zone", "z0"), ("room", series)]);
        assert!(engine.create_series(key(series), labels).is_ok());
    }

    let owned = |names: &[(&str, usize, usize)]| {
        let names = names.iter();
        let names = names.map(|&(name, series, values)| (name.to_owned(), series, values));
        names.collect::<Vec<_>>()
    };
    let metric = |number: usize| (format!("m{}", number - 1), number, 0);
    let expected: Vec<_> = (count - 2..=count).rev().map(metric).collect();
    assert_eq!(largest(&engine, &NameKind::Metric, 3), expected);
    // Series without points don't count.
    assert_eq!(largest(&engine, &NameKind::Metric, usize::MAX).len(), count);

    let total = count * (count + 1) / 2;
    assert_eq!(
        largest(&engine, &NameKind::Label, 10),
        owned(&[
            ("zone", total + 3, 4),
            ("pod", total, count),
            ("room", 3, 3)
        ])
    );
    let zones = largest(&engine, &NameKind::ValueOf("zone".to_owned()), 2);
    assert_eq!(zones[0].0, "z0");
    assert_eq!(zones.len(), 2);
    let pods = NameKind::ValueOf("pod".to_owned());
    assert_eq!(largest(&engine, &pods, 1), owned(&[("0", count, 0)]));
    let rooms = NameKind::ValueOf("room".to_owned());
    assert_eq!(
        largest(&engine, &rooms, 2),
        owned(&[("m0", 1, 0), ("x", 1, 0)])
    );
}

#[test]
fn the_largest_names_are_counted_once_while_others_write() {
    const PODS: usize = 4 * PER_PART;
    let (engine, _directory) = engine();
    let described = (0..PODS).map(|pod| {
        let pod = pod.to_string();
        (key(&format!("created-{pod}")), describe(&[("pod", &pod)]))
    });
    let created = engine.create_many_series(described.collect());
    assert!(created.iter().all(Result::is_ok));

    // Every value is only in a description at first, and then in the key of another series too.
    let pods = NameKind::ValueOf("pod".to_owned());
    thread::scope(|scope| {
        let writer = scope.spawn(|| {
            for pod in 0..PODS {
                let series = key(&format!(r#"cpu{{pod="{pod}"}}"#));
                let write = PreparedWrite::batch([(series, Point::new(1, 1.0))]).unwrap();
                engine.commit(vec![write]).unwrap();
            }
        });
        while !writer.is_finished() {
            let found = largest(&engine, &pods, usize::MAX);
            let names: HashSet<_> = found.iter().map(|(name, ..)| name).collect();
            assert_eq!((found.len(), names.len()), (PODS, PODS));
        }
    });
    let found = largest(&engine, &pods, usize::MAX);
    assert!(found.iter().all(|(_, series, _)| *series == 2));
}

#[test]
fn memory_is_divided_among_series() {
    let directory = tempdir().unwrap();
    let limits = EngineLimits {
        memory: MemoryLimits {
            segment_points: 5_000,
            ..MemoryLimits::default()
        },
        ..EngineLimits::default()
    };
    let engine = Engine::open_with_limits(directory.path(), limits).unwrap();
    let hosts = PER_PART + 50;
    let series = |host: usize| {
        let metric = if host < 10 { "cpu" } else { "mem" };
        key(&format!(r#"{metric}{{host="web-{host}"}}"#))
    };
    for time in 0..40 {
        let points = (0..hosts).map(|host| (series(host), Point::new(time, 1.0)));
        for points in points.collect::<Vec<_>>().chunks(200) {
            let write = PreparedWrite::batch(points.iter().cloned()).unwrap();
            engine.commit(vec![write]).unwrap();
        }
    }
    engine.flush().unwrap();
    engine
        .create_series(key("cpu"), describe(&[("room", "hall")]))
        .unwrap();
    // Background work after the flush, such as the copy of a segment's index, changes the memory that each part
    // uses. The three readings have to see the same state.
    crate::checkpoint::tests::wait_until_idle(&engine);
    let use_of = |selector: Option<&str>| {
        let selector = selector.map(|text| text.parse().unwrap());
        let (limits, cancellation) = (Limits::default(), Cancellation::new());
        let found = engine.memory_use(selector.as_ref(), &limits, &cancellation);
        found.unwrap()
    };

    let (cpu, mem, all) = (use_of(Some("cpu")), use_of(Some("mem")), use_of(None));
    assert_eq!(
        (cpu.series, mem.series, all.series),
        (10, hosts - 10, hosts)
    );
    assert!(all.point_bytes > 0 && all.segment_index_bytes > 0);
    for (part, whole) in [
        (cpu.index_bytes + mem.index_bytes, all.index_bytes),
        (cpu.point_bytes + mem.point_bytes, all.point_bytes),
    ] {
        assert!(
            (whole / 2..=whole * 3 / 2).contains(&part),
            "{part} of {whole}"
        );
    }
    assert_eq!(
        cpu.segment_index_bytes + mem.segment_index_bytes,
        all.segment_index_bytes
    );
    assert_eq!(cpu.description_bytes, all.description_bytes);
    let memory = all.index_bytes + all.point_bytes + all.segment_index_bytes;
    assert_eq!(memory + all.description_bytes, engine.memory_bytes());

    let one = use_of(Some(r#"cpu{host="web-1"}"#));
    assert_eq!((one.series, one.description_bytes), (1, 0));
    assert!(one.index_bytes > 100 && one.index_bytes < cpu.index_bytes / 5);
    let created = use_of(Some(r#"cpu{room="hall"}"#));
    let only_description = MemoryUse {
        description_bytes: all.description_bytes,
        ..MemoryUse::default()
    };
    assert_eq!(created, only_description);
    assert_eq!(use_of(Some("none")), MemoryUse::default());
}

/// What a client did to a series.
#[derive(Clone, Copy, Debug)]
enum Origin {
    Written,
    Created,
    CreatedAndWritten,
}

type Labels = BTreeMap<&'static str, &'static str>;

fn labels(names: &'static [&'static str]) -> impl Strategy<Value = Labels> {
    let label = (select(names), select(&["1", "2", "3"][..]));
    vec(label, 0..3).prop_map(|labels| labels.into_iter().collect())
}

fn key_of(metric: &str, labels: &Labels) -> SeriesKey {
    let labels = labels.iter();
    let labels: Vec<_> = labels
        .map(|(name, value)| format!(r#"{name}="{value}""#))
        .collect();
    key(&format!("{metric}{{{}}}", labels.join(",")))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn lists_agree_with_looking_at_every_series(
        created in vec(
            (
                select(&["cpu", "mem"][..]),
                labels(&["a", "b", "c"]),
                labels(&["d", "e"]),
                select(&[Origin::Written, Origin::Created, Origin::CreatedAndWritten][..]),
            ),
            0..25,
        ),
        (condition, accepts) in select(&[
            ("", (|_| true) as fn(&Labels) -> bool),
            (r#"a="1""#, |labels| labels.get("a") == Some(&"1")),
            (r#"d="1""#, |labels| labels.get("d") == Some(&"1")),
            (r#"a="1",d="2""#, |labels| labels.get("a") == Some(&"1") && labels.get("d") == Some(&"2")),
            (r#"e="1",!a"#, |labels| labels.get("e") == Some(&"1") && !labels.contains_key("a")),
            ("d,a", |labels| labels.contains_key("d") && labels.contains_key("a")),
            (r#"d!="1""#, |labels| labels.get("d") != Some(&"1")),
            (r#"d=~"1|2",b!~"3""#, |labels| {
                labels.get("d").is_some_and(|value| *value < "3") && labels.get("b") != Some(&"3")
            }),
        ][..]),
        after in option::of(select(&["1", "a", "b", "cpu", r#"cpu{a="2"}"#][..])),
        limit in 1_usize..6,
    ) {
        let (engine, _directory) = engine();
        let mut series = BTreeMap::new();
        let mut metrics = BTreeMap::<_, usize>::new();
        let mut labels_with = BTreeMap::<_, usize>::new();
        let mut values_of_d = BTreeMap::<_, usize>::new();
        for (metric, labels, described, origin) in created {
            let key = key_of(metric, &labels);
            if series.contains_key(&key) {
                continue;
            }
            let written = (!matches!(origin, Origin::Created)).then(|| labels.clone());
            let mut counted_as = Vec::from_iter(written);
            let mut found_by = labels;
            if !matches!(origin, Origin::Written) {
                let described_as: Vec<_> = described.iter().map(|(a, b)| (*a, *b)).collect();
                engine.create_series(key.clone(), describe(&described_as)).unwrap();
                found_by.extend(described.clone());
                counted_as.push(described);
            }
            if !matches!(origin, Origin::Created) {
                engine.write(key.clone(), &Point::new(1, 1.0)).unwrap();
            }
            *metrics.entry(metric).or_default() += usize::from(!matches!(origin, Origin::Created));
            for (name, value) in counted_as.iter().flatten() {
                *labels_with.entry(*name).or_default() += 1;
                if *name == "d" {
                    *values_of_d.entry(*value).or_default() += 1;
                }
            }
            series.insert(key, found_by);
        }

        for (kind, expected) in [
            (NameKind::Metric, metrics),
            (NameKind::Label, labels_with),
            (NameKind::ValueOf("d".to_owned()), values_of_d),
        ] {
            let mut expected: Vec<_> = expected.into_iter().filter(|(_, series)| *series > 0).collect();
            expected.sort_by_key(|(_, series)| Reverse(*series));
            let found = largest(&engine, &kind, usize::MAX);
            // Labels with equally many series are in the order of their values, which the other test checks.
            let mut found: Vec<_> = found.iter().map(|(name, series, _)| (name.as_str(), *series)).collect();
            prop_assert!(found.is_sorted_by_key(|(_, series)| Reverse(*series)));
            found.sort_by_key(|(name, series)| (Reverse(*series), *name));
            prop_assert_eq!(found, expected, "{:?}", kind);
        }

        let every = || series.iter();
        let matching = || every().filter(|(key, labels)| key.metric.as_str() == "cpu" && accepts(labels));
        let selector = selector(&format!("cpu{{{condition}}}"));
        let names = |labels: &Labels| labels.keys().map(|name| (*name).to_owned()).collect::<Vec<_>>();
        let value = |labels: &Labels| labels.get("d").map(|value| (*value).to_owned());
        let of_d = |selector| Listed::Values { label: "d".to_owned(), selector };
        let expected: [(Listed, BTreeSet<String>); 6] = [
            (Listed::Metrics, every().map(|(key, _)| key.metric.to_string()).collect()),
            (Listed::Labels(None), every().flat_map(|(_, labels)| names(labels)).collect()),
            (
                Listed::Labels(Some(selector.clone())),
                matching().flat_map(|(_, labels)| names(labels)).collect(),
            ),
            (of_d(None), every().filter_map(|(_, labels)| value(labels)).collect()),
            (
                of_d(Some(selector.clone())),
                matching().filter_map(|(_, labels)| value(labels)).collect(),
            ),
            (Listed::Series(selector), matching().map(|(key, _)| key.to_string()).collect()),
        ];
        for (listed, expected) in expected {
            let mut expected: Vec<_> = expected.into_iter().collect();
            prop_assert_eq!(&all(&engine, &listed), &expected, "{:?}", listed);
            expected.retain(|name| after.is_none_or(|after| name.as_str() > after));
            let has_more = expected.len() > limit;
            expected.truncate(limit);
            let found = list(&engine, &listed, after, limit);
            prop_assert_eq!(found, Names { names: expected, has_more }, "{:?}", listed);
        }
    }
}

/// For a user that may only use some metrics, the others are as if they weren't there, also for limits.
#[test]
fn lists_and_counts_of_some_metrics_leave_out_the_others() {
    let (engine, _directory) = engine();
    for series in ["mine_a{x=\"1\"}", "mine_a{x=\"2\"}", "mine_b{y=\"1\"}"] {
        engine.write(key(series), &Point::new(1, 1.0)).unwrap();
    }
    // More of others, so that a limit would be reached by them first.
    for value in 0..5 {
        let series = format!("other{{x=\"{value}\",secret=\"s\"}}");
        engine.write(key(&series), &Point::new(1, 1.0)).unwrap();
    }
    engine
        .create_series(key("mine_c"), describe(&[("x", "9")]))
        .unwrap();
    let mine: &dyn Fn(&str) -> bool = &|metric: &str| metric.starts_with("mine_");
    let (limits, cancellation) = (Limits::default(), Cancellation::new());
    let list = |listed: &Listed| {
        let names = engine.list_of(listed, None, 10, &limits, &cancellation, mine);
        names.unwrap().names
    };
    assert_eq!(list(&Listed::Metrics), ["mine_a", "mine_b", "mine_c"]);
    assert_eq!(list(&Listed::Labels(None)), ["x", "y"]);
    let values = Listed::Values {
        label: "x".to_owned(),
        selector: None,
    };
    assert_eq!(list(&values), ["1", "2", "9"]);
    let values = Listed::Values {
        label: "x".to_owned(),
        selector: Some(selector("other")),
    };
    assert!(list(&values).is_empty());

    let largest = |kind: &NameKind| {
        let counted = engine.largest_of(kind, 10, &limits, &cancellation, mine);
        let counted = counted.unwrap().into_iter();
        counted
            .map(|Counted { name, series, .. }| (name, series))
            .collect::<Vec<_>>()
    };
    let expected = [("mine_a".to_owned(), 2), ("mine_b".to_owned(), 1)];
    assert_eq!(largest(&NameKind::Metric)[..2], expected);
    assert!(
        largest(&NameKind::Label)
            .iter()
            .all(|(name, _)| name != "secret")
    );
    assert_eq!(largest(&NameKind::ValueOf("x".to_owned())).len(), 3);

    // Only the series of those metrics count for the limit of how many may be found.
    let filter = crate::LabelFilter {
        name: "x".to_owned(),
        values: (0..10).map(|value| value.to_string()).collect(),
        is_negated: false,
    };
    let found = engine.find_series_of(&[filter], 3, mine);
    let mut found: Vec<_> = found.iter().map(ToString::to_string).collect();
    found.sort();
    assert_eq!(found, ["mine_a{x=\"1\"}", "mine_a{x=\"2\"}", "mine_c"]);
}
