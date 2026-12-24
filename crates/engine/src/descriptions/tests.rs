use std::{collections::BTreeMap, fs, path::Path, sync::Arc};

use nova_query::{Cancellation, Limits, Operation, Query, Selection, TimeRange};
use nova_storage::{DescriptionFile, StoredDescription};
use nova_types::{
    LabelFilter, MAX_LABELS, MAX_WRITTEN_SERIES_BYTES, Point, Retention, STORED_LABEL_BYTES, SeriesKey,
};
use proptest::{collection::vec, option, prelude::*, sample::Index, sample::select};
use tempfile::tempdir;

use super::Description;
use crate::{
    Engine, EngineError, EngineLimits, EngineOptions, IndexLimits, SERIES_PER_LOCK,
    checkpoint::tests::write_both,
};

fn open(directory: &Path) -> Engine {
    Engine::open(directory).unwrap()
}

fn key(text: &str) -> SeriesKey {
    text.parse().unwrap()
}

fn labels(labels: &[(&str, &str)]) -> Description {
    let labels = labels.iter();
    Description {
        retention: None,
        labels: labels
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect(),
    }
}

/// Parses `name=value,value` or `name!=value`.
fn filter(text: &str) -> LabelFilter {
    let (name, values) = text.split_once('=').unwrap();
    LabelFilter {
        name: name.trim_end_matches('!').to_owned(),
        values: values
            .split_terminator(',')
            .map(ToOwned::to_owned)
            .collect(),
        is_negated: name.ends_with('!'),
    }
}

fn find(engine: &Engine, filters: &[&str]) -> Vec<String> {
    let filters: Vec<_> = filters.iter().map(|text| filter(text)).collect();
    let found = engine.find_series(&filters, usize::MAX);
    found.iter().map(ToString::to_string).collect()
}

#[test]
fn series_are_found_by_both_kinds_of_labels() {
    let directory = tempdir().unwrap();
    let engine = open(directory.path());
    for (series, description) in [
        (
            "a",
            labels(&[("sensor id", "1"), ("type", "temperature"), ("x", "1")]),
        ),
        ("b", labels(&[("sensor id", "2"), ("type", "temperature")])),
        (r#"c{type="temperature"}"#, labels(&[("sensor id", "1")])),
        ("d", labels(&[])),
    ] {
        engine.create_series(key(series), description).unwrap();
    }
    engine
        .write(key(r#"e{type="humidity"}"#), &Point::new(1, 1.0))
        .unwrap();

    let check = |engine: &Engine| {
        let (c, e) = (r#"c{type="temperature"}"#, r#"e{type="humidity"}"#);
        for (filters, expected) in [
            (&["type=temperature"][..], &["a", "b", c][..]),
            (&["type=temperature,humidity"], &["a", "b", c, e]),
            (&["type=temperature", "sensor id=1"], &["a", c]),
            (&["type=temperature", "sensor id!=1"], &["b"]),
            (&["type=temperature,humidity", "sensor id!=1,2"], &[e]),
            (&["type=temperature,humidity", "sensor id="], &[e]),
            (&["type=temperature", "x!="], &["a"]),
            (&["type=temperature", "x="], &["b", c]),
            (&["type=temperature", "type!=temperature"], &[]),
            (&["type=other"], &[]),
            // Every series would have to be looked at.
            (&["type!=humidity"], &[]),
            (&["type="], &[]),
        ] {
            assert_eq!(find(engine, filters), expected, "{filters:?}");
        }
        assert_eq!(engine.series_count(), 1);
        assert_eq!(engine.description(&key("d")).unwrap().labels, []);
        assert_eq!(engine.description(&key("a")).unwrap().labels.len(), 3);
        assert!(engine.description(&key(e)).is_none());
        assert!(engine.has_series(&key(e)) && engine.has_series(&key("d")));
        assert!(!engine.has_series(&key("f")));
    };
    check(&engine);
    drop(engine);
    check(&open(directory.path()));
}

#[test]
fn series_that_exist_are_not_described_again() {
    let directory = tempdir().unwrap();
    let engine = open(directory.path());
    engine.write(key("a"), &Point::new(1, 1.0)).unwrap();
    engine.create_series(key("b"), labels(&[])).unwrap();
    engine.write(key("b"), &Point::new(1, 1.0)).unwrap();
    for series in ["a", "b"] {
        let again = engine.create_series(key(series), labels(&[("x", "1")]));
        assert_eq!(again.unwrap_err().code(), "SERIES_EXISTS");
    }
    assert_eq!(find(&engine, &["x=1"]), [""; 0]);
}

#[test]
fn invalid_descriptions_are_refused() {
    let directory = tempdir().unwrap();
    let options = EngineOptions {
        limits: EngineLimits {
            series: IndexLimits {
                series: 1,
                ..IndexLimits::default()
            },
            ..EngineLimits::default()
        },
        ..EngineOptions::default()
    };
    let engine = Engine::open_with_options(directory.path(), options).unwrap();
    // Names and values can have any text, but together at most 12,288 bytes, where each label counts two more.
    let long_value = "x".repeat(MAX_WRITTEN_SERIES_BYTES - 2);
    let many: Vec<_> = (0..=MAX_LABELS).map(|index| index.to_string()).collect();
    let many: Vec<_> = many.iter().map(|name| (name.as_str(), "1")).collect();
    for invalid in [
        &[("", "1")][..],
        &[("x", "")],
        &[("x", &long_value)],
        &[("x", "1"), ("x", "1")],
        // This would hide the label of the key, or be hidden by it.
        &[("host", "b")],
        &many,
    ] {
        let refused = engine.create_series(key(r#"a{host="a"}"#), labels(invalid));
        assert_eq!(refused.unwrap_err().code(), "INVALID_LABELS", "{invalid:?}");
    }
    assert!(!directory.path().join("DESCRIPTIONS").exists());
    // 256 labels, one of them with any text.
    let mut most = many[2..].to_vec();
    most.push(("x\0", "a\nb"));
    engine.create_series(key("a"), labels(&most)).unwrap();
    let refused = engine.create_series(key("b"), labels(&[]));
    assert!(matches!(refused, Err(EngineError::DescriptionLimit)));
}

#[test]
fn a_description_that_could_not_be_stored_does_not_exist() {
    let directory = tempdir().unwrap();
    let engine = open(directory.path());
    let blocker = directory.path().join("DESCRIPTIONS.tmp");
    fs::create_dir(&blocker).unwrap();
    let description = labels(&[("x", "1")]);
    let failed = engine.create_series(key("a"), description.clone());
    assert_eq!(failed.unwrap_err().code(), "IO");
    assert!(!engine.has_series(&key("a")));
    fs::remove_dir(&blocker).unwrap();
    engine.create_series(key("a"), description).unwrap();
    assert_eq!(find(&engine, &["x=1"]), ["a"]);
}

#[test]
fn a_damaged_file_keeps_the_database_closed() {
    let directory = tempdir().unwrap();
    let engine = open(directory.path());
    for series in ["a", "b"] {
        engine.create_series(key(series), labels(&[])).unwrap();
    }
    drop(engine);
    let path = directory.path().join("DESCRIPTIONS");
    let mut bytes = fs::read(&path).unwrap();
    bytes[30] ^= 1;
    write_both(&path, &bytes);
    let error = Engine::open(directory.path()).err().unwrap();
    assert_eq!(error.code(), "CORRUPT");
}

#[test]
fn queries_read_exactly_the_series_they_name() {
    let directory = tempdir().unwrap();
    let engine = open(directory.path());
    for series in ["a", r#"a{x="1"}"#, "b", "c"] {
        for timestamp in 0..5 {
            engine
                .write(key(series), &Point::new(timestamp, 1.0))
                .unwrap();
        }
    }
    let series = vec![key("b"), key("a"), key("missing"), key("b")];
    let range = TimeRange::new(1, 9).unwrap();
    let query = Query::new(Selection::Series(series), range, Operation::First(2)).unwrap();
    let result = engine
        .query(&query, &Limits::default(), &Cancellation::new())
        .unwrap();
    let found = result.series.iter().map(|series| {
        let points = series.points.iter().map(|point| point.timestamp);
        (series.key.to_string(), points.collect::<Vec<_>>())
    });
    let expected = ["a", "b"].map(|name| (name.to_owned(), vec![1, 2]));
    assert_eq!(found.collect::<Vec<_>>(), expected);
}

#[test]
fn a_reserved_label_is_refused_but_found_in_an_existing_file() {
    let directory = tempdir().unwrap();
    let engine = open(directory.path());
    let reserved = r#"a{__name__="x"}"#;
    for (series, description) in [("a", labels(&[("__name__", "x")])), (reserved, labels(&[]))] {
        let error = engine.create_series(key(series), description).unwrap_err();
        assert_eq!(error.code(), "INVALID_LABELS");
        assert!(!engine.has_series(&key(series)));
    }
    drop(engine);

    // As a version without this rule wrote it.
    let (mut file, ..) = DescriptionFile::open(directory.path()).unwrap();
    let stored = [
        ("b", vec![("__name__".into(), "x".into())]),
        (reserved, vec![]),
    ];
    let stored = stored.map(|(series, labels)| StoredDescription {
        series: series.to_owned(),
        retention_ms: None,
        labels,
    });
    assert_eq!(file.add(&stored).unwrap(), 2);
    drop(file);
    let engine = open(directory.path());
    assert_eq!(find(&engine, &["__name__=x"]), [reserved, "b"]);
}

#[test]
fn series_are_created_together() {
    let directory = tempdir().unwrap();
    let engine = open(directory.path());
    engine.create_series(key("a"), labels(&[])).unwrap();
    let series = ["b", "a", "c", "b", "d"].map(|name| {
        // One of them is invalid.
        let value = if name == "c" { "" } else { name };
        (key(name), labels(&[("x", value), ("y", "1")]))
    });
    let results = engine.create_many_series(series.to_vec());
    let codes = results
        .iter()
        .map(|result| result.as_ref().map_err(EngineError::code));
    assert_eq!(
        codes.collect::<Vec<_>>(),
        [
            Ok(&()),
            Err("SERIES_EXISTS"),
            Err("INVALID_LABELS"),
            Err("SERIES_EXISTS"),
            Ok(&())
        ]
    );
    assert_eq!(find(&engine, &["y=1"]), ["b", "d"]);

    // Every one of them gets an error if the disk doesn't work.
    drop(engine);
    let other = tempdir().unwrap();
    let engine = open(other.path());
    fs::create_dir(other.path().join("DESCRIPTIONS.tmp")).unwrap();
    let results = engine.create_many_series(series.to_vec());
    let codes = results.iter().map(|result| result.as_ref().unwrap_err());
    let codes: Vec<_> = codes.map(EngineError::code).collect();
    assert_eq!(codes[0], "IO");
    assert_eq!(codes[4], "IO");
    // The disk was only tried once.
    let (EngineError::NotCreated(first), EngineError::NotCreated(last)) = (
        results[0].as_ref().unwrap_err(),
        results[4].as_ref().unwrap_err(),
    ) else {
        panic!("{results:?}");
    };
    assert!(Arc::ptr_eq(first, last));
    assert!(!engine.has_series(&key("b")));
}

#[test]
fn threads_that_create_series_wait_for_each_other_only_once() {
    let directory = tempdir().unwrap();
    let engine = open(directory.path());
    std::thread::scope(|scope| {
        for thread in 0..8 {
            let engine = &engine;
            scope.spawn(move || {
                for index in 0..20 {
                    let mine = format!("a{thread}.{index}");
                    engine
                        .create_series(key(&mine), labels(&[("x", "1")]))
                        .unwrap();
                    assert!(engine.description(&key(&mine)).is_some());
                    // Exactly one of them creates this one.
                    let _ = engine.create_series(key(&format!("b{index}")), labels(&[]));
                }
            });
        }
    });
    assert_eq!(find(&engine, &["x=1"]).len(), 160);
    drop(engine);
    let engine = open(directory.path());
    assert_eq!(find(&engine, &["x=1"]).len(), 160);
    assert!((0..20).all(|index| engine.has_series(&key(&format!("b{index}")))));
}

/// Also if they are created together, and if their labels are in the key.
#[test]
fn descriptions_use_a_limited_part_of_memory() {
    const TOTAL: usize = 800_000;
    let directory = tempdir().unwrap();
    let options = || {
        let mut limits = EngineLimits::default();
        limits.memory.total_bytes = TOTAL;
        EngineOptions::from(limits)
    };
    let engine = Engine::open_with_options(directory.path(), options()).unwrap();
    let before = engine.memory_bytes();
    let series = (0..1000).map(|index| {
        let names = (0..10).map(|label| format!("label{label}=\"value-{index}\""));
        let names: Vec<_> = names.collect();
        (key(&format!("a{{{}}}", names.join(","))), labels(&[]))
    });
    let results = engine.create_many_series(series.collect());
    let created = results.iter().filter(|result| result.is_ok()).count();
    // Each takes about 3 KiB.
    assert!((25..50).contains(&created), "{created}");
    let refused = results.last().unwrap().as_ref().unwrap_err();
    assert_eq!(refused.code(), "SERIES_LIMIT");
    let used = engine.memory_bytes() - before;
    assert!((TOTAL / 8..TOTAL / 7).contains(&used), "{used}");
    assert_eq!(engine.status().memory_bytes, before + used);
    drop(engine);
    let engine = Engine::open_with_options(directory.path(), options()).unwrap();
    assert_eq!(engine.memory_bytes(), before + used);
}

#[test]
fn many_series_are_found_in_parts_and_up_to_a_limit() {
    let directory = tempdir().unwrap();
    let engine = open(directory.path());
    // More than one part of each kind, and one that is exactly full.
    for (count, env) in [(SERIES_PER_LOCK, "full"), (2 * SERIES_PER_LOCK + 5, "more")] {
        let described = (0..count).map(|index| {
            let name = format!("described-{env}-{index:05}");
            // A few have the label in their key, and points as well. They are found in both places.
            if index < 3 {
                (key(&format!(r#"{name}{{env="{env}"}}"#)), labels(&[]))
            } else {
                (key(&name), labels(&[("env", env)]))
            }
        });
        let described: Vec<_> = described.collect();
        let names = described.iter().map(|(series, _)| series.clone());
        let written = names
            .take(3)
            .chain((0..count).map(|index| key(&format!(r#"written-{index:05}{{env="{env}"}}"#))));
        let written: Vec<_> = written.map(|series| (series, Point::new(1, 1.0))).collect();
        let created = engine.create_many_series(described);
        assert!(created.iter().all(Result::is_ok));
        for part in written.chunks(100) {
            engine.write_batch(part.to_vec()).unwrap();
        }
        let filter = [filter(&format!("env={env}"))];
        let found = engine.find_series(&filter, usize::MAX);
        assert_eq!(found.len(), 2 * count);
        assert!(found.is_sorted());
        for max in [1, count, count + 1, 2 * count - 1] {
            assert_eq!(engine.find_series(&filter, max).len(), max);
        }
    }
    // Series that don't satisfy the other filter don't count.
    let filters = ["env=full,more", "env!=more"].map(filter);
    let found = engine.find_series(&filters, 2 * SERIES_PER_LOCK + 1);
    assert_eq!(found.len(), 2 * SERIES_PER_LOCK);
}

/// The longest series by the limits before RFC 0016 has a metric of 255 bytes, and 32 labels whose names have 64 and
/// whose values have 255. It has to stay valid.
const OLD_METRIC_BYTES: usize = 255;
const OLD_LABELS: usize = 32;
const OLD_NAME_BYTES: usize = 64;
const OLD_VALUE_BYTES: usize = 255;

/// Names that are short, or as long as they may be, in one byte or several.
fn name(max_bytes: usize) -> impl Strategy<Value = String> {
    let long = |text: &str| text.repeat(max_bytes / text.len());
    let names = ["a", "b", "host", "sensor id", "\u{1F980}", "\\\"{},="];
    let mut names = names.map(ToOwned::to_owned).to_vec();
    names.extend([
        long("x"),
        long("\u{1F980}"),
        format!("{}y", "x".repeat(max_bytes - 1)),
    ]);
    select(names)
}

/// Few enough that many are created twice, with labels in their keys that descriptions can repeat.
fn series() -> impl Strategy<Value = SeriesKey> {
    let mut all: Vec<_> = [
        "a",
        "b",
        "c",
        "d.e-f:g",
        r#"a{host="a"}"#,
        r#"b{host="b",a="são \"x\\"}"#,
    ]
    .map(key)
    .to_vec();
    all.push(key(&"m".repeat(OLD_METRIC_BYTES)));
    let labels = (0..OLD_LABELS).map(|index| {
        let name = format!("{index:x>OLD_NAME_BYTES$}");
        format!("{name}=\"{}\"", "v".repeat(OLD_VALUE_BYTES))
    });
    let labels: Vec<_> = labels.collect();
    all.push(key(&format!(
        "{}{{{}}}",
        "n".repeat(OLD_METRIC_BYTES),
        labels.join(",")
    )));
    // The longest by the rule of RFC 0016: one value with all of the room.
    let value = "v".repeat(MAX_WRITTEN_SERIES_BYTES - 1 - 1 - STORED_LABEL_BYTES);
    all.push(key(&format!("l{{a=\"{value}\"}}")));
    select(all)
}

fn description() -> impl Strategy<Value = Description> {
    let labels = vec(
        (name(OLD_NAME_BYTES), name(OLD_VALUE_BYTES)),
        0..4,
    );
    let millis = prop_oneof![Just(0), Just(u64::MAX), any::<u64>()];
    (option::of(millis), labels).prop_map(|(millis, labels)| Description {
        retention: millis.map(Retention::from_millis),
        labels,
    })
}

/// Returns whether the labels can be stored with a series.
fn is_allowed(series: &SeriesKey, description: &Description) -> bool {
    let mut names: Vec<_> = description.labels.iter().map(|(name, _)| name).collect();
    names.sort_unstable();
    names.is_sorted_by(|earlier, later| earlier < later)
        && names.iter().all(|name| series.labels.get(name).is_none())
}

/// Every description has to be as it was created, and lead to its series by each label.
fn check_descriptions(engine: &Engine, expected: &[(SeriesKey, Description)]) {
    let mut by_label = BTreeMap::<_, Vec<_>>::new();
    for (series, description) in expected {
        assert_eq!(engine.description(series).as_deref(), Some(description));
        let described = description
            .labels
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()));
        for label in series.labels.iter().chain(described) {
            by_label.entry(label).or_default().push(series.clone());
        }
    }
    for ((name, value), mut series) in by_label {
        series.sort();
        let filter = LabelFilter {
            name: name.to_owned(),
            values: vec![value.to_owned()],
            is_negated: false,
        };
        assert_eq!(engine.find_series(&[filter], usize::MAX), series);
    }
}

proptest! {
    // Every step waits for the disk.
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn descriptions_are_kept_as_they_were_created(
        steps in vec((vec((series(), description()), 1..4), any::<bool>()), 1..8),
        max_series in 1_usize..8,
        cut in any::<Index>(),
        position in any::<Index>(),
        mask in 1_u8..,
    ) {
        let directory = tempdir().unwrap();
        let options = || {
            let mut limits = EngineLimits::default();
            limits.series.series = max_series;
            EngineOptions::from(limits)
        };
        let open = || Engine::open_with_options(directory.path(), options());
        let mut engine = open().unwrap();
        let mut created = Vec::<(SeriesKey, Description)>::new();
        // How many there are after each time that something was stored.
        let mut counts = vec![0];
        for (batch, is_opened_again) in steps {
            if is_opened_again {
                drop(engine);
                engine = open().unwrap();
            }
            let results = engine.create_many_series(batch.clone());
            prop_assert_eq!(results.len(), batch.len());
            for (result, (series, description)) in results.into_iter().zip(batch) {
                let expected = if !is_allowed(&series, &description) {
                    Some("INVALID_LABELS")
                } else if created.iter().any(|(other, _)| *other == series) {
                    // The first description stays.
                    Some("SERIES_EXISTS")
                } else if created.len() >= max_series {
                    Some("SERIES_LIMIT")
                } else {
                    created.push((series, description));
                    None
                };
                prop_assert_eq!(result.err().map(|error| error.code()), expected);
            }
            if created.len() > counts[counts.len() - 1] {
                counts.push(created.len());
            }
            check_descriptions(&engine, &created);
        }
        drop(engine);
        check_descriptions(&open().unwrap(), &created);

        // A damaged file has the first ones, as they were, or keeps the database closed.
        if created.is_empty() {
            return Ok(());
        }
        let path = directory.path().join("DESCRIPTIONS");
        let intact = fs::read(&path).unwrap();
        let mut changed = intact.clone();
        changed[position.index(intact.len())] ^= mask;
        for damaged in [intact[..cut.index(intact.len())].to_vec(), changed] {
            write_both(&path, &damaged);
            match open() {
                Ok(engine) => {
                    let exist = |(series, _): &&(SeriesKey, Description)| engine.has_series(series);
                    let count = created.iter().filter(exist).count();
                    prop_assert!(counts.contains(&count) && count < created.len());
                    check_descriptions(&engine, &created[..count]);
                }
                Err(error) => {
                    prop_assert_eq!(error.code(), "CORRUPT");
                    prop_assert_eq!(fs::read(&path).unwrap(), damaged);
                }
            }
        }
    }
}
