//! What clients said about series: more labels to find them by, and how long to keep their points.
//!
//! Unlike the labels in a [`SeriesKey`], these don't distinguish one series from another. They belong to a
//! name even while there are no points under it.

use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    path::Path,
    sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard},
};

use nova_storage::{DescriptionFile, StorageError, StoredDescription};
use nova_types::{
    InvalidLabels, LabelFilter, MAX_LABEL_NAME_BYTES, MAX_LABEL_VALUE_BYTES, MAX_LABELS, Retention,
    SeriesKey,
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

    fn label(&self, name: &str) -> Option<&str> {
        let mut labels = self.labels.iter();
        labels.find_map(|(found, value)| (found == name).then_some(value.as_str()))
    }
}

/// The descriptions of all series, and the file they are kept in.
#[derive(Debug)]
pub struct Descriptions {
    state: RwLock<State>,
    /// Locked before the state, and while a description is added.
    file: Mutex<DescriptionFile>,
    max_series: usize,
    max_bytes: usize,
}

#[derive(Debug, Default)]
struct State {
    by_series: HashMap<Arc<SeriesKey>, Arc<Description>>,
    by_label: HashMap<String, HashMap<String, Vec<Arc<SeriesKey>>>>,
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
        let mut state = State::default();
        for stored in stored {
            let series = stored.series.parse().map_err(|error| {
                EngineError::StoredDescription(format!(
                    "`{}` was stored, but {error}",
                    stored.series
                ))
            })?;
            let description = Description {
                retention: stored.retention_ms.map(Retention::from_millis),
                labels: stored.labels,
            };
            state.insert(series, description);
        }
        Ok(Self {
            state: RwLock::new(state),
            file: Mutex::new(file),
            max_series,
            max_bytes,
        })
    }

    /// Describes a series for the first time, on disk first.
    pub fn add(
        &self,
        series: SeriesKey,
        description: Description,
        has_points: impl FnOnce(&SeriesKey) -> bool,
    ) -> Result<(), EngineError> {
        let invalid = EngineError::InvalidDescription;
        description.validate(&series).map_err(invalid)?;
        let mut file = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        if self.get(&series).is_some() || has_points(&series) {
            return Err(EngineError::SeriesExists);
        }
        let (count, bytes) = {
            let state = self.read();
            (state.by_series.len(), state.bytes)
        };
        if count >= self.max_series || bytes >= self.max_bytes {
            return Err(EngineError::DescriptionLimit);
        }
        let limit = description.retention;
        file.add(&StoredDescription {
            series: series.to_string(),
            retention_ms: limit.map(|limit| limit.millis().map_or(0, std::num::NonZero::get)),
            labels: description.labels.clone(),
        })
        .map_err(|error| match error {
            StorageError::InvalidInput(_) => EngineError::DescriptionLimit,
            error => error.into(),
        })?;
        let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
        state.insert(series, description);
        Ok(())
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

    /// Adds the series to `found` that have one of the values that a filter requires.
    pub fn find(&self, filter: &LabelFilter, found: &mut HashSet<Arc<SeriesKey>>) {
        let state = self.read();
        let Some(values) = state.by_label.get(&filter.name) else {
            return;
        };
        let series = filter.values.iter().filter_map(|value| values.get(value));
        found.extend(series.flatten().cloned());
    }

    /// Returns whether a series satisfies all filters, with the labels of its key or its description.
    pub fn matches(&self, series: &SeriesKey, filters: &[LabelFilter]) -> bool {
        let description = self.get(series);
        filters.iter().all(|filter| {
            let described = || description.as_deref()?.label(&filter.name);
            filter.matches(series.labels.get(&filter.name).or_else(described))
        })
    }

    fn read(&self) -> RwLockReadGuard<'_, State> {
        self.state.read().unwrap_or_else(PoisonError::into_inner)
    }
}

impl State {
    /// Adds a description. If there is one for the series already, that stays.
    fn insert(&mut self, series: SeriesKey, description: Description) {
        let series = Arc::new(series);
        let Entry::Vacant(entry) = self.by_series.entry(Arc::clone(&series)) else {
            return;
        };
        let labels = description.labels.iter();
        let text: usize = labels.map(|(name, value)| name.len() + value.len()).sum();
        // Text exists twice, and every label also has an entry in a list, and perhaps in a map.
        self.bytes += series.to_string().len() + 2 * text + 250 * (1 + description.labels.len());
        self.shortest = description
            .retention
            .map_or(self.shortest, |limit| limit.min(self.shortest));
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

#[cfg(test)]
mod tests;
