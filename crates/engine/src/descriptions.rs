//! What clients said about series: more labels to find them by, and how long to keep their points.
//!
//! Unlike the labels in a [`SeriesKey`], these don't distinguish one series from another. They belong to a
//! name even while there are no points under it.

use std::{
    borrow::Borrow,
    cell::OnceCell,
    collections::{
        BTreeMap,
        Bound::{Excluded, Unbounded},
        HashMap, HashSet,
        hash_map::Entry,
    },
    ops::Range,
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard},
};

use nova_storage::{DescriptionFile, StorageError, StoredDescription, read_descriptions};
use nova_types::{
    Counted, InvalidLabels, LabelFilter, MAX_LABELS, MAX_WRITTEN_SERIES_BYTES, MatchKind,
    MetricName, NameKind, RESERVED_LABEL, Retention, STORED_LABEL_BYTES, Selector, SeriesKey,
};
use tracing::warn;

use crate::{EngineError, durability::Busy};

/// What a client said about one series.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Description {
    /// How long to keep its points. This comes before any [`RetentionRule`](crate::RetentionRule).
    pub retention: Option<Retention>,
    /// Labels to find it by. The names can be any text.
    pub labels: Vec<(String, String)>,
}

impl Description {
    /// Its labels have the same limit as those of a series that a client writes, counted on their own. Counting them
    /// with the series would refuse descriptions that were possible before that limit.
    fn validate(&self, series: &SeriesKey) -> Result<(), InvalidLabels> {
        if self.labels.len() > MAX_LABELS {
            return Err(InvalidLabels::TooMany);
        }
        series.labels.check_writable()?;
        series.check_written()?;
        let mut names = HashSet::new();
        let mut bytes = 0;
        for (name, value) in &self.labels {
            if name.is_empty() {
                return Err(InvalidLabels::Name);
            }
            if name == RESERVED_LABEL {
                return Err(InvalidLabels::Reserved);
            }
            if value.is_empty() {
                return Err(InvalidLabels::Value);
            }
            if !names.insert(name) || series.labels.get(name).is_some() {
                return Err(InvalidLabels::Duplicate);
            }
            bytes += name.len() + value.len() + STORED_LABEL_BYTES;
        }
        if bytes > MAX_WRITTEN_SERIES_BYTES {
            return Err(InvalidLabels::TooLong {
                bytes,
                limit: MAX_WRITTEN_SERIES_BYTES,
            });
        }
        Ok(())
    }

    fn to_stored(&self, series: &SeriesKey) -> StoredDescription {
        let limit = self.retention;
        StoredDescription {
            series: series.to_string(),
            retention_ms: limit.map(|limit| limit.millis().map_or(0, std::num::NonZero::get)),
            labels: self.labels.clone(),
        }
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

/// What has an entry that all series with the same name share.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Named {
    Metric,
    Label,
}

impl Named {
    /// Estimates how much memory the entry takes, in bytes. It is in a tree whose nodes are partly empty.
    const fn entry_bytes(self, name: &str) -> usize {
        /// Even a tree with one entry has space for this many.
        const NODE_ENTRIES: usize = 11;
        name.len()
            + match self {
                Self::Metric => size_of::<(MetricName, Vec<Arc<SeriesKey>>)>() * 8 / 5 + 32,
                // Its values are in a tree of their own.
                Self::Label => {
                    size_of::<(String, DescribedLabel)>() * 8 / 5
                        + NODE_ENTRIES * size_of::<(String, DescribedValue)>()
                }
            }
    }
}

/// Returns the metric and the names of all labels of a described series.
fn names_in<'a>(
    series: &'a SeriesKey,
    description: &'a Description,
) -> impl Iterator<Item = (Named, &'a str)> {
    let in_key = series.labels.iter().map(|(name, _)| name);
    let described = description.labels.iter().map(|(name, _)| name.as_str());
    let labels = in_key.chain(described).map(|name| (Named::Label, name));
    std::iter::once((Named::Metric, series.metric.as_str())).chain(labels)
}

#[derive(Debug, Default)]
struct State {
    by_series: HashMap<Arc<SeriesKey>, Arc<Description>>,
    /// In the order in which they were added, which is also that of the file.
    in_order: Vec<Arc<SeriesKey>>,
    /// In order, like labels and their values, so that they can be listed in parts. Nothing is ever removed
    /// from these lists, so a position in one keeps its meaning.
    by_metric: BTreeMap<MetricName, Vec<Arc<SeriesKey>>>,
    by_label: BTreeMap<String, DescribedLabel>,
    /// The shortest limit of any.
    shortest: Retention,
    /// The longest limit of any, if one has a limit of its own.
    longest: Option<Retention>,
    /// Roughly how much memory all of them use.
    bytes: usize,
}

#[derive(Debug, Default)]
struct DescribedLabel {
    values: BTreeMap<String, DescribedValue>,
    /// How many series have the label, whether it is in their key or their description.
    all: usize,
    /// How many series have the label from their description. Others in the list have it in their key, so
    /// that the index counts them when they have points.
    series: usize,
    /// How many values are in some description.
    described_values: usize,
}

#[derive(Debug, Default)]
struct DescribedValue {
    /// All described series with the value, whether it is in their key or their description.
    list: Vec<Arc<SeriesKey>>,
    /// How many of them have it from their description.
    series: usize,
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
    /// to synchronize. `has_room` says whether one more has room if those before it take some number of bytes.
    pub fn add(
        &self,
        series: Vec<(SeriesKey, Description)>,
        has_points: &dyn Fn(&SeriesKey) -> bool,
        has_room: &dyn Fn(usize) -> Result<(), EngineError>,
        busy: &Busy,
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
        self.store(file, &requests, has_points, has_room, busy);
        let results = lock(&request.results).take();
        results.unwrap_or_default()
    }

    /// Carries out requests, and leaves the results in them.
    fn store(
        &self,
        file: &mut DescriptionFile,
        requests: &[Arc<Request>],
        has_points: &dyn Fn(&SeriesKey) -> bool,
        has_room: &dyn Fn(usize) -> Result<(), EngineError>,
        busy: &Busy,
    ) {
        let (count, mut bytes) = {
            let state = self.read();
            (state.by_series.len(), state.bytes)
        };
        let mut results = Vec::new();
        let mut accepted = Vec::new();
        let mut names = HashSet::new();
        let mut new = HashSet::new();
        let mut sizes = Vec::with_capacity(requests.len());
        for request in requests {
            let series = std::mem::take(&mut *lock(&request.series));
            sizes.push(series.len());
            for (series, description) in series {
                let result = if let Err(error) = description.validate(&series) {
                    Err(EngineError::InvalidLabels(error))
                } else if names.contains(&series)
                    || self.get(&series).is_some()
                    || has_points(&series)
                {
                    Err(EngineError::SeriesExists)
                } else if count + accepted.len() >= self.max_series || bytes >= self.max_bytes {
                    Err(EngineError::DescriptionLimit)
                } else if let Err(error) = has_room(bytes) {
                    Err(error)
                } else {
                    bytes += self.read().growth_bytes(&series, &description, &mut new);
                    names.insert(series.clone());
                    accepted.push((results.len(), series, description));
                    Ok(())
                };
                results.push(result);
            }
        }

        let stored = accepted
            .iter()
            .map(|(_, series, description)| description.to_stored(series));
        let stored: Vec<_> = stored.collect();
        let mut accepted = accepted.into_iter();
        let mut next = 0;
        while next < stored.len() {
            let waiting = busy.on_disk();
            let added = file.add(&stored[next..]);
            drop(waiting);
            match added {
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

    pub fn longest(&self) -> Option<Retention> {
        self.read().longest
    }

    pub fn len(&self) -> usize {
        self.read().in_order.len()
    }

    /// Returns some of them as they are stored, by their place in the order in which they were added. It never changes.
    pub fn stored(&self, range: Range<usize>) -> Vec<StoredDescription> {
        let state = self.read();
        let series = state.in_order.get(range).unwrap_or_default().iter();
        let stored = series.filter_map(|series| {
            let description = state.by_series.get(series)?;
            Some(description.to_stored(series))
        });
        stored.collect()
    }

    /// Estimates the memory that all descriptions use, in bytes.
    pub fn bytes(&self) -> usize {
        self.read().bytes
    }

    /// Estimates the memory that one description uses, in bytes. What several have in common is divided among them.
    pub fn bytes_of(&self, series: &SeriesKey, description: &Description) -> usize {
        let state = self.read();
        let shared = names_in(series, description)
            .map(|(named, name)| named.entry_bytes(name) / state.users(named, name).max(1));
        description_bytes(series, description) + shared.sum::<usize>()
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

    /// Returns whether a series of a metric was described.
    pub fn has_metric(&self, metric: &MetricName) -> bool {
        self.read().by_metric.contains_key(metric)
    }

    /// Returns whether a series satisfies all filters, with the labels of its key or its description.
    pub fn matches(&self, series: &SeriesKey, filters: &[LabelFilter]) -> bool {
        // Only looked up if a label isn't in the key.
        let description = OnceCell::new();
        filters.iter().all(|filter| {
            let described = || {
                let description = description.get_or_init(|| self.get(series));
                description.as_deref()?.label(&filter.name)
            };
            filter.matches(series.labels.get(&filter.name).or_else(described))
        })
    }

    /// Returns up to `limit` names of described series in ascending order, starting after one of them.
    ///
    /// The numbers only count what is in descriptions. They are 0 for names that are only in the keys.
    pub fn names_after(&self, kind: &NameKind, after: Option<&str>, limit: usize) -> Vec<Counted> {
        let state = self.read();
        match kind {
            NameKind::Metric => names_after(&state.by_metric, after, limit, |_| (0, 0)),
            NameKind::Label => names_after(&state.by_label, after, limit, DescribedLabel::count),
            NameKind::ValueOf(label) => state.by_label.get(label).map_or_else(Vec::new, |label| {
                names_after(&label.values, after, limit, |value| (value.series, 0))
            }),
        }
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
                let value = values.and_then(|label| label.values.get(&matcher.value));
                value.map(|value| &value.list)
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
    count: impl Fn(&V) -> (usize, usize),
) -> Vec<Counted> {
    let after = after.map_or(Unbounded, Excluded);
    let following = names.range::<str, _>((after, Unbounded)).take(limit);
    let counted = following.map(|(name, entry)| {
        let (series, values) = count(entry);
        Counted {
            name: name.borrow().to_owned(),
            series,
            values,
        }
    });
    counted.collect()
}

impl DescribedLabel {
    const fn count(&self) -> (usize, usize) {
        (self.series, self.described_values)
    }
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
            .and_then(|label| label.values.get(value))
            .map_or(&[], |value| value.list.as_slice())
    }

    /// Estimates what adding a description does to the memory that all of them use. `new` has the names that others
    /// need an entry for, which are added at the same time, and gets those of this one.
    fn growth_bytes(
        &self,
        series: &SeriesKey,
        description: &Description,
        new: &mut HashSet<(Named, String)>,
    ) -> usize {
        let names = names_in(series, description);
        let added = names.filter(|&(named, name)| {
            self.users(named, name) == 0 && new.insert((named, name.to_owned()))
        });
        let added = added.map(|(named, name)| named.entry_bytes(name));
        description_bytes(series, description) + added.sum::<usize>()
    }

    /// Returns how many descriptions need the entry of a name.
    fn users(&self, named: Named, name: &str) -> usize {
        match named {
            Named::Metric => self.by_metric.get(name).map_or(0, Vec::len),
            Named::Label => self.by_label.get(name).map_or(0, |label| label.all),
        }
    }

    /// Adds a description. If there is one for the series already, that stays.
    fn insert(&mut self, series: SeriesKey, description: Description) {
        let series = Arc::new(series);
        let growth = self.growth_bytes(&series, &description, &mut HashSet::new());
        let Entry::Vacant(entry) = self.by_series.entry(Arc::clone(&series)) else {
            return;
        };
        self.bytes += growth;
        self.in_order.push(Arc::clone(&series));
        self.shortest = description
            .retention
            .map_or(self.shortest, |limit| limit.min(self.shortest));
        self.longest = self.longest.max(description.retention);
        let same_metric = self.by_metric.entry(series.metric.clone());
        same_metric.or_default().push(Arc::clone(&series));
        // The index only knows the labels of series that have points.
        let in_key = series.labels.iter().map(|label| (label, false));
        let described = description.labels.iter();
        let described = described.map(|(name, value)| ((name.as_str(), value.as_str()), true));
        for ((name, value), is_described) in in_key.chain(described) {
            let label = self.by_label.entry(name.to_owned()).or_default();
            let value = label.values.entry(value.to_owned()).or_default();
            value.list.push(Arc::clone(&series));
            label.all += 1;
            if is_described {
                label.series += 1;
                label.described_values += usize::from(value.series == 0);
                value.series += 1;
            }
        }
        entry.insert(Arc::new(description));
    }
}

/// Estimates the memory that the description of a series takes, in bytes, without the entries for its metric and
/// the names of its labels, which others can have too.
fn description_bytes(series: &SeriesKey, description: &Description) -> usize {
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
