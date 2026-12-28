//! Evaluating selectors against posting lists.

use std::{borrow::Cow, sync::Arc};

use nova_types::{LabelMatcher, MatchKind, Selector, SeriesId, SeriesKey};
use regex::Regex;

use crate::{
    IndexError, MAX_PATTERNS, SeriesIndex,
    pattern::{compile, too_many},
    postings::{Postings, difference, intersection},
};

/// The compiled regular expressions of a selector.
#[derive(Debug)]
pub struct Patterns(Vec<Pattern>);

#[derive(Debug)]
struct Pattern {
    label: String,
    regex: Regex,
    /// Whether values should match, or should not.
    wanted: bool,
}

impl Patterns {
    /// Compiles the regular expressions of a selector.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::InvalidRegex`] if one is malformed or too large, or there are more than
    /// [`MAX_PATTERNS`].
    pub fn compile(selector: &Selector) -> Result<Self, IndexError> {
        let mut patterns = Vec::new();
        for LabelMatcher { name, kind, value } in &selector.matchers {
            let wanted = match kind {
                MatchKind::Regex => true,
                MatchKind::NotRegex => false,
                _ => continue,
            };
            if patterns.len() == MAX_PATTERNS {
                return Err(too_many(name));
            }
            patterns.push(Pattern {
                label: name.clone(),
                regex: compile(name, value)?,
                wanted,
            });
        }
        Ok(Self(patterns))
    }

    /// Returns whether the selector has no regular expressions.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns whether a series satisfies all of them.
    #[must_use]
    pub fn matches(&self, key: &SeriesKey) -> bool {
        self.matches_labels(|name| key.labels.get(name))
    }

    fn matches_labels<'a>(&self, label: impl Fn(&str) -> Option<&'a str>) -> bool {
        self.0.iter().all(|pattern| {
            let value = label(&pattern.label);
            value.is_some_and(|value| pattern.regex.is_match(value)) == pattern.wanted
        })
    }
}

/// A selector that is ready to be compared with series one at a time, without an index.
#[derive(Debug)]
pub struct Matcher {
    selector: Selector,
    patterns: Patterns,
}

impl Matcher {
    /// Compiles the regular expressions of a selector.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Patterns::compile`].
    pub fn compile(selector: Selector) -> Result<Self, IndexError> {
        let patterns = Patterns::compile(&selector)?;
        Ok(Self { selector, patterns })
    }

    /// Returns the selector.
    #[must_use]
    pub const fn selector(&self) -> &Selector {
        &self.selector
    }

    /// Returns whether a series satisfies the selector, as [`SeriesIndex::select`] would.
    #[must_use]
    pub fn matches(&self, key: &SeriesKey) -> bool {
        self.selector.metric == key.metric && self.matches_labels(|name| key.labels.get(name))
    }

    /// Returns whether labels satisfy the conditions of the selector, given the value of each by name.
    #[must_use]
    pub fn matches_labels<'a>(&self, label: impl Fn(&str) -> Option<&'a str>) -> bool {
        let satisfies = |LabelMatcher { name, kind, value }: &LabelMatcher| {
            let found = label(name);
            match kind {
                MatchKind::Equal => found == Some(value),
                MatchKind::NotEqual => found != Some(value),
                MatchKind::Exists => found.is_some(),
                MatchKind::Missing => found.is_none(),
                MatchKind::Regex | MatchKind::NotRegex => true,
            }
        };
        self.selector.matchers.iter().all(satisfies) && self.patterns.matches_labels(label)
    }
}

impl SeriesIndex {
    /// Finds the series that satisfy a selector, in ascending order of identifier.
    ///
    /// The search starts from the shortest posting list that every match must be in. Regular
    /// expressions come last, and are only matched with the series that are left.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::InvalidRegex`] if a regular expression is malformed or too large,
    /// even if no series could match.
    pub fn select(&self, selector: &Selector) -> Result<Vec<SeriesId>, IndexError> {
        let patterns = Patterns::compile(selector)?;
        let mut found = self.select_without_patterns(selector);
        if !patterns.is_empty() {
            found.retain(|id| self.key(*id).is_some_and(|key| patterns.matches(key)));
        }
        Ok(found)
    }

    /// Finds the series that satisfy every condition of a selector except its regular expressions,
    /// in ascending order of identifier.
    ///
    /// Regular expressions can be slow. With [`Patterns`], a caller can match them after releasing
    /// a lock on the index.
    #[must_use]
    pub fn select_without_patterns(&self, selector: &Selector) -> Vec<SeriesId> {
        let (mut required, excluded) = self.lists(selector);
        required.sort_unstable_by_key(|ids| ids.len());
        let mut required = required.into_iter();
        let mut found = Cow::Borrowed(required.next().unwrap_or_default());
        for ids in required {
            found = Cow::Owned(intersection(&found, ids));
        }
        for ids in excluded {
            found = Cow::Owned(difference(&found, ids));
        }

        let mut found = found.into_owned();
        if self.tombstones > 0 {
            found.retain(|id| self.keys.contains_key(id));
        }
        found
    }

    /// Returns how many series [`SeriesIndex::select_without_patterns`] can find at most, without finding them: as
    /// many as the shortest posting list that every match is in has. While it intersects lists, it holds up to two
    /// lists of that length.
    #[must_use]
    pub fn most_selected(&self, selector: &Selector) -> usize {
        let (required, _) = self.lists(selector);
        required.iter().map(|ids| ids.len()).min().unwrap_or(0)
    }

    /// Returns the posting lists that every match is in, the first of which is that of the metric, and those
    /// that no match is in.
    pub(crate) fn lists(&self, selector: &Selector) -> (Vec<&[SeriesId]>, Vec<&[SeriesId]>) {
        let mut required = vec![ids(self.metrics.get(&selector.metric))];
        let mut excluded = Vec::new();
        for LabelMatcher { name, kind, value } in &selector.matchers {
            let label = self.labels.get(name);
            let with_label = ids(label.map(|label| &label.series));
            let with_value = ids(label.and_then(|label| label.values.get(value)));
            match kind {
                MatchKind::Equal => required.push(with_value),
                MatchKind::NotEqual => excluded.push(with_value),
                MatchKind::Exists => required.push(with_label),
                MatchKind::Missing => excluded.push(with_label),
                MatchKind::Regex | MatchKind::NotRegex => {}
            }
        }
        (required, excluded)
    }
}

impl SeriesIndex {
    /// Returns the series of any metric that have a label with a value, in ascending order of identifier.
    /// They start with the first one after `after`, so that a caller can release a lock in between.
    pub fn with_label(
        &self,
        name: &str,
        value: &str,
        after: Option<SeriesId>,
    ) -> impl Iterator<Item = (SeriesId, &Arc<SeriesKey>)> {
        let ids = ids(self.label_postings(name, value));
        let start = ids.partition_point(|&id| Some(id) <= after);
        let keys = ids[start..].iter();
        keys.filter_map(|&id| Some((id, self.keys.get(&id)?)))
    }

    /// Returns how many series of any metric have a label with a value.
    #[must_use]
    pub fn count_with_label(&self, name: &str, value: &str) -> usize {
        self.label_postings(name, value).map_or(0, Postings::live)
    }

    /// Returns the series of a metric, in ascending order of identifier. Some can have been removed.
    #[must_use]
    pub fn ids_of_metric(&self, name: &str) -> &[SeriesId] {
        ids(self.metrics.get(name))
    }

    /// Returns the series of any metric that have a label with a value, in ascending order of identifier. Some can
    /// have been removed.
    #[must_use]
    pub fn ids_with_label(&self, name: &str, value: &str) -> &[SeriesId] {
        ids(self.label_postings(name, value))
    }

    fn label_postings(&self, name: &str, value: &str) -> Option<&Postings> {
        self.labels.get(name)?.values.get(value)
    }
}

fn ids(postings: Option<&Postings>) -> &[SeriesId] {
    postings.map_or(&[], Postings::ids)
}
