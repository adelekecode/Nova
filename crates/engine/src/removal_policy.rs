//! Chooses which segments on disk to remove expired points from.

use std::{collections::HashSet, path::PathBuf, sync::Arc};

use nova_storage::{Segment, SegmentSeries};

use crate::retention::Cutoffs;

/// Once a point has been expired for this long, its segment is rewritten even if that frees little.
pub const MAX_OVERDUE_MS: i64 = 24 * 60 * 60 * 1000;

/// A segment to remove all expired points from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Removal {
    /// Where the segment is in the list.
    pub position: usize,
    /// Whether every point in it has expired, so that the file can be deleted without reading it.
    pub is_whole: bool,
}

/// Returns the next segment to clean, or `None` if it isn't worthwhile or possible for any.
///
/// `segments` are in order, with the oldest first, and those in `damaged` can't be rewritten.
///
/// Deleting a segment costs nothing, but rewriting one does. So a segment is only rewritten if at least
/// as much is removed as is kept, or if a point in it has been expired for [`MAX_OVERDUE_MS`].
///
/// # Order
///
/// If a point was written twice, the segments that hold it may have different values. Reads use the
/// newest. If it was removed while an older one stayed, a longer retention would later bring back a
/// value that had been replaced. So before anything is removed from a segment, the same time of the same
/// series is removed from every older one. Whatever is still there is then always the newest value.
pub fn next_removal(
    segments: &[Arc<Segment>],
    damaged: &HashSet<PathBuf>,
    cutoffs: &Cutoffs,
) -> Option<Removal> {
    let shares: Vec<_> = segments
        .iter()
        .map(|segment| Share::of(segment, cutoffs))
        .collect();
    for (position, share) in shares.iter().enumerate() {
        if !share.is_worthwhile() {
            continue;
        }
        // This one and all older ones that have to come first, directly or because of another.
        let mut group = vec![position];
        for older in (0..position).rev() {
            let mut newer = group.iter().map(|&newer| &segments[newer]);
            if newer.any(|newer| holds_expired_points_of(&segments[older], newer, cutoffs)) {
                group.push(older);
            }
        }
        let is_possible = group
            .iter()
            .all(|&member| shares[member].is_whole() || !damaged.contains(segments[member].path()));
        let members = group.iter().map(|&member| shares[member]);
        let total = members.fold(Share::default(), Share::plus);
        if is_possible && total.is_worthwhile() {
            let oldest = *group.last()?;
            return Some(Removal {
                position: oldest,
                is_whole: shares[oldest].is_whole(),
            });
        }
    }
    None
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
        // Most segments are either too new for this or were looked at for the same reason before.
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
        self.kept_bytes == 0
    }

    const fn is_worthwhile(&self) -> bool {
        self.is_overdue || (self.expired_bytes > 0 && self.expired_bytes >= self.kept_bytes)
    }
}

/// Returns whether a segment holds points that could be older values of expired points in a newer one.
fn holds_expired_points_of(older: &Segment, newer: &Segment, cutoffs: &Cutoffs) -> bool {
    let first_kept = cutoffs.latest();
    let has_expired =
        |segment: &Segment| segment.span().is_some_and(|(first, _)| first < first_kept);
    if !has_expired(older) || !has_expired(newer) {
        return false;
    }
    newer.series().any(|series: SegmentSeries| {
        let last_expired = cutoffs.of(series.key()).saturating_sub(1);
        let expired = series.blocks(i64::MIN, last_expired);
        let (Some(first), Some(last)) = (expired.clone().next(), expired.last()) else {
            return false;
        };
        let (start, end) = (first.stats().start, last.stats().end.min(last_expired));
        let older = older.get(series.key());
        older.is_some_and(|older| older.blocks(start, end).len() > 0)
    })
}
