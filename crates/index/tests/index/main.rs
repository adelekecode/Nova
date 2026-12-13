//! Tests of the public interface of `nova-index`.

mod limits;
mod model;
mod round_trip;
mod selectors;
mod snapshot;

use nova_types::{LabelMatcher, LabelSet, MatchKind, MetricName, Selector, SeriesKey};

fn key(metric: &str, labels: &[(&str, &str)]) -> SeriesKey {
    SeriesKey::new(
        MetricName::new(metric).unwrap(),
        LabelSet::new(labels.iter().copied()).unwrap(),
    )
}

fn selector(metric: &str, matchers: &[(&str, MatchKind, &str)]) -> Selector {
    Selector {
        metric: MetricName::new(metric).unwrap(),
        matchers: matchers
            .iter()
            .map(|&(name, kind, value)| LabelMatcher {
                name: name.to_owned(),
                kind,
                value: value.to_owned(),
            })
            .collect(),
    }
}
