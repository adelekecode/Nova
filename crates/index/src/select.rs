//! Evaluating selectors against posting lists.

use std::borrow::Cow;

use nova_types::{LabelMatcher, MatchKind, Selector, SeriesId};
use regex::Regex;

use crate::{
    IndexError, SeriesIndex,
    pattern::compile,
    postings::{Postings, difference, intersection, union},
};

impl SeriesIndex {
    /// Finds the series that satisfy a selector, in ascending order of identifier.
    ///
    /// The search starts from the shortest posting list that every match must be in. Regular
    /// expressions come last, and each is tried at most once per distinct value of its label.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::InvalidRegex`] if a regular expression is malformed or too large,
    /// even if no series could match.
    pub fn select(&self, selector: &Selector) -> Result<Vec<SeriesId>, IndexError> {
        let mut required = vec![ids(self.metrics.get(&selector.metric))];
        let mut excluded = Vec::new();
        let mut patterns = Vec::new();
        for LabelMatcher { name, kind, value } in &selector.matchers {
            let label = self.labels.get(name);
            let with_label = ids(label.map(|label| &label.series));
            let with_value = ids(label.and_then(|label| label.values.get(value)));
            match kind {
                MatchKind::Equal => required.push(with_value),
                MatchKind::NotEqual => excluded.push(with_value),
                MatchKind::Exists => required.push(with_label),
                MatchKind::Missing => excluded.push(with_label),
                MatchKind::Regex => patterns.push((name, compile(name, value)?, true)),
                MatchKind::NotRegex => patterns.push((name, compile(name, value)?, false)),
            }
        }

        required.sort_unstable_by_key(|ids| ids.len());
        let mut required = required.into_iter();
        let mut found = Cow::Borrowed(required.next().unwrap_or_default());
        for ids in required {
            found = Cow::Owned(intersection(&found, ids));
        }
        for ids in excluded {
            found = Cow::Owned(difference(&found, ids));
        }
        for (name, regex, wanted) in patterns {
            let matching = self.matching(&found, name, &regex);
            found = Cow::Owned(if wanted {
                matching
            } else {
                difference(&found, &matching)
            });
        }

        let mut found = found.into_owned();
        if self.tombstones > 0 {
            found.retain(|id| self.keys.contains_key(id));
        }
        Ok(found)
    }

    /// Returns the candidates that have a label whose value matches.
    fn matching(&self, candidates: &[SeriesId], name: &str, regex: &Regex) -> Vec<SeriesId> {
        let Some(label) = self.labels.get(name) else {
            return Vec::new();
        };
        // With few candidates left, it is cheaper to test their values than all distinct ones.
        if candidates.len() <= label.values.len() {
            let matches = |id: &SeriesId| {
                self.key(*id)
                    .and_then(|key| key.labels.get(name))
                    .is_some_and(|value| regex.is_match(value))
            };
            return candidates.iter().copied().filter(matches).collect();
        }
        let matching = label
            .values
            .iter()
            .filter(|(value, _)| regex.is_match(value))
            .map(|(_, postings)| postings.ids());
        intersection(candidates, &union(matching))
    }
}

fn ids(postings: Option<&Postings>) -> &[SeriesId] {
    postings.map_or(&[], Postings::ids)
}
