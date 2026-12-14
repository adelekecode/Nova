//! Finding out what is in an index, and what makes it large. Removed series are never counted.
//!
//! An index can be so large that going through all of it takes long. What can be listed is therefore returned
//! in parts, so that the caller can release a lock on the index between them.

use std::{
    borrow::Borrow,
    collections::BTreeMap,
    ops::Bound::{Excluded, Unbounded},
    sync::Arc,
};

use nova_types::{Counted, NameKind, Selector, SeriesId, SeriesKey};

use crate::{SeriesIndex, index::Label, postings::Postings};

/// Part of a list.
#[derive(Clone, Debug, PartialEq)]
pub struct Part<T, P> {
    /// What was found, in ascending order. This can be nothing although more follows.
    pub items: Vec<T>,
    /// The position after which the next part starts, unless this is the last one.
    pub next: Option<P>,
}

impl SeriesIndex {
    /// Returns the number of metrics.
    #[must_use]
    pub const fn metric_count(&self) -> usize {
        self.live_metrics
    }

    /// Returns names in ascending order, starting after one of them. Looks at no more than `limit`.
    #[must_use]
    pub fn names_after(
        &self,
        kind: &NameKind,
        after: Option<&str>,
        limit: usize,
    ) -> Part<Counted, String> {
        match kind {
            NameKind::Metric => part(&self.metrics, after, limit),
            NameKind::Label => part(&self.labels, after, limit),
            NameKind::ValueOf(label) => match self.labels.get(label) {
                Some(label) => part(&label.values, after, limit),
                None => part(&BTreeMap::<String, Postings>::new(), after, limit),
            },
        }
    }

    /// Returns whether some series has a name.
    #[must_use]
    pub fn has_name(&self, kind: &NameKind, name: &str) -> bool {
        let found = match kind {
            NameKind::Metric => self.metrics.get(name),
            NameKind::Label => self.labels.get(name).map(|label| &label.series),
            NameKind::ValueOf(label) => {
                let label = self.labels.get(label);
                label.and_then(|label| label.values.get(name))
            }
        };
        found.is_some_and(|series| series.live() > 0)
    }

    /// Returns series in ascending order of identifier, starting after one. Looks at no more than `limit`
    /// of them.
    ///
    /// These are all series that have the labels that the selector requires, with the required values, and
    /// some others of the same metric or label. The caller has to compare each with the selector.
    #[must_use]
    pub fn candidates(
        &self,
        selector: &Selector,
        after: Option<SeriesId>,
        limit: usize,
    ) -> Part<Arc<SeriesKey>, SeriesId> {
        let (required, _) = self.lists(selector);
        let shortest = required.into_iter().min_by_key(|ids| ids.len());
        let ids = shortest.unwrap_or_default();
        let ids = &ids[after.map_or(0, |after| ids.partition_point(|&id| id <= after))..];
        let found = &ids[..limit.min(ids.len())];
        Part {
            items: found.iter().filter_map(|&id| self.shared_key(id)).collect(),
            next: found.last().copied().filter(|_| found.len() < ids.len()),
        }
    }
}

/// What has a name.
trait Named {
    /// Returns how many series there are, and how many different values they have.
    fn count(&self) -> (usize, usize);
}

impl Named for Postings {
    fn count(&self) -> (usize, usize) {
        (self.live(), 0)
    }
}

impl Named for Label {
    fn count(&self) -> (usize, usize) {
        (self.series.live(), self.live_values)
    }
}

/// Returns the names in a map after one of them, without those that only removed series had.
fn part<K: Borrow<str> + Ord, V: Named>(
    names: &BTreeMap<K, V>,
    after: Option<&str>,
    limit: usize,
) -> Part<Counted, String> {
    let after = after.map_or(Unbounded, Excluded);
    let mut following = names.range::<str, _>((after, Unbounded));
    let mut items = Vec::new();
    let mut last = None;
    for (name, entry) in following.by_ref().take(limit) {
        last = Some(name);
        let (series, values) = entry.count();
        if series > 0 {
            items.push(Counted {
                name: name.borrow().to_owned(),
                series,
                values,
            });
        }
    }
    Part {
        items,
        next: last
            .filter(|_| following.next().is_some())
            .map(|name| name.borrow().to_owned()),
    }
}
