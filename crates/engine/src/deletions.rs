//! Points that clients deleted, but that may still be in some files.
//!
//! A deletion starts a new log, so that everything written before it is in an older one, or in a segment that
//! was started earlier. It is then stored in a file of its own. From then on, reads leave its points out, and the
//! background thread does so in every file that it writes. `docs/rfcs/0013-deleting-points.md` describes why that
//! never shows a deleted point again, and never removes one that was written later.

use std::{
    collections::{HashMap, HashSet},
    fmt, fs,
    ops::RangeInclusive,
    path::Path,
    sync::{Arc, MutexGuard},
};

use nova_index::Matcher;
use nova_query::TimeRange;
use nova_storage::{
    RequiredFiles, Segment as DiskSegment, SegmentStore, StoredDeletion, StoredTarget, WalError,
    deletions_path, load_deletions, segment_number, store_deletions,
};
use nova_types::{MatchKind, MetricName, Selector, SeriesKey};
use tracing::info;

use crate::{ActiveLog, Engine, EngineError, Shared, checkpoint::Stage, logs};

/// Most deletions whose points may still be in a file, since reads have to consider all of them.
pub const MAX_DELETIONS: usize = 10_000;
/// Most of these with a selector, since each can be compared with every series of its metric.
const MAX_SELECTORS: usize = 1_000;
/// Most regular expressions in all of them together. Each can take up to 256 KiB of memory.
const MAX_PATTERNS: usize = 100;
/// Most bytes of all series and selectors, because the whole file is written for each deletion.
const MAX_TEXT_BYTES: usize = 4 * 1024 * 1024;
/// Most segments of memory that can wait for the disk when a deletion starts another one.
const MAX_WAITING_SEGMENTS: usize = 8;
/// After this time, a segment is rewritten even if few of its points were deleted. The rest of a day is for
/// getting it done.
pub const DUE_AFTER_MS: i64 = 23 * 60 * 60 * 1000;

/// Whose points were deleted.
#[derive(Debug)]
pub enum Target {
    /// Exactly one series.
    Series(SeriesKey),
    Matching(Matcher),
}

impl Target {
    fn matching(selector: Selector) -> Result<Self, EngineError> {
        Ok(Self::Matching(Matcher::compile(selector)?))
    }

    fn metric(&self) -> &MetricName {
        match self {
            Self::Series(series) => &series.metric,
            Self::Matching(matcher) => &matcher.selector().metric,
        }
    }

    fn includes(&self, key: &SeriesKey) -> bool {
        match self {
            Self::Series(series) => series == key,
            Self::Matching(matcher) => matcher.matches(key),
        }
    }

    /// Returns whether this certainly includes every series that the other one does.
    fn includes_all_of(&self, other: &Self) -> bool {
        match (self, other) {
            (_, Self::Series(series)) => self.includes(series),
            (Self::Matching(this), Self::Matching(other)) => this.selector() == other.selector(),
            (Self::Series(_), Self::Matching(_)) => false,
        }
    }

    fn patterns(&self) -> usize {
        let Self::Matching(matcher) = self else {
            return 0;
        };
        let is_pattern = |kind| matches!(kind, MatchKind::Regex | MatchKind::NotRegex);
        let matchers = matcher.selector().matchers.iter();
        matchers.filter(|matcher| is_pattern(matcher.kind)).count()
    }

    /// Returns whether the stored text means exactly this. If it didn't, the database could not be opened again,
    /// or other points would be deleted then.
    fn can_be_stored(&self) -> bool {
        let text = self.to_string();
        match self {
            Self::Series(series) => text.parse().as_ref() == Ok(series),
            Self::Matching(matcher) => text.parse().as_ref() == Ok(matcher.selector()),
        }
    }
}

impl fmt::Display for Target {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Series(series) => series.fmt(formatter),
            Self::Matching(matcher) => matcher.selector().fmt(formatter),
        }
    }
}

/// Points that must not be visible anymore.
#[derive(Debug)]
pub struct Deletion {
    /// Greater than that of all deletions before it. Only known while the engine is open.
    id: u64,
    /// The first log with writes that are newer than the deletion.
    first_log: u64,
    /// The first segment that was started after the deletion, and so was written without its points.
    first_segment: u64,
    /// When it was accepted. This only decides when its points are removed from files.
    time: i64,
    start: i64,
    end: i64,
    target: Arc<Target>,
}

impl Deletion {
    pub const fn id(&self) -> u64 {
        self.id
    }

    pub const fn start(&self) -> i64 {
        self.start
    }

    pub const fn end(&self) -> i64 {
        self.end
    }

    /// Returns whether a segment can hold its points.
    pub fn concerns(&self, segment: &DiskSegment) -> bool {
        // All of them are from the store. If one wasn't, hiding too much would be noticed, and showing deleted
        // points might not.
        segment_number(segment).is_none_or(|number| number < self.first_segment)
    }

    /// Returns whether a log that begins at `first_log` can hold its points.
    pub const fn concerns_logs_from(&self, first_log: u64) -> bool {
        first_log < self.first_log
    }

    /// Returns whether its points should be removed from all files now, whatever that costs.
    pub const fn is_due(&self, now: i64) -> bool {
        // Nobody knows how long ago it was if the clock was set back since.
        now < self.time || now.saturating_sub(self.time) >= DUE_AFTER_MS
    }

    /// Returns whether the other deletion makes no difference next to this later one.
    fn replaces(&self, earlier: &Self) -> bool {
        self.start <= earlier.start
            && self.end >= earlier.end
            && self.target.includes_all_of(&earlier.target)
    }
}

/// All deletions whose points may still be in a file, in the order in which they were accepted. This never
/// changes, so that a query can keep it.
#[derive(Debug, Default)]
pub struct Deletions {
    list: Vec<Arc<Deletion>>,
    by_series: HashMap<SeriesKey, Vec<Arc<Deletion>>>,
    /// Those with a selector.
    by_metric: HashMap<MetricName, Vec<Arc<Deletion>>>,
    /// The last [`Deletion::id`] that was used.
    last_id: u64,
}

impl Deletions {
    fn new(list: Vec<Arc<Deletion>>, last_id: u64) -> Self {
        let mut by_series: HashMap<_, Vec<_>> = HashMap::new();
        let mut by_metric: HashMap<_, Vec<_>> = HashMap::new();
        for deletion in &list {
            let deletions = match deletion.target.as_ref() {
                Target::Series(series) => by_series.entry(series.clone()).or_default(),
                Target::Matching(_) => by_metric
                    .entry(deletion.target.metric().clone())
                    .or_default(),
            };
            deletions.push(Arc::clone(deletion));
        }
        Self {
            list,
            by_series,
            by_metric,
            last_id,
        }
    }

    /// Reads the deletions of a database. `required` is what its manifest needs.
    ///
    /// Nothing is checked against the limits, so that lowering one never prevents a restart.
    pub fn load(directory: &Path, required: RequiredFiles) -> Result<Self, EngineError> {
        let stored = match load_deletions(directory)? {
            Some(stored) => stored,
            None if required.contains(RequiredFiles::DELETIONS) => {
                return Err(EngineError::MissingDeletions(deletions_path(directory)));
            }
            None => Vec::new(),
        };
        let invalid = |text: &str, error: &dyn fmt::Display| {
            EngineError::StoredDeletion(format!("`{text}` was stored, but {error}"))
        };
        let mut list = Vec::with_capacity(stored.len());
        for (id, deletion) in (1..).zip(stored) {
            let target = match &deletion.target {
                StoredTarget::Series(text) => {
                    Target::Series(text.parse().map_err(|error| invalid(text, &error))?)
                }
                StoredTarget::Matching(text) => {
                    let selector = text.parse().map_err(|error| invalid(text, &error))?;
                    Target::matching(selector)?
                }
            };
            list.push(Arc::new(Deletion {
                id,
                first_log: deletion.first_log,
                first_segment: deletion.first_segment,
                time: deletion.time,
                start: deletion.start,
                end: deletion.end,
                target: Arc::new(target),
            }));
        }
        let last_id = list.len() as u64;
        Ok(Self::new(list, last_id))
    }

    fn to_stored(&self) -> Vec<StoredDeletion> {
        let stored = |deletion: &Arc<Deletion>| StoredDeletion {
            first_log: deletion.first_log,
            first_segment: deletion.first_segment,
            time: deletion.time,
            start: deletion.start,
            end: deletion.end,
            target: match deletion.target.as_ref() {
                Target::Series(series) => StoredTarget::Series(series.to_string()),
                Target::Matching(matcher) => StoredTarget::Matching(matcher.selector().to_string()),
            },
        };
        self.list.iter().map(stored).collect()
    }

    pub const fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    pub const fn len(&self) -> usize {
        self.list.len()
    }

    /// Returns when the oldest one was accepted.
    pub fn oldest_time(&self) -> Option<i64> {
        self.list.iter().map(|deletion| deletion.time).min()
    }

    /// Returns the lowest number for a new segment. Files that are written without the deleted points must never get a
    /// lower one after a restart.
    pub fn next_segment(&self) -> u64 {
        let last = self.list.last();
        last.map_or(0, |deletion| deletion.first_segment)
    }

    /// Returns the first log that certainly exists in this database.
    pub fn last_log(&self) -> Option<u64> {
        self.list.last().map(|deletion| deletion.first_log)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Arc<Deletion>> {
        self.list.iter()
    }

    /// Returns whether finding the deletions for many series of a metric can take long.
    pub fn has_selectors(&self, metric: &MetricName) -> bool {
        self.by_metric.contains_key(metric)
    }

    /// Returns all that include a series.
    pub fn of(&self, key: &SeriesKey) -> Vec<Arc<Deletion>> {
        let exact = self.by_series.get(key).into_iter().flatten();
        let candidates = self.by_metric.get(&key.metric).into_iter().flatten();
        let matching = candidates.filter(|deletion| deletion.target.includes(key));
        exact.chain(matching).cloned().collect()
    }

    /// Adds those that include a series and are missing from an earlier version of the list.
    pub fn add_since(&self, earlier: &Self, key: &SeriesKey, deletions: &mut Vec<Arc<Deletion>>) {
        let newer = self.list.iter().rev();
        let newer = newer.take_while(|deletion| deletion.id > earlier.last_id);
        deletions.extend(
            newer
                .filter(|deletion| deletion.target.includes(key))
                .cloned(),
        );
    }

    /// Returns whether there is room for another one.
    fn has_room_for(&self, deletion: &Deletion) -> bool {
        let kept = self.list.iter().map(AsRef::as_ref);
        let kept = kept.filter(|earlier| !deletion.replaces(earlier));
        let (mut count, mut selectors, mut patterns, mut bytes) = (0, 0, 0, 0);
        for deletion in kept.chain([deletion]) {
            count += 1;
            selectors += usize::from(matches!(*deletion.target, Target::Matching(_)));
            patterns += deletion.target.patterns();
            bytes += deletion.target.to_string().len();
        }
        count <= MAX_DELETIONS
            && selectors <= MAX_SELECTORS
            && patterns <= MAX_PATTERNS
            && bytes <= MAX_TEXT_BYTES
    }

    /// Returns these deletions with another one, without those that make no difference anymore.
    fn with(&self, mut deletion: Deletion) -> Self {
        deletion.id = self.last_id + 1;
        let (replaced, mut list): (Vec<_>, Vec<_>) = self
            .list
            .iter()
            .cloned()
            .partition(|earlier| deletion.replaces(earlier));
        // Repeating a deletion doesn't give it more time.
        let times = replaced.iter().map(|earlier| earlier.time);
        deletion.time = times.fold(deletion.time, i64::min);
        list.push(Arc::new(deletion));
        Self::new(list, self.last_id + 1)
    }

    fn without(&self, ids: &HashSet<u64>) -> Self {
        let mut list = self.list.clone();
        list.retain(|deletion| !ids.contains(&deletion.id));
        Self::new(list, self.last_id)
    }
}

/// The deleted ranges of one series in one segment, in order and without overlaps.
#[derive(Clone, Debug, Default)]
pub struct Hidden(Vec<RangeInclusive<i64>>);

impl Hidden {
    /// Returns what is deleted from a segment on disk by some of the series' deletions.
    pub fn on_disk(deletions: &[Arc<Deletion>], segment: &DiskSegment) -> Self {
        if deletions.is_empty() {
            return Self::default();
        }
        Self::new(deletions, |deletion| deletion.concerns(segment))
    }

    /// Returns what is deleted from a segment in memory that came from a certain log.
    pub fn in_memory(deletions: &[Arc<Deletion>], log: u64) -> Self {
        Self::new(deletions, |deletion| deletion.concerns_logs_from(log))
    }

    fn new(deletions: &[Arc<Deletion>], is_concerned: impl Fn(&Deletion) -> bool) -> Self {
        let concerned = deletions.iter().filter(|deletion| is_concerned(deletion));
        let mut ranges: Vec<_> = concerned
            .map(|deletion| (deletion.start, deletion.end))
            .collect();
        ranges.sort_unstable();
        let mut joined: Vec<RangeInclusive<i64>> = Vec::with_capacity(ranges.len());
        for (start, end) in ranges {
            match joined.last_mut() {
                Some(last) if start <= last.end().saturating_add(1) => {
                    *last = *last.start()..=end.max(*last.end());
                }
                _ => joined.push(start..=end),
            }
        }
        Self(joined)
    }

    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns whether every timestamp of a range is deleted.
    pub fn covers(&self, start: i64, end: i64) -> bool {
        let range = self.0.partition_point(|range| *range.end() < end);
        self.0
            .get(range)
            .is_some_and(|range| *range.start() <= start)
    }

    pub fn contains(&self, timestamp: i64) -> bool {
        self.covers(timestamp, timestamp)
    }

    /// Returns the deleted parts of a range.
    pub fn within(&self, start: i64, end: i64) -> Vec<TimeRange> {
        let first = self.0.partition_point(|range| *range.end() < start);
        let overlapping = self.0[first..]
            .iter()
            .take_while(|range| *range.start() <= end);
        overlapping
            .filter_map(|range| {
                TimeRange::new(start.max(*range.start()), end.min(*range.end())).ok()
            })
            .collect()
    }

    /// Returns the parts of a range that are left.
    pub fn around(&self, start: i64, end: i64) -> Vec<(i64, i64)> {
        let mut left = Vec::new();
        let mut next = Some(start);
        for deleted in self.within(start, end) {
            if let Some(from) = next
                && from < deleted.start()
            {
                left.push((from, deleted.start() - 1));
            }
            next = deleted.end().checked_add(1);
        }
        left.extend(next.filter(|&from| from <= end).map(|from| (from, end)));
        left
    }

    pub fn into_ranges(self) -> Vec<RangeInclusive<i64>> {
        self.0
    }
}

/// The files that say which segments are live, and what is deleted from them. They belong together: no list of
/// segments can be stored while it isn't certain which deletions a restart would find.
pub struct Files {
    pub store: SegmentStore,
    /// The last deletion failed, but might be in the file. If the process ended now, it could take effect.
    is_uncertain: bool,
}

impl Files {
    pub const fn new(store: SegmentStore) -> Self {
        Self {
            store,
            is_uncertain: false,
        }
    }
}

impl Engine {
    /// Deletes the points of exactly one series from `start` to `end`, including both. It is durable and in effect
    /// when this returns, whatever [`Durability`](crate::Durability) is, and can't be undone.
    ///
    /// It applies to everything that was written before, and to nothing that is written later. Queries see either
    /// all of its effects or none. The points are gone from all files within a day. Until then, they count towards
    /// [`Engine::point_count`], and a series without any others towards [`Engine::series_count`].
    ///
    /// Deleting points that don't exist is not an error.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::InvalidRange`] when `start` is greater than `end`, and
    /// [`EngineError::DeletionLimit`] if too many deletions are waiting for their points to be removed. Nothing is
    /// deleted then, and neither if the deletion can't be stored. In that case, it can still take effect if the
    /// process ends right afterwards.
    pub fn delete_series(
        &self,
        series: SeriesKey,
        start: i64,
        end: i64,
    ) -> Result<(), EngineError> {
        self.shared.delete(Target::Series(series), start, end)
    }

    /// Deletes a time range from every series that satisfies a selector, in one step. See
    /// [`Engine::delete_series`].
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Engine::delete_series`], or another one if the selector is invalid.
    pub fn delete_matching(
        &self,
        selector: Selector,
        start: i64,
        end: i64,
    ) -> Result<(), EngineError> {
        let target = Target::matching(selector.normalized())?;
        self.shared.delete(target, start, end)
    }
}

impl Shared {
    fn delete(&self, target: Target, start: i64, end: i64) -> Result<(), EngineError> {
        if start > end {
            return Err(EngineError::InvalidRange);
        }
        if !target.can_be_stored() {
            return Err(EngineError::InvalidDeletion);
        }
        let target = Arc::new(target);
        let deletion = |first_log, first_segment| Deletion {
            id: 0,
            first_log,
            first_segment,
            time: self.now().wall,
            start,
            end,
            target: Arc::clone(&target),
        };

        // Each deletion between two writes adds a segment, however small. Waiting for them to reach the disk keeps
        // their number low. It mostly happens here, where no write has to wait as well.
        let is_crowded = || self.read_memory().sealed_count() >= MAX_WAITING_SEGMENTS;
        self.signals.wait_for_progress(|_| !is_crowded());
        let mut log = self.lock_log();
        self.signals.wait_for_progress(|_| !is_crowded());
        // Nobody else adds one while the log is locked.
        if is_crowded() || !self.deletions().has_room_for(&deletion(0, 0)) {
            return Err(EngineError::DeletionLimit);
        }

        // Everything that was written so far is now in an older log, or in a segment that was started already.
        self.start_log_for_deletion(&mut log)?;
        let mut files = self.settled_files()?;
        let current = self.deletions();
        if !files
            .store
            .required_files()
            .contains(RequiredFiles::DELETIONS)
        {
            // In this order, because a database that requires the file can't be opened without it.
            self.store_deletions(&current)?;
            self.with_reserve(|| Ok(files.store.require(RequiredFiles::DELETIONS)?))?;
            self.reach(Stage::DeletionsRequired)?;
        }
        let deletion = deletion(log.number, files.store.next_segment());
        let deletions = Arc::new(current.with(deletion));
        files.is_uncertain = true;
        let stored = self
            .store_deletions(&deletions)
            .and_then(|()| Ok(self.reach(Stage::DeletionStored)?));
        if let Err(error) = stored {
            // If this fails as well, it is repeated before anything else is stored that depends on it.
            let _ = self.settle(&mut files);
            return Err(error);
        }
        files.is_uncertain = false;
        self.write_memory().set_deletions(deletions);
        drop(files);
        drop(log);
        self.metrics.deletions.increment();
        info!(%target, start, end, "deleted points");
        self.signals.request();
        Ok(())
    }

    /// Makes sure that the active log has no writes yet, so that its number tells older ones from newer ones.
    fn start_log_for_deletion(&self, log: &mut ActiveLog) -> Result<(), EngineError> {
        let path = logs::path(&self.directory, log.number);
        // The log can have writes that memory lacks, if it was replayed or if undoing a failed write failed.
        let is_unused = self.read_memory().active().is_empty()
            && fs::metadata(path).map_err(WalError::from)?.len() == 0;
        if is_unused {
            return Ok(());
        }
        self.try_replace_log(log)
    }

    /// Deletions make room, so they can use the space that is kept for that.
    fn store_deletions(&self, deletions: &Deletions) -> Result<(), EngineError> {
        let stored = deletions.to_stored();
        self.with_reserve(|| Ok(store_deletions(&self.directory, &stored)?))
    }

    /// Returns all deletions that reads have to consider.
    ///
    /// Must not be called while the lock on memory is held, because this takes it again. If a write waited for it in
    /// between, neither could go on. Whoever has the lock uses [`Memory::deletions`](crate::memory::Memory::deletions).
    pub fn deletions(&self) -> Arc<Deletions> {
        self.read_memory().deletions()
    }

    /// Removes deletions from the list whose points are gone from all files.
    pub fn retire_deletions(
        &self,
        files: &mut Files,
        finished: &HashSet<u64>,
    ) -> Result<(), EngineError> {
        let deletions = Arc::new(self.deletions().without(finished));
        // It doesn't matter if a restart finds those that were finished.
        self.store_deletions(&deletions)?;
        files.is_uncertain = false;
        self.reach(Stage::DeletionsRetired)?;
        self.write_memory().set_deletions(deletions);
        Ok(())
    }

    /// Locks the files that say which segments are live, to change them.
    pub fn settled_files(&self) -> Result<MutexGuard<'_, Files>, EngineError> {
        let mut files = self.lock_files();
        self.settle(&mut files)?;
        Ok(files)
    }

    /// Makes sure that a deletion that failed can't take effect after a restart anymore.
    ///
    /// Every segment that was started since then has a number that says that the deletion was carried out on it. It
    /// wasn't, so if such a segment became live first, only some of the points would be deleted.
    fn settle(&self, files: &mut Files) -> Result<(), EngineError> {
        if files.is_uncertain {
            self.store_deletions(&self.deletions())?;
            files.is_uncertain = false;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
