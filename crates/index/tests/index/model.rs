//! Compares the index with a model that checks every series one by one.

use std::collections::BTreeMap;

use nova_index::{IndexLimits, Matcher, Part, SeriesIndex};
use nova_types::{
    Counted, LabelSet, MatchKind, MetricName, NameKind, Selector, SeriesId, SeriesKey,
};
use proptest::{
    collection::vec,
    option,
    prelude::*,
    sample::{Index, select},
};
use tempfile::tempdir;

const METRICS: &[&str] = &["cpu", "mem"];
const HOSTS: &[&str] = &["h0", "h1", "h2", "h3", "h4", "h5", "h6", "h7"];
const REGIONS: &[&str] = &["eu", "eu-west", "us", "são"];
const RACKS: &[&str] = &["1", "2"];

const MATCHED_NAMES: &[&str] = &["host", "region", "rack", "unused", "not a name"];
const KINDS: &[MatchKind] = &[
    MatchKind::Equal,
    MatchKind::NotEqual,
    MatchKind::Regex,
    MatchKind::NotRegex,
    MatchKind::Exists,
    MatchKind::Missing,
];

/// Values to match with, each with what it accepts when read as a regular expression.
type Pattern = (&'static str, fn(&str) -> bool);
const PATTERNS: &[Pattern] = &[
    ("", str::is_empty),
    ("h3", |value| value == "h3"),
    ("eu", |value| value == "eu"),
    ("1", |value| value == "1"),
    ("none", |_| false),
    (".*", |_| true),
    ("eu.*", |value| value.starts_with("eu")),
    ("eu|eu-west", |value| value.starts_with("eu")),
    ("h[0-4]", |value| value.starts_with('h') && value < "h5"),
    ("h1|h2", |value| value == "h1" || value == "h2"),
    ("[^1]", |value| value == "2"),
    ("(?i)US", |value| value == "us"),
    ("s.o", |value| value == "são"),
];

#[derive(Clone, Debug)]
enum Step {
    Create(SeriesKey),
    Remove(Index),
    Compact,
    Reload,
    Select(Selector),
}

fn keys() -> impl Strategy<Value = SeriesKey> {
    (
        select(METRICS),
        option::of(select(HOSTS)),
        option::of(select(REGIONS)),
        option::of(select(RACKS)),
    )
        .prop_map(|(metric, host, region, rack)| {
            let labels = [("host", host), ("region", region), ("rack", rack)]
                .into_iter()
                .filter_map(|(name, value)| Some((name, value?)));
            SeriesKey::new(
                MetricName::new(metric).unwrap(),
                LabelSet::new(labels).unwrap(),
            )
        })
}

fn selectors() -> impl Strategy<Value = Selector> {
    let matcher = (select(MATCHED_NAMES), select(KINDS), 0..PATTERNS.len())
        .prop_map(|(name, kind, pattern)| (name, kind, PATTERNS[pattern].0));
    (select(METRICS), vec(matcher, 0..4))
        .prop_map(|(metric, matchers)| crate::selector(metric, &matchers))
}

fn steps() -> impl Strategy<Value = Step> {
    prop_oneof![
        10 => keys().prop_map(Step::Create),
        14 => any::<Index>().prop_map(Step::Remove),
        10 => selectors().prop_map(Step::Select),
        2 => Just(Step::Compact),
        1 => Just(Step::Reload),
    ]
}

#[derive(Default)]
struct Model {
    series: BTreeMap<SeriesId, SeriesKey>,
    last_id: Option<SeriesId>,
}

impl Model {
    fn id(&self, key: &SeriesKey) -> Option<SeriesId> {
        let mut series = self.series.iter();
        series
            .find(|(_, candidate)| *candidate == key)
            .map(|(id, _)| *id)
    }

    fn select(&self, selector: &Selector) -> Vec<SeriesId> {
        self.series
            .iter()
            .filter(|(_, key)| matches(key, selector))
            .map(|(id, _)| *id)
            .collect()
    }
}

fn matches(key: &SeriesKey, selector: &Selector) -> bool {
    let satisfies_all = selector.matchers.iter().all(|matcher| {
        let value = key.labels.get(&matcher.name);
        let accepts = |value: &str| {
            let (_, accepts) = PATTERNS
                .iter()
                .find(|(pattern, _)| *pattern == matcher.value)
                .unwrap();
            accepts(value)
        };
        match matcher.kind {
            MatchKind::Equal => value == Some(matcher.value.as_str()),
            MatchKind::NotEqual => value != Some(matcher.value.as_str()),
            MatchKind::Regex => value.is_some_and(accepts),
            MatchKind::NotRegex => value.is_none_or(|value| !accepts(value)),
            MatchKind::Exists => value.is_some(),
            MatchKind::Missing => value.is_none(),
        }
    });
    key.metric == selector.metric && satisfies_all
}

fn create(index: &mut SeriesIndex, model: &mut Model, key: SeriesKey) {
    let existing = model.id(&key);
    assert_eq!(index.id(&key), existing);
    let id = index.get_or_create(&key).unwrap();
    if let Some(existing) = existing {
        assert_eq!(id, existing);
    } else {
        assert!(model.last_id < Some(id), "identifier {id:?} was reused");
        model.last_id = Some(id);
        model.series.insert(id, key);
    }
}

fn apply(index: &mut SeriesIndex, model: &mut Model, step: Step) {
    match step {
        Step::Create(key) => create(index, model, key),
        Step::Remove(position) if !model.series.is_empty() => {
            let ids: Vec<_> = model.series.keys().copied().collect();
            let id = *position.get(&ids);
            model.series.remove(&id);
            assert!(index.remove(id));
            assert!(!index.remove(id));
            assert!(index.tombstones() > 0);
        }
        Step::Remove(_) => {}
        Step::Compact => {
            index.compact();
            assert_eq!(index.tombstones(), 0);
        }
        Step::Reload => *index = reload(index),
        Step::Select(selector) => {
            assert_eq!(index.select(&selector).unwrap(), model.select(&selector));
        }
    }
}

fn reload(index: &SeriesIndex) -> SeriesIndex {
    let directory = tempdir().unwrap();
    let path = directory.path().join("index");
    index.save(&path).unwrap();
    SeriesIndex::load(&path, IndexLimits::default()).unwrap()
}

/// Compares everything an index can tell with the model.
fn check(index: &SeriesIndex, model: &Model, selectors: &[Selector]) {
    for selector in selectors {
        let selected = model.select(selector);
        assert_eq!(index.select(selector).unwrap(), selected);
        let matcher = Matcher::compile(selector.clone()).unwrap();
        assert_eq!(matcher.selector(), selector);
        let found = model.series.iter().filter(|(_, key)| matcher.matches(key));
        let (ids, keys): (Vec<SeriesId>, Vec<_>) = found.unzip();
        assert_eq!(ids, selected);
        check_candidates(index, &matcher, &keys);
    }
    assert_eq!(index.len(), model.series.len());
    for (id, key) in &model.series {
        assert_eq!(index.key(*id), Some(key));
        assert_eq!(index.id(key), Some(*id));
    }

    let mut metrics = BTreeMap::<_, usize>::new();
    let mut values = BTreeMap::<_, BTreeMap<_, usize>>::new();
    for key in model.series.values() {
        *metrics.entry(&key.metric).or_default() += 1;
        for (name, value) in key.labels.iter() {
            *values.entry(name).or_default().entry(value).or_default() += 1;
        }
    }
    assert_eq!(index.metric_count(), metrics.len());
    check_parts(index, &metrics, &values);
}

/// Compares everything that can be listed in parts, for parts of different sizes.
fn check_parts(
    index: &SeriesIndex,
    metrics: &BTreeMap<&MetricName, usize>,
    values: &BTreeMap<&str, BTreeMap<&str, usize>>,
) {
    let counted = |(name, (series, values)): (&str, (usize, usize))| Counted {
        name: name.to_owned(),
        series,
        values,
    };
    for metric in METRICS.iter().chain(&["none"]) {
        let is_known = metrics.keys().any(|known| known.as_str() == *metric);
        assert_eq!(index.has_name(&NameKind::Metric, metric), is_known);
    }
    for name in MATCHED_NAMES {
        assert_eq!(
            index.has_name(&NameKind::Label, name),
            values.contains_key(name)
        );
    }
    for limit in [1, 2, 3, 100] {
        let found = collect(limit, |after| {
            index.names_after(&NameKind::Metric, after, limit)
        });
        let expected = metrics.iter();
        let expected = expected.map(|(metric, series)| (metric.as_str(), (*series, 0)));
        assert_eq!(found, expected.map(counted).collect::<Vec<_>>());

        let found = collect(limit, |after| {
            index.names_after(&NameKind::Label, after, limit)
        });
        let expected = values.iter();
        let expected =
            expected.map(|(name, values)| (*name, (values.values().sum(), values.len())));
        assert_eq!(found, expected.map(counted).collect::<Vec<_>>());

        for name in MATCHED_NAMES {
            let kind = NameKind::ValueOf((*name).to_owned());
            let found = collect(limit, |after| index.names_after(&kind, after, limit));
            let expected = values.get(name).into_iter().flatten();
            let expected = expected.map(|(value, series)| (*value, (*series, 0)));
            assert_eq!(found, expected.map(counted).collect::<Vec<_>>());
            for value in &found {
                assert!(index.has_name(&kind, &value.name));
            }
            assert!(!index.has_name(&kind, "none"));
        }
    }
}

/// Puts the parts of a list together.
fn collect(limit: usize, part: impl Fn(Option<&str>) -> Part<Counted, String>) -> Vec<Counted> {
    let mut found = Vec::new();
    let mut after = None;
    loop {
        let Part { items, next } = part(after.as_deref());
        assert!(items.len() <= limit);
        found.extend(items);
        if next.is_none() {
            return found;
        }
        assert!(next > after);
        after = next;
    }
}

/// Compares the series that are found in parts with those that satisfy a selector.
fn check_candidates(index: &SeriesIndex, matcher: &Matcher, selected: &[&SeriesKey]) {
    for limit in [1, 7, 1000] {
        let mut found = Vec::new();
        let mut after = None;
        loop {
            let part = index.candidates(matcher.selector(), after, limit);
            assert!(part.items.len() <= limit);
            found.extend(part.items);
            if part.next.is_none() {
                break;
            }
            assert!(part.next > after);
            after = part.next;
        }
        let found = found
            .iter()
            .map(AsRef::as_ref)
            .filter(|key| matcher.matches(key));
        assert_eq!(found.collect::<Vec<_>>(), selected);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn index_agrees_with_checking_every_series(
        initial in vec(keys(), 0..150),
        steps in vec(steps(), 0..80),
        selectors in vec(selectors(), 1..8),
    ) {
        let mut index = SeriesIndex::new(IndexLimits::default());
        let mut model = Model::default();
        for key in initial {
            create(&mut index, &mut model, key);
        }
        for step in steps {
            apply(&mut index, &mut model, step);
        }

        check(&index, &model, &selectors);
        check(&reload(&index), &model, &selectors);
        index.compact();
        check(&index, &model, &selectors);
    }
}
