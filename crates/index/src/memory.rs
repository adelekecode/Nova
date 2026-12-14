//! Estimating how much memory an index uses.

use std::collections::{BTreeMap, HashMap};

use nova_types::{SeriesId, SeriesKey};

use crate::{SeriesIndex, postings::Postings};

/// Allocators hand out memory in steps of about this many bytes.
const ALLOCATION_STEP: usize = 16;
/// What one more series adds to a posting list, with the unused space of a growing list.
const POSTING_BYTES: usize = 2 * size_of::<SeriesId>();
/// Even a tree with one entry has space for about this many.
const FIRST_TREE_ENTRIES: usize = 7;
/// The smallest allocation of a posting list.
const FIRST_POSTING_BYTES: usize = 4 * size_of::<SeriesId>();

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
                    + tree_bytes(&label.values)
                    + values
                        .map(|(value, postings)| entry_bytes(value, postings))
                        .sum::<usize>()
            })
            .sum();
        series + metrics + labels + self.own_table_bytes()
    }

    /// Estimates the memory the index uses, in bytes, without visiting every series.
    ///
    /// This is less exact than [`SeriesIndex::memory_bytes`], but fast enough for every write.
    #[must_use]
    pub fn approximate_bytes(&self) -> usize {
        self.content_bytes + self.own_table_bytes()
    }

    /// Estimates what adding a series does to `content_bytes`.
    pub(crate) fn growth_bytes(&self, key: &SeriesKey) -> usize {
        let metric = if self.metrics.contains_key(&key.metric) {
            POSTING_BYTES
        } else {
            allocated(key.metric.as_str().len()) + FIRST_POSTING_BYTES
        };
        let labels = key.labels.iter().map(|(name, value)| {
            let label = self.labels.get(name);
            let name_bytes = label.map_or(allocated(name.len()), |_| 0);
            let value_bytes = if label.is_some_and(|label| label.values.contains_key(value)) {
                POSTING_BYTES
            } else {
                tree_entry_bytes::<String, Postings>()
                    + allocated(value.len())
                    + FIRST_POSTING_BYTES
            };
            name_bytes + POSTING_BYTES + value_bytes
        });
        key_bytes(key) + metric + labels.sum::<usize>()
    }

    /// Replaces the running estimate with an exact sum.
    pub(crate) fn recount_bytes(&mut self) {
        self.content_bytes = self.memory_bytes() - self.own_table_bytes();
    }

    fn own_table_bytes(&self) -> usize {
        table_bytes(&self.ids)
            + table_bytes(&self.keys)
            + tree_bytes(&self.metrics)
            + tree_bytes(&self.labels)
    }
}

/// A key as it is shared by both lookup tables, with its two reference counts.
pub fn key_bytes(key: &SeriesKey) -> usize {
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

/// Nodes of a tree are partly empty, and the nodes above them take a little space too.
fn tree_bytes<K, V>(tree: &BTreeMap<K, V>) -> usize {
    let entries = if tree.is_empty() {
        0
    } else {
        tree.len().max(FIRST_TREE_ENTRIES)
    };
    entries * tree_entry_bytes::<K, V>()
}

const fn tree_entry_bytes<K, V>() -> usize {
    size_of::<(K, V)>() * 8 / 5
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

    #[test]
    fn running_estimate_stays_close_to_the_exact_sum() {
        let mut index = SeriesIndex::default();
        let mut ids = Vec::new();
        let check = |index: &SeriesIndex| {
            let (exact, estimate) = (index.memory_bytes(), index.approximate_bytes());
            assert!(
                (exact * 3 / 4..=exact * 3 / 2).contains(&estimate),
                "{estimate} of {exact} for {} series",
                index.len()
            );
        };
        for series in 0..20_000 {
            let metric = MetricName::new(format!("metric-{}", series % 7)).unwrap();
            let labels = LabelSet::new([
                ("host", format!("web-{}", series / 10)),
                ("pod", series.to_string()),
                ("region", format!("eu-{}", series % 3)),
            ])
            .unwrap();
            ids.push(
                index
                    .get_or_create(&SeriesKey::new(metric, labels))
                    .unwrap(),
            );
            if series % 997 == 996 {
                check(&index);
            }
        }
        for id in &ids[1_000..] {
            index.remove(*id);
        }
        index.compact();
        check(&index);
    }
}
