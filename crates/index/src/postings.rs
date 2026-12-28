//! Posting lists: which series have something in common.

use nova_types::SeriesId;

/// Series in ascending order of identifier, some of which may since have been removed.
#[derive(Debug, Default)]
pub struct Postings {
    ids: Vec<SeriesId>,
    live: usize,
}

impl Postings {
    /// Adds a series with a higher identifier than any added before.
    pub fn push(&mut self, id: SeriesId) {
        debug_assert!(self.ids.last().is_none_or(|&last| last < id));
        self.ids.push(id);
        self.live += 1;
    }

    /// Notes that one of the series was removed. It stays listed until the next compaction.
    pub const fn remove_one(&mut self) {
        self.live -= 1;
    }

    /// Drops removed series and returns whether any are left.
    pub fn compact(&mut self, is_live: impl Fn(&SeriesId) -> bool) -> bool {
        if self.live > 0 && self.live < self.ids.len() {
            self.ids.retain(is_live);
            self.ids.shrink_to_fit();
        }
        self.live > 0
    }

    /// All listed series, including removed ones.
    pub fn ids(&self) -> &[SeriesId] {
        &self.ids
    }

    /// Number of listed series that were not removed.
    pub const fn live(&self) -> usize {
        self.live
    }

    /// Bytes allocated for the list.
    pub const fn allocated_bytes(&self) -> usize {
        self.ids.capacity() * size_of::<SeriesId>()
    }

    /// Returns how many bytes are allocated for the list once this many series are added, one at a time.
    pub fn allocated_bytes_after(&self, added: usize) -> usize {
        let needed = self.ids.len() + added;
        let mut capacity = self.ids.capacity();
        // As a vector grows: twice what it had, and at least four entries.
        while capacity < needed {
            capacity = (capacity * 2).max(4);
        }
        capacity * size_of::<SeriesId>()
    }
}

/// Returns the identifiers in both lists.
///
/// The time depends mostly on the shorter list, so a selective list stays cheap to combine with a
/// long one. The result has room for as many as the shorter list, so its memory is known before it is made.
pub fn intersection(first: &[SeriesId], second: &[SeriesId]) -> Vec<SeriesId> {
    let (short, mut long) = if first.len() <= second.len() {
        (first, second)
    } else {
        (second, first)
    };
    let mut common = Vec::with_capacity(short.len());
    for &id in short {
        long = skip_below(long, id);
        if long.first() == Some(&id) {
            common.push(id);
        }
    }
    common
}

/// Returns the identifiers in `ids` that are not in `excluded`, with room for as many as `ids`.
pub fn difference(ids: &[SeriesId], mut excluded: &[SeriesId]) -> Vec<SeriesId> {
    let mut kept = Vec::with_capacity(ids.len());
    for &id in ids {
        excluded = skip_below(excluded, id);
        if excluded.first() != Some(&id) {
            kept.push(id);
        }
    }
    kept
}

/// Drops the leading identifiers below `target`, in time logarithmic in how many there are.
fn skip_below(ids: &[SeriesId], target: SeriesId) -> &[SeriesId] {
    let mut reach = 1;
    while ids.get(reach).is_some_and(|&id| id < target) {
        reach *= 2;
    }
    let searched = &ids[..ids.len().min(reach + 1)];
    &ids[searched.partition_point(|&id| id < target)..]
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use nova_types::SeriesId;
    use proptest::{collection::btree_set, prelude::*};

    use super::{Postings, difference, intersection};

    fn list(ids: &BTreeSet<u64>) -> Vec<SeriesId> {
        ids.iter().copied().map(SeriesId).collect()
    }

    proptest! {
        #[test]
        fn operations_agree_with_sets(
            // Very different lengths exercise long skips.
            first in btree_set(0_u64..500, 0..12),
            second in btree_set(0_u64..500, 0..300),
        ) {
            let lists = [list(&first), list(&second)];
            let expected: BTreeSet<u64> = first.intersection(&second).copied().collect();
            prop_assert_eq!(intersection(&lists[0], &lists[1]), list(&expected));
            prop_assert_eq!(intersection(&lists[1], &lists[0]), list(&expected));

            let expected: BTreeSet<u64> = first.difference(&second).copied().collect();
            prop_assert_eq!(difference(&lists[0], &lists[1]), list(&expected));
            let expected: BTreeSet<u64> = second.difference(&first).copied().collect();
            prop_assert_eq!(difference(&lists[1], &lists[0]), list(&expected));
        }
    }

    #[test]
    fn compaction_drops_only_removed_series() {
        let mut postings = Postings::default();
        for id in [2, 3, 5, 8] {
            postings.push(SeriesId(id));
        }
        postings.remove_one();
        postings.remove_one();
        assert_eq!((postings.live(), postings.ids().len()), (2, 4));

        assert!(postings.compact(|id| [2, 8].contains(&id.0)));
        assert_eq!(postings.ids(), [SeriesId(2), SeriesId(8)]);

        postings.remove_one();
        postings.remove_one();
        assert!(!postings.compact(|_| false));
    }
}
