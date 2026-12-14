//! Chooses which segments on disk to remove expired points from.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

use nova_storage::{Segment, SegmentSeries};

use crate::retention::Cutoffs;

/// Once a point has been expired for this long, its segment is rewritten even if that frees little.
pub const MAX_OVERDUE_MS: i64 = 24 * 60 * 60 * 1000;

/// Finds out which segments are worth cleaning, with the same limits for all of them.
///
/// Deleting a segment costs nothing, but rewriting one does. So a segment is only rewritten if at least
/// as much is removed as is kept, or if a point in it has been expired for [`MAX_OVERDUE_MS`].
///
/// # Order
///
/// If a point was written twice, the segments that hold it may have different values. Reads use the
/// newest. If it was removed while an older one stayed, a longer retention would later bring back a
/// value that had been replaced. So before anything is removed from a segment, the same time of the same
/// series is removed from every older one, or at least in the same step. Whatever is still there is then
/// always the newest value.
pub struct Plan {
    cutoffs: Cutoffs,
    /// Kept from one step to the next, since looking at every series of a segment takes time.
    shares: HashMap<PathBuf, Share>,
}

impl Plan {
    pub fn new(cutoffs: Cutoffs) -> Self {
        Self {
            cutoffs,
            shares: HashMap::new(),
        }
    }

    pub const fn cutoffs(&self) -> &Cutoffs {
        &self.cutoffs
    }

    /// Finds out how much of a segment has expired. Returns false if that was known already.
    pub fn measure(&mut self, segment: &Segment) -> bool {
        if self.shares.contains_key(segment.path()) {
            return false;
        }
        let share = Share::of(segment, &self.cutoffs);
        self.shares.insert(segment.path().to_owned(), share);
        true
    }

    /// Returns the positions of all segments that can be deleted without reading them, if that happens
    /// in one step. `segments` are in order, with the oldest first, and must have been measured.
    pub fn whole(&self, segments: &[Arc<Segment>]) -> Vec<usize> {
        let mut whole = Vec::new();
        // Those that stay for now.
        let mut kept = Vec::new();
        for (position, segment) in segments.iter().enumerate() {
            let holds_back = |older: &&Arc<Segment>| self.holds_back(older, segment);
            if self.share(segment).is_whole() && !kept.iter().any(holds_back) {
                whole.push(position);
            } else {
                kept.push(segment);
            }
        }
        whole
    }

    /// Returns the position of the next segment to write again, or `None` if that isn't worthwhile or
    /// possible for any. Those in `blocked` can't be written again. Must not be used while there are
    /// segments that can be deleted.
    pub fn next_rewrite(
        &self,
        segments: &[Arc<Segment>],
        blocked: &HashSet<PathBuf>,
    ) -> Option<usize> {
        for (position, segment) in segments.iter().enumerate() {
            if !self.share(segment).is_worthwhile() {
                continue;
            }
            // This one and all older ones that have to come first, directly or because of another.
            let mut group = vec![position];
            for older in (0..position).rev() {
                let mut newer = group.iter().map(|&newer| &segments[newer]);
                if newer.any(|newer| self.holds_back(&segments[older], newer)) {
                    group.push(older);
                }
            }
            let mut members = group.iter().map(|&member| &segments[member]);
            let is_possible = members
                .clone()
                .all(|member| self.share(member).is_whole() || !blocked.contains(member.path()));
            let total = members.try_fold(Share::default(), |total, member| {
                Some(total.plus(self.share(member)))
            })?;
            if is_possible && total.is_worthwhile() {
                return group.last().copied();
            }
        }
        None
    }

    fn share(&self, segment: &Segment) -> Share {
        let share = self.shares.get(segment.path()).copied();
        share.unwrap_or_default()
    }

    /// Returns whether an older segment holds points that could be earlier values of expired points in a
    /// newer one.
    fn holds_back(&self, older: &Segment, newer: &Segment) -> bool {
        let (Some((older_first, older_last)), Some((newer_first, newer_last))) =
            (older.span(), newer.span())
        else {
            return false;
        };
        // Most segments are from different times, so that their series don't have to be compared.
        let last_expired = newer_last.min(self.cutoffs.latest().saturating_sub(1));
        if older_last < newer_first || older_first > last_expired {
            return false;
        }
        newer.series().any(|series: SegmentSeries| {
            let last_expired = self.cutoffs.of(series.key()).saturating_sub(1);
            let expired = series.blocks(i64::MIN, last_expired);
            let (Some(first), Some(last)) = (expired.clone().next(), expired.last()) else {
                return false;
            };
            let (start, end) = (first.stats().start, last.stats().end.min(last_expired));
            let older = older.get(series.key());
            older.is_some_and(|older| older.blocks(start, end).len() > 0)
        })
    }
}

/// How much of a segment has expired.
#[derive(Clone, Copy, Debug, Default)]
struct Share {
    /// Bytes of the blocks in which every point has expired.
    expired_bytes: u64,
    /// Bytes of the other blocks.
    kept_bytes: u64,
    /// Whether a point has been expired for long.
    is_overdue: bool,
}

impl Share {
    fn of(segment: &Segment, cutoffs: &Cutoffs) -> Self {
        let mut share = Self::default();
        // Most segments are too new.
        if segment
            .span()
            .is_none_or(|(first, _)| first >= cutoffs.latest())
        {
            share.kept_bytes = segment.file_bytes();
            return share;
        }
        for series in segment.series() {
            let cutoff = cutoffs.of(series.key());
            let overdue = cutoff.saturating_sub(MAX_OVERDUE_MS);
            for block in series.blocks(i64::MIN, i64::MAX) {
                let stats = block.stats();
                if stats.end < cutoff {
                    share.expired_bytes += block.file_bytes();
                } else {
                    share.kept_bytes += block.file_bytes();
                }
                share.is_overdue |= stats.start < overdue;
            }
        }
        share
    }

    const fn plus(self, other: Self) -> Self {
        Self {
            expired_bytes: self.expired_bytes + other.expired_bytes,
            kept_bytes: self.kept_bytes + other.kept_bytes,
            is_overdue: self.is_overdue || other.is_overdue,
        }
    }

    const fn is_whole(&self) -> bool {
        self.kept_bytes == 0 && self.expired_bytes > 0
    }

    const fn is_worthwhile(&self) -> bool {
        self.is_overdue || (self.expired_bytes > 0 && self.expired_bytes >= self.kept_bytes)
    }
}
