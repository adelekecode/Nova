//! The in-memory index: which series exist, and which of them have each label.

use std::{
    collections::{BTreeMap, HashMap},
    hash::{BuildHasher, Hash},
    sync::Arc,
};

use nova_types::{IdMap, MetricName, SeriesId, SeriesKey, SeriesText, ShareKeys};

use crate::{IndexError, memory, postings::Postings};

/// Removed series that are always tolerated before [`SeriesIndex::remove`] compacts.
const MIN_TOMBSTONES: usize = 1024;

/// How many series an index accepts. Removed series do not count.
///
/// The limits do not consider the size of labels. A series with the most and longest labels takes
/// more than 10 KiB, so [`SeriesIndex::approximate_bytes`] should be limited as well.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IndexLimits {
    /// Series in total.
    pub series: usize,
    /// Series with the same metric name.
    pub series_per_metric: usize,
    /// Distinct values of one label name, across all metrics. This is what stops a label that
    /// holds something unique, such as a request identifier.
    pub values_per_label: usize,
}

impl IndexLimits {
    /// No limits, for loading series that were accepted before.
    pub const NONE: Self = Self {
        series: usize::MAX,
        series_per_metric: usize::MAX,
        values_per_label: usize::MAX,
    };
}

impl Default for IndexLimits {
    /// One million series, with at most 100,000 for one metric and 100,000 values for one label.
    fn default() -> Self {
        Self {
            series: 1_000_000,
            series_per_metric: 100_000,
            values_per_label: 100_000,
        }
    }
}

/// Assigns identifiers to series and finds series by metric name and labels.
///
/// # Identifiers
///
/// An identifier always means the same series. It is never used for another one, not even after
/// the series is removed. Creating a removed series again gives it a new identifier.
///
/// This only holds for one index. The next start creates a new one with other identifiers, so nothing that is
/// stored or sent may refer to them.
#[derive(Debug, Default)]
pub struct SeriesIndex {
    pub(crate) limits: IndexLimits,
    /// Higher than every identifier ever assigned.
    pub(crate) next_id: u64,
    pub(crate) ids: HashMap<Arc<SeriesKey>, SeriesId>,
    pub(crate) keys: IdMap<Arc<SeriesKey>>,
    /// In order, like all names below, so that they can be listed in parts.
    pub(crate) metrics: BTreeMap<MetricName, Postings>,
    /// Number of metrics that some live series has.
    pub(crate) live_metrics: usize,
    pub(crate) labels: BTreeMap<String, Label>,
    /// Removed series that may still be in posting lists.
    pub(crate) tombstones: usize,
    /// Estimated size of everything the tables above refer to, without the tables themselves.
    pub(crate) content_bytes: usize,
}

/// The series that have one label name.
#[derive(Debug, Default)]
pub struct Label {
    /// Series that have the label, whatever its value.
    pub series: Postings,
    /// Series by the label's value.
    pub values: BTreeMap<String, Postings>,
    /// Number of values that some live series has.
    pub live_values: usize,
}

impl SeriesIndex {
    /// Creates an empty index.
    #[must_use]
    pub fn new(limits: IndexLimits) -> Self {
        Self {
            limits,
            ..Self::default()
        }
    }

    /// Replaces the limits. Series that already exist are kept, even beyond the new limits.
    pub const fn set_limits(&mut self, limits: IndexLimits) {
        self.limits = limits;
    }

    /// Returns the identifier of a series, creating the series if it does not exist.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::SeriesLimit`], [`IndexError::MetricSeriesLimit`], or
    /// [`IndexError::LabelValuesLimit`] if creating the series would exceed a limit. The index is
    /// then unchanged.
    pub fn get_or_create(&mut self, key: &SeriesKey) -> Result<SeriesId, IndexError> {
        if let Some(id) = self.id(key) {
            return Ok(id);
        }
        self.check_limits(key)?;
        let id = SeriesId(self.next_id);
        self.insert(key.clone());
        Ok(id)
    }

    /// Returns a series in the form that the index keeps, creating it if it does not exist. Whoever keeps it as well
    /// only needs the memory of a pointer for it.
    ///
    /// This ignores the limits, since it is meant for series that were accepted before.
    pub fn share(&mut self, key: SeriesKey) -> Arc<SeriesKey> {
        if let Some((known, _)) = self.ids.get_key_value(&key) {
            return Arc::clone(known);
        }
        self.insert(key)
    }

    /// Returns the identifier of a series.
    #[must_use]
    pub fn id(&self, key: &SeriesKey) -> Option<SeriesId> {
        self.ids.get(key).copied()
    }

    /// Returns the identifier that the next new series gets. All others have lower ones.
    #[must_use]
    pub const fn next_id(&self) -> SeriesId {
        SeriesId(self.next_id)
    }

    /// Returns the series with an identifier, unless it was removed.
    #[must_use]
    pub fn key(&self, id: SeriesId) -> Option<&SeriesKey> {
        self.keys.get(&id).map(Arc::as_ref)
    }

    /// Returns the series with an identifier in a form that is cheap to keep, unless it was removed.
    #[must_use]
    pub fn shared_key(&self, id: SeriesId) -> Option<Arc<SeriesKey>> {
        self.keys.get(&id).cloned()
    }

    /// Removes a series and returns whether it existed. It no longer matches any selector.
    ///
    /// Posting lists keep a tombstone until the index is compacted. That happens on its own once
    /// tombstones number more than 1,024 and outnumber the remaining series, so they cannot use
    /// unbounded memory.
    pub fn remove(&mut self, id: SeriesId) -> bool {
        let Some(key) = self.keys.remove(&id) else {
            return false;
        };
        self.ids.remove(&key);
        self.content_bytes = self.content_bytes.saturating_sub(memory::key_bytes(&key));
        if let Some(postings) = self.metrics.get_mut(&key.metric) {
            postings.remove_one();
            if postings.live() == 0 {
                self.live_metrics -= 1;
            }
        }
        for (name, value) in key.labels.iter() {
            if let Some(label) = self.labels.get_mut(name) {
                label.remove_one(value);
            }
        }
        self.tombstones += 1;
        if self.tombstones > self.len().max(MIN_TOMBSTONES) {
            self.compact();
        }
        true
    }

    /// Drops all tombstones and releases most unused memory. Identifiers do not change.
    pub fn compact(&mut self) {
        let is_live = |id: &SeriesId| self.keys.contains_key(id);
        self.metrics.retain(|_, postings| postings.compact(is_live));
        self.labels.retain(|_, label| label.compact(is_live));
        shrink(&mut self.ids);
        shrink(&mut self.keys);
        self.tombstones = 0;
        self.recount_bytes();
    }

    /// Returns the number of series, not counting removed ones.
    #[must_use]
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// Returns whether there are no series.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Returns the number of removed series that were not compacted away yet.
    #[must_use]
    pub const fn tombstones(&self) -> usize {
        self.tombstones
    }

    /// Returns whether removed series take a part of the memory that compacting would give back, about an eighth of
    /// the series. Compacting visits every series, so this keeps it to once per that many removals.
    #[must_use]
    pub fn is_worth_compacting(&self) -> bool {
        self.tombstones > 0 && self.tombstones >= self.len() / 8
    }

    /// Adds a series that does not exist yet, under the next identifier.
    fn insert(&mut self, key: SeriesKey) -> Arc<SeriesKey> {
        let id = SeriesId(self.next_id);
        self.next_id += 1;
        // What each list and tree takes after the series is added, less what it took before, so that removing the
        // series and compacting gives back exactly what was counted.
        let mut bytes = memory::key_bytes(&key);
        if !self.metrics.contains_key(&key.metric) {
            bytes += memory::text_bytes(key.metric.as_str());
        }
        let postings = self.metrics.entry(key.metric.clone()).or_default();
        let before = memory::list_bytes(postings);
        postings.push(id);
        bytes += memory::list_bytes(postings) - before;
        if postings.live() == 1 {
            self.live_metrics += 1;
        }
        for (name, value) in key.labels.iter() {
            if !self.labels.contains_key(name) {
                bytes += memory::text_bytes(name);
            }
            let label = self.labels.entry(name.to_owned()).or_default();
            bytes += label.push(value, id);
        }
        self.content_bytes += bytes;
        let key = Arc::new(key);
        self.ids.insert(Arc::clone(&key), id);
        self.keys.insert(id, Arc::clone(&key));
        key
    }

    fn check_limits(&self, key: &SeriesKey) -> Result<(), IndexError> {
        let limits = self.limits;
        if self.len() >= limits.series {
            return Err(IndexError::SeriesLimit {
                limit: limits.series,
            });
        }
        let same_metric = self.metrics.get(&key.metric).map_or(0, Postings::live);
        if same_metric >= limits.series_per_metric {
            return Err(IndexError::MetricSeriesLimit {
                metric: key.metric.clone(),
                limit: limits.series_per_metric,
            });
        }
        for (name, value) in key.labels.iter() {
            let label = self.labels.get(name);
            let is_known = label.is_some_and(|label| label.has_live(value));
            let values = label.map_or(0, |label| label.live_values);
            if !is_known && values >= limits.values_per_label {
                return Err(IndexError::LabelValuesLimit {
                    label: name.to_owned(),
                    limit: limits.values_per_label,
                });
            }
        }
        Ok(())
    }
}

/// Releases memory of a table if most of it is unused.
///
/// Every entry has to be hashed again for this, which would take up to half of the time of a compaction. If
/// new series replace those that were removed, the table would only have to grow again.
impl ShareKeys for SeriesIndex {
    /// Finds a known series by its text, so that no key is made for it.
    fn known(&mut self, text: &dyn SeriesText) -> Option<Arc<SeriesKey>> {
        self.ids
            .get_key_value(text)
            .map(|(known, _)| Arc::clone(known))
    }

    fn share(&mut self, key: SeriesKey) -> Arc<SeriesKey> {
        Self::share(self, key)
    }

    fn knows_none(&self) -> bool {
        self.ids.is_empty()
    }

    /// The first segment that a start reads has only new series, so the tables get their room at once instead of
    /// growing to it, and end as large as growing would make them. Room that can't be had is left to growing.
    fn reserve(&mut self, series: usize) {
        let _ = self.ids.try_reserve(series);
        let _ = self.keys.try_reserve(series);
    }
}

fn shrink<K: Eq + Hash, V, S: BuildHasher>(table: &mut HashMap<K, V, S>) {
    table.shrink_to(4 * table.len());
}

impl Label {
    /// Adds a series with this label, and returns how much more memory the label takes now.
    fn push(&mut self, value: &str, id: SeriesId) -> usize {
        let before = memory::list_bytes(&self.series) + memory::tree_bytes(&self.values);
        self.series.push(id);
        let is_new = !self.values.contains_key(value);
        let postings = self.values.entry(value.to_owned()).or_default();
        let list_before = memory::list_bytes(postings);
        postings.push(id);
        let mut bytes = memory::list_bytes(postings) - list_before;
        if is_new {
            bytes += memory::text_bytes(value);
        }
        if postings.live() == 1 {
            self.live_values += 1;
        }
        bytes + memory::list_bytes(&self.series) + memory::tree_bytes(&self.values) - before
    }

    fn remove_one(&mut self, value: &str) {
        self.series.remove_one();
        if let Some(postings) = self.values.get_mut(value) {
            postings.remove_one();
            if postings.live() == 0 {
                self.live_values -= 1;
            }
        }
    }

    fn has_live(&self, value: &str) -> bool {
        self.values
            .get(value)
            .is_some_and(|postings| postings.live() > 0)
    }

    fn compact(&mut self, is_live: impl Fn(&SeriesId) -> bool + Copy) -> bool {
        self.values.retain(|_, postings| postings.compact(is_live));
        self.series.compact(is_live)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use nova_types::{LabelSet, MetricName, SeriesKey, ShareKeys};

    use super::{IndexLimits, MIN_TOMBSTONES, SeriesIndex};

    /// Room made at once for the series of a segment ends as large as growing to them makes it.
    #[test]
    fn room_made_at_once_is_what_growing_gives() {
        for count in [1, 7, 1_000, 10_000] {
            let mut grown = SeriesIndex::new(IndexLimits::NONE);
            let mut reserved = SeriesIndex::new(IndexLimits::NONE);
            assert!(reserved.knows_none());
            reserved.reserve(count);
            for host in 0..count {
                grown.share(key(host));
                ShareKeys::share(&mut reserved, key(host));
            }
            assert!(!reserved.knows_none());
            assert_eq!(reserved.ids.capacity(), grown.ids.capacity(), "{count}");
            assert_eq!(reserved.keys.capacity(), grown.keys.capacity(), "{count}");
        }
    }

    fn key(host: usize) -> SeriesKey {
        let labels = LabelSet::new([("host", format!("web-{host}"))]).unwrap();
        SeriesKey::new(MetricName::new("cpu").unwrap(), labels)
    }

    #[test]
    fn tombstones_stay_bounded_while_series_come_and_go() {
        let mut index = SeriesIndex::new(IndexLimits::default());
        let kept = index.get_or_create(&key(0)).unwrap();
        let mut compactions = 0;
        for host in 1..=3 * MIN_TOMBSTONES {
            let id = index.get_or_create(&key(host)).unwrap();
            assert!(index.remove(id));
            assert!(index.tombstones() <= MIN_TOMBSTONES);
            assert!(index.labels["host"].values.len() <= MIN_TOMBSTONES + 1);
            compactions += usize::from(index.tombstones() == 0);
        }
        assert_eq!(compactions, 2);
        assert_eq!(index.key(kept), Some(&key(0)));
    }

    #[test]
    fn tables_shrink_once_most_of_them_is_unused() {
        let mut index = SeriesIndex::new(IndexLimits::default());
        let ids: Vec<_> = (0..10_000)
            .map(|host| index.get_or_create(&key(host)).unwrap())
            .collect();
        for id in &ids[6000..] {
            index.remove(*id);
        }
        index.compact();
        // One that just fits would have 7,168.
        assert!(index.ids.capacity() > 8000);
        for id in &ids[100..6000] {
            index.remove(*id);
        }
        index.compact();
        for capacity in [index.ids.capacity(), index.keys.capacity()] {
            assert!((100..1000).contains(&capacity), "{capacity}");
        }
    }

    #[test]
    fn a_shared_series_is_the_one_in_the_index() {
        // As for everything that was accepted before, the limits don't matter.
        let mut index = SeriesIndex::new(IndexLimits {
            series: 1,
            ..IndexLimits::default()
        });
        let known = index.get_or_create(&key(0)).unwrap();
        let shared = [
            index.share(key(0)),
            index.share(key(1)),
            index.share(key(1)),
        ];
        assert_eq!(index.len(), 2);
        assert_eq!(index.id(&key(0)), Some(known));
        for (shared, number) in shared.iter().zip([0, 1, 1]) {
            let id = index.id(&key(number)).unwrap();
            assert!(Arc::ptr_eq(shared, &index.shared_key(id).unwrap()));
            assert_eq!(**shared, key(number));
        }
        let mut other = SeriesIndex::new(IndexLimits::default());
        for number in 0..2 {
            other.get_or_create(&key(number)).unwrap();
        }
        assert_eq!(index.approximate_bytes(), other.approximate_bytes());
    }

    #[test]
    fn compaction_leaves_nothing_behind() {
        let mut index = SeriesIndex::new(IndexLimits::default());
        let id = index.get_or_create(&key(1)).unwrap();
        index.remove(id);
        assert_eq!((index.tombstones(), index.labels.len()), (1, 1));

        index.compact();

        assert_eq!(index.tombstones(), 0);
        assert!(index.is_empty() && index.metrics.is_empty() && index.labels.is_empty());
        assert_eq!(index.memory_bytes(), 0);
        assert!(!index.remove(id));
        assert!(index.get_or_create(&key(1)).unwrap() > id);
    }
}
