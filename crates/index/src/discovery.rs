//! Finding out what is in an index, and what makes it large. Removed series are never counted.
//!
//! An index can be so large that going through all of it takes long. What can be listed is therefore returned
//! in parts, so that the caller can release a lock on the index between them.

use std::{
    borrow::Borrow,
    collections::BTreeMap,
    ops::Bound::{Excluded, Unbounded},
    sync::Arc,
};

use nova_types::{MetricName, Selector, SeriesId, SeriesKey};

use crate::SeriesIndex;

/// Part of a list.
#[derive(Clone, Debug, PartialEq)]
pub struct Part<T, P> {
    /// What was found, in ascending order. This can be nothing although more follows.
    pub items: Vec<T>,
    /// The position after which the next part starts, unless this is the last one.
    pub next: Option<P>,
}

impl SeriesIndex {
    /// Returns the number of metrics.
    #[must_use]
    pub const fn metric_count(&self) -> usize {
        self.live_metrics
    }

    /// Returns metrics in ascending order, starting after a name. Looks at no more than `limit` of them.
    #[must_use]
    pub fn metrics_after(&self, after: Option<&str>, limit: usize) -> Part<String, String> {
        part(&self.metrics, after, limit, |metric| metric.live() > 0)
    }

    /// Returns the names of labels in ascending order, starting after a name. Looks at no more than `limit`
    /// of them.
    #[must_use]
    pub fn labels_after(&self, after: Option<&str>, limit: usize) -> Part<String, String> {
        part(&self.labels, after, limit, |label| label.live_values > 0)
    }

    /// Returns the values of a label in ascending order, starting after one. Looks at no more than `limit`
    /// of them.
    #[must_use]
    pub fn values_after(
        &self,
        label: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Part<String, String> {
        let Some(label) = self.labels.get(label) else {
            return Part {
                items: Vec::new(),
                next: None,
            };
        };
        part(&label.values, after, limit, |value| value.live() > 0)
    }

    /// Returns series in ascending order of identifier, starting after one. Looks at no more than `limit`
    /// of them.
    ///
    /// These are all series that have the labels that the selector requires, with the required values, and
    /// some others of the same metric or label. The caller has to compare each with the selector.
    #[must_use]
    pub fn candidates(
        &self,
        selector: &Selector,
        after: Option<SeriesId>,
        limit: usize,
    ) -> Part<Arc<SeriesKey>, SeriesId> {
        let (required, _) = self.lists(selector);
        let shortest = required.into_iter().min_by_key(|ids| ids.len());
        let ids = shortest.unwrap_or_default();
        let ids = &ids[after.map_or(0, |after| ids.partition_point(|&id| id <= after))..];
        let found = &ids[..limit.min(ids.len())];
        Part {
            items: found.iter().filter_map(|&id| self.shared_key(id)).collect(),
            next: found.last().copied().filter(|_| found.len() < ids.len()),
        }
    }

    /// Returns every metric with its number of series, starting with the most.
    #[must_use]
    pub fn series_per_metric(&self) -> Vec<(&MetricName, usize)> {
        most_first(
            self.metrics
                .iter()
                .map(|(metric, postings)| (metric, postings.live())),
        )
    }

    /// Returns every label name with its number of distinct values, starting with the most.
    #[must_use]
    pub fn values_per_label(&self) -> Vec<(&str, usize)> {
        most_first(
            self.labels
                .iter()
                .map(|(name, label)| (name.as_str(), label.live_values)),
        )
    }

    /// Returns the `limit` most common values of a label across all metrics, each with its number
    /// of series, starting with the most.
    #[must_use]
    pub fn top_label_values(&self, name: &str, limit: usize) -> Vec<(&str, usize)> {
        let Some(label) = self.labels.get(name) else {
            return Vec::new();
        };
        let values = label.values.iter();
        let mut counts =
            most_first(values.map(|(value, postings)| (value.as_str(), postings.live())));
        counts.truncate(limit);
        counts
    }
}

/// Sorts by descending count and then by name, leaving out what only removed series had.
fn most_first<T: Ord>(counts: impl Iterator<Item = (T, usize)>) -> Vec<(T, usize)> {
    let mut counts: Vec<_> = counts.filter(|(_, count)| *count > 0).collect();
    counts.sort_unstable_by(|(a, a_count), (b, b_count)| b_count.cmp(a_count).then(a.cmp(b)));
    counts
}

/// Returns the names in a map after one of them, without those that only removed series had.
fn part<K: Borrow<str> + Ord, V>(
    names: &BTreeMap<K, V>,
    after: Option<&str>,
    limit: usize,
    is_live: impl Fn(&V) -> bool,
) -> Part<String, String> {
    let after = after.map_or(Unbounded, Excluded);
    let mut following = names.range::<str, _>((after, Unbounded));
    let mut items = Vec::new();
    let mut last = None;
    for (name, entry) in following.by_ref().take(limit) {
        last = Some(name);
        if is_live(entry) {
            items.push(name.borrow().to_owned());
        }
    }
    Part {
        items,
        next: last
            .filter(|_| following.next().is_some())
            .map(|name| name.borrow().to_owned()),
    }
}
