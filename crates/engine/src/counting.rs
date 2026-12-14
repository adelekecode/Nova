//! How much a new series counts towards a limit on how many are created in some time.
//!
//! Such a limit is there to keep memory free, and series take different amounts of it. So one with long labels counts
//! several times. Before it exists, only an upper bound is known, because it can share values with others.

use nova_index::most_series_bytes;
use nova_types::SeriesKey;

use crate::{Engine, PreparedWrite};

/// A series counts once for each time that it takes this much memory, rounded up.
const COUNTED_BYTES: usize = 4096;

/// Returns about the most that a new series can count, with labels that its description has next to those in its key.
#[must_use]
pub fn most_counted(series: &SeriesKey, described: &[(String, String)]) -> usize {
    most_series_bytes(series, described).div_ceil(COUNTED_BYTES)
}

impl PreparedWrite {
    /// Returns the most that the series of this write can count if all of them are new. This doesn't look for them,
    /// and one with several points counts for each.
    #[must_use]
    pub fn most_counted(&self) -> usize {
        self.series().map(|series| most_counted(series, &[])).sum()
    }
}

impl Engine {
    /// Returns how much a series that was just created counts.
    #[must_use]
    pub fn counted(&self, series: &SeriesKey) -> usize {
        let descriptions = &self.shared.descriptions;
        if let Some(description) = descriptions.get(series) {
            // Its first point takes memory in the index too, and isn't counted then.
            let bytes =
                descriptions.bytes_of(series, &description) + most_series_bytes(series, &[]);
            return bytes.div_ceil(COUNTED_BYTES);
        }
        let most = most_counted(series, &[]);
        if most == 1 {
            // This is so for most series, and saves looking at what they share.
            return 1;
        }
        let bytes = self.shared.read_memory().index.series_bytes(series);
        // If many others were removed, this includes space that they left.
        bytes.map_or(most, |bytes| bytes.div_ceil(COUNTED_BYTES).min(most))
    }
}

#[cfg(test)]
mod tests {
    use nova_types::{LabelSet, MetricName, Point, SeriesKey};
    use tempfile::tempdir;

    use super::most_counted;
    use crate::{Description, Engine, PreparedWrite};

    fn key(metric: &str, labels: impl IntoIterator<Item = (String, String)>) -> SeriesKey {
        let labels = LabelSet::new(labels).unwrap();
        SeriesKey::new(MetricName::new(metric).unwrap(), labels)
    }

    /// The longest series that is possible. No other has one of its values.
    fn longest(number: usize) -> SeriesKey {
        let label = |label: usize| (format!("{label:a>64}"), format!("{number:x>255}"));
        key(&"m".repeat(255), (0..32).map(label))
    }

    /// 20 labels with about 1,000 bytes, as programs in containers have. Two are different for each.
    fn container(number: usize) -> SeriesKey {
        let label = |label: usize| {
            let value = if label < 2 { number } else { 0 };
            (
                format!("container_label{label:02}"),
                format!("{value:x>33}"),
            )
        };
        key("container_cpu_usage_seconds", (0..20).map(label))
    }

    fn write(keys: impl IntoIterator<Item = SeriesKey>) -> PreparedWrite {
        PreparedWrite::batch(keys.into_iter().map(|key| (key, Point::new(1, 1.0)))).unwrap()
    }

    #[test]
    fn only_long_series_count_several_times() {
        let short = |labels: usize| {
            let label = |label| (format!("label{label}"), "a short value".to_owned());
            key("http_requests_total", (0..labels).map(label))
        };
        for labels in 0..=8 {
            assert_eq!(most_counted(&short(labels), &[]), 1, "{labels} labels");
        }
        assert_eq!(most_counted(&longest(1), &[]), 8);
        // It makes no difference where the labels are.
        let described: Vec<_> = longest(1)
            .labels
            .iter()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect();
        assert_eq!(most_counted(&key(&"m".repeat(255), []), &described), 8);

        let both = write([short(3), short(3), longest(1)]);
        assert_eq!(both.most_counted(), 10);
    }

    #[test]
    fn a_commit_counts_series_by_the_memory_that_they_take() {
        let directory = tempdir().unwrap();
        let engine = Engine::open(directory.path()).unwrap();
        let counted = |writes: Vec<PreparedWrite>| -> Vec<_> {
            let results = engine.commit(writes).unwrap();
            results.into_iter().map(Result::unwrap).collect()
        };
        let first = write([longest(1)]);
        assert_eq!(counted(vec![first, write([longest(1)])]), [8, 0]);
        assert_eq!(counted(vec![write([longest(1), key("cpu", [])])]), [1]);
        // The next one shares the names of its labels.
        assert_eq!(counted(vec![write([longest(2)])]), [7]);

        // Nobody knows before whether the values are shared.
        assert_eq!(most_counted(&container(0), &[]), 3);
        assert_eq!(counted(vec![write([container(0)])]), [3]);
        let more = (0..10).map(|part| write((1..=10).map(|number| container(10 * part + number))));
        assert_eq!(counted(more.collect()), [10; 10]);
    }

    #[test]
    fn labels_of_a_description_count() {
        let directory = tempdir().unwrap();
        let engine = Engine::open(directory.path()).unwrap();
        let describe = |series: &str, labels: Vec<(String, String)>| {
            let series: SeriesKey = series.parse().unwrap();
            let most = most_counted(&series, &labels);
            let description = Description {
                labels,
                ..Description::default()
            };
            engine.create_series(series.clone(), description).unwrap();
            (engine.counted(&series), most)
        };
        assert_eq!(describe("short", Vec::new()), (1, 1));
        let long = |number: usize| {
            (0..32).map(move |label| (format!("{label:a>64}"), format!("{number:x>255}")))
        };
        assert_eq!(describe("long", long(1).collect()), (14, 8));
        // It was counted when it was created, so its first point doesn't count.
        let point = write(["long".parse().unwrap()]);
        assert_eq!(engine.commit(vec![point]).unwrap().remove(0).unwrap(), 0);
    }
}
