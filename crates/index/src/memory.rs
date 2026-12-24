//! Estimating how much memory an index uses.

use std::collections::{BTreeMap, HashMap, HashSet};

use nova_types::{MetricName, SeriesId, SeriesKey};

use crate::{SeriesIndex, index::Label, postings::Postings};

/// Allocators hand out memory in steps of about this many bytes.
const ALLOCATION_STEP: usize = 16;
/// Even a tree with one entry has space for about this many.
const FIRST_TREE_ENTRIES: usize = 7;
/// The smallest allocation of a posting list.
const FIRST_POSTING_BYTES: usize = 4 * size_of::<SeriesId>();
/// The most that one series takes in the lookup tables, which have just grown or have only one entry.
const MOST_TABLE_BYTES: usize = 128;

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

    /// Estimates the memory that one series uses, in bytes, or returns `None` if it isn't in the index.
    ///
    /// What several series have in common, such as the name of their metric, is divided among them, so that all
    /// series together use about as much as the index does.
    #[must_use]
    pub fn series_bytes(&self, key: &SeriesKey) -> Option<usize> {
        self.ids.get(key)?;
        let share = |entry: usize, name: &str, postings: &Postings| {
            (entry + entry_bytes(name, postings)) / postings.live().max(1)
        };
        let metric = self.metrics.get(&key.metric).map_or(0, |postings| {
            let entry = tree_entry_bytes::<MetricName, Postings>();
            share(entry, key.metric.as_str(), postings)
        });
        let labels = key.labels.iter().filter_map(|(name, value)| {
            let label = self.labels.get(name)?;
            let postings = label.values.get(value)?;
            let entry = tree_entry_bytes::<String, Label>();
            Some(
                share(entry, name, &label.series)
                    + share(tree_entry_bytes::<String, Postings>(), value, postings),
            )
        });
        let tables = (table_bytes(&self.ids) + table_bytes(&self.keys)) / self.len();
        Some(key_bytes(key) + tables + metric + labels.sum::<usize>())
    }

    /// Works out how much [`SeriesIndex::approximate_bytes`] grows if those of some series are added that don't exist
    /// yet. They can occur several times.
    #[must_use]
    pub fn growth_bytes_of_all<'a>(&self, keys: impl IntoIterator<Item = &'a SeriesKey>) -> usize {
        let is_new = |key: &&SeriesKey| !self.ids.contains_key(*key);
        let new: HashSet<_> = keys.into_iter().filter(is_new).collect();
        // How many series each posting list gets, and which values each label name gets that it doesn't have.
        let mut metrics: HashMap<&MetricName, usize> = HashMap::new();
        let mut names: HashMap<&str, usize> = HashMap::new();
        let mut values: HashMap<(&str, &str), usize> = HashMap::new();
        let mut bytes = 0;
        for key in &new {
            bytes += key_bytes(key);
            *metrics.entry(&key.metric).or_default() += 1;
            for (name, value) in key.labels.iter() {
                *names.entry(name).or_default() += 1;
                *values.entry((name, value)).or_default() += 1;
            }
        }
        let empty = Postings::default();
        let mut new_metrics = 0;
        for (metric, added) in metrics {
            let postings = self.metrics.get(metric).unwrap_or_else(|| {
                new_metrics += 1;
                bytes += text_bytes(metric.as_str());
                &empty
            });
            bytes += list_growth(postings, added);
        }
        let mut new_names = 0;
        let mut new_values: HashMap<&str, usize> = HashMap::new();
        for (name, added) in names {
            let postings = self.labels.get(name).map_or_else(
                || {
                    new_names += 1;
                    bytes += text_bytes(name);
                    &empty
                },
                |label| &label.series,
            );
            bytes += list_growth(postings, added);
        }
        for ((name, value), added) in values {
            let label = self.labels.get(name);
            let postings = label
                .and_then(|label| label.values.get(value))
                .unwrap_or_else(|| {
                    *new_values.entry(name).or_default() += 1;
                    bytes += text_bytes(value);
                    &empty
                });
            bytes += list_growth(postings, added);
        }
        for (name, added) in new_values {
            let values = self.labels.get(name).map_or(0, |label| label.values.len());
            bytes += (tree_entries(values + added) - tree_entries(values))
                * tree_entry_bytes::<String, Postings>();
        }
        bytes
            + table_growth(&self.ids, new.len())
            + table_growth(&self.keys, new.len())
            + tree_growth(&self.metrics, new_metrics)
            + tree_growth(&self.labels, new_names)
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

/// What sharing text or labels takes next to them: two reference counts.
const SHARED_BYTES: usize = 2 * size_of::<usize>();

/// Estimates the memory of a key, in bytes, as it is shared by both lookup tables with its two reference counts.
#[must_use]
pub fn key_bytes(key: &SeriesKey) -> usize {
    let labels = key.labels.iter();
    allocated(2 * size_of::<usize>() + size_of::<SeriesKey>())
        + allocated(SHARED_BYTES + key.metric.as_str().len())
        + allocated(SHARED_BYTES + labels.len() * size_of::<(String, String)>())
        + labels
            .map(|(name, value)| allocated(name.len()) + allocated(value.len()))
            .sum::<usize>()
}

/// Estimates the most memory that a new series can take, in bytes, with labels that it has next to those in its key.
///
/// [`SeriesIndex::series_bytes`] is as much if no other series has one of its labels, and otherwise less.
#[must_use]
pub fn most_series_bytes(key: &SeriesKey, more_labels: &[(String, String)]) -> usize {
    // Text is stored with the series, and where series are found by it.
    let entry = |bytes: usize, name: &str| bytes + 2 * allocated(name.len()) + FIRST_POSTING_BYTES;
    let per_label = size_of::<(String, String)>()
        + tree_entry_bytes::<String, Label>()
        + tree_entry_bytes::<String, Postings>();
    let label = |(name, value)| entry(per_label, name) + entry(0, value);
    let more_labels = more_labels
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()));
    allocated(2 * size_of::<usize>() + size_of::<SeriesKey>())
        // The text of the metric name and the labels are each shared.
        + 2 * allocated(SHARED_BYTES)
        + MOST_TABLE_BYTES
        + entry(
            tree_entry_bytes::<MetricName, Postings>(),
            key.metric.as_str(),
        )
        + key
            .labels
            .iter()
            .chain(more_labels)
            .map(label)
            .sum::<usize>()
}

/// What a table entry refers to, without the entry itself.
fn entry_bytes(name: &str, postings: &Postings) -> usize {
    text_bytes(name) + list_bytes(postings)
}

/// What the text of a name or value takes.
pub(crate) const fn text_bytes(text: &str) -> usize {
    allocated(text.len())
}

/// What a posting list grows by when this many series are added.
fn list_growth(postings: &Postings, added: usize) -> usize {
    allocated(postings.allocated_bytes_after(added)) - list_bytes(postings)
}

/// What a posting list takes now, which grows only when its capacity does.
pub(crate) const fn list_bytes(postings: &Postings) -> usize {
    allocated(postings.allocated_bytes())
}

/// Hash tables leave an eighth of their slots empty and keep a byte of metadata for each.
fn table_bytes<K, V, S>(table: &HashMap<K, V, S>) -> usize {
    slot_bytes::<K, V>(table.capacity() * 8 / 7)
}

const fn slot_bytes<K, V>(slots: usize) -> usize {
    allocated(slots * (size_of::<(K, V)>() + 1))
}

/// Returns the most that a table can grow by when a number of entries are added.
fn table_growth<K, V, S>(table: &HashMap<K, V, S>, added: usize) -> usize {
    let len = table.len() + added;
    if len <= table.capacity() {
        return 0;
    }
    // The number of slots is always a power of two.
    let slots = (len * 8 / 7 + 1).next_power_of_two().max(4);
    slot_bytes::<K, V>(slots).saturating_sub(table_bytes(table))
}

fn tree_growth<K, V>(tree: &BTreeMap<K, V>, added: usize) -> usize {
    (tree_entries(tree.len() + added) - tree_entries(tree.len())) * tree_entry_bytes::<K, V>()
}

/// Nodes of a tree are partly empty, and the nodes above them take a little space too.
pub(crate) fn tree_bytes<K, V>(tree: &BTreeMap<K, V>) -> usize {
    tree_entries(tree.len()) * tree_entry_bytes::<K, V>()
}

/// Returns how many entries a tree has space for, apart from what is empty in every tree.
fn tree_entries(used: usize) -> usize {
    if used == 0 {
        0
    } else {
        used.max(FIRST_TREE_ENTRIES)
    }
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

    use super::most_series_bytes;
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

    /// Adds more and more series at once, some of which exist, until every table has grown several times.
    #[test]
    fn the_growth_is_known_before_series_are_added() {
        let key = |number: usize| {
            let metric = MetricName::new(format!("metric-{}", number / 40)).unwrap();
            let labels = [
                ("host".to_owned(), format!("web-{number:05}")),
                ("region".to_owned(), format!("region-{}", number % 9)),
                (
                    format!("label_{}", number / 60),
                    "x".repeat(number % 50 + 1),
                ),
            ];
            SeriesKey::new(metric, LabelSet::new(labels).unwrap())
        };
        let mut index = SeriesIndex::default();
        let mut next = 0;
        for added in (1..60).chain([1; 30]) {
            let keys: Vec<_> = (next.max(5) - 5..next + added).map(key).collect();
            let before = index.approximate_bytes();
            let expected = index.growth_bytes_of_all(keys.iter().chain(&keys));
            for key in &keys {
                index.get_or_create(key).unwrap();
            }
            let growth = index.approximate_bytes() - before;
            // Without other series, all of these look like the first ones with their labels.
            let most = if next == 0 { 10 * growth } else { 4 * growth };
            assert!(
                (growth..=most).contains(&expected),
                "{expected} for {growth} at {next}"
            );
            assert_eq!(index.growth_bytes_of_all(&keys), 0);
            next += added;
        }
    }

    #[test]
    fn the_memory_of_all_series_adds_up_to_that_of_the_index() {
        let metric = |name: &str| MetricName::new(name).unwrap();
        let mut index = SeriesIndex::default();
        let mut keys = Vec::new();
        for series in 0..5_000 {
            let labels = LabelSet::new([
                ("host", format!("web-{}", series / 10)),
                ("pod", series.to_string()),
            ]);
            keys.push(SeriesKey::new(metric("cpu"), labels.unwrap()));
            index.get_or_create(&keys[series]).unwrap();
        }
        let bytes = |index: &SeriesIndex, key| index.series_bytes(key).unwrap();
        let sum: usize = keys.iter().map(|key| bytes(&index, key)).sum();
        let exact = index.memory_bytes();
        assert!(
            (exact * 9 / 10..=exact * 11 / 10).contains(&sum),
            "{sum} of {exact}"
        );

        // A value that no other series has costs more than one that is shared.
        let labels = |host| LabelSet::new([("host", host), ("pod", "x")]).unwrap();
        let (shared, alone) = (labels("web-1"), labels("alone"));
        let [shared, alone] = [shared, alone].map(|labels| SeriesKey::new(metric("cpu"), labels));
        assert_eq!(index.series_bytes(&shared), None);
        index.get_or_create(&shared).unwrap();
        index.get_or_create(&alone).unwrap();
        assert!(bytes(&index, &alone) > bytes(&index, &shared) + 50);
    }

    #[test]
    fn no_new_series_takes_more_than_the_most() {
        let mut index = SeriesIndex::default();
        for series in 0..3_000_usize {
            // Some labels are in many series, and some only in one.
            let labels = (0..series % 24).map(|label| {
                let name = format!("n{label:n>0$}", 1 + series * 7 % 63);
                let value = if label % 3 == 0 { series } else { label };
                (name, format!("{value:v>0$}", 1 + series * 11 % 255))
            });
            let metric =
                MetricName::new(format!("m{:m>1$}", series / 5, 1 + series % 250)).unwrap();
            let key = SeriesKey::new(metric, LabelSet::new(labels).unwrap());
            index.get_or_create(&key).unwrap();
            let (bytes, most) = (
                index.series_bytes(&key).unwrap(),
                most_series_bytes(&key, &[]),
            );
            assert!(bytes <= most, "{bytes} of {most} for {key}");
            assert!(series > 0 || bytes > most / 2, "{bytes} of {most}");
        }
    }

    fn check(index: &SeriesIndex) {
        let (exact, estimate) = (index.memory_bytes(), index.approximate_bytes());
        assert!(
            (exact * 3 / 4..=exact * 3 / 2).contains(&estimate),
            "{estimate} of {exact} for {} series",
            index.len()
        );
    }

    #[test]
    fn running_estimate_includes_new_names_of_labels() {
        for values in [1, 3, 20] {
            let mut index = SeriesIndex::default();
            for series in 0..2_000 {
                let name = |label: usize| format!("label_{}_{label}", series / values);
                let labels = (0..16).map(|label| (name(label), series.to_string()));
                let labels = LabelSet::new(labels).unwrap();
                let key = SeriesKey::new(MetricName::new("cpu").unwrap(), labels);
                index.get_or_create(&key).unwrap();
            }
            check(&index);
        }
    }

    /// The running estimate is the exact sum after every change, so series that come and go never make it drift, and
    /// compacting leaves it where it would be with only the series that are left.
    #[test]
    fn running_estimate_is_exact_while_series_come_and_go() {
        let key = |number: usize| {
            let metric = MetricName::new(format!("metric-{}", number % 3)).unwrap();
            let labels = LabelSet::new([
                ("host", format!("web-{}", number % 50)),
                ("pod", number.to_string()),
            ])
            .unwrap();
            SeriesKey::new(metric, labels)
        };
        let mut index = SeriesIndex::default();
        let mut live = std::collections::VecDeque::new();
        for number in 0..5_000 {
            live.push_back(index.get_or_create(&key(number)).unwrap());
            if live.len() > 100 {
                index.remove(live.pop_front().unwrap());
            }
            assert_eq!(
                index.approximate_bytes(),
                index.memory_bytes(),
                "after series {number}"
            );
        }
        index.compact();
        assert_eq!(index.approximate_bytes(), index.memory_bytes());
        let mut fresh = SeriesIndex::default();
        for &id in &live {
            fresh.share(index.key(id).unwrap().clone());
        }
        assert!(index.approximate_bytes() <= fresh.approximate_bytes() * 2);
    }

    #[test]
    fn running_estimate_stays_close_to_the_exact_sum() {
        let mut index = SeriesIndex::default();
        let mut ids = Vec::new();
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
