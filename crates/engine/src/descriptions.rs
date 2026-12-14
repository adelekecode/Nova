//! What clients said about series: more labels to find them by, and how long to keep their points.
//!
//! Unlike the labels in a [`SeriesKey`], these don't distinguish one series from another. They belong to a
//! name even while there are no points under it.

use std::{
    borrow::Borrow,
    collections::{
        BTreeMap,
        Bound::{Excluded, Unbounded},
        HashMap, HashSet,
        hash_map::Entry,
    },
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard},
};

use nova_storage::{DescriptionFile, StorageError, StoredDescription, read_descriptions};
use nova_types::{
    InvalidLabels, LabelFilter, MAX_LABEL_NAME_BYTES, MAX_LABEL_VALUE_BYTES, MAX_LABELS, MatchKind,
    MetricName, Retention, Selector, SeriesKey,
};
use tracing::warn;

use crate::EngineError;

/// What a client said about one series.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Description {
    /// How long to keep its points. This comes before any [`RetentionRule`](crate::RetentionRule).
    pub retention: Option<Retention>,
    /// Labels to find it by. The names can be any text.
    pub labels: Vec<(String, String)>,
}

impl Description {
    fn validate(&self, series: &SeriesKey) -> Result<(), InvalidLabels> {
        let is_text = |text: &str, max_bytes| {
            !text.is_empty() && text.len() <= max_bytes && !text.chars().any(char::is_control)
        };
        if self.labels.len() > MAX_LABELS {
            return Err(InvalidLabels::TooMany);
        }
        let mut names = HashSet::new();
        for (name, value) in &self.labels {
            if !is_text(name, MAX_LABEL_NAME_BYTES) {
                return Err(InvalidLabels::Name);
            }
            if !is_text(value, MAX_LABEL_VALUE_BYTES) {
                return Err(InvalidLabels::Value);
            }
            if !names.insert(name) || series.labels.get(name).is_some() {
                return Err(InvalidLabels::Duplicate);
            }
        }
        Ok(())
    }

    pub(crate) fn label(&self, name: &str) -> Option<&str> {
        let mut labels = self.labels.iter();
        labels.find_map(|(found, value)| (found == name).then_some(value.as_str()))
    }
}

/// The descriptions of all series, and the file they are kept in.
#[derive(Debug)]
pub struct Descriptions {
    state: RwLock<State>,
    /// Locked before the state, and while descriptions are added. `None` if nothing can be added.
    file: Mutex<Option<DescriptionFile>>,
    /// Those that wait for the file.
    waiting: Mutex<Vec<Arc<Request>>>,
    max_series: usize,
    max_bytes: usize,
}

/// Series that one caller wants to describe, until somebody has the file and does it for all.
#[derive(Debug)]
struct Request {
    series: Mutex<Vec<(SeriesKey, Description)>>,
    results: Mutex<Option<Vec<Result<(), EngineError>>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Default)]
struct State {
    by_series: HashMap<Arc<SeriesKey>, Arc<Description>>,
    /// In order, like labels and their values, so that they can be listed in parts. Nothing is ever removed
    /// from these lists, so a position in one keeps its meaning.
    by_metric: BTreeMap<MetricName, Vec<Arc<SeriesKey>>>,
    by_label: BTreeMap<String, BTreeMap<String, Vec<Arc<SeriesKey>>>>,
    /// The shortest limit of any.
    shortest: Retention,
    /// Roughly how much memory all of them use.
    bytes: usize,
}

impl Descriptions {
    /// Reads the descriptions of a database. The limits apply to those that are added later.
    pub fn load(
        directory: &Path,
        max_series: usize,
        max_bytes: usize,
    ) -> Result<Self, EngineError> {
        let (file, stored, cut) = DescriptionFile::open(directory)?;
        if cut > 0 {
            warn!(
                bytes = cut,
                "removed the description of a series that was not stored completely"
            );
        }
        Ok(Self {
            state: RwLock::new(State::from_stored(stored)?),
            file: Mutex::new(Some(file)),
            waiting: Mutex::default(),
            max_series,
            max_bytes,
        })
    }

    /// Reads the descriptions of a closed database without changing anything. None can be added.
    pub fn load_unchangeable(directory: &Path) -> Result<Self, EngineError> {
        Ok(Self {
            state: RwLock::new(State::from_stored(read_descriptions(directory)?)?),
            file: Mutex::new(None),
            waiting: Mutex::default(),
            max_series: 0,
            max_bytes: 0,
        })
    }

    /// Describes series for the first time, on disk first. Returns what became of each, in order.
    ///
    /// Calls that wait for each other are stored together, because each time takes as long as the disk needs
    /// to synchronize.
    pub fn add(
        &self,
        series: Vec<(SeriesKey, Description)>,
        has_points: &dyn Fn(&SeriesKey) -> bool,
    ) -> Vec<Result<(), EngineError>> {
        let request = Arc::new(Request {
            series: Mutex::new(series),
            results: Mutex::default(),
        });
        lock(&self.waiting).push(Arc::clone(&request));
        let mut file = lock(&self.file);
        let results = lock(&request.results).take();
        if let Some(results) = results {
            return results;
        }
        // Nobody has taken this request yet, so it is among these.
        let requests = std::mem::take(&mut *lock(&self.waiting));
        let file = file.as_mut().expect("the database is open");
        self.store(file, &requests, has_points);
        let results = lock(&request.results).take();
        results.unwrap_or_default()
    }

    /// Carries out requests, and leaves the results in them.
    fn store(
        &self,
        file: &mut DescriptionFile,
        requests: &[Arc<Request>],
        has_points: &dyn Fn(&SeriesKey) -> bool,
    ) {
        let (count, mut bytes) = {
            let state = self.read();
            (state.by_series.len(), state.bytes)
        };
        let mut results = Vec::new();
        let mut accepted = Vec::new();
        let mut names = HashSet::new();
        let mut sizes = Vec::with_capacity(requests.len());
        for request in requests {
            let series = std::mem::take(&mut *lock(&request.series));
            sizes.push(series.len());
            for (series, description) in series {
                let result = if let Err(error) = description.validate(&series) {
                    Err(EngineError::InvalidDescription(error))
                } else if names.contains(&series)
                    || self.get(&series).is_some()
                    || has_points(&series)
                {
                    Err(EngineError::SeriesExists)
                } else if count + accepted.len() >= self.max_series || bytes >= self.max_bytes {
                    Err(EngineError::DescriptionLimit)
                } else {
                    bytes += memory_bytes(&series, &description);
                    names.insert(series.clone());
                    accepted.push((results.len(), series, description));
                    Ok(())
                };
                results.push(result);
            }
        }

        let stored = accepted.iter().map(|(_, series, description)| {
            let limit = description.retention;
            StoredDescription {
                series: series.to_string(),
                retention_ms: limit.map(|limit| limit.millis().map_or(0, std::num::NonZero::get)),
                labels: description.labels.clone(),
            }
        });
        let stored: Vec<_> = stored.collect();
        let mut accepted = accepted.into_iter();
        let mut next = 0;
        while next < stored.len() {
            match file.add(&stored[next..]) {
                Ok(count) => {
                    let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
                    for (_, series, description) in accepted.by_ref().take(count) {
                        state.insert(series, description);
                    }
                    next += count;
                }
                // This only says something about the first one.
                Err(StorageError::InvalidInput(_)) => {
                    if let Some((position, ..)) = accepted.next() {
                        results[position] = Err(EngineError::DescriptionLimit);
                    }
                    next += 1;
                }
                // The others would most likely fail too, and each would have to wait for the disk.
                Err(error) => {
                    let error = Arc::new(error);
                    for (position, ..) in accepted.by_ref() {
                        results[position] = Err(EngineError::NotCreated(Arc::clone(&error)));
                    }
                    break;
                }
            }
        }
        let mut results = results.into_iter();
        for (request, size) in requests.iter().zip(sizes) {
            *lock(&request.results) = Some(results.by_ref().take(size).collect());
        }
    }

    pub fn get(&self, series: &SeriesKey) -> Option<Arc<Description>> {
        self.read().by_series.get(series).cloned()
    }

    /// Returns how long to keep the points of a series, if a client said so.
    pub fn retention(&self, series: &SeriesKey) -> Option<Retention> {
        self.read().by_series.get(series)?.retention
    }

    pub fn shortest(&self) -> Retention {
        self.read().shortest
    }

    /// Estimates the memory that all descriptions use, in bytes.
    pub fn bytes(&self) -> usize {
        self.read().bytes
    }

    /// Returns how many described series have a label with a value.
    pub fn count_with_label(&self, name: &str, value: &str) -> usize {
        self.read().with_label(name, value).len()
    }

    /// Returns at most `count` of the described series that have a label with a value, without the first
    /// `skipped`. The order never changes.
    pub fn with_label(
        &self,
        name: &str,
        value: &str,
        skipped: usize,
        count: usize,
    ) -> Vec<Arc<SeriesKey>> {
        let state = self.read();
        let series = state.with_label(name, value).iter();
        series.skip(skipped).take(count).cloned().collect()
    }

    /// Returns whether a series satisfies all filters, with the labels of its key or its description.
    pub fn matches(&self, series: &SeriesKey, filters: &[LabelFilter]) -> bool {
        let description = self.get(series);
        filters.iter().all(|filter| {
            let described = || description.as_deref()?.label(&filter.name);
            filter.matches(series.labels.get(&filter.name).or_else(described))
        })
    }

    /// Returns up to `limit` metrics of described series in ascending order, starting after a name.
    pub fn metrics_after(&self, after: Option<&str>, limit: usize) -> Vec<String> {
        names_after(&self.read().by_metric, after, limit)
    }

    /// Returns up to `limit` names of labels of described series, like
    /// [`metrics_after`](Self::metrics_after).
    pub fn labels_after(&self, after: Option<&str>, limit: usize) -> Vec<String> {
        names_after(&self.read().by_label, after, limit)
    }

    /// Returns up to `limit` values of a label of described series, like
    /// [`metrics_after`](Self::metrics_after).
    pub fn values_after(&self, label: &str, after: Option<&str>, limit: usize) -> Vec<String> {
        let state = self.read();
        let values = state.by_label.get(label);
        values.map_or_else(Vec::new, |values| names_after(values, after, limit))
    }

    /// Returns up to `limit` described series, starting at a position. All that satisfy the selector are at
    /// some position, next to others.
    pub fn candidates(
        &self,
        selector: &Selector,
        position: usize,
        limit: usize,
    ) -> Vec<Arc<SeriesKey>> {
        let state = self.read();
        let mut conditions = selector.matchers.iter();
        // Always the first of them, so that every position is in the same list.
        let list = match conditions.find(|matcher| matcher.kind == MatchKind::Equal) {
            Some(matcher) => {
                let values = state.by_label.get(&matcher.name);
                values.and_then(|values| values.get(&matcher.value))
            }
            None => state.by_metric.get(&selector.metric),
        };
        let following = list.and_then(|list| list.get(position..));
        let following = following.unwrap_or_default();
        following[..limit.min(following.len())].to_vec()
    }

    fn read(&self) -> RwLockReadGuard<'_, State> {
        self.state.read().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Returns up to `limit` names in a map after one of them.
fn names_after<K: Borrow<str> + Ord, V>(
    names: &BTreeMap<K, V>,
    after: Option<&str>,
    limit: usize,
) -> Vec<String> {
    let after = after.map_or(Unbounded, Excluded);
    let following = names.range::<str, _>((after, Unbounded)).take(limit);
    following
        .map(|(name, _)| name.borrow().to_owned())
        .collect()
}

impl State {
    fn from_stored(stored: Vec<StoredDescription>) -> Result<Self, EngineError> {
        let mut state = Self::default();
        for stored in stored {
            let series = stored.series.parse().map_err(|error| {
                let message = format!("`{}` was stored, but {error}", stored.series);
                EngineError::StoredDescription(message)
            })?;
            let description = Description {
                retention: stored.retention_ms.map(Retention::from_millis),
                labels: stored.labels,
            };
            state.insert(series, description);
        }
        Ok(state)
    }

    fn with_label(&self, name: &str, value: &str) -> &[Arc<SeriesKey>] {
        let values = self.by_label.get(name);
        values
            .and_then(|values| values.get(value))
            .map_or(&[], Vec::as_slice)
    }

    /// Adds a description. If there is one for the series already, that stays.
    fn insert(&mut self, series: SeriesKey, description: Description) {
        let series = Arc::new(series);
        let Entry::Vacant(entry) = self.by_series.entry(Arc::clone(&series)) else {
            return;
        };
        self.bytes += memory_bytes(&series, &description);
        self.shortest = description
            .retention
            .map_or(self.shortest, |limit| limit.min(self.shortest));
        let same_metric = self.by_metric.entry(series.metric.clone());
        same_metric.or_default().push(Arc::clone(&series));
        // The index only knows the labels of series that have points.
        let described = description.labels.iter();
        let described = described.map(|(name, value)| (name.as_str(), value.as_str()));
        for (name, value) in series.labels.iter().chain(described) {
            let values = self.by_label.entry(name.to_owned()).or_default();
            let series = Arc::clone(&series);
            values.entry(value.to_owned()).or_default().push(series);
        }
        entry.insert(Arc::new(description));
    }
}

/// Estimates the memory that the description of a series takes, in bytes.
fn memory_bytes(series: &SeriesKey, description: &Description) -> usize {
    // The text of all labels exists twice: with the series or its description, and where series are found by
    // their labels. Every label also has an entry in a list there, and perhaps in a map.
    let length = |(name, value): (&str, &str)| name.len() + value.len();
    let in_key: usize = series.labels.iter().map(length).sum();
    let described = description.labels.iter();
    let described: usize = described.map(|(name, value)| length((name, value))).sum();
    let labels = series.labels.iter().count() + description.labels.len();
    series.to_string().len() + in_key + 2 * described + 250 * (1 + labels)
}

#[cfg(test)]
mod tests;
