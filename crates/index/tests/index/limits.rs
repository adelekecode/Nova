//! Limits on the number of series and label values.

use nova_index::{IndexLimits, SeriesIndex};
use nova_types::SeriesKey;

use crate::key;

/// Checks that creating a series is refused and changes nothing at all.
fn assert_refused(index: &mut SeriesIndex, key: &SeriesKey, code: &str, message: &str) {
    let before = format!("{index:?}");
    let error = index.get_or_create(key).unwrap_err();
    assert_eq!(error.code(), code);
    assert_eq!(error.to_string(), message);
    assert_eq!(format!("{index:?}"), before);
}

#[test]
fn label_explosion_stops_at_the_limit() {
    let mut index = SeriesIndex::new(IndexLimits {
        values_per_label: 100,
        ..IndexLimits::default()
    });
    let request = |number: usize| {
        let number = number.to_string();
        key("http", &[("method", "GET"), ("request", number.as_str())])
    };
    let ids: Vec<_> = (0..100)
        .map(|number| index.get_or_create(&request(number)).unwrap())
        .collect();
    let memory = index.memory_bytes();

    for number in 100..5_000 {
        let error = index.get_or_create(&request(number)).unwrap_err();
        assert_eq!(error.code(), "LABEL_VALUES_LIMIT");
    }
    assert_eq!(index.len(), 100);
    assert_eq!(index.memory_bytes(), memory);
    let labels = index
        .names_after(&nova_types::NameKind::Label, None, 10)
        .items;
    let labels: Vec<_> = labels
        .iter()
        .map(|label| (label.name.as_str(), label.series, label.values))
        .collect();
    assert_eq!(labels, [("method", 100, 1), ("request", 100, 100)]);

    // Known series and known values still work, whatever the metric.
    assert_eq!(index.get_or_create(&request(7)).unwrap(), ids[7]);
    index
        .get_or_create(&key("errors", &[("request", "7")]))
        .unwrap();

    // A value makes room once its last series is removed.
    index.remove(ids[7]);
    index.get_or_create(&request(100)).unwrap_err();
    index.remove(ids[8]);
    index.get_or_create(&request(100)).unwrap();
    index.get_or_create(&request(101)).unwrap_err();
}

#[test]
fn every_limit_refuses_without_changing_the_index() {
    let mut index = SeriesIndex::new(IndexLimits {
        series: 3,
        series_per_metric: 2,
        values_per_label: 2,
    });
    let first = index.get_or_create(&key("cpu", &[("host", "a")])).unwrap();
    index.get_or_create(&key("cpu", &[("host", "b")])).unwrap();

    assert_refused(
        &mut index,
        &key("cpu", &[]),
        "METRIC_SERIES_LIMIT",
        "metric cpu has reached the limit of 2 series per metric",
    );
    // The first label is acceptable, but must not be recorded either.
    assert_refused(
        &mut index,
        &key("mem", &[("channel", "1"), ("host", "c")]),
        "LABEL_VALUES_LIMIT",
        "label host has reached the limit of 2 distinct values per label",
    );
    index.get_or_create(&key("mem", &[("host", "a")])).unwrap();
    assert_refused(
        &mut index,
        &key("disk", &[]),
        "SERIES_LIMIT",
        "the limit of 3 series is reached",
    );

    // Removed series do not count, even before they are compacted away.
    index.remove(first);
    assert_eq!(index.tombstones(), 1);
    index.get_or_create(&key("cpu", &[])).unwrap();
}

#[test]
fn limits_can_forbid_labels() {
    let mut index = SeriesIndex::new(IndexLimits {
        values_per_label: 0,
        ..IndexLimits::default()
    });
    index.get_or_create(&key("cpu", &[])).unwrap();
    assert_refused(
        &mut index,
        &key("cpu", &[("host", "a")]),
        "LABEL_VALUES_LIMIT",
        "label host has reached the limit of 0 distinct values per label",
    );
}
