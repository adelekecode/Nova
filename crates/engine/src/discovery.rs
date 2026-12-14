//! Listing what a database contains.
//!
//! Writes wait while the index is read, and it can be very large. A list is therefore read in parts, without
//! a lock between them, and compared, sorted, and copied outside of it. The price is that a list isn't taken
//! at one moment: series that are created or removed meanwhile can be in it or not.

use std::collections::BTreeSet;

use nova_index::{Matcher, Part};
use nova_query::{Cancellation, Execution, Limits, QueryError, SystemClock};
use nova_types::{Listed, Selector, SeriesKey};

use crate::{Description, Engine, view::index_error};

/// How many names or series to look at before writes get a turn.
const PER_PART: usize = 256;

/// Part of a list, in ascending order of the names' bytes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Names {
    /// The names, or the series as text.
    pub names: Vec<String>,
    /// Whether there are more after these.
    pub has_more: bool,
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
        let mut found = Smallest::new(after, limit, limits.max_memory_bytes);
        let descriptions = &self.shared.descriptions;
        let index = || self.shared.read_memory();
        match listed {
            Listed::Metrics => {
                add_names(&mut found, &execution, |after, count| {
                    index().index.metrics_after(after, count)
                })?;
                add_names(&mut found, &execution, |after, count| {
                    part_of(descriptions.metrics_after(after, count), count)
                })?;
            }
            Listed::Labels(None) => {
                add_names(&mut found, &execution, |after, count| {
                    index().index.labels_after(after, count)
                })?;
                add_names(&mut found, &execution, |after, count| {
                    part_of(descriptions.labels_after(after, count), count)
                })?;
            }
            Listed::Values {
                label,
                selector: None,
            } => {
                add_names(&mut found, &execution, |after, count| {
                    index().index.values_after(label, after, count)
                })?;
                add_names(&mut found, &execution, |after, count| {
                    part_of(descriptions.values_after(label, after, count), count)
                })?;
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

    /// Calls a function at least once for every series that matches, whether it has points or was only
    /// created.
    fn for_each_match(
        &self,
        selector: &Selector,
        execution: &Execution,
        mut found: impl FnMut(&SeriesKey, Option<&Description>) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        let matcher = Matcher::compile(selector.clone()).map_err(index_error)?;
        let descriptions = &self.shared.descriptions;
        let mut check = |series: &SeriesKey| -> Result<(), QueryError> {
            if series.metric != selector.metric {
                return Ok(());
            }
            let description = descriptions.get(series);
            let description = description.as_deref();
            if matcher.matches_labels(|name| label_of(series, description, name)) {
                found(series, description)?;
            }
            Ok(())
        };

        let mut after = None;
        loop {
            execution.check()?;
            let index = self.shared.read_memory();
            let part = index.index.candidates(selector, after, PER_PART);
            drop(index);
            part.items.iter().try_for_each(|series| check(series))?;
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
            part.iter().try_for_each(|series| check(series))?;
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
    part: impl Fn(Option<&str>, usize) -> Part<String, String>,
) -> Result<(), QueryError> {
    let mut after = found.after.clone();
    let mut needed = found.limit.saturating_add(1);
    loop {
        execution.check()?;
        let Part { items, next } = part(after.as_deref(), needed.min(PER_PART));
        items.iter().try_for_each(|name| found.add(name))?;
        needed = needed.saturating_sub(items.len());
        if next.is_none() || needed == 0 {
            return Ok(());
        }
        after = next;
    }
}

/// A part that ends the list if it has fewer names than it could have.
fn part_of(items: Vec<String>, count: usize) -> Part<String, String> {
    let next = items.last().filter(|_| items.len() == count).cloned();
    Part { items, next }
}

/// Keeps the smallest names after one of them, and one more than the limit to know whether there are more.
struct Smallest {
    after: Option<String>,
    limit: usize,
    names: BTreeSet<String>,
    /// How long all of them are.
    bytes: u64,
    max_bytes: u64,
}

impl Smallest {
    fn new(after: Option<&str>, limit: usize, max_bytes: u64) -> Self {
        Self {
            after: after.map(str::to_owned),
            limit,
            names: BTreeSet::new(),
            bytes: 0,
            max_bytes,
        }
    }

    fn add(&mut self, name: &str) -> Result<(), QueryError> {
        let is_full = self.names.len() > self.limit;
        let is_late = is_full && self.names.last().is_some_and(|last| name >= last.as_str());
        let is_early = self.after.as_deref().is_some_and(|after| name <= after);
        if is_late || is_early || self.names.contains(name) {
            return Ok(());
        }
        self.bytes += entry_bytes(name);
        self.names.insert(name.to_owned());
        if is_full && let Some(last) = self.names.pop_last() {
            self.bytes -= entry_bytes(&last);
        }
        if self.bytes > self.max_bytes {
            return Err(QueryError::MemoryLimit(self.max_bytes));
        }
        Ok(())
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

const fn entry_bytes(name: &str) -> u64 {
    (size_of::<String>() + name.len()) as u64
}

#[cfg(test)]
mod tests;
