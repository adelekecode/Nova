//! Random snapshots: series of any name survive saving and loading, and damage is never accepted.

use std::{collections::BTreeMap, fs};

use nova_index::{IndexLimits, SeriesIndex};
use nova_types::{
    LabelSet, MAX_LABEL_NAME_BYTES, MAX_LABEL_VALUE_BYTES, MAX_LABELS, MAX_METRIC_NAME_BYTES,
    MetricName, SeriesId, SeriesKey,
};
use proptest::{
    collection::{btree_map, vec},
    prelude::*,
    sample::Index,
};
use tempfile::tempdir;

use crate::key;

const METRIC: &str = "[a-zA-Z0-9_.:-]{1,12}";
const LABEL_NAME: &str = "[a-zA-Z_][a-zA-Z0-9_]{0,8}";
/// One to eight characters of any language, but no control characters.
const LABEL_VALUE: &str = "\\PC{1,8}";

fn series() -> impl Strategy<Value = SeriesKey> {
    (METRIC, btree_map(LABEL_NAME, LABEL_VALUE, 0..5)).prop_map(|(metric, labels)| {
        SeriesKey::new(
            MetricName::new(metric).unwrap(),
            LabelSet::new(labels).unwrap(),
        )
    })
}

/// The series with the longest names, and as many labels as are allowed.
fn largest_series() -> SeriesKey {
    let labels = (0..MAX_LABELS).map(|label| {
        let name = format!("l{label:0width$}", width = MAX_LABEL_NAME_BYTES - 1);
        (name, "v".repeat(MAX_LABEL_VALUE_BYTES))
    });
    SeriesKey::new(
        MetricName::new("m".repeat(MAX_METRIC_NAME_BYTES)).unwrap(),
        LabelSet::new(labels).unwrap(),
    )
}

/// Creates series and then removes some of them. Returns those that are left.
fn fill(
    index: &mut SeriesIndex,
    created: &[SeriesKey],
    removed: &[Index],
) -> BTreeMap<SeriesId, SeriesKey> {
    let mut left = BTreeMap::new();
    for key in created {
        left.insert(index.get_or_create(key).unwrap(), key.clone());
    }
    for position in removed {
        let id = index
            .id(position.get(created))
            .unwrap_or(SeriesId(u64::MAX));
        assert_eq!(index.remove(id), left.remove(&id).is_some());
    }
    left
}

proptest! {
    // Every save is synchronized, which takes several milliseconds on some systems.
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn saved_series_keep_their_identifiers(
        mut created in vec(series(), 0..20),
        add_largest in any::<bool>(),
        removed in vec(any::<Index>(), 0..10),
    ) {
        if add_largest {
            created.push(largest_series());
        }
        let removed = if created.is_empty() { &[] } else { &removed[..] };
        let directory = tempdir().unwrap();
        let path = directory.path().join("index");
        let mut index = SeriesIndex::default();
        let left = fill(&mut index, &created, removed);
        index.save(&path).unwrap();
        let saved = fs::read(&path).unwrap();

        let mut loaded = SeriesIndex::load(&path, IndexLimits::default()).unwrap();

        prop_assert_eq!((loaded.len(), loaded.tombstones()), (left.len(), 0));
        for (id, key) in &left {
            prop_assert_eq!(loaded.key(*id), Some(key));
            prop_assert_eq!(loaded.id(key), Some(*id));
        }
        // Equal contents give equal files, so nothing was lost that the checks above don't see.
        let copy = directory.path().join("copy");
        loaded.save(&copy).unwrap();
        prop_assert_eq!(fs::read(&copy).unwrap(), saved);
        // No random name is this long, so the series is new to both.
        let new = key("a.name.that.is.new", &[]);
        prop_assert_eq!(
            loaded.get_or_create(&new).unwrap(),
            index.get_or_create(&new).unwrap()
        );
    }

    #[test]
    fn damaged_snapshots_are_never_loaded(
        created in vec(series(), 0..10),
        position in any::<Index>(),
        // A checksum notices all damage within four consecutive bytes.
        masks in vec(any::<u8>(), 1..=4),
        cut in any::<Index>(),
    ) {
        let directory = tempdir().unwrap();
        let path = directory.path().join("index");
        let mut index = SeriesIndex::default();
        fill(&mut index, &created, &[]);
        index.save(&path).unwrap();
        let intact = fs::read(&path).unwrap();

        let mut damaged = intact.clone();
        let position = position.index(intact.len());
        for (byte, mask) in damaged[position..].iter_mut().zip(masks) {
            *byte ^= mask;
        }
        prop_assume!(damaged != intact);
        for contents in [&damaged[..], &intact[..cut.index(intact.len())]] {
            fs::write(&path, contents).unwrap();
            let error = SeriesIndex::load(&path, IndexLimits::default()).unwrap_err();
            prop_assert_eq!(error.code(), "CORRUPT");
            prop_assert_eq!(&fs::read(&path).unwrap()[..], contents);
        }
    }
}
