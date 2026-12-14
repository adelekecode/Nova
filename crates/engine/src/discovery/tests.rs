use std::collections::{BTreeMap, BTreeSet};

use nova_query::{Cancellation, Limits};
use nova_types::{Listed, Point, Selector, SeriesKey};
use proptest::{collection::vec, option, prelude::*, sample::select};
use tempfile::{TempDir, tempdir};

use super::{Names, PER_PART};
use crate::{Description, Engine, PreparedWrite};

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
    for listed in [values("host", None), Listed::Series(selector("cpu"))] {
        assert!(code(&listed, 1_000, &running).is_ok());
        assert_eq!(code(&listed, 40, &running), Err("MEMORY_LIMIT"));
        assert_eq!(code(&listed, 1_000, &stopped), Err("CANCELLED"));
    }
    let broken = Listed::Labels(Some(selector(r#"cpu{host=~"("}"#)));
    assert_eq!(code(&broken, 1_000, &running), Err("INVALID_REGEX"));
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
        for (metric, labels, described, origin) in created {
            let key = key_of(metric, &labels);
            if series.contains_key(&key) {
                continue;
            }
            let mut found_by = labels;
            if !matches!(origin, Origin::Written) {
                let described_as: Vec<_> = described.iter().map(|(a, b)| (*a, *b)).collect();
                engine.create_series(key.clone(), describe(&described_as)).unwrap();
                found_by.extend(described);
            }
            if !matches!(origin, Origin::Created) {
                engine.write(key.clone(), &Point::new(1, 1.0)).unwrap();
            }
            series.insert(key, found_by);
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
