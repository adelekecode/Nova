//! Listing what a database contains.
//!
//! Writes wait while the index is read, and it can be very large. A list is therefore read in parts, without
//! a lock between them, and compared, sorted, and copied outside of it. The price is that a list isn't taken
//! at one moment: series that are created or removed meanwhile can be in it or not.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, btree_map::Entry},
    sync::Arc,
};

use nova_index::{Matcher, Part};
use nova_query::{Cancellation, Execution, Limits, QueryError, SystemClock};
use nova_types::{Counted, Listed, MetricName, NameKind, Selector, SeriesKey};

use crate::{Description, Engine, view::index_error};

/// How many names or series to look at before writes get a turn.
const PER_PART: usize = 256;
/// How many series to add up the memory of before writes get a turn. This takes longer for each, because it looks
/// at all of its labels.
const PER_MEMORY_PART: usize = 64;

/// Decides which metrics a list or a count may look at. Series of others are left out, as if they weren't there.
pub type Metrics<'a> = &'a dyn Fn(&str) -> bool;

/// Part of a list, in ascending order of the names' bytes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Names {
    /// The names, or the series as text.
    pub names: Vec<String>,
    /// Whether there are more after these.
    pub has_more: bool,
}

/// How much memory some series use, in bytes. All numbers are estimates.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MemoryUse {
    /// How many of the series have points.
    pub series: usize,
    /// The names, labels, and tables to find series by.
    pub index_bytes: usize,
    /// Points that aren't on disk yet.
    pub point_bytes: usize,
    /// Where the points on disk are.
    pub segment_index_bytes: usize,
    /// What the series were described with when they were created. The limit on memory doesn't include this.
    pub description_bytes: usize,
}

impl Engine {
    /// Lists the first `limit` names after `after`, whether or not that exists.
    ///
    /// A series is listed until its last point is deleted, which is a little after it expired, or for as long
    /// as the database exists if it was created without points.
    ///
    /// Writes never wait for more than a small part of this, however many series there are.
    ///
    /// # Errors
    ///
    /// Returns an error if a regular expression is invalid, the answer needs more memory than a query may use,
    /// it takes too long, or it is cancelled.
    pub fn list(
        &self,
        listed: &Listed,
        after: Option<&str>,
        limit: usize,
        limits: &Limits,
        cancellation: &Cancellation,
    ) -> Result<Names, QueryError> {
        let execution = Execution::new(limits, &SystemClock, cancellation);
        let mut found = Smallest::new(after, limit, limits);
        match listed {
            Listed::Metrics => self.add_names(&mut found, &execution, &NameKind::Metric)?,
            Listed::Labels(None) => self.add_names(&mut found, &execution, &NameKind::Label)?,
            Listed::Values {
                label,
                selector: None,
            } => {
                let kind = NameKind::ValueOf(label.clone());
                self.add_names(&mut found, &execution, &kind)?;
            }
            Listed::Labels(Some(selector)) => {
                self.for_each_match(selector, &execution, |series, description| {
                    let described = description.map_or(&[][..], |description| &description.labels);
                    let mut names = series
                        .labels
                        .iter()
                        .map(|(name, _)| name)
                        .chain(described.iter().map(|(name, _)| name.as_str()));
                    names.try_for_each(|name| found.add(name))
                })?;
            }
            Listed::Values {
                label,
                selector: Some(selector),
            } => {
                self.for_each_match(selector, &execution, |series, description| {
                    label_of(series, description, label).map_or(Ok(()), |value| found.add(value))
                })?;
            }
            Listed::Series(selector) => {
                self.for_each_match(selector, &execution, |series, _| {
                    found.add(&series.to_string())
                })?;
            }
        }
        Ok(found.finish())
    }

    /// Lists as [`Engine::list`] does, but only what series of the metrics that `metrics` accepts have.
    ///
    /// A list of metrics goes through the names of all metrics. Without a selector, a list of labels or values goes
    /// through every series of those metrics, as `LIST SERIES` would for each of them.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Engine::list`].
    pub fn list_of(
        &self,
        listed: &Listed,
        after: Option<&str>,
        limit: usize,
        limits: &Limits,
        cancellation: &Cancellation,
        metrics: Metrics<'_>,
    ) -> Result<Names, QueryError> {
        let execution = Execution::new(limits, &SystemClock, cancellation);
        let mut found = Smallest::new(after, limit, limits);
        match listed {
            Listed::Metrics => {
                let names = self.metrics_of(&execution, metrics)?;
                names.iter().try_for_each(|name| found.add(name))?;
            }
            Listed::Labels(None) => {
                self.for_each_of(&execution, metrics, |series, description| {
                    let described = description.map_or(&[][..], |description| &description.labels);
                    let names = series.labels.iter().map(|(name, _)| name);
                    let mut names = names.chain(described.iter().map(|(name, _)| name.as_str()));
                    names.try_for_each(|name| found.add(name))
                })?;
            }
            Listed::Values {
                label,
                selector: None,
            } => {
                self.for_each_of(&execution, metrics, |series, description| {
                    label_of(series, description, label).map_or(Ok(()), |value| found.add(value))
                })?;
            }
            // A selector has one metric.
            Listed::Labels(Some(selector))
            | Listed::Values {
                selector: Some(selector),
                ..
            }
            | Listed::Series(selector)
                if !metrics(selector.metric.as_str()) => {}
            _ => return self.list(listed, after, limit, limits, cancellation),
        }
        Ok(found.finish())
    }

    /// Returns what [`Engine::largest`] returns, but counts only series of the metrics that `metrics` accepts.
    ///
    /// For metrics, this reads the counts that the index keeps. For labels and values, it goes through every series
    /// of those metrics, as `LIST SERIES` would for each of them, and also counts those without points.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Engine::largest`].
    pub fn largest_of(
        &self,
        kind: &NameKind,
        limit: usize,
        limits: &Limits,
        cancellation: &Cancellation,
        metrics: Metrics<'_>,
    ) -> Result<Vec<Counted>, QueryError> {
        if *kind == NameKind::Metric {
            return self.count_names(kind, limit, limits, cancellation, metrics);
        }
        let execution = Execution::new(limits, &SystemClock, cancellation);
        let mut memory = NameBytes::new(limits);
        // How many series have each name, and its values if it is a label.
        let mut counted: HashMap<String, (usize, HashSet<String>)> = HashMap::new();
        self.for_each_of(&execution, metrics, |series, description| {
            let described = description.map_or(&[][..], |description| &description.labels);
            let labels = series.labels.iter();
            let labels = labels.chain(
                described
                    .iter()
                    .map(|(name, value)| (name.as_str(), value.as_str())),
            );
            // A label can be in both, and counts once for the series.
            let mut seen = HashSet::new();
            for (name, value) in labels {
                let counted_name = match kind {
                    NameKind::ValueOf(label) if label == name => value,
                    NameKind::ValueOf(_) => continue,
                    _ => name,
                };
                if !seen.insert(counted_name) {
                    continue;
                }
                if !counted.contains_key(counted_name) {
                    memory.add(counted_name)?;
                }
                let entry = counted.entry(counted_name.to_owned()).or_default();
                entry.0 += 1;
                if matches!(kind, NameKind::Label) && entry.1.insert(value.to_owned()) {
                    memory.add(value)?;
                }
            }
            Ok(())
        })?;
        let mut found = Largest {
            limit,
            names: BTreeSet::new(),
            memory: NameBytes::new(limits),
        };
        for (name, (series, values)) in counted {
            let values = values.len();
            found.add(Counted {
                name,
                series,
                values,
            })?;
        }
        Ok(found.finish())
    }

    /// Returns the names of the metrics that `metrics` accepts and that some series have, also only in descriptions.
    fn metrics_of(
        &self,
        execution: &Execution,
        metrics: Metrics<'_>,
    ) -> Result<BTreeSet<String>, QueryError> {
        let mut found = BTreeSet::new();
        let mut memory = NameBytes::new(execution.limits());
        let descriptions = &self.shared.descriptions;
        let mut add = |part: &dyn Fn(Option<&str>) -> Part<Counted, String>| {
            let mut after: Option<String> = None;
            loop {
                execution.check()?;
                let Part { items, next } = part(after.as_deref());
                for name in items {
                    if metrics(&name.name) && !found.contains(&name.name) {
                        memory.add(&name.name)?;
                        found.insert(name.name);
                    }
                }
                if next.is_none() {
                    return Ok::<_, QueryError>(());
                }
                after = next;
            }
        };
        add(&|after| self.indexed_names(&NameKind::Metric, after, PER_PART))?;
        add(&|after| {
            let names = descriptions.names_after(&NameKind::Metric, after, PER_PART);
            part_of(names, PER_PART)
        })?;
        Ok(found)
    }

    /// Calls a function for every series of the metrics that `metrics` accepts, as [`Engine::for_each_match`] does.
    fn for_each_of(
        &self,
        execution: &Execution,
        metrics: Metrics<'_>,
        mut found: impl FnMut(&Arc<SeriesKey>, Option<&Description>) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        for name in self.metrics_of(execution, metrics)? {
            // The name was in the index or a description, so it is valid.
            let Ok(metric) = MetricName::new(name) else {
                continue;
            };
            let selector = Selector {
                metric,
                matchers: Vec::new(),
            };
            self.for_each_match(&selector, execution, &mut found)?;
        }
        Ok(())
    }

    /// Lists the first `limit` names that series with points have in their keys. Unlike [`Engine::list`], this leaves
    /// out what only descriptions have.
    ///
    /// # Errors
    ///
    /// Returns an error if the answer needs more memory than a query may use, it takes too long, or it is cancelled.
    pub fn stored_names(
        &self,
        kind: &NameKind,
        limit: usize,
        limits: &Limits,
        cancellation: &Cancellation,
    ) -> Result<Names, QueryError> {
        let execution = Execution::new(limits, &SystemClock, cancellation);
        let mut found = Smallest::new(None, limit, limits);
        add_names(&mut found, &execution, |after, count| {
            self.indexed_names(kind, after, count)
        })?;
        Ok(found.finish())
    }

    /// Returns the `limit` names that most series have, and of those with equally many the ones with the most
    /// values, starting with the largest.
    ///
    /// This counts series with points, like the limits on series do. It also counts labels in descriptions,
    /// whether or not the series has points. A value that is in descriptions and in keys counts twice as a
    /// value of its label.
    ///
    /// # Errors
    ///
    /// Returns an error if this needs more memory than a query may use, takes too long, or is cancelled.
    pub fn largest(
        &self,
        kind: &NameKind,
        limit: usize,
        limits: &Limits,
        cancellation: &Cancellation,
    ) -> Result<Vec<Counted>, QueryError> {
        self.count_names(kind, limit, limits, cancellation, &|_| true)
    }

    /// Returns what [`Engine::largest`] returns, but only names that `names` accepts.
    fn count_names(
        &self,
        kind: &NameKind,
        limit: usize,
        limits: &Limits,
        cancellation: &Cancellation,
        names_wanted: Metrics<'_>,
    ) -> Result<Vec<Counted>, QueryError> {
        let execution = Execution::new(limits, &SystemClock, cancellation);
        let mut found = Largest {
            limit,
            names: BTreeSet::new(),
            memory: NameBytes::new(limits),
        };
        let descriptions = &self.shared.descriptions;
        let mut after = None;
        loop {
            execution.check()?;
            // Both are read up to the same name, so that each name is counted once, whatever happens to its series
            // in between.
            let indexed = self.indexed_names(kind, after.as_deref(), PER_PART);
            let described = descriptions.names_after(kind, after.as_deref(), PER_PART);
            let described = part_of(described, PER_PART);
            let ends = [&indexed.next, &described.next];
            let end = ends.into_iter().flatten().min().cloned();
            let mut names: BTreeMap<String, Counted> = BTreeMap::new();
            for name in indexed.items.into_iter().chain(described.items) {
                if end.as_ref().is_some_and(|end| name.name > *end) {
                    continue;
                }
                match names.entry(name.name.clone()) {
                    Entry::Vacant(entry) => {
                        entry.insert(name);
                    }
                    Entry::Occupied(mut entry) => {
                        entry.get_mut().series += name.series;
                        entry.get_mut().values += name.values;
                    }
                }
            }
            // Descriptions also have the names in the keys of series without points, which don't count.
            names.retain(|_, name| name.series > 0 && names_wanted(&name.name));
            names.into_values().try_for_each(|name| found.add(name))?;
            if end.is_none() {
                return Ok(found.finish());
            }
            after = end;
        }
    }

    /// Estimates how much memory the whole database uses, or only the series that match.
    ///
    /// What several series have in common, such as the text of a label, is divided among them.
    ///
    /// # Errors
    ///
    /// Returns an error if a regular expression is invalid, this needs more memory than a query may use, takes
    /// too long, or is cancelled.
    pub fn memory_use(
        &self,
        selector: Option<&Selector>,
        limits: &Limits,
        cancellation: &Cancellation,
    ) -> Result<MemoryUse, QueryError> {
        let Some(selector) = selector else {
            let memory = self.shared.read_memory();
            return Ok(MemoryUse {
                series: memory.index.len(),
                index_bytes: memory.index.approximate_bytes(),
                point_bytes: memory.point_bytes(),
                segment_index_bytes: memory.disk_index_bytes(),
                description_bytes: memory.description_bytes,
            });
        };
        let execution = Execution::new(limits, &SystemClock, cancellation);
        let mut total = MemoryUse::default();
        let mut waiting = Vec::with_capacity(PER_MEMORY_PART);
        self.for_each_match(selector, &execution, |series, description| {
            total.description_bytes += description.map_or(0, |description| {
                self.shared.descriptions.bytes_of(series, description)
            });
            waiting.push(Arc::clone(series));
            if waiting.len() == PER_MEMORY_PART {
                self.add_memory(&waiting, &mut total);
                waiting.clear();
            }
            Ok(())
        })?;
        self.add_memory(&waiting, &mut total);
        Ok(total)
    }

    /// Adds the memory that some series use, except for their descriptions.
    fn add_memory(&self, series: &[Arc<SeriesKey>], total: &mut MemoryUse) {
        let memory = self.shared.read_memory();
        let mut ids = Vec::with_capacity(series.len());
        for key in series {
            let Some(id) = memory.index.id(key) else {
                continue;
            };
            ids.push(id);
            total.series += 1;
            total.index_bytes += memory.index.series_bytes(key).unwrap_or(0);
            total.point_bytes += memory.active().series_bytes(id);
        }
        let (sealed, disk) = (memory.sealed(), memory.disk());
        drop(memory);
        // These never change.
        for segment in sealed {
            total.point_bytes += ids
                .iter()
                .map(|id| segment.series_bytes(*id))
                .sum::<usize>();
        }
        for segment in disk.iter() {
            let found = series.iter().filter_map(|key| segment.get(key));
            total.segment_index_bytes += found.map(|series| series.index_bytes()).sum::<usize>();
        }
    }

    fn indexed_names(
        &self,
        kind: &NameKind,
        after: Option<&str>,
        count: usize,
    ) -> Part<Counted, String> {
        self.shared
            .read_memory()
            .index
            .names_after(kind, after, count)
    }

    /// Adds names that some series have, until there are enough.
    fn add_names(
        &self,
        found: &mut Smallest,
        execution: &Execution,
        kind: &NameKind,
    ) -> Result<(), QueryError> {
        let descriptions = &self.shared.descriptions;
        add_names(found, execution, |after, count| {
            self.indexed_names(kind, after, count)
        })?;
        add_names(found, execution, |after, count| {
            part_of(descriptions.names_after(kind, after, count), count)
        })
    }

    /// Calls a function for every series that matches, whether it has points or was only created. It is
    /// called once for each, unless the series is removed and created again meanwhile.
    fn for_each_match(
        &self,
        selector: &Selector,
        execution: &Execution,
        mut found: impl FnMut(&Arc<SeriesKey>, Option<&Description>) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        let matcher = Matcher::compile(selector.clone()).map_err(index_error)?;
        let descriptions = &self.shared.descriptions;
        let is_match = |series: &SeriesKey, description: Option<&Description>| {
            series.metric == selector.metric
                && matcher.matches_labels(|name| label_of(series, description, name))
        };

        let mut described = HashSet::new();
        let mut after = None;
        loop {
            execution.check()?;
            let memory = self.shared.read_memory();
            let part = memory.index.candidates(selector, after, PER_PART);
            drop(memory);
            for series in &part.items {
                let description = descriptions.get(series);
                if is_match(series, description.as_deref()) {
                    found(series, description.as_deref())?;
                    if description.is_some() {
                        described.insert(Arc::clone(series));
                        let bytes = described.capacity() * size_of::<(Arc<SeriesKey>, u8)>();
                        let max_bytes = execution.limits().max_memory_bytes;
                        if bytes as u64 > max_bytes {
                            return Err(QueryError::MemoryLimit(max_bytes));
                        }
                    }
                }
            }
            if part.next.is_none() {
                break;
            }
            after = part.next;
        }
        // The index doesn't have the labels of descriptions, nor series without points.
        let mut position = 0;
        loop {
            execution.check()?;
            let part = descriptions.candidates(selector, position, PER_PART);
            for series in &part {
                let description = descriptions.get(series);
                if is_match(series, description.as_deref()) && !described.contains(series) {
                    found(series, description.as_deref())?;
                }
            }
            if part.len() < PER_PART {
                return Ok(());
            }
            position += part.len();
        }
    }
}

/// Returns a label of a series, from its key or its description.
fn label_of<'a>(
    series: &'a SeriesKey,
    description: Option<&'a Description>,
    name: &str,
) -> Option<&'a str> {
    let described = || description?.label(name);
    series.labels.get(name).or_else(described)
}

/// Adds names from a source that returns them in order, until there are enough.
fn add_names(
    found: &mut Smallest,
    execution: &Execution,
    part: impl Fn(Option<&str>, usize) -> Part<Counted, String>,
) -> Result<(), QueryError> {
    let mut after = found.after.clone();
    let mut needed = found.limit.saturating_add(1);
    loop {
        execution.check()?;
        let Part { items, next } = part(after.as_deref(), needed.min(PER_PART));
        items
            .iter()
            .try_for_each(|found_name| found.add(&found_name.name))?;
        needed = needed.saturating_sub(items.len());
        if next.is_none() || needed == 0 {
            return Ok(());
        }
        after = next;
    }
}

/// A part that ends the list if it has fewer names than it could have.
fn part_of(items: Vec<Counted>, count: usize) -> Part<Counted, String> {
    let next = items.last().filter(|_| items.len() == count);
    let next = next.map(|last| last.name.clone());
    Part { items, next }
}

/// How much memory the names of an answer use.
struct NameBytes {
    bytes: u64,
    max_bytes: u64,
}

impl NameBytes {
    const fn new(limits: &Limits) -> Self {
        Self {
            bytes: 0,
            max_bytes: limits.max_memory_bytes,
        }
    }

    const fn add(&mut self, name: &str) -> Result<(), QueryError> {
        self.bytes += Self::size(name);
        if self.bytes > self.max_bytes {
            return Err(QueryError::MemoryLimit(self.max_bytes));
        }
        Ok(())
    }

    const fn remove(&mut self, name: &str) {
        self.bytes -= Self::size(name);
    }

    const fn size(name: &str) -> u64 {
        (size_of::<Counted>() + name.len()) as u64
    }
}

/// Keeps the smallest names after one of them, and one more than the limit to know whether there are more.
struct Smallest {
    after: Option<String>,
    limit: usize,
    names: BTreeSet<String>,
    memory: NameBytes,
}

impl Smallest {
    fn new(after: Option<&str>, limit: usize, limits: &Limits) -> Self {
        Self {
            after: after.map(str::to_owned),
            limit,
            names: BTreeSet::new(),
            memory: NameBytes::new(limits),
        }
    }

    fn add(&mut self, name: &str) -> Result<(), QueryError> {
        let is_full = self.names.len() > self.limit;
        let is_late = is_full && self.names.last().is_some_and(|last| name >= last.as_str());
        let is_early = self.after.as_deref().is_some_and(|after| name <= after);
        if is_late || is_early || self.names.contains(name) {
            return Ok(());
        }
        if is_full && let Some(last) = self.names.pop_last() {
            self.memory.remove(&last);
        }
        self.names.insert(name.to_owned());
        self.memory.add(name)
    }

    fn finish(mut self) -> Names {
        let has_more = self.names.len() > self.limit;
        if has_more {
            self.names.pop_last();
        }
        Names {
            names: self.names.into_iter().collect(),
            has_more,
        }
    }
}

/// Keeps the names that most series have.
struct Largest {
    limit: usize,
    /// In the order of the answer: by series, values, and then the name.
    names: BTreeSet<(Reverse<usize>, Reverse<usize>, String)>,
    memory: NameBytes,
}

impl Largest {
    fn add(&mut self, found: Counted) -> Result<(), QueryError> {
        self.memory.add(&found.name)?;
        self.names
            .insert((Reverse(found.series), Reverse(found.values), found.name));
        if self.names.len() > self.limit
            && let Some((_, _, name)) = self.names.pop_last()
        {
            self.memory.remove(&name);
        }
        Ok(())
    }

    fn finish(self) -> Vec<Counted> {
        let names = self.names.into_iter();
        let names = names.map(|(Reverse(series), Reverse(values), name)| Counted {
            name,
            series,
            values,
        });
        names.collect()
    }
}

#[cfg(test)]
mod tests;
