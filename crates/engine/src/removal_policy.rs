//! Chooses which segments on disk to remove expired and deleted points from.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

use nova_storage::{ListedSegment, Segment, SegmentSeries, SegmentTimes};
use nova_types::SeriesKey;

use crate::{
    deletions::{Deletion, Deletions, Hidden},
    is_hidden,
    retention::Cutoffs,
};

/// Once a point has been expired for this long, its segment is rewritten even if that frees little.
pub const MAX_OVERDUE_MS: i64 = 24 * 60 * 60 * 1000;

/// Finds out which segments are worth cleaning, with the same limits for all of them.
///
/// Deleting a segment costs nothing, but rewriting one does. So a segment is only rewritten if at least
/// as much is removed as is kept, or if a point in it has been expired for [`MAX_OVERDUE_MS`]. Deleted points
/// wait for at most [`DUE_AFTER_MS`](crate::deletions::DUE_AFTER_MS), and less long if
/// [many deletions](Deletions::are_many) wait.
///
/// # Order
///
/// If a point was written twice, the segments that hold it may have different values. Reads use the
/// newest. If it was removed while an older one stayed, a longer retention would later bring back a
/// value that had been replaced. So before anything is removed from a segment, the same time of the same
/// series is removed from every older one, or at least in the same step. Whatever is still there is then
/// always the newest value.
///
/// Deleted points don't need this. One that is still in an older segment stays hidden, because its deletion
/// is kept until it is gone from every segment.
///
/// # Segments that can't be read
///
/// One of these stays as it is until it can be read again, or everything in it has expired or was deleted. Its points
/// count for the order like those of any other, so newer segments keep what may be a later value of a point in it, and
/// the deletions that apply to it are kept. The copy of its index says what it has. If that can't be read either, it may
/// have points of any series in its time, or at any time if that isn't known. All other segments go on as usual.
pub struct Plan {
    /// Not set if nothing can be removed now because it expired.
    cutoffs: Option<Cutoffs>,
    deletions: Arc<Deletions>,
    now: i64,
    /// Segments that nothing can be done to now, because a rollup is being calculated from them.
    busy: HashSet<PathBuf>,
    /// Kept from one step to the next, since looking at every series of a segment takes time.
    shares: HashMap<PathBuf, Share>,
}

impl Plan {
    pub fn new(cutoffs: Option<Cutoffs>, deletions: Arc<Deletions>, now: i64) -> Self {
        Self {
            cutoffs,
            deletions,
            now,
            busy: HashSet::new(),
            shares: HashMap::new(),
        }
    }

    /// Must be called before each decision.
    pub fn set_busy(&mut self, busy: HashSet<PathBuf>) {
        self.busy = busy;
    }

    /// Must be called when a segment was written again, before the next decision.
    pub fn note_rewritten(&mut self, segment: &Segment, replacement: &Segment) {
        if let Some(cutoffs) = &mut self.cutoffs {
            cutoffs.note_rewritten(segment, replacement);
        }
    }

    fn is_busy(&self, segment: &Segment) -> bool {
        self.busy.contains(segment.path())
    }

    pub const fn cutoffs(&self) -> Option<&Cutoffs> {
        self.cutoffs.as_ref()
    }

    /// Returns the first timestamp of a series to keep in a segment.
    fn cutoff_of(&self, key: &SeriesKey, segment: &Segment) -> i64 {
        let cutoffs = self.cutoffs.as_ref();
        cutoffs.map_or(i64::MIN, |cutoffs| cutoffs.of_in(key, segment))
    }

    /// Returns a timestamp from which no point of any series has expired.
    fn latest_cutoff(&self) -> i64 {
        let cutoffs = self.cutoffs.as_ref();
        cutoffs.map_or(i64::MIN, Cutoffs::latest)
    }

    /// Finds out how much of a segment has expired or was deleted. Returns false if that was known already.
    pub fn measure(&mut self, segment: &Segment) -> bool {
        if self.shares.contains_key(segment.path()) {
            return false;
        }
        let share = self.share_of(segment);
        self.shares.insert(segment.path().to_owned(), share);
        true
    }

    /// Returns the positions of all segments that can be deleted without reading them, if that happens
    /// in one step. `segments` are in order, with the oldest first, and must have been measured.
    pub fn whole(&self, segments: &[ListedSegment]) -> Vec<usize> {
        let mut whole = Vec::new();
        // Those that stay for now.
        let mut kept = Vec::new();
        for (position, segment) in segments.iter().enumerate() {
            let holds_back = |older: &&ListedSegment| self.holds_back(older, segment);
            let can_go = match segment {
                ListedSegment::Readable(segment) | ListedSegment::Indexed(segment) => {
                    self.share(segment).is_whole() && !self.is_busy(segment)
                }
                ListedSegment::Unlisted { times, .. } => {
                    times.is_some_and(|times| self.has_expired(times))
                }
            };
            if can_go && !kept.iter().any(holds_back) {
                whole.push(position);
            } else {
                kept.push(segment);
            }
        }
        whole
    }

    /// Returns whether all points of a segment have expired, whatever their series are. A rollup may need them, and
    /// nobody knows which.
    fn has_expired(&self, times: SegmentTimes) -> bool {
        self.cutoffs
            .as_ref()
            .is_some_and(|cutoffs| cutoffs.rollups().is_empty() && times.last < cutoffs.earliest())
    }

    /// Returns how many points of a segment that can be deleted as a whole had expired, and how many were deleted.
    pub fn points(&self, segment: &Segment) -> (u64, u64) {
        let share = self.share(segment);
        (share.expired_points, share.deleted_points)
    }

    /// Returns the position of the next segment to write again because of deleted points in it, or `None` if
    /// that isn't worthwhile or possible for any. This doesn't depend on older segments.
    pub fn next_deletion(
        &self,
        segments: &[ListedSegment],
        blocked: &HashSet<PathBuf>,
    ) -> Option<usize> {
        // Room is needed for other deletions.
        let are_many = self.deletions.are_many();
        segments.iter().position(|segment| {
            let Some(segment) = segment.readable() else {
                return false;
            };
            let share = self.share(segment);
            let is_worthwhile = share.is_deletion_due
                || (share.deleted_bytes > 0
                    && share.deleted_bytes >= share.expired_bytes + share.kept_bytes)
                || (are_many && !share.deletions.is_empty());
            is_worthwhile && !blocked.contains(segment.path()) && !self.is_busy(segment)
        })
    }

    /// Returns the deletions that don't matter anymore, because every point that they apply to is gone from all
    /// files. `first_log` is the first log that still has points which may be missing from the segments.
    pub fn finished_deletions(&self, segments: &[ListedSegment], first_log: u64) -> HashSet<u64> {
        let is_gone = |segment: &ListedSegment, deletion: &Deletion| match segment {
            ListedSegment::Readable(segment) | ListedSegment::Indexed(segment) => {
                let share = self.shares.get(segment.path());
                !deletion.concerns(segment)
                    || share.is_some_and(|share| !share.deletions.contains(&deletion.id()))
            }
            ListedSegment::Unlisted { number, times } => {
                let is_elsewhere = |times: SegmentTimes| {
                    times.last < deletion.start() || deletion.end() < times.first
                };
                !deletion.concerns_number(*number) || times.is_some_and(is_elsewhere)
            }
        };
        let deletions = self.deletions.iter().filter(|deletion| {
            !deletion.concerns_logs_from(first_log)
                && deletion.waiting_values().next().is_none()
                && segments.iter().all(|segment| is_gone(segment, deletion))
        });
        deletions.map(|deletion| deletion.id()).collect()
    }

    /// Returns the position of the next segment to write again, or `None` if that isn't worthwhile or
    /// possible for any. Those in `blocked` can't be written again. Must not be used while there are
    /// segments that can be deleted.
    pub fn next_rewrite(
        &self,
        segments: &[ListedSegment],
        blocked: &HashSet<PathBuf>,
    ) -> Option<usize> {
        for (position, segment) in segments.iter().enumerate() {
            let is_worthwhile = |segment: &Arc<Segment>| self.share(segment).is_worthwhile();
            if !segment.readable().is_some_and(is_worthwhile) {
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
            // One that can't be read has to wait, and so have all that follow it here.
            let members = group.iter().map(|&member| segments[member].readable());
            let Some(members) = members.collect::<Option<Vec<_>>>() else {
                continue;
            };
            let is_possible = members.iter().all(|member| {
                let can_write = || !blocked.contains(member.path());
                !self.is_busy(member) && (self.share(member).is_whole() || can_write())
            });
            let total = members.iter().fold(Share::default(), |total, member| {
                total.plus(&self.share(member))
            });
            if is_possible && total.is_worthwhile() {
                return group.last().copied();
            }
        }
        None
    }

    fn share(&self, segment: &Segment) -> Cow<'_, Share> {
        let share = self.shares.get(segment.path());
        share.map_or_else(Cow::default, Cow::Borrowed)
    }

    fn share_of(&self, segment: &Segment) -> Share {
        let mut share = Share::default();
        let mut deletions = self.deletions.iter();
        let is_deleted_from = deletions.any(|deletion| deletion.concerns(segment));
        // Most segments are too new.
        let latest = self.latest_cutoff();
        if !is_deleted_from && segment.span().is_none_or(|(first, _)| first >= latest) {
            share.kept_bytes = segment.file_bytes();
            return share;
        }
        for series in segment.series() {
            let cutoff = self.cutoff_of(series.key(), segment);
            let overdue = cutoff.saturating_sub(MAX_OVERDUE_MS);
            let hidden = if is_deleted_from {
                self.measure_deletions(segment, &series, &mut share)
            } else {
                Hidden::default()
            };
            for block in series.blocks(i64::MIN, i64::MAX) {
                let stats = block.stats();
                // One that is both can be removed like any deleted one.
                if is_hidden(&hidden, &block) {
                    share.deleted_bytes += block.file_bytes();
                    share.deleted_points += u64::from(stats.count);
                    continue;
                }
                if stats.end < cutoff {
                    share.expired_bytes += block.file_bytes();
                    share.expired_points += u64::from(stats.count);
                } else {
                    share.kept_bytes += block.file_bytes();
                }
                share.is_overdue |= stats.start < overdue;
            }
        }
        share
    }

    /// Adds the deletions that can have points of a series in a segment, and returns what they hide.
    fn measure_deletions(
        &self,
        segment: &Segment,
        series: &SegmentSeries,
        share: &mut Share,
    ) -> Hidden {
        let deletions = self.deletions.of(series.key());
        for deletion in &deletions {
            let blocks = series.blocks(deletion.start(), deletion.end());
            if deletion.concerns(segment) && blocks.len() > 0 {
                share.deletions.insert(deletion.id());
                share.is_deletion_due |= deletion.is_due(self.now);
            }
        }
        Hidden::on_disk(&deletions, segment)
    }

    /// Returns whether an older segment holds points that could be earlier values of expired points in a
    /// newer one. One that nobody knows the series of can hold those of any.
    fn holds_back(&self, older: &ListedSegment, newer: &ListedSegment) -> bool {
        use ListedSegment::{Indexed, Readable, Unlisted};
        match (older, newer) {
            (Readable(older) | Indexed(older), Readable(newer) | Indexed(newer)) => {
                self.holds_back_series(older, newer)
            }
            (Unlisted { times, .. }, Readable(newer) | Indexed(newer)) => {
                let (first, last) =
                    times.map_or((i64::MIN, i64::MAX), |times| (times.first, times.last));
                let mut series = newer.series();
                series.any(|series| {
                    let last_expired = self.cutoff_of(series.key(), newer).saturating_sub(1);
                    let last = last.min(last_expired);
                    first <= last && series.blocks(first, last).len() > 0
                })
            }
            // All of its points have expired, or it wouldn't be asked about.
            (Readable(older) | Indexed(older), Unlisted { times, .. }) => {
                let (first, last) =
                    times.map_or((i64::MIN, i64::MAX), |times| (times.first, times.last));
                let mut series = older.series();
                series.any(|series| series.blocks(first, last).len() > 0)
            }
            (Unlisted { times: older, .. }, Unlisted { times: newer, .. }) => {
                let are_apart = |(older, newer): (SegmentTimes, SegmentTimes)| {
                    older.last < newer.first || newer.last < older.first
                };
                !older.zip(*newer).is_some_and(are_apart)
            }
        }
    }

    fn holds_back_series(&self, older: &Segment, newer: &Segment) -> bool {
        let (Some((older_first, older_last)), Some((newer_first, newer_last))) =
            (older.span(), newer.span())
        else {
            return false;
        };
        // Most segments are from different times, so that their series don't have to be compared.
        let last_expired = newer_last.min(self.latest_cutoff().saturating_sub(1));
        if older_last < newer_first || older_first > last_expired {
            return false;
        }
        newer.series().any(|series: SegmentSeries| {
            let last_expired = self.cutoff_of(series.key(), newer).saturating_sub(1);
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

/// How much of a segment has expired or was deleted.
#[derive(Clone, Debug, Default)]
struct Share {
    /// Bytes of the blocks in which every point was deleted, and how many points these are.
    deleted_bytes: u64,
    deleted_points: u64,
    /// The same for other blocks in which every point has expired.
    expired_bytes: u64,
    expired_points: u64,
    /// Bytes of the other blocks.
    kept_bytes: u64,
    /// Whether a point has been expired for long.
    is_overdue: bool,
    /// Whether a deletion has waited for long.
    is_deletion_due: bool,
    /// The [`Deletion::id`] of those that can have points in it.
    deletions: HashSet<u64>,
}

impl Share {
    /// Adds what decides whether rewriting several segments is worthwhile.
    fn plus(self, other: &Self) -> Self {
        Self {
            deleted_bytes: self.deleted_bytes + other.deleted_bytes,
            expired_bytes: self.expired_bytes + other.expired_bytes,
            kept_bytes: self.kept_bytes + other.kept_bytes,
            is_overdue: self.is_overdue || other.is_overdue,
            ..Self::default()
        }
    }

    const fn removable_bytes(&self) -> u64 {
        self.deleted_bytes + self.expired_bytes
    }

    const fn is_whole(&self) -> bool {
        self.kept_bytes == 0 && self.removable_bytes() > 0
    }

    const fn is_worthwhile(&self) -> bool {
        self.is_overdue || (self.expired_bytes > 0 && self.removable_bytes() >= self.kept_bytes)
    }
}
