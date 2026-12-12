//! Finding out what is in an index, and what makes it large. Removed series are never counted.

use std::collections::BTreeSet;

use nova_types::{MetricName, SeriesId};

use crate::{SeriesIndex, postings::Postings};

impl SeriesIndex {
    /// Returns the number of metrics.
    #[must_use]
    pub fn metric_count(&self) -> usize {
        self.metrics
            .values()
            .filter(|postings| postings.live() > 0)
            .count()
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

    /// Returns the label names that occur on a metric.
    ///
    /// This visits every series of the metric.
    #[must_use]
    pub fn label_names(&self, metric: &MetricName) -> BTreeSet<&str> {
        let ids: &[SeriesId] = self.metrics.get(metric).map_or(&[], Postings::ids);
        ids.iter()
            .filter_map(|&id| self.key(id))
            .flat_map(|key| key.labels.iter().map(|(name, _)| name))
            .collect()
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
