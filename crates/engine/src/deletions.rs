//! Points that clients deleted, but that may still be in some files.
//!
//! A deletion starts a new log, so that everything written before it is in an older one, or in a segment that
//! was started earlier. It is then stored in a file of its own. From then on, reads leave its points out, and the
//! background thread does so in every file that it writes. `docs/rfcs/0013-deleting-points.md` describes why that
//! never shows a deleted point again, and never removes one that was written later.

use std::{
    collections::{HashMap, HashSet},
    fmt,
    iter::Sum,
    ops::{Add, RangeInclusive, Sub},
    path::Path,
    sync::{Arc, MutexGuard, PoisonError},
};

use nova_index::{MAX_COMPILED_PATTERN_BYTES, Matcher};
use nova_query::TimeRange;
use nova_storage::{
    DeletedValues, RequiredFiles, RollupOutput, RollupProgress, Segment as DiskSegment,
    SegmentStore, StoredDeletion, StoredTarget, Wal, load_deletions, segment_number,
    store_deletions,
};
use nova_types::{LabelSet, MetricName, Selector, SeriesKey};
use tracing::{info, warn};

use crate::{
    ActiveLog, Engine, EngineError, Shared, WalError,
    checkpoint::Stage,
    commands::{Command, Record},
    durability::LockedLog,
    logs,
    rollups::{self, Notes, ValuesToDelete, output_metrics},
};

/// Most deletions whose points may still be in a file, since reads have to consider all of them.
pub const MAX_DELETIONS: usize = 10_000;
/// Most of these with a selector, since each can be compared with every series of its metric.
const MAX_SELECTORS: usize = 1_000;
/// Most regular expressions in all of them together. Each can take up to 256 KiB of memory.
const MAX_PATTERNS: usize = 100;
/// Most memory that the regular expressions of the deletions in a file can take when it is read, as each can take
/// [`MAX_COMPILED_PATTERN_BYTES`]. That is ten times what [`MAX_PATTERNS`] allows, so that a file that Nova wrote is
/// read also after a limit was lowered. This one is never lowered.
const MAX_LOADED_PATTERN_BYTES: usize = 10 * MAX_PATTERNS * MAX_COMPILED_PATTERN_BYTES;
/// Most bytes of all series and selectors, because the whole file is written for each deletion.
const MAX_TEXT_BYTES: usize = 4 * 1024 * 1024;
/// Most segments of memory that can wait for the disk when a deletion starts another one.
const MAX_WAITING_SEGMENTS: usize = 8;
/// How often a deletion lets go of the log to wait for segments to reach the disk, before it waits with it.
const TRIES_WITHOUT_LOG: usize = 4;
/// After this time, a segment is rewritten even if few of its points were deleted. The rest of a day is for
/// getting it done.
pub const DUE_AFTER_MS: i64 = 23 * 60 * 60 * 1000;

/// Whose points were deleted.
#[derive(Debug)]
pub enum Target {
    /// Exactly one series.
    Series(SeriesKey),
    Matching(Matcher),
    /// The values of a rollup for these series.
    Values {
        metrics: Vec<MetricName>,
        of: Arc<Self>,
    },
}

impl Target {
    fn matching(selector: Selector) -> Result<Self, EngineError> {
        Ok(Self::Matching(Matcher::compile(selector)?))
    }

    /// Returns the metric that the client named.
    pub fn metric(&self) -> &MetricName {
        match self {
            Self::Series(series) => &series.metric,
            Self::Matching(matcher) => &matcher.selector().metric,
            Self::Values { of, .. } => of.metric(),
        }
    }

    pub fn includes(&self, key: &SeriesKey) -> bool {
        match self {
            Self::Series(series) => series == key,
            Self::Matching(matcher) => matcher.matches(key),
            Self::Values { metrics, of } => {
                metrics.contains(&key.metric) && of.includes_labels(&key.labels)
            }
        }
    }

    /// Returns whether this includes the series with some labels and the metric that the client named.
    pub fn includes_labels(&self, labels: &LabelSet) -> bool {
        match self {
            Self::Series(series) => series.labels == *labels,
            Self::Matching(matcher) => matcher.matches_labels(|name| labels.get(name)),
            Self::Values { of, .. } => of.includes_labels(labels),
        }
    }

    /// Returns whether this certainly includes every series that the other one does.
    fn includes_all_of(&self, other: &Self) -> bool {
        match (self, other) {
            (_, Self::Series(series)) => self.includes(series),
            (Self::Matching(this), Self::Matching(other)) => this.selector() == other.selector(),
            (Self::Series(_), Self::Matching(_))
            | (Self::Values { .. }, _)
            | (_, Self::Values { .. }) => false,
        }
    }

    fn patterns(&self) -> usize {
        match self {
            Self::Matching(matcher) => rollups::patterns(matcher.selector()),
            Self::Series(_) | Self::Values { .. } => 0,
        }
    }

    /// Returns whether the stored text means exactly this. If it didn't, the database could not be opened again,
    /// or other points would be deleted then.
    fn can_be_stored(&self) -> bool {
        let text = self.to_string();
        match self {
            Self::Series(series) => text.parse().as_ref() == Ok(series),
            Self::Matching(matcher) => text.parse().as_ref() == Ok(matcher.selector()),
            Self::Values { .. } => false,
        }
    }
}

/// Returns what a command deletes.
pub fn deletion_of(command: &Command) -> Result<(Target, i64, i64), EngineError> {
    match command {
        Command::DeleteSeries { series, start, end } => {
            Ok((Target::Series(series.clone()), *start, *end))
        }
        Command::DeleteMatching {
            selector,
            start,
            end,
        } => Ok((Target::matching(selector.clone())?, *start, *end)),
        _ => Err(WalError::Corrupt("the command deletes nothing").into()),
    }
}

impl fmt::Display for Target {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Series(series) => series.fmt(formatter),
            Self::Matching(matcher) => matcher.selector().fmt(formatter),
            Self::Values { of, .. } => write!(formatter, "values of {of}"),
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
    /// What else is deleted, because it comes from these points.
    values: Vec<DeletedValues>,
    /// The same as deletions with the same identifier. A rollup has its own periods, so the times are others.
    of_values: Vec<Arc<Self>>,
}

impl Deletion {
    /// Prepares the deletions of values. Must be called whenever something else has changed.
    fn prepare_values(&mut self) -> Result<(), EngineError> {
        let deletions = self.values.iter().map(|values| {
            let target = match values.output {
                RollupOutput::Named => {
                    let metrics = output_metrics(&values.name, values.functions)?;
                    Target::Values {
                        metrics: metrics.into_iter().map(|(_, metric)| metric).collect(),
                        of: Arc::clone(&self.target),
                    }
                }
                // The one series with the values.
                RollupOutput::Series => Target::Series(values.name.parse().map_err(|error| {
                    EngineError::StoredDeletion(format!(
                        "`{}` was stored, but {error}",
                        values.name
                    ))
                })?),
            };
            Ok(Arc::new(Self {
                start: values.start,
                end: values.end,
                target: Arc::new(target),
                values: Vec::new(),
                of_values: Vec::new(),
                ..*self
            }))
        });
        self.of_values = deletions.collect::<Result<_, EngineError>>()?;
        Ok(())
    }

    pub const fn target(&self) -> &Arc<Target> {
        &self.target
    }

    /// Returns the values that are deleted as well and have to be calculated again for some periods.
    pub fn waiting_values(&self) -> impl Iterator<Item = &DeletedValues> {
        let is_waiting =
            |values: &&DeletedValues| values.recalculate_first || values.recalculate_last;
        self.values.iter().filter(is_waiting)
    }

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
        segment_number(segment).is_none_or(|number| self.concerns_number(number))
    }

    /// Returns whether the segment with a number can hold its points.
    pub const fn concerns_number(&self, segment: u64) -> bool {
        segment < self.first_segment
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
        let covers = |earlier: &DeletedValues| {
            self.values.iter().any(|values| {
                values.name == earlier.name
                    && values.functions.contains(earlier.functions)
                    && values.start <= earlier.start
                    && values.end >= earlier.end
            })
        };
        self.start <= earlier.start
            && self.end >= earlier.end
            && self.target.includes_all_of(&earlier.target)
            && earlier.values.iter().all(covers)
            && earlier.waiting_values().next().is_none()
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
    size: Size,
}

impl Deletions {
    fn new(list: Vec<Arc<Deletion>>, last_id: u64) -> Self {
        let size = list.iter().map(|deletion| Size::of(deletion)).sum();
        Self::with_size(list, last_id, size)
    }

    /// Does the same when the size of all of them together is known already.
    fn with_size(list: Vec<Arc<Deletion>>, last_id: u64, size: Size) -> Self {
        let mut by_series: HashMap<_, Vec<_>> = HashMap::new();
        let mut by_metric: HashMap<_, Vec<_>> = HashMap::new();
        for deletion in &list {
            let deletions = match deletion.target.as_ref() {
                Target::Series(series) => by_series.entry(series.clone()).or_default(),
                Target::Matching(_) | Target::Values { .. } => by_metric
                    .entry(deletion.target.metric().clone())
                    .or_default(),
            };
            deletions.push(Arc::clone(deletion));
            for of_values in &deletion.of_values {
                match of_values.target.as_ref() {
                    Target::Values { metrics, .. } => {
                        for metric in metrics {
                            let deletions = by_metric.entry(metric.clone()).or_default();
                            deletions.push(Arc::clone(of_values));
                        }
                    }
                    Target::Series(series) => {
                        let deletions = by_series.entry(series.clone()).or_default();
                        deletions.push(Arc::clone(of_values));
                    }
                    Target::Matching(_) => {}
                }
            }
        }
        Self {
            list,
            by_series,
            by_metric,
            last_id,
            size,
        }
    }

    /// Returns whether so many wait that room is needed for others, whatever it costs: half of what any of the limits
    /// allows. Beyond the limit, clients can't delete anything.
    pub const fn are_many(&self) -> bool {
        self.size.is_part(2)
    }

    /// Reads the deletions of a database, after [`required::check`](crate::required::check).
    ///
    /// Nothing is checked against the limits, so that lowering one never prevents a restart. Only the memory of their
    /// regular expressions has a limit of its own, which is far higher.
    pub fn load(directory: &Path) -> Result<Self, EngineError> {
        let stored = load_deletions(directory)?.unwrap_or_default();
        let invalid = |text: &str, error: &dyn fmt::Display| {
            EngineError::StoredDeletion(format!("`{text}` was stored, but {error}"))
        };
        let mut list = Vec::with_capacity(stored.len());
        let mut pattern_bytes = 0_usize;
        for (id, deletion) in (1..).zip(stored) {
            let target = match &deletion.target {
                StoredTarget::Series(text) => {
                    Target::Series(text.parse().map_err(|error| invalid(text, &error))?)
                }
                StoredTarget::Matching(text) => {
                    let selector = text.parse().map_err(|error| invalid(text, &error))?;
                    let patterns = rollups::patterns(&selector);
                    pattern_bytes = pattern_bytes
                        .saturating_add(patterns.saturating_mul(MAX_COMPILED_PATTERN_BYTES));
                    if pattern_bytes > MAX_LOADED_PATTERN_BYTES {
                        let error =
                            "the regular expressions of all deletions could take too much memory";
                        return Err(EngineError::StoredDeletion(error.to_owned()));
                    }
                    Target::matching(selector)?
                }
            };
            let mut deletion = Deletion {
                id,
                first_log: deletion.first_log,
                first_segment: deletion.first_segment,
                time: deletion.time,
                start: deletion.start,
                end: deletion.end,
                target: Arc::new(target),
                values: deletion.rollups,
                of_values: Vec::new(),
            };
            deletion.prepare_values()?;
            list.push(Arc::new(deletion));
        }
        let last_id = list.len() as u64;
        Ok(Self::new(list, last_id))
    }

    pub fn to_stored(&self) -> Vec<StoredDeletion> {
        let stored = |deletion: &Arc<Deletion>| StoredDeletion {
            first_log: deletion.first_log,
            first_segment: deletion.first_segment,
            time: deletion.time,
            start: deletion.start,
            end: deletion.end,
            target: match deletion.target.as_ref() {
                Target::Series(series) => StoredTarget::Series(series.to_string()),
                target => StoredTarget::Matching(target.to_string()),
            },
            rollups: deletion.values.clone(),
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
                .flat_map(|deletion| std::iter::once(deletion).chain(&deletion.of_values))
                .filter(|deletion| deletion.target.includes(key))
                .cloned(),
        );
    }

    pub const fn last_id(&self) -> u64 {
        self.last_id
    }

    /// Returns whether points of a metric were deleted since an earlier version of the list.
    pub fn concern_since(&self, earlier: &Self, metric: &MetricName) -> bool {
        let newer = self.list.iter().rev();
        let mut newer = newer.take_while(|deletion| deletion.id > earlier.last_id);
        newer.any(|deletion| deletion.target.metric() == metric)
    }

    /// Returns those with values that have to be calculated again.
    pub fn waiting(&self) -> impl Iterator<Item = &Arc<Deletion>> {
        let is_waiting = |deletion: &&Arc<Deletion>| deletion.waiting_values().next().is_some();
        self.list.iter().filter(is_waiting)
    }

    /// Returns these after the values of a rollup were calculated again for a deletion.
    fn recalculated(&self, id: u64, rollup: &str) -> Result<Self, EngineError> {
        let mut list = self.list.clone();
        for deletion in list.iter_mut().filter(|deletion| deletion.id == id) {
            let mut changed = Deletion {
                target: Arc::clone(&deletion.target),
                values: deletion.values.clone(),
                of_values: Vec::new(),
                ..**deletion
            };
            for values in &mut changed.values {
                if values.name == rollup {
                    (values.recalculate_first, values.recalculate_last) = (false, false);
                }
            }
            changed.prepare_values()?;
            *deletion = Arc::new(changed);
        }
        Ok(Self::new(list, self.last_id))
    }

    /// Returns how much room some of them take. Those that aren't on the list anymore take none.
    pub fn size_of(&self, ids: &HashSet<u64>) -> Size {
        let some = self
            .list
            .iter()
            .filter(|deletion| ids.contains(&deletion.id));
        some.map(|deletion| Size::of(deletion)).sum()
    }

    fn without(&self, ids: &HashSet<u64>) -> Self {
        let mut list = self.list.clone();
        list.retain(|deletion| !ids.contains(&deletion.id));
        Self::new(list, self.last_id)
    }
}

/// A list of deletions that others are added to, before all of them together replace the list that applies.
struct Draft {
    list: Vec<Arc<Deletion>>,
    last_id: u64,
    size: Size,
}

impl Draft {
    fn of(deletions: &Deletions) -> Self {
        Self {
            list: deletions.list.clone(),
            last_id: deletions.last_id,
            size: deletions.size,
        }
    }

    /// Returns how much there is without those that make no difference next to a new one.
    fn size_next_to(&self, deletion: &Deletion) -> Size {
        let replaced = self
            .list
            .iter()
            .filter(|earlier| deletion.replaces(earlier));
        self.size - replaced.map(|earlier| Size::of(earlier)).sum()
    }

    /// Returns whether there is room for another one.
    fn has_room_for(&self, deletion: &Deletion) -> bool {
        (self.size_next_to(deletion) + Size::of(deletion)).is_allowed()
    }

    /// Adds another one, which is newer than all others, and removes those that make no difference anymore. Returns
    /// whether there was room for it. Without room, nothing changes.
    fn add(&mut self, mut deletion: Deletion) -> Result<bool, EngineError> {
        let size = self.size_next_to(&deletion) + Size::of(&deletion);
        if !size.is_allowed() {
            return Ok(false);
        }
        deletion.id = self.last_id + 1;
        // Repeating a deletion doesn't give it more time.
        let replaced = self
            .list
            .iter()
            .filter(|earlier| deletion.replaces(earlier));
        let times = replaced.map(|earlier| earlier.time);
        deletion.time = times.fold(deletion.time, i64::min);
        deletion.prepare_values()?;
        self.size = size;
        self.list.retain(|earlier| !deletion.replaces(earlier));
        self.last_id = deletion.id;
        self.list.push(Arc::new(deletion));
        Ok(true)
    }

    fn finish(self) -> Deletions {
        Deletions::with_size(self.list, self.last_id, self.size)
    }
}

/// What the limits on waiting deletions count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Size {
    count: usize,
    selectors: usize,
    patterns: usize,
    bytes: usize,
}

impl Size {
    fn of(deletion: &Deletion) -> Self {
        let names = deletion.values.iter().map(|values| values.name.len());
        Self {
            count: 1,
            selectors: usize::from(matches!(*deletion.target, Target::Matching(_))),
            patterns: deletion.target.patterns(),
            bytes: deletion.target.to_string().len() + names.sum::<usize>(),
        }
    }

    const fn is_allowed(self) -> bool {
        self.count <= MAX_DELETIONS
            && self.selectors <= MAX_SELECTORS
            && self.patterns <= MAX_PATTERNS
            && self.bytes <= MAX_TEXT_BYTES
    }

    /// Returns whether this is at least the given part of any limit, such as a half for 2.
    pub const fn is_part(self, part: usize) -> bool {
        self.count >= MAX_DELETIONS / part
            || self.selectors >= MAX_SELECTORS / part
            || self.patterns >= MAX_PATTERNS / part
            || self.bytes >= MAX_TEXT_BYTES / part
    }
}

impl Add for Size {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self {
            count: self.count + other.count,
            selectors: self.selectors + other.selectors,
            patterns: self.patterns + other.patterns,
            bytes: self.bytes + other.bytes,
        }
    }
}

impl Sub for Size {
    type Output = Self;

    fn sub(self, other: Self) -> Self {
        Self {
            count: self.count - other.count,
            selectors: self.selectors - other.selectors,
            patterns: self.patterns - other.patterns,
            bytes: self.bytes - other.bytes,
        }
    }
}

impl Sum for Size {
    fn sum<I: Iterator<Item = Self>>(sizes: I) -> Self {
        sizes.fold(Self::default(), Add::add)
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

    /// Returns what is deleted from the segment with a number, which needn't be there anymore.
    pub fn in_numbered(deletions: &[Arc<Deletion>], segment: u64) -> Self {
        Self::new(deletions, |deletion| deletion.concerns_number(segment))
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
    /// What is known about the segments, and who is working on them.
    pub notes: Notes,
    /// The last deletion failed, but might be in the file. If the process ended now, it could take effect.
    is_uncertain: bool,
}

impl Files {
    pub fn new(store: SegmentStore) -> Self {
        Self {
            store,
            notes: Notes::default(),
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
        let command = Command::DeleteSeries { series, start, end };
        self.shared.delete(&command, Record::New)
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
        let command = Command::DeleteMatching {
            selector: selector.normalized(),
            start,
            end,
        };
        self.shared.delete(&command, Record::New)
    }

    /// Carries out several deletions, as [`delete_series`](Self::delete_series) and
    /// [`delete_matching`](Self::delete_matching) do for one, and returns what became of each. This takes hardly longer
    /// than for one, because all of them are stored together.
    ///
    /// They apply to the same points as if they came one after the other. One that is refused doesn't affect the
    /// others. If storing them fails, it fails for all, and each of them can still take effect if the process ends right
    /// afterwards.
    #[must_use]
    pub fn delete_many(&self, requests: Vec<DeleteRequest>) -> Vec<Result<(), EngineError>> {
        let commands: Vec<_> = requests.into_iter().map(Command::from).collect();
        let commands = commands.iter().map(|command| (command, Record::New));
        self.shared.delete_many(&commands.collect::<Vec<_>>())
    }
}

/// A deletion for [`Engine::delete_many`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeleteRequest {
    /// Deletes from exactly one series, see [`Engine::delete_series`].
    Series {
        /// The series.
        series: SeriesKey,
        /// The first timestamp to delete.
        start: i64,
        /// The last timestamp to delete.
        end: i64,
    },
    /// Deletes from every series that satisfies a selector, see [`Engine::delete_matching`].
    Matching {
        /// Which series.
        selector: Selector,
        /// The first timestamp to delete.
        start: i64,
        /// The last timestamp to delete.
        end: i64,
    },
}

impl From<DeleteRequest> for Command {
    fn from(request: DeleteRequest) -> Self {
        match request {
            DeleteRequest::Series { series, start, end } => {
                Self::DeleteSeries { series, start, end }
            }
            DeleteRequest::Matching {
                selector,
                start,
                end,
            } => Self::DeleteMatching {
                selector: selector.normalized(),
                start,
                end,
            },
        }
    }
}

/// A command that deletes points, and what it means.
pub struct Request<'a> {
    command: &'a Command,
    record: Record<'a>,
    target: Arc<Target>,
    start: i64,
    end: i64,
}

impl<'a> Request<'a> {
    pub fn new(
        command: &'a Command,
        record: Record<'a>,
        (target, start, end): (Target, i64, i64),
    ) -> Self {
        Self {
            command,
            record,
            target: Arc::new(target),
            start,
            end,
        }
    }

    /// Returns the values to delete as they are stored, and the names of the rollups with periods whose points are gone
    /// here. A client's own deletion is refused if there are any.
    fn values_to_store(
        &self,
        values: &ValuesToDelete,
        progress: &[RollupProgress],
    ) -> Result<(Vec<DeletedValues>, Vec<String>), EngineError> {
        match self.record {
            Record::New => {
                values.check_frozen(progress)?;
                Ok((values.to_stored(), Vec::new()))
            }
            // Whoever wrote it to a log first has checked that, and this server's log must have the same changes. But each
            // server removes expired points by itself, so this one can be ahead.
            Record::Given(_) | Record::Logged => Ok(values.to_stored_if_known(progress)),
        }
    }

    fn warn_of_unknown(&self, rollups: &[String]) {
        warn!(
            target = %self.target,
            start = self.start,
            end = self.end,
            rollups = rollups.join(", "),
            "a deletion cut periods of rollups whose points have expired here in part, so this server doesn't calculate \
             their values again; until those of its primary come, these periods have none"
        );
    }

    fn deletion(
        &self,
        values: Vec<DeletedValues>,
        time: i64,
        first_log: u64,
        first_segment: u64,
    ) -> Deletion {
        Deletion {
            id: 0,
            first_log,
            first_segment,
            time,
            start: self.start,
            end: self.end,
            target: Arc::clone(&self.target),
            values,
            of_values: Vec::new(),
        }
    }
}

/// Returns the requests that have a result and aren't refused.
fn accepted<'r, 'a>(
    requests: &'r [Request<'a>],
    results: &'r [Result<(), EngineError>],
) -> impl Iterator<Item = &'r Request<'a>> {
    let with_results = requests.iter().zip(results);
    with_results.filter_map(|(request, result)| result.is_ok().then_some(request))
}

/// Replaces every success by an error that all of them have together.
fn fail_all(results: &mut [Result<(), EngineError>], error: EngineError) {
    let mut open: Vec<_> = results.iter_mut().filter(|result| result.is_ok()).collect();
    if let [only] = open.as_mut_slice() {
        **only = Err(error);
        return;
    }
    let error = Arc::new(error);
    for result in open {
        *result = Err(EngineError::Together(Arc::clone(&error)));
    }
}

impl Shared {
    /// Returns what a command deletes, or an error if it can't be carried out whatever the database has.
    pub fn checked_deletion(&self, command: &Command) -> Result<(Target, i64, i64), EngineError> {
        let (target, start, end) = deletion_of(command)?;
        if start > end {
            return Err(EngineError::InvalidRange);
        }
        if !target.can_be_stored() {
            return Err(EngineError::InvalidDeletion);
        }
        match &target {
            Target::Series(series) => self.check_no_output(series)?,
            Target::Matching(matcher) => self.check_selects_no_output(matcher.selector())?,
            Target::Values { .. } => {}
        }
        Ok((target, start, end))
    }

    /// Carries out a deletion. A record of it goes into the log, with replication.
    pub fn delete(&self, command: &Command, record: Record<'_>) -> Result<(), EngineError> {
        let results = self.delete_many(&[(command, record)]);
        results.into_iter().collect()
    }

    /// Carries out deletions together, and returns what became of each. Those that a primary sent must not be skipped, so
    /// nothing is carried out after the first of them that fails, and the results end with it.
    pub fn delete_many(&self, commands: &[(&Command, Record<'_>)]) -> Vec<Result<(), EngineError>> {
        let mut requests = Vec::with_capacity(commands.len());
        let mut checked = Vec::with_capacity(commands.len());
        for &(command, record) in commands {
            let deletion = self.checked_deletion(command);
            let is_last = deletion.is_err() && matches!(record, Record::Given(_));
            checked.push(deletion.map(|deletion| {
                requests.push(Request::new(command, record, deletion));
            }));
            if is_last {
                break;
            }
        }
        if requests.is_empty() {
            return checked;
        }
        let mut log = self.lock_log_to_delete();
        let ready = self.finish_command(&mut log).and_then(|()| {
            // Only with replication, the log gets records of them.
            match self.replication.get() {
                Some(_) => self.leave_suspect_log(&mut log),
                None => Ok(()),
            }
        });
        if let Err(error) = ready {
            fail_all(&mut checked, error);
            return checked;
        }
        let deleted = self.delete_group(&mut log, &requests, &mut false);
        drop(log);
        let mut deleted = deleted.into_iter();
        let mut results = Vec::with_capacity(checked.len());
        for checked in checked {
            match checked {
                Ok(()) => match deleted.next() {
                    Some(result) => results.push(result),
                    None => break,
                },
                Err(error) => results.push(Err(error)),
            }
        }
        results
    }

    /// Locks the log for a deletion, once there is room for another segment in memory.
    fn lock_log_to_delete(&self) -> LockedLog<'_> {
        // Each deletion between two writes adds a segment, however small. Waiting for them to reach the disk keeps
        // their number low. It happens without the log, so that writes go on meanwhile, also when other deletions
        // crowded memory again before this one got the log. Only after some tries does it wait with the log, as a
        // record from the replication stream does, so that it can't wait forever.
        let is_crowded = || self.read_memory().sealed_count() >= MAX_WAITING_SEGMENTS;
        let mut log = self.lock_log();
        for _ in 0..TRIES_WITHOUT_LOG {
            if !is_crowded() {
                break;
            }
            drop(log);
            self.signals.wait_for_progress(|_| !is_crowded());
            log = self.lock_log();
        }
        log
    }

    /// Carries out deletions in their order, as if each came after the one before, but stores them together. Returns what
    /// became of each, as [`Shared::delete_many`] does: one that is refused doesn't affect the others, and if storing them
    /// fails, it fails for all others. Those that the log has a record of are unfinished then.
    ///
    /// The records of all of them come from the same place.
    pub fn delete_group(
        &self,
        log: &mut ActiveLog,
        requests: &[Request<'_>],
        in_log: &mut bool,
    ) -> Vec<Result<(), EngineError>> {
        let mut results = Vec::with_capacity(requests.len());
        if let Err(error) = self.try_delete_group(log, requests, in_log, &mut results) {
            if *in_log && !results.is_empty() {
                let logged = accepted(requests, &results);
                log.unfinished = Some(logged.map(|request| request.command.clone()).collect());
            }
            if results.is_empty() {
                results.extend(requests.iter().map(|_| Ok(())));
            }
            fail_all(&mut results, error);
        }
        results
    }

    /// Adds to `results` which deletions are accepted and which are refused. An error is one of all that aren't refused.
    fn try_delete_group(
        &self,
        log: &mut ActiveLog,
        requests: &[Request<'_>],
        in_log: &mut bool,
        results: &mut Vec<Result<(), EngineError>>,
    ) -> Result<(), EngineError> {
        let is_crowded = || self.read_memory().sealed_count() >= MAX_WAITING_SEGMENTS;
        let blocked = self.busy.on_others();
        self.signals.wait_for_progress(|_| !is_crowded());
        drop(blocked);
        // Nobody else adds one while the log is locked, and neither a rollup nor values.
        let current = self.deletions();
        let mut draft = Draft::of(&current);
        let time = self.now().wall;
        let values = requests
            .iter()
            .map(|request| self.values_of(&request.target, request.start, request.end));
        let values: Vec<_> = values.collect();
        // If the first has no room, the list stays as it is for the second, and so on. So if none has room by itself, none
        // is carried out, and no log is started for them.
        let has_room = |(request, values): (&Request<'_>, &ValuesToDelete)| {
            draft.has_room_for(&request.deletion(values.to_stored(), time, 0, 0))
        };
        if is_crowded() {
            return Err(EngineError::CheckpointFailed);
        }
        if !requests.iter().zip(&values).any(has_room) {
            return Err(self.refuse_for_room());
        }

        // Everything that was written so far is now in an older log, or in a segment that was started already. Records
        // that are carried out again are the only changes of their log already, since nothing is written after them, so
        // their log stays: a new one would hide them from the next start if storing failed again.
        let is_logged = |request: &Request<'_>| matches!(request.record, Record::Logged);
        if !requests.iter().all(is_logged) {
            self.start_empty_log(log)?;
        }
        let mut files = self.settled_files()?;
        let first_segment = files.store.next_segment();
        // The deletions with periods whose points are gone here, with the names of their rollups.
        let mut unknown = Vec::new();
        for (request, values) in requests.iter().zip(&values) {
            // Nothing can expire anymore that is needed to calculate some values again.
            let stored = request.values_to_store(values, files.store.rollups());
            let result = stored.and_then(|(stored, rollups)| {
                let deletion = request.deletion(stored, time, log.number, first_segment);
                let has_room = draft.add(deletion)?;
                if has_room && !rollups.is_empty() {
                    unknown.push((request, rollups));
                }
                has_room.then_some(()).ok_or_else(|| self.refuse_for_room())
            });
            let is_last = result.is_err() && matches!(request.record, Record::Given(_));
            results.push(result);
            if is_last {
                break;
            }
        }
        // The records are the first changes of the new log, so a start can tell whether the deletions were stored.
        let commands = accepted(requests, results).map(|request| (request.command, request.record));
        let commands: Vec<_> = commands.collect();
        if commands.is_empty() {
            return Ok(());
        }
        *in_log = self.log_commands(log, &commands)?;
        if !files
            .store
            .required_files()
            .contains(RequiredFiles::DELETIONS)
        {
            // In this order, because a database that requires the file can't be opened without it.
            self.store_deletions(&current)?;
            self.with_reserve(|| {
                let _waiting = self.busy.on_disk();
                Ok(files.store.require(RequiredFiles::DELETIONS)?)
            })?;
            self.reach(Stage::DeletionsRequired)?;
        }
        let deletions = Arc::new(draft.finish());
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
        let are_many = deletions.are_many();
        self.write_memory().set_deletions(deletions);
        drop(files);
        if are_many {
            self.signals.request_room();
        }
        for Request {
            target, start, end, ..
        } in accepted(requests, results)
        {
            self.metrics.deletions.increment();
            info!(%target, start, end, "deleted points");
        }
        for (request, rollups) in unknown {
            request.warn_of_unknown(&rollups);
        }
        self.signals.request();
        self.rollup_signals.request();
        Ok(())
    }

    /// Has the background thread make room for deletions, and returns the error for one that found none.
    fn refuse_for_room(&self) -> EngineError {
        self.signals.request_room();
        let wait = self.signals.wait_for_room();
        EngineError::DeletionLimit { wait }
    }

    /// Returns whether the last log begins with a deletion that the list lacks, because the process ended before it
    /// was stored. A deletion whose log is still the active one stays in the list, so a stored one is always found.
    pub fn lacks_deletion_of(&self, log: u64) -> bool {
        !self
            .deletions()
            .iter()
            .any(|deletion| deletion.first_log == log)
    }

    /// Notes that the values of a rollup were calculated again for a deletion. They must be durable already.
    pub fn finish_recalculation(
        &self,
        files: &mut Files,
        id: u64,
        (rollup, number): (&str, Option<u64>),
    ) -> Result<(), EngineError> {
        let deletions = Arc::new(self.deletions().recalculated(id, rollup)?);
        // It doesn't matter if a restart does it again.
        self.store_deletions(&deletions)?;
        files.is_uncertain = false;
        // The values may be the first of a series again, as after a round. Not while a read that waits for no round
        // finds the series with values.
        let recording = self
            .round_records
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let mut memory = self.write_memory();
        memory.set_deletions(deletions);
        if let Some(number) = number {
            memory.count_round(number);
        }
        drop(memory);
        drop(recording);
        Ok(())
    }

    /// Makes sure that the active log has no writes yet, so that its number tells older ones from newer ones.
    pub fn start_empty_log(&self, log: &mut ActiveLog) -> Result<(), EngineError> {
        let path = logs::path(&self.directory, log.number);
        // The log can have writes that memory lacks, if it was replayed or if undoing a failed write failed.
        let is_unused =
            self.read_memory().active().is_empty() && !Wal::has_frames_besides_marks(path)?;
        if is_unused {
            return Ok(());
        }
        self.try_replace_log(log)
    }

    /// Deletions make room, so they can use the space that is kept for that.
    fn store_deletions(&self, deletions: &Deletions) -> Result<(), EngineError> {
        let stored = deletions.to_stored();
        self.with_reserve(|| {
            let _waiting = self.busy.on_disk();
            Ok(store_deletions(&self.directory, &stored)?)
        })
    }

    /// Returns all deletions that reads have to consider.
    ///
    /// Must not be called while the lock on memory is held, because this takes it again. If a write waited for it in
    /// between, neither could go on. Whoever has the lock uses [`Memory::deletions`](crate::memory::Memory::deletions).
    pub fn deletions(&self) -> Arc<Deletions> {
        self.read_memory().deletions()
    }

    /// Removes deletions from the list whose points are gone from all files. Returns how much room that made.
    pub fn retire_deletions(
        &self,
        files: &mut Files,
        finished: &HashSet<u64>,
    ) -> Result<Size, EngineError> {
        let current = self.deletions();
        let mut finished = finished.clone();
        if self.replication.get().is_some() {
            // With replication, a deletion is a record at the start of a log. While that log is the last one, a start
            // relies on finding the deletion in the list, so that the record isn't carried out again.
            let active = self.read_memory().active().log();
            let is_active = |deletion: &Arc<Deletion>| deletion.first_log >= active;
            for deletion in current.iter().filter(|deletion| is_active(deletion)) {
                finished.remove(&deletion.id);
            }
            if finished.is_empty() {
                return Ok(Size::default());
            }
        }
        let deletions = Arc::new(current.without(&finished));
        let freed = current.size - deletions.size;
        // It doesn't matter if a restart finds those that were finished.
        self.store_deletions(&deletions)?;
        files.is_uncertain = false;
        self.reach(Stage::DeletionsRetired)?;
        self.write_memory().set_deletions(deletions);
        Ok(freed)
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
