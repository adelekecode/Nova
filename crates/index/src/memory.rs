//! Estimating how much memory an index uses.

use std::collections::HashMap;

use nova_types::SeriesKey;

use crate::{SeriesIndex, postings::Postings};

/// Allocators hand out memory in steps of about this many bytes.
const ALLOCATION_STEP: usize = 16;

impl SeriesIndex {
    /// Estimates the memory the index uses, in bytes.
    ///
    /// This adds up the sizes of all allocations, without the allocator's own overhead. It visits
    /// every series, so it is meant for periodic reports rather than for every write.
    #[must_use]
    pub fn memory_bytes(&self) -> usize {
        let series: usize = self.keys.values().map(|key| key_bytes(key)).sum();
        let metrics: usize = self
            .metrics
            .iter()
            .map(|(metric, postings)| entry_bytes(metric.as_str(), postings))
            .sum();
        let labels: usize = self
            .labels
            .iter()
            .map(|(name, label)| {
                let values = label.values.iter();
                entry_bytes(name, &label.series)
                    + table_bytes(&label.values)
                    + values
                        .map(|(value, postings)| entry_bytes(value, postings))
                        .sum::<usize>()
            })
            .sum();
        let tables = table_bytes(&self.ids)
            + table_bytes(&self.keys)
            + table_bytes(&self.metrics)
            + table_bytes(&self.labels);
        series + metrics + labels + tables
    }
}

/// A key as it is shared by both lookup tables, with its two reference counts.
fn key_bytes(key: &SeriesKey) -> usize {
    let labels = key.labels.iter();
    allocated(2 * size_of::<usize>() + size_of::<SeriesKey>())
        + allocated(key.metric.as_str().len())
        + allocated(labels.len() * size_of::<(String, String)>())
        + labels
            .map(|(name, value)| allocated(name.len()) + allocated(value.len()))
            .sum::<usize>()
}

/// What a table entry refers to, without the entry itself.
fn entry_bytes(name: &str, postings: &Postings) -> usize {
    allocated(name.len()) + allocated(postings.allocated_bytes())
}

/// Hash tables leave an eighth of their slots empty and keep a byte of metadata for each.
fn table_bytes<K, V>(table: &HashMap<K, V>) -> usize {
    allocated(table.capacity() * 8 / 7 * (size_of::<(K, V)>() + 1))
}

const fn allocated(bytes: usize) -> usize {
    bytes.next_multiple_of(ALLOCATION_STEP)
}

#[cfg(test)]
mod tests {
    use nova_types::{LabelSet, MetricName, SeriesKey};

    use crate::SeriesIndex;

    #[test]
    fn estimate_follows_the_contents() {
        let metric = MetricName::new("cpu").unwrap();
        let mut index = SeriesIndex::default();
        assert_eq!(index.memory_bytes(), 0);
        let mut ids = Vec::new();
        for host in 0..1000 {
            let labels = LabelSet::new([("host", format!("{host:0>200}"))]).unwrap();
            ids.push(
                index
                    .get_or_create(&SeriesKey::new(metric.clone(), labels))
                    .unwrap(),
            );
        }
        // Each value is stored in the series and in the index, next to at least two table entries.
        let full = index.memory_bytes();
        assert!((500_000..1_000_000).contains(&full), "{full}");

        for id in &ids[100..] {
            index.remove(*id);
        }
        index.compact();
        let compacted = index.memory_bytes();
        assert!(compacted < full / 5, "{compacted} of {full}");
    }
}
