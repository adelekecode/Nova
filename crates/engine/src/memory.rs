//! Recent points in memory, divided into segments of bounded size, and what is known about the
//! segments on disk.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque, btree_map},
    fmt,
    sync::{Arc, Mutex, PoisonError, Weak},
    time::{Duration, Instant},
};

use nova_index::{IndexLimits, SeriesIndex};
use nova_query::{Incomplete, TimeRange};
use nova_storage::{Gap, Segment as DiskSegment, SegmentStore, SegmentTimes, WalRecord};
use nova_types::{IdMap, Point, SeriesId, SeriesKey, is_stale_marker};
use tracing::warn;

use crate::{EngineError, Hints, SeriesHint};

use crate::deletions::Deletions;

/// What a point can add to memory while its buffer has unused space from growing.
pub const POINT_BYTES: usize = 2 * size_of::<(i64, f64)>();
/// What writing a segment, or merging segments, takes for each series in it until it is done: the index that is
/// built, the same encoded, and the index of the new segment once it is opened. Measured with 344,500 series.
pub const WORK_BYTES_PER_SERIES: usize = 384;
/// What a late point takes on average, as a tree's nodes are partly empty.
const LATE_POINT_BYTES: usize = 32;
/// A point that is late by at most this many others of its series goes between them, instead of with the late ones.
const NEARLY_IN_ORDER: usize = 64;
/// How often the log says that writes are refused, as long as they are.
const WARNING_PERIOD: Duration = Duration::from_secs(60);
/// How often it says that there are nearly too many series.
const SERIES_WARNING_PERIOD: Duration = Duration::from_secs(60 * 60);

/// How much memory an engine uses for its data.
///
/// Sizes are estimates that don't include the allocator's own overhead.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryLimits {
    /// Bytes for all series and their descriptions, the points in memory, and the indexes of segments on
    /// disk. Writes wait for points to be moved to disk and for segments to be merged when this is reached, and are
    /// refused if that doesn't help. A growing buffer can exceed this by up to the size of one segment.
    pub total_bytes: usize,
    /// Points after which a segment is sealed.
    pub segment_points: usize,
    /// Bytes after which a segment is sealed.
    pub segment_bytes: usize,
    /// How long the first point of a segment can be in memory before the segment is sealed. Zero means as long as it
    /// takes to reach the other limits.
    pub segment_age: Duration,
}

impl Default for MemoryLimits {
    /// 2 GiB in total, in segments of one million points, 64 MiB, or ten seconds.
    fn default() -> Self {
        Self {
            total_bytes: 2 * 1024 * 1024 * 1024,
            segment_points: 1_000_000,
            segment_bytes: 64 * 1024 * 1024,
            // Tests that take longer would have segments that they don't expect.
            segment_age: if cfg!(test) {
                Duration::ZERO
            } else {
                Duration::from_secs(10)
            },
        }
    }
}

/// Every series and its points.
///
/// Writes go to the active segment. Once that is full it is sealed: it never changes again, so
/// reads can use it without holding a lock, and it can be written to disk. A point in a later
/// segment replaces one with the same series and timestamp in an earlier segment. Every segment on
/// disk is earlier than those in memory.
pub struct Memory {
    pub index: SeriesIndex,
    active: Segment,
    /// Oldest first.
    sealed: VecDeque<Sealed>,
    /// How many segments were sealed so far.
    sealed_so_far: u64,
    /// Oldest first.
    disk: Arc<Vec<Arc<DiskSegment>>>,
    disk_points: usize,
    disk_index_bytes: usize,
    /// What segments that are written and merges take until they are done. See [`WORK_BYTES_PER_SERIES`].
    working_bytes: usize,
    /// The most that [`Memory::start_work`] counted at once, for tests.
    #[cfg(test)]
    pub peak_working_bytes: usize,
    /// Segments that left memory or the disk while queries still read them, and what they take. They count until the
    /// last query lets go of them.
    lingering: Vec<(Weak<Segment>, usize)>,
    lingering_on_disk: Vec<(Weak<DiskSegment>, usize)>,
    /// Set while memory is short on the machine, so that no series are created.
    refuses_series: bool,
    /// What the descriptions of series take. They are kept elsewhere.
    pub description_bytes: usize,
    /// What was deleted, but may still be in some of the segments. Kept here so that whoever locks the memory sees
    /// segments and deletions that belong together.
    deletions: Arc<Deletions>,
    /// How far each rollup is with the segments on disk. Kept here for the same reason.
    rollups: Arc<Vec<RollupPlace>>,
    /// How many rounds of each rollup recorded how far it is, so that a read can tell whether one did meanwhile.
    recorded_rounds: Arc<BTreeMap<u64, u64>>,
    /// Points of whole segments that can't be read, or that this database never got.
    lost: Lost,
    /// The series of writes that are being stored. They may not have any points yet. Writes to series that exist
    /// add theirs while others read, which is why this has a lock of its own.
    storing: Mutex<Vec<SeriesId>>,
    /// When the log last said that writes are refused.
    warned: Option<Instant>,
    /// Whether new series have to leave room for points. Those that were stored earlier don't.
    pub limits_series: bool,
    max_series: usize,
    /// When the log last said that there are nearly too many series.
    warned_of_series: Option<Instant>,
    limits: MemoryLimits,
}

/// How far a rollup is with the segments on disk.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RollupPlace {
    /// The number of the rollup.
    pub number: u64,
    /// How many of the segments, from the oldest on, have no points that it lacks.
    pub done: usize,
    /// Until when its values can't be calculated again, because some of the points may be gone.
    pub frozen: i64,
}

impl RollupPlace {
    /// That of a rollup that isn't known yet.
    const fn new(number: u64) -> Self {
        Self {
            number,
            done: 0,
            frozen: i64::MIN,
        }
    }

    /// Finds that of a rollup.
    pub fn find(places: &[Self], number: u64) -> Self {
        let mut places = places.iter();
        let place = places.find(|place| place.number == number);
        place.copied().unwrap_or(Self::new(number))
    }
}

/// What fills the memory when a write is refused, in bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryFull {
    /// The limit. See [`MemoryLimits::total_bytes`].
    pub limit: usize,
    /// All series and their descriptions.
    pub series: usize,
    /// The indexes of segments on disk.
    pub segment_indexes: usize,
    /// The points that aren't on disk yet.
    pub points: usize,
}

impl fmt::Display for MemoryFull {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            limit,
            series,
            segment_indexes,
            points,
        } = self;
        write!(
            formatter,
            "the memory limit of {limit} bytes is reached: series take {series}, the indexes of segments \
             {segment_indexes}, and points {points}"
        )?;
        if is_short(series + segment_indexes, *limit) {
            formatter.write_str(". Raise max_memory_bytes, or shorten the retention")?;
        }
        Ok(())
    }
}

/// Returns whether so little memory is left for points that writes may soon be refused, although points can be
/// moved to disk.
///
/// The rest has to be enough for the points of one segment and, once they are on disk, for its index.
const fn is_short(lasting: usize, limit: usize) -> bool {
    lasting >= limit / 4 * 3
}

/// Remembers a segment that has left, if anybody else still holds it, and forgets those that nobody holds any more.
fn linger<T>(lingering: &mut Vec<(Weak<T>, usize)>, segment: &Arc<T>, bytes: usize) {
    lingering.retain(|(segment, _)| segment.strong_count() > 0);
    // The engine's own reference is the one that is let go now.
    if Arc::strong_count(segment) > 1 {
        lingering.push((Arc::downgrade(segment), bytes));
    }
}

/// A segment that is waiting to be written to disk.
#[derive(Clone)]
pub struct Sealed {
    pub segment: Arc<Segment>,
    /// If set, this segment and those before it hold everything in the logs before this one.
    pub next_log: Option<u64>,
    /// When it was sealed.
    pub since: Instant,
    /// Every point that arrived before this time is in this segment or an earlier one. Not set if the points are from a
    /// log that was replayed.
    pub closed: Option<i64>,
    /// The position in the stream of replication after its last change, if that is known.
    pub end: Option<u64>,
    /// Whether its buffers can still have space for more points, which [`Memory::release_unused`] gives back.
    has_unused: bool,
    /// Tells it from the others that are or were sealed.
    number: u64,
}

/// A live segment that can't be read.
pub struct Unusable {
    number: u64,
    /// The copy of its index, if that can be read.
    index: Option<Arc<DiskSegment>>,
    /// When its points are and how many it has, if that is known.
    times: Option<SegmentTimes>,
    /// Whether its file was deleted on purpose, since all of its points have expired.
    is_released: bool,
}

impl Unusable {
    /// Returns the time in which it may have points of a series within a range, and how many at most, if that is
    /// known. Without the copy of its index, that is the part of the range in which it has points of any series, or all
    /// of it if that isn't known either.
    pub fn missing(
        &self,
        key: &SeriesKey,
        start: i64,
        end: i64,
    ) -> Option<((i64, i64), Option<u64>)> {
        let Some(index) = &self.index else {
            let Some(times) = self.times else {
                return Some(((start, end), None));
            };
            let (start, end) = (times.first.max(start), times.last.min(end));
            return (start <= end).then_some(((start, end), Some(times.points)));
        };
        let blocks = index.get(key)?.blocks(start, end);
        let (mut first, mut last, mut points) = (i64::MAX, i64::MIN, 0_u64);
        for block in blocks {
            let stats = block.stats();
            first = first.min(stats.start);
            last = last.max(stats.end);
            points += u64::from(stats.count);
        }
        (points > 0).then(|| ((first.max(start), last.min(end)), Some(points)))
    }
}

/// Points of segments that this database never got, since the backup or copy that it came from couldn't read them.
/// Only notes in `GAPS` say what they were. Reads look them up by series, and in a short list for notes of every
/// series, since a query reads many series.
#[derive(Default)]
struct LeftOut {
    series: HashMap<Arc<SeriesKey>, TimeRanges>,
    every: TimeRanges,
}

/// All that is known about points that can't be read because their whole segment can't, or isn't there.
#[derive(Clone, Default)]
pub struct Lost {
    unusable: Arc<Vec<Unusable>>,
    left_out: Arc<LeftOut>,
}

impl Lost {
    /// Returns the times within a range in which a series may lack points, and how many at most, if that is known. The
    /// series doesn't have to be in the index.
    pub fn of(
        &self,
        key: &SeriesKey,
        start: i64,
        end: i64,
    ) -> impl Iterator<Item = ((i64, i64), Option<u64>)> + '_ {
        let unusable: Vec<_> = self
            .unusable
            .iter()
            .filter_map(|segment| segment.missing(key, start, end))
            .collect();
        unusable
            .into_iter()
            .chain(self.left_out.missing(key, start, end))
    }

    /// Returns what [`Lost::of`] does, in the form in which answers have it.
    pub fn of_series(
        &self,
        key: &SeriesKey,
        start: i64,
        end: i64,
    ) -> impl Iterator<Item = Incomplete> + '_ {
        let series = key.clone();
        self.of(key, start, end)
            .filter_map(move |((start, end), points)| {
                Some(Incomplete {
                    series: series.clone(),
                    range: TimeRange::new(start, end).ok()?,
                    points,
                })
            })
    }

    /// Returns whether a series is known to lack points, so that the index needs it even if it has no others. A segment
    /// that was deleted on purpose has only points that expired.
    fn names(&self, key: &SeriesKey) -> bool {
        let mut needed = self.unusable.iter().filter(|segment| !segment.is_released);
        self.left_out.series.contains_key(key)
            || needed.any(|segment| {
                let index = segment.index.as_ref();
                index.is_some_and(|index| index.get(key).is_some())
            })
    }

    /// Returns whether nothing is lost.
    pub fn is_empty(&self) -> bool {
        self.unusable.is_empty()
            && self.left_out.series.is_empty()
            && self.left_out.every.0.is_empty()
    }

    /// Returns the times within a range in which there may be points of series that aren't in the index, because
    /// nothing says which ones they are, and how many at most, if that is known.
    pub fn of_unknown_series(&self, start: i64, end: i64) -> Vec<((i64, i64), Option<u64>)> {
        let unlisted = self.unusable.iter();
        let unlisted = unlisted.filter(|segment| segment.index.is_none());
        let ranges = unlisted.map(|segment| {
            let times = segment.times?;
            Some((times.first, times.last, Some(times.points)))
        });
        let Some(mut ranges) = ranges.collect::<Option<Vec<_>>>() else {
            return vec![((start, end), None)];
        };
        if ranges.is_empty() {
            return self.left_out.every.within(start, end).collect();
        }
        ranges.extend_from_slice(&self.left_out.every.0);
        TimeRanges::new(ranges).within(start, end).collect()
    }
}

/// Times in which points may be missing, sorted, without overlaps, and with how many at most, if that is known.
#[derive(Default)]
struct TimeRanges(Vec<(i64, i64, Option<u64>)>);

impl TimeRanges {
    fn new(mut ranges: Vec<(i64, i64, Option<u64>)>) -> Self {
        ranges.sort_unstable_by_key(|&(start, ..)| start);
        let mut joined: Vec<(i64, i64, Option<u64>)> = Vec::with_capacity(ranges.len());
        for (start, end, points) in ranges {
            match joined.last_mut() {
                Some(last) if start <= last.1 => {
                    last.1 = last.1.max(end);
                    last.2 = last.2.zip(points).map(|(a, b)| a.saturating_add(b));
                }
                _ => joined.push((start, end, points)),
            }
        }
        Self(joined)
    }

    /// Returns those within a range, cut to it.
    fn within(&self, start: i64, end: i64) -> impl Iterator<Item = ((i64, i64), Option<u64>)> + '_ {
        let first = self.0.partition_point(|&(_, last, _)| last < start);
        let ranges = self.0[first..]
            .iter()
            .take_while(move |&&(first, ..)| first <= end);
        ranges.map(move |&(first, last, points)| ((first.max(start), last.min(end)), points))
    }
}

impl LeftOut {
    /// Learns the notes of whole segments, or of all points of a series in a segment.
    fn new(notes: Vec<Gap>, mut share: impl FnMut(SeriesKey) -> Arc<SeriesKey>) -> Self {
        let mut series: HashMap<SeriesKey, Vec<_>> = HashMap::new();
        let mut every = Vec::new();
        for note in notes {
            let points = (note.points != u64::MAX).then_some(note.points);
            let range = (note.start, note.end, points);
            match note.series {
                Some(key) => series.entry(key).or_default().push(range),
                None => every.push(range),
            }
        }
        Self {
            series: series
                .into_iter()
                .map(|(key, ranges)| (share(key), TimeRanges::new(ranges)))
                .collect(),
            every: TimeRanges::new(every),
        }
    }

    /// Returns the times in which a series may lack points within a range, and how many at most, if that is known.
    fn missing(
        &self,
        key: &SeriesKey,
        start: i64,
        end: i64,
    ) -> impl Iterator<Item = ((i64, i64), Option<u64>)> + '_ {
        let series = self.series.get(key).into_iter();
        let series = series.flat_map(move |ranges| ranges.within(start, end));
        series.chain(self.every.within(start, end))
    }
}

impl Memory {
    /// Creates an empty memory that accepts any number of series.
    pub fn new(limits: MemoryLimits) -> Self {
        Self {
            index: SeriesIndex::new(IndexLimits::NONE),
            active: Segment::default(),
            sealed: VecDeque::new(),
            sealed_so_far: 0,
            disk: Arc::default(),
            disk_points: 0,
            disk_index_bytes: 0,
            working_bytes: 0,
            #[cfg(test)]
            peak_working_bytes: 0,
            lingering: Vec::new(),
            lingering_on_disk: Vec::new(),
            refuses_series: false,
            description_bytes: 0,
            deletions: Arc::default(),
            rollups: Arc::default(),
            recorded_rounds: Arc::default(),
            lost: Lost::default(),
            storing: Mutex::default(),
            warned: None,
            limits_series: false,
            max_series: usize::MAX,
            warned_of_series: None,
            limits,
        }
    }

    /// Learns which live segments can't be read from the store.
    pub fn set_unusable(&mut self, store: &SegmentStore) {
        let unusable = store.unusable().iter().map(|segment| Unusable {
            number: segment.number,
            index: segment.index.clone(),
            times: segment.times,
            is_released: segment.is_released,
        });
        self.lost.unusable = Arc::new(unusable.collect());
    }

    /// Learns what the store has at a start: the segments on disk, those that can't be read, and what notes say that
    /// segments had which this database never got. The index gets the series in those notes too, as it does those of
    /// segments that can't be read, so that reads find them and say what they lack. The numbers of those segments stay
    /// unused, so that the notes never apply to a segment of this database.
    pub fn learn_store(&mut self, store: &mut SegmentStore, left_out: Vec<Gap>) {
        if let Some(highest) = left_out.iter().map(|note| note.segment).max() {
            store.skip_segments_before(highest.saturating_add(1));
        }
        for segment in store.segments() {
            self.add_disk_segment(Arc::clone(segment));
        }
        self.set_unusable(store);
        self.set_left_out(left_out);
    }

    /// Learns the notes about segments that this database never got, in place of those before.
    pub fn set_left_out(&mut self, notes: Vec<Gap>) {
        let left_out = LeftOut::new(notes, |key| self.index.share(key));
        self.lost.left_out = Arc::new(left_out);
    }

    /// Returns what is known about points of whole segments that can't be read, or that this database never got.
    pub const fn lost(&self) -> &Lost {
        &self.lost
    }

    /// Returns whether a live segment can't be read.
    pub fn is_unusable(&self, number: u64) -> bool {
        let mut unusable = self.lost.unusable.iter();
        unusable.any(|segment| segment.number == number)
    }

    /// Returns how many live segments can't be read.
    pub fn unusable_count(&self) -> usize {
        self.lost.unusable.len()
    }

    /// Returns how many live segments can't be read although their points are still needed, and of how many of them
    /// the series aren't known either.
    pub fn missing_segments(&self) -> (usize, usize) {
        let missing = self.lost.unusable.iter();
        let missing = missing.filter(|segment| !segment.is_released);
        let unlisted = missing.clone().filter(|segment| segment.index.is_none());
        (missing.count(), unlisted.count())
    }

    /// Adds a segment on disk that could be read again, in the same place as in the store.
    pub fn insert_disk_segment(&mut self, segment: Arc<DiskSegment>, order: &[Arc<DiskSegment>]) {
        let position = order.iter().position(|live| Arc::ptr_eq(live, &segment));
        let before = position.map_or(&[][..], |position| &order[..position]);
        let disk = Arc::make_mut(&mut self.disk);
        let after = disk
            .iter()
            .rposition(|known| before.iter().any(|live| Arc::ptr_eq(live, known)));
        self.disk_points += usize::try_from(segment.points()).unwrap_or(usize::MAX);
        self.disk_index_bytes += segment.index_bytes();
        disk.insert(after.map_or(0, |after| after + 1), segment);
    }

    /// Returns the deletions that apply to some of the segments.
    pub fn deletions(&self) -> Arc<Deletions> {
        Arc::clone(&self.deletions)
    }

    pub fn set_deletions(&mut self, deletions: Arc<Deletions>) {
        self.deletions = deletions;
    }

    /// Returns how far each rollup is with the segments on disk.
    pub const fn rollups(&self) -> &Arc<Vec<RollupPlace>> {
        &self.rollups
    }

    pub fn set_rollups(&mut self, places: Vec<RollupPlace>) {
        self.rollups = Arc::new(places);
    }

    /// Records how far the rollups are after a round of `rollup`, or after the store learnt of rounds, such as those of
    /// a primary. These may have written the first values of some series, so it counts a round for every rollup whose
    /// place changed, and for `rollup`.
    pub fn note_recorded_rounds(&mut self, rollup: Option<u64>, places: Vec<RollupPlace>) {
        let changed = places
            .iter()
            .filter(|place| RollupPlace::find(&self.rollups, place.number) != **place)
            .map(|place| place.number);
        let changed: BTreeSet<_> = changed.chain(rollup).collect();
        for number in changed {
            self.count_round(number);
        }
        self.set_rollups(places);
    }

    /// Counts a round of a rollup that may have written the first values of some series, see [`Self::recorded_rounds`].
    pub fn count_round(&mut self, rollup: u64) {
        *Arc::make_mut(&mut self.recorded_rounds)
            .entry(rollup)
            .or_default() += 1;
    }

    /// Returns how many rounds of each rollup recorded how far it is, or calculated again periods that a deletion cut.
    pub const fn recorded_rounds(&self) -> &Arc<BTreeMap<u64, u64>> {
        &self.recorded_rounds
    }

    /// Returns whether a segment that a rollup isn't done with has a point before some time, of its only source, or of
    /// any series if it has more than one.
    pub fn has_late_points(&self, rollup: u64, time: i64, source: Option<&SeriesKey>) -> bool {
        let Some(last) = time.checked_sub(1) else {
            return false;
        };
        let done = RollupPlace::find(&self.rollups, rollup).done;
        let mut on_disk = self.disk.iter().skip(done).filter(|segment| {
            let span = segment.span();
            span.is_some_and(|(oldest, _)| oldest <= last)
        });
        let mut in_memory = self
            .segments()
            .filter(|segment| segment.oldest.is_some_and(|oldest| oldest <= last));
        let Some(source) = source else {
            return in_memory.next().is_some() || on_disk.next().is_some();
        };
        let id = self.index.id(source);
        id.is_some_and(|id| in_memory.any(|segment| segment.starts_by(id, last)))
            || on_disk.any(|segment| {
                let series = segment.get(source);
                series.is_some_and(|series| series.blocks(i64::MIN, last).len() > 0)
            })
    }

    /// Records which log the next points are from. There must be none yet that aren't sealed.
    pub fn start_log(&mut self, number: u64) {
        debug_assert!(self.active.is_empty());
        self.active.log = number;
    }

    /// Finds or creates the series of every record, adding those it creates to `created`. There must be room for
    /// `bytes` already.
    ///
    /// With `is_careful`, nothing is created if the new series may not have room next to these bytes. Removed series
    /// leave a trace in the index for a while, which could take the room of other writes.
    pub fn resolve(
        &mut self,
        (records, hints): (&[WalRecord], &[(usize, Arc<SeriesHint>)]),
        bytes: usize,
        is_careful: bool,
        created: &mut Vec<SeriesId>,
    ) -> Result<Vec<(SeriesId, Point)>, EngineError> {
        // Points of one series are mostly next to each other, and share its key. Comparing keys that are shared is
        // quick.
        let mut last: Option<(&SeriesKey, SeriesId)> = None;
        let mut found = Hints::new(hints);
        let known = records
            .iter()
            .enumerate()
            .map(|(at, WalRecord { series, point })| {
                let hint = found.at(at);
                let id = match last {
                    Some((key, id)) if key == series => id,
                    _ => self.find(series, hint)?,
                };
                last = Some((series, id));
                Some((id, point.clone()))
            });
        if let Some(known) = known.collect() {
            return Ok(known);
        }
        let mut found = Hints::new(hints);
        self.make_room_for_series()?;
        if is_careful {
            let series = records.iter().map(|record| &record.series);
            self.check_room(bytes + self.index.growth_bytes_of_all(series))?;
        }
        let resolved = records
            .iter()
            .enumerate()
            .map(|(at, WalRecord { series, point })| {
                let hint = found.at(at);
                let id = if let Some(id) = self.find(series, hint) {
                    id
                } else {
                    self.make_room_for_series()?;
                    let id = self.index.get_or_create(series)?;
                    created.push(id);
                    if let Some(hint) = hint {
                        hint.set(id);
                    }
                    id
                };
                Ok((id, point.clone()))
            });
        let resolved = resolved.collect::<Result<_, EngineError>>()?;
        self.check_room(bytes)?;
        Ok(resolved)
    }

    /// Returns the identifier of a series, if it exists. A hint saves working out the hash of its key, and is updated.
    pub fn find(&self, series: &SeriesKey, hint: Option<&SeriesHint>) -> Option<SeriesId> {
        let Some(hint) = hint else {
            return self.index.id(series);
        };
        // An identifier is never used for another series, and keys are mostly shared, so this is quick.
        if let Some(id) = hint.get()
            && self.index.key(id) == Some(series)
        {
            return Some(id);
        }
        let id = self.index.id(series)?;
        hint.set(id);
        Some(id)
    }

    /// Refuses new series from now on if they don't leave enough room for points.
    pub fn limit_series(&mut self, limits: IndexLimits) {
        self.index.set_limits(limits);
        self.max_series = limits.series;
        self.limits_series = true;
        self.warn_of_series();
    }

    /// Returns an error if there are so many series, with descriptions that take this many bytes, that points would
    /// soon have no room.
    ///
    /// Series can take three quarters of the memory. Each counts twice, because every segment on disk that has the
    /// series needs some memory for it too. With short names, this is enough for about six segments.
    pub fn check_room_with(&self, description_bytes: usize) -> Result<(), EngineError> {
        if self.refuses_series {
            return Err(EngineError::MemoryShort);
        }
        let (used, most) = self.memory_for_series(description_bytes);
        if self.limits_series && used > most {
            let limit = self.limits.total_bytes;
            return Err(EngineError::SeriesMemoryLimit { limit });
        }
        Ok(())
    }

    /// Does the same as [`Memory::check_room_with`] for the descriptions there are, but first compacts the index if a
    /// new series would be refused and removed series take enough of it that this may give room. Only creating series
    /// calls it, so writes to series that exist never wait for it.
    pub fn make_room_for_series(&mut self) -> Result<(), EngineError> {
        self.make_room_with(self.description_bytes)
    }

    /// Does the same for when the descriptions of series take this many bytes.
    pub fn make_room_with(&mut self, description_bytes: usize) -> Result<(), EngineError> {
        let checked = self.check_room_with(description_bytes);
        if matches!(checked, Err(EngineError::SeriesMemoryLimit { .. }))
            && self.index.is_worth_compacting()
        {
            self.index.compact();
            return self.check_room_with(description_bytes);
        }
        checked
    }

    /// Returns how much memory counts for series if their descriptions take this many bytes, and how much can.
    fn memory_for_series(&self, description_bytes: usize) -> (usize, usize) {
        let used = 2 * self.index.approximate_bytes() + description_bytes;
        (used, self.limits.total_bytes / 4 * 3)
    }

    /// Returns what is wrong if there are nearly too many series, so that writes may soon be refused.
    pub fn series_warning(&self) -> Option<String> {
        let is_most = |used: usize, most: usize| used >= most - most / 5;
        let (series, most) = (self.index.len(), self.max_series);
        if is_most(series, most) {
            return Some(format!(
                "there are {series} series, and writes can't create more than {most}. Raise max_series, or use \
                 labels with fewer values"
            ));
        }
        let (used, most) = self.memory_for_series(self.description_bytes);
        (self.limits_series && is_most(used, most)).then(|| {
            format!(
                "the {series} series take up {} of the {most} bytes of memory that they can, and writes can't create \
                 more than that. Raise max_memory_bytes, or use fewer or shorter labels",
                used.min(most)
            )
        })
    }

    /// Says in the log that there are nearly too many series, but not after every write that creates some.
    pub fn warn_of_series(&mut self) {
        let is_due = |warned: Instant| warned.elapsed() >= SERIES_WARNING_PERIOD;
        if self.warned_of_series.is_none_or(is_due)
            && let Some(warning) = self.series_warning()
        {
            warn!(see = "docs/guides/problems/many-series.md", "{warning}");
            self.warned_of_series = Some(Instant::now());
        }
    }

    /// Returns what takes up the memory.
    pub fn usage(&self) -> MemoryFull {
        MemoryFull {
            limit: self.limits.total_bytes,
            series: self.series_bytes(),
            segment_indexes: self.disk_index_bytes,
            points: self.point_bytes(),
        }
    }

    /// Removes series that were created for writes that did not happen.
    pub fn forget(&mut self, created: impl IntoIterator<Item = SeriesId>) {
        for id in created {
            self.index.remove(id);
        }
    }

    /// Keeps series in the index until [`Memory::finish_storing`], even if they have no points.
    pub fn start_storing(&self, series: impl IntoIterator<Item = SeriesId>) {
        let mut storing = self.storing.lock().unwrap_or_else(PoisonError::into_inner);
        storing.extend(series);
    }

    pub fn finish_storing(&mut self) {
        self.storing_mut().clear();
    }

    fn storing_mut(&mut self) -> &mut Vec<SeriesId> {
        self.storing
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Removes those of some series from the index that have no points, for example because a write to
    /// them failed. This looks at every segment on disk for each series, so that each is only wanted once.
    pub fn forget_unused(&mut self, series: HashSet<SeriesId>) {
        for id in series {
            let Some(key) = self.index.shared_key(id) else {
                continue;
            };
            if !self.disk.iter().any(|segment| segment.get(&key).is_some()) {
                self.remove_unused(&[&key]);
            }
        }
    }

    /// Removes those of some series from the index that have no points in memory. The caller has made
    /// sure that they have none on disk. Series that are known to lack points stay, since reads wouldn't say so without
    /// them. Returns how many were removed.
    pub fn remove_unused(&mut self, series: &[&SeriesKey]) -> u64 {
        let storing: HashSet<_> = self.storing_mut().iter().copied().collect();
        let mut removed = 0;
        for key in series {
            let Some(id) = self.index.id(key) else {
                continue;
            };
            let has_points = self
                .segments()
                .any(|segment| segment.series.contains_key(&id));
            if !has_points && !storing.contains(&id) && !self.lost.names(key) {
                self.index.remove(id);
                removed += 1;
            }
        }
        removed
    }

    /// Returns whether there is room for a number of points that were not inserted yet.
    #[cfg(test)]
    pub fn has_room_for(&self, points: usize) -> bool {
        self.has_room(points * POINT_BYTES)
    }

    /// Returns whether a number of bytes are free.
    pub fn has_room(&self, bytes: usize) -> bool {
        self.bytes().saturating_add(bytes) <= self.limits.total_bytes
    }

    /// Returns an error if fewer bytes are free.
    pub fn check_room(&self, bytes: usize) -> Result<(), EngineError> {
        if self.has_room(bytes) {
            return Ok(());
        }
        Err(EngineError::MemoryLimit(self.usage()))
    }

    /// Returns whether so little memory is left that segments should be merged to free some of it.
    pub fn is_short(&self) -> bool {
        is_short(
            self.series_bytes() + self.disk_index_bytes,
            self.limits.total_bytes,
        )
    }

    /// Returns the fewest bytes that a merge has to free for being worthwhile when memory is short.
    pub const fn least_relief(&self) -> usize {
        self.limits.total_bytes / 64
    }

    /// Writes to the log that writes are refused and why, but not for every write.
    pub fn warn_of_refusal(&mut self, full: MemoryFull) {
        let is_due = |warned: Instant| warned.elapsed() >= WARNING_PERIOD;
        if self.warned.is_none_or(is_due) {
            warn!(
                see = "docs/guides/problems/memory-short.md",
                "writes are refused because {full}"
            );
            self.warned = Some(Instant::now());
        }
    }

    /// Inserts points in order.
    ///
    /// `arrived` is the time of the wall clock, or `None` if nobody knows when they arrived.
    pub fn insert(
        &mut self,
        points: impl IntoIterator<Item = (SeriesId, Point)>,
        arrived: Option<i64>,
    ) {
        let earlier = if self.active.is_empty() {
            arrived
        } else {
            self.active.arrived
        };
        for (id, point) in points {
            self.active.insert(id, &point);
        }
        self.active.arrived = earlier
            .zip(arrived)
            .map(|(earlier, arrived)| earlier.min(arrived));
        if self.active.first_at.is_none() && !self.active.is_empty() {
            self.active.first_at = Some(Instant::now());
        }
    }

    /// Returns whether the first point of the active segment has been in memory for longer than its limit.
    pub fn is_old(&self) -> bool {
        let age = self.limits.segment_age;
        !age.is_zero()
            && self
                .active
                .first_at
                .is_some_and(|first| first.elapsed() >= age)
    }

    /// Returns whether the active segment should be sealed.
    pub fn is_full(&self) -> bool {
        self.active.points >= self.limits.segment_points.max(1)
            || (self.active.points > 0 && self.active.bytes() >= self.limits.segment_bytes)
    }

    /// Returns what the points of the newest segment take.
    pub fn active_bytes(&self) -> usize {
        self.active.bytes()
    }

    /// Refuses to create series, or allows it again.
    pub const fn refuse_series(&mut self, refuses: bool) {
        self.refuses_series = refuses;
    }

    /// Returns whether the active segment takes up enough of the limit for sealing it early to be
    /// worthwhile. Without this, memory that is full of series would lead to tiny segments.
    pub fn is_worth_sealing(&self) -> bool {
        self.active.points > 0 && self.active.bytes() >= self.limits.total_bytes / 8
    }

    /// Seals the active segment, even if it is empty. See [`Sealed::next_log`] and [`Sealed::closed`].
    ///
    /// This takes as long for a million series as for one, since writes and queries wait for it. So the space that the
    /// buffers have left over stays until [`Memory::release_unused`].
    pub fn seal(&mut self, next_log: Option<u64>, closed: Option<i64>, end: Option<u64>) {
        let next = Segment {
            log: next_log.unwrap_or(self.active.log),
            ..Segment::default()
        };
        let segment = std::mem::replace(&mut self.active, next);
        self.sealed_so_far += 1;
        self.sealed.push_back(Sealed {
            has_unused: !segment.is_empty(),
            number: self.sealed_so_far,
            segment: Arc::new(segment),
            next_log,
            since: Instant::now(),
            closed,
            end,
        });
    }

    /// Returns the sealed segments whose buffers can still have unused space, with their numbers.
    pub fn with_unused(&self) -> Vec<(u64, Arc<Segment>)> {
        let unused = self.sealed.iter().filter(|sealed| sealed.has_unused);
        unused
            .map(|sealed| (sealed.number, Arc::clone(&sealed.segment)))
            .collect()
    }

    fn sealed_mut(&mut self, number: u64) -> Option<&mut Sealed> {
        self.sealed
            .iter_mut()
            .find(|sealed| sealed.number == number)
    }

    /// Gives back the space that the buffers of some series in a sealed segment reserved for more points. Returns
    /// `false` and does nothing if the segment isn't there anymore, and while something else reads it, since it can't
    /// change then.
    pub fn release_unused(&mut self, number: u64, series: &[SeriesId]) -> bool {
        let sealed = self.sealed_mut(number);
        let segment = sealed.and_then(|sealed| Arc::get_mut(&mut sealed.segment));
        segment
            .map(|segment| segment.release_unused(series))
            .is_some()
    }

    /// Notes that the buffers of a sealed segment have no unused space anymore.
    pub fn note_no_unused(&mut self, number: u64) {
        if let Some(sealed) = self.sealed_mut(number) {
            sealed.has_unused = false;
        }
    }

    /// Returns whether one of some series has points that aren't on disk yet.
    pub fn has_points(&self, series: &[SeriesId]) -> bool {
        let mut segments = self.segments().filter(|segment| !segment.is_empty());
        segments.any(|segment| series.iter().any(|id| segment.series.contains_key(id)))
    }

    /// Returns the sealed segments, oldest first.
    pub fn sealed(&self) -> Vec<Arc<Segment>> {
        let sealed = self.sealed.iter();
        sealed.map(|sealed| Arc::clone(&sealed.segment)).collect()
    }

    /// Returns how many segments wait to be written to disk.
    pub fn sealed_count(&self) -> usize {
        self.sealed.len()
    }

    /// Returns the next segment to write to disk.
    pub fn oldest_sealed(&self) -> Option<Sealed> {
        self.sealed.front().cloned()
    }

    /// Drops the oldest sealed segment in favor of its copy on disk, if it had any points.
    pub fn release_oldest(&mut self, copy: Option<Arc<DiskSegment>>) {
        if let Some(sealed) = self.sealed.pop_front() {
            let bytes = sealed.segment.bytes();
            linger(&mut self.lingering, &sealed.segment, bytes);
        }
        if let Some(segment) = copy {
            self.add_disk_segment(segment);
        }
    }

    /// Adds a segment on disk that is later than all others on disk.
    pub fn add_disk_segment(&mut self, segment: Arc<DiskSegment>) {
        self.disk_points += usize::try_from(segment.points()).unwrap_or(usize::MAX);
        self.disk_index_bytes += segment.index_bytes();
        Arc::make_mut(&mut self.disk).push(segment);
    }

    /// Replaces segments on disk that follow each other with the one they were merged into. Without one,
    /// the segments are removed, and don't have to follow each other. Does nothing a second time.
    pub fn replace_disk_segments(
        &mut self,
        replaced: &[Arc<DiskSegment>],
        merged: Option<Arc<DiskSegment>>,
    ) {
        let replaced: HashSet<_> = replaced.iter().map(Arc::as_ptr).collect();
        let mut merged = merged;
        let mut disk = Vec::with_capacity(self.disk.len());
        for segment in self.disk.iter() {
            if !replaced.contains(&Arc::as_ptr(segment)) {
                disk.push(Arc::clone(segment));
                continue;
            }
            self.disk_points -= usize::try_from(segment.points()).unwrap_or(usize::MAX);
            self.disk_index_bytes -= segment.index_bytes();
            linger(&mut self.lingering_on_disk, segment, segment.index_bytes());
            // It takes the place of the first one.
            if let Some(merged) = merged.take() {
                self.disk_points += usize::try_from(merged.points()).unwrap_or(usize::MAX);
                self.disk_index_bytes += merged.index_bytes();
                disk.push(merged);
            }
        }
        self.disk = Arc::new(disk);
    }

    /// Returns the segments on disk, oldest first.
    pub fn disk(&self) -> Arc<Vec<Arc<DiskSegment>>> {
        Arc::clone(&self.disk)
    }

    /// Returns the segment that takes new points.
    pub const fn active(&self) -> &Segment {
        &self.active
    }

    /// Returns the segments in memory, newest first: the one that takes new points, then the sealed ones.
    pub fn newest_first(&self) -> impl Iterator<Item = &Segment> {
        let sealed = self
            .sealed
            .iter()
            .rev()
            .map(|sealed| sealed.segment.as_ref());
        std::iter::once(&self.active).chain(sealed)
    }

    /// Returns the segments on disk, oldest first, without sharing them.
    pub fn disk_segments(&self) -> &[Arc<DiskSegment>] {
        &self.disk
    }

    /// Returns the latest timestamp of any point.
    pub fn newest(&self) -> Option<i64> {
        let on_disk = self.disk.iter().filter_map(|segment| segment.span());
        let in_memory = self.segments().filter_map(|segment| segment.newest);
        on_disk.map(|(_, last)| last).chain(in_memory).max()
    }

    /// Returns the earliest and the latest timestamp of any point, also of those that are deleted or have expired but
    /// are still in a segment.
    pub fn span(&self) -> Option<(i64, i64)> {
        let on_disk = self.disk.iter().filter_map(|segment| segment.span());
        let in_memory = self
            .segments()
            .filter_map(|segment| Some((segment.oldest?, segment.newest?)));
        on_disk
            .chain(in_memory)
            .reduce(|(oldest, newest), (first, last)| (oldest.min(first), newest.max(last)))
    }

    /// Returns the number of points in all segments, including those on disk.
    pub fn points(&self) -> usize {
        self.disk_points + self.segments().map(|segment| segment.points).sum::<usize>()
    }

    /// Estimates the memory used by all series, their descriptions, points, and segment indexes, in bytes.
    pub fn bytes(&self) -> usize {
        self.series_bytes() + self.disk_index_bytes + self.point_bytes()
    }

    /// Estimates all the memory that the engine uses: [`Memory::bytes`], and what segments that are written and
    /// merges take until they are done. That doesn't count toward the room for writes, because merges are what makes
    /// room when series and the indexes of segments fill the memory.
    pub fn counted_bytes(&self) -> usize {
        self.bytes() + self.working_bytes + self.lingering_bytes()
    }

    /// What segments take that left memory or the disk while queries still read them.
    fn lingering_bytes(&self) -> usize {
        let held = |(segment, bytes): &(Weak<Segment>, usize)| {
            (segment.strong_count() > 0).then_some(*bytes)
        };
        let held_on_disk = |(segment, bytes): &(Weak<DiskSegment>, usize)| {
            (segment.strong_count() > 0).then_some(*bytes)
        };
        let in_memory: usize = self.lingering.iter().filter_map(held).sum();
        in_memory
            + self
                .lingering_on_disk
                .iter()
                .filter_map(held_on_disk)
                .sum::<usize>()
    }

    /// Counts what writing or merging this many series takes, until [`Memory::end_work`]. Returns the bytes.
    pub const fn start_work(&mut self, series: usize) -> usize {
        let bytes = series.saturating_mul(WORK_BYTES_PER_SERIES);
        self.working_bytes += bytes;
        #[cfg(test)]
        if self.working_bytes > self.peak_working_bytes {
            self.peak_working_bytes = self.working_bytes;
        }
        bytes
    }

    /// Returns how many bytes are free beside all that is counted, work included.
    pub fn free_for_work(&self) -> usize {
        self.limits.total_bytes.saturating_sub(self.counted_bytes())
    }

    /// Stops counting what [`Memory::start_work`] counted.
    pub const fn end_work(&mut self, bytes: usize) {
        self.working_bytes -= bytes;
    }

    /// Whether writing the points that arrived last as a segment would fit in the memory now, with the work that runs.
    pub fn can_write_active(&self) -> bool {
        let needed = self
            .active
            .series_count()
            .saturating_mul(WORK_BYTES_PER_SERIES);
        self.counted_bytes().saturating_add(needed) <= self.limits.total_bytes
    }

    /// Estimates the memory used by all series and their descriptions, in bytes.
    fn series_bytes(&self) -> usize {
        self.index.approximate_bytes() + self.description_bytes
    }

    /// Estimates the memory used by the points that aren't on disk yet, in bytes.
    pub fn point_bytes(&self) -> usize {
        self.segments().map(Segment::bytes).sum()
    }

    /// Estimates the memory used by the indexes of the segments on disk, in bytes.
    pub const fn disk_index_bytes(&self) -> usize {
        self.disk_index_bytes
    }

    fn segments(&self) -> impl Iterator<Item = &Segment> {
        let sealed = self.sealed.iter().map(|sealed| sealed.segment.as_ref());
        sealed.chain([&self.active])
    }
}

/// The points of many series that were written during one period.
#[derive(Default)]
pub struct Segment {
    series: IdMap<Buffer>,
    points: usize,
    buffer_bytes: usize,
    /// The latest timestamp of any point.
    newest: Option<i64>,
    /// The earliest timestamp of any point.
    oldest: Option<i64>,
    /// The number of the log that all points are from.
    log: u64,
    /// When the first point arrived.
    first_at: Option<Instant>,
    /// The earliest time that the wall clock had when a point arrived. Not set if nobody knows, as for points from a log.
    arrived: Option<i64>,
}

impl Segment {
    /// Returns the log that all points are from.
    pub const fn log(&self) -> u64 {
        self.log
    }

    pub const fn set_log(&mut self, log: u64) {
        self.log = log;
    }

    /// Returns the latest timestamp of any point.
    pub const fn newest(&self) -> Option<i64> {
        self.newest
    }

    /// Returns the earliest timestamp of any point.
    pub const fn oldest(&self) -> Option<i64> {
        self.oldest
    }

    /// Returns the earliest time that the wall clock had when a point arrived, if it is known for all of them.
    pub const fn arrived(&self) -> Option<i64> {
        self.arrived
    }

    /// Returns the point of one series with the latest timestamp up to `end`.
    pub fn newest_until(&self, id: SeriesId, end: i64) -> Option<Point> {
        let buffer = self.series.get(&id)?;
        let timestamps = &buffer.timestamps;
        // Usually all of them are early enough, which the last one shows without a search.
        let count = if timestamps.last().is_some_and(|&last| last <= end) {
            timestamps.len()
        } else {
            timestamps.partition_point(|&time| time <= end)
        };
        let in_order = count
            .checked_sub(1)
            .map(|last| Point::new(buffer.timestamps[last], buffer.values[last]));
        let late = buffer.late.range(..=end).next_back();
        let late = late.map(|(&timestamp, &value)| Point::new(timestamp, value));
        // Late points never have the timestamp of one in order.
        in_order
            .into_iter()
            .chain(late)
            .max_by_key(|point| point.timestamp)
    }

    fn insert(&mut self, id: SeriesId, point: &Point) {
        let buffer = self.series.entry(id).or_default();
        let bytes_before = buffer.bytes();
        if buffer.insert(point) {
            self.points += 1;
        }
        self.buffer_bytes += buffer.bytes() - bytes_before;
        self.newest = self.newest.max(Some(point.timestamp));
        self.oldest = Some(
            self.oldest
                .map_or(point.timestamp, |oldest| oldest.min(point.timestamp)),
        );
    }

    pub fn is_empty(&self) -> bool {
        self.points == 0
    }

    /// Returns every series that has points in the segment.
    pub fn series(&self) -> impl Iterator<Item = SeriesId> {
        self.series.keys().copied()
    }

    /// Returns how many series have points in the segment.
    pub fn series_count(&self) -> usize {
        self.series.len()
    }

    /// Adds the points of one series from `start` to `end` to `output`. They can be out of order,
    /// but no timestamp occurs twice.
    pub fn read(&self, id: SeriesId, start: i64, end: i64, output: &mut Vec<Point>) {
        if let Some(buffer) = self.series.get(&id) {
            buffer.read(start, end, output);
        }
    }

    /// Returns the points of one series from `start` to `end` that were written in time order, as
    /// separate columns.
    pub fn in_order(&self, id: SeriesId, start: i64, end: i64) -> (&[i64], &[f64]) {
        let buffer = self.series.get(&id);
        buffer.map_or((&[], &[]), |buffer| buffer.in_order(start, end))
    }

    /// Returns the points of one series from `start` to `end` that [`Segment::in_order`] lacks, in
    /// time order.
    pub fn late(&self, id: SeriesId, start: i64, end: i64) -> btree_map::Range<'_, i64, f64> {
        let buffer = self.series.get(&id);
        buffer.map_or_else(btree_map::Range::default, |buffer| {
            buffer.late.range(start..=end)
        })
    }

    /// Returns whether a series has a point up to `time`.
    fn starts_by(&self, id: SeriesId, time: i64) -> bool {
        self.series.get(&id).is_some_and(|buffer| {
            let in_order = buffer.timestamps.first();
            let late = buffer.late.first_key_value().map(|(first, _)| first);
            in_order.into_iter().chain(late).any(|first| *first <= time)
        })
    }

    /// Calls `found` with the start of each period between `start` and `end` in which a series has points, in order.
    /// `period` returns the first and the last timestamp of a period. Stops at the first error.
    pub fn periods<E>(
        &self,
        id: SeriesId,
        (start, end): (i64, i64),
        period: impl Fn(i64) -> (i64, i64),
        mut found: impl FnMut(i64) -> Result<(), E>,
    ) -> Result<(), E> {
        let (mut in_order, _) = self.in_order(id, start, end);
        let mut from = start;
        while from <= end {
            let late = self.late(id, from, end).next().map(|(&time, _)| time);
            let Some(next) = in_order.first().copied().into_iter().chain(late).min() else {
                return Ok(());
            };
            let (first, last) = period(next);
            found(first)?;
            in_order = &in_order[in_order.partition_point(|&time| time <= last)..];
            let Some(after) = last.checked_add(1) else {
                return Ok(());
            };
            from = after;
        }
        Ok(())
    }

    /// Copies the points of one series from `start` to `end` out of another segment. Only the `last`
    /// values are needed, and older points can be left out. Notes that the series ended don't count as values, since
    /// queries leave them out. Returns the size of the copy.
    pub fn copy_last(
        &mut self,
        from: &Self,
        id: SeriesId,
        start: i64,
        end: i64,
        last: usize,
    ) -> usize {
        let (timestamps, values) = from.in_order(id, start, end);
        let skipped = timestamps.len() - newest_needed(values.iter().rev(), last);
        let late = from.late(id, start, end);
        let late_needed = newest_needed(late.clone().rev().map(|(_, value)| value), last);
        let copy = Buffer {
            timestamps: timestamps[skipped..].to_vec(),
            values: values[skipped..].to_vec(),
            late: late
                .rev()
                .take(late_needed)
                .map(|(&time, &value)| (time, value))
                .collect(),
        };
        let points = copy.timestamps.len() + copy.late.len();
        if points == 0 {
            return 0;
        }
        let bytes = copy.bytes() + size_of::<(SeriesId, Buffer)>();
        self.points += points;
        self.buffer_bytes += copy.bytes();
        self.series.insert(id, copy);
        bytes
    }

    /// Gives back the space that was reserved for more points of some series. The table of the series has none to give
    /// back: it doubles only when it has to, and nothing leaves it.
    fn release_unused(&mut self, series: &[SeriesId]) {
        for id in series {
            let Some(buffer) = self.series.get_mut(id) else {
                continue;
            };
            let before = buffer.bytes();
            buffer.timestamps.shrink_to_fit();
            buffer.values.shrink_to_fit();
            self.buffer_bytes -= before - buffer.bytes();
        }
    }

    fn bytes(&self) -> usize {
        self.table_bytes() + self.buffer_bytes
    }

    fn table_bytes(&self) -> usize {
        // A hash table leaves an eighth of its slots empty and keeps a byte of metadata for each.
        let slots = self.series.capacity() * 8 / 7;
        slots * (size_of::<(SeriesId, Buffer)>() + 1)
    }

    /// Estimates the memory that the points of one series use, with its share of the table, in bytes.
    pub fn series_bytes(&self, id: SeriesId) -> usize {
        let buffer = self.series.get(&id);
        buffer.map_or(0, |buffer| {
            buffer.bytes() + self.table_bytes() / self.series.len()
        })
    }
}

/// Returns how many values, from the newest, hold the newest `last` ones that are more than a note that the series
/// ended.
fn newest_needed<'a>(newest_first: impl Iterator<Item = &'a f64>, last: usize) -> usize {
    let (mut needed, mut found) = (0, 0);
    for &value in newest_first {
        if found == last {
            break;
        }
        needed += 1;
        found += usize::from(!is_stale_marker(value));
    }
    needed
}

/// The points of one series in a segment, stored as separate columns.
#[derive(Default)]
struct Buffer {
    /// Strictly ascending.
    timestamps: Vec<i64>,
    /// The value at each timestamp.
    values: Vec<f64>,
    /// Points that arrived after more than [`NEARLY_IN_ORDER`] newer ones. Keeping them apart means that a late point
    /// never has to move all the points after it. Their timestamps are not in `timestamps`.
    late: BTreeMap<i64, f64>,
}

impl Buffer {
    /// Adds a point or replaces the one with its timestamp. Returns whether the timestamp is new.
    fn insert(&mut self, point: &Point) -> bool {
        let &Point { timestamp, value } = point;
        if self.timestamps.last().is_none_or(|&last| last < timestamp) {
            self.timestamps.push(timestamp);
            self.values.push(value);
            return true;
        }
        // Points that are only a little late are usual when several clients write at once. Among the newest ones, they
        // move few others.
        let newest = self.timestamps.len().saturating_sub(NEARLY_IN_ORDER);
        let position = match self.timestamps[newest..].binary_search(&timestamp) {
            Ok(position) => {
                self.values[newest + position] = value;
                return false;
            }
            Err(0) if newest > 0 => match self.timestamps[..newest].binary_search(&timestamp) {
                Ok(position) => {
                    self.values[position] = value;
                    return false;
                }
                Err(_) => return self.late.insert(timestamp, value).is_none(),
            },
            Err(position) => newest + position,
        };
        if let Some(earlier) = self.late.get_mut(&timestamp) {
            // The point replaces one that came late before. Each timestamp is only in one place.
            *earlier = value;
            return false;
        }
        self.timestamps.insert(position, timestamp);
        self.values.insert(position, value);
        true
    }

    fn in_order(&self, start: i64, end: i64) -> (&[i64], &[f64]) {
        let from = self.timestamps.partition_point(|&time| time < start);
        let until = self.timestamps.partition_point(|&time| time <= end);
        (&self.timestamps[from..until], &self.values[from..until])
    }

    fn read(&self, start: i64, end: i64, output: &mut Vec<Point>) {
        let (timestamps, values) = self.in_order(start, end);
        output.extend(
            timestamps
                .iter()
                .zip(values)
                .chain(self.late.range(start..=end))
                .map(|(&timestamp, &value)| Point::new(timestamp, value)),
        );
    }

    fn bytes(&self) -> usize {
        self.timestamps.capacity() * size_of::<i64>()
            + self.values.capacity() * size_of::<f64>()
            + self.late.len() * LATE_POINT_BYTES
    }
}

/// Sorts points that were read from several segments, oldest segment first. Of those with the same
/// timestamp, only the one from the newest segment remains.
pub fn merge(points: &mut Vec<Point>) {
    let is_merged = |pair: &[Point]| pair[0].timestamp < pair[1].timestamp;
    if points.windows(2).all(is_merged) {
        return;
    }
    // This sort keeps the order of equal timestamps, and is fast when its input is mostly sorted.
    points.sort_by_key(|point| point.timestamp);
    points.dedup_by(|newer, kept| {
        let is_same = newer.timestamp == kept.timestamp;
        if is_same {
            kept.value = newer.value;
        }
        is_same
    });
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};

    use nova_index::IndexLimits;
    use nova_storage::WalRecord;
    use nova_types::{Point, STALE_MARKER, SeriesId, SeriesKey};
    use proptest::prelude::*;

    use super::{Memory, MemoryLimits, Segment, merge};

    fn insert(memory: &mut Memory, id: SeriesId, timestamp: i64, value: f64) {
        memory.insert([(id, Point::new(timestamp, value))], None);
        if memory.is_full() {
            memory.seal(None, None, None);
        }
    }

    /// Adds a point as if many newer ones of its series had come before it.
    fn insert_late(memory: &mut Memory, id: SeriesId, timestamp: i64, value: f64) {
        let segment = &mut memory.active;
        let buffer = segment.series.entry(id).or_default();
        assert!(buffer.late.insert(timestamp, value).is_none());
        segment.points += 1;
        segment.buffer_bytes += super::LATE_POINT_BYTES;
    }

    /// Several clients that write at once send many points a little late, which go between the others.
    #[test]
    fn points_that_are_a_little_late_are_in_order() {
        let mut memory = Memory::new(MemoryLimits::default());
        let id = SeriesId(1);
        let late = i64::try_from(super::NEARLY_IN_ORDER).unwrap();
        for time in (0..200).step_by(2) {
            insert(&mut memory, id, time, 1.0);
        }
        // Each of these is late by fewer points than the limit, except the first.
        for time in [199 - 2 * late - 2, 199 - 2 * late + 2, 197, 199, 201] {
            insert(&mut memory, id, time, 2.0);
        }
        insert(&mut memory, id, 197, 3.0);
        let buffer = &memory.active().series[&id];
        assert_eq!(
            buffer.late.keys().collect::<Vec<_>>(),
            [&(199 - 2 * late - 2)]
        );
        assert!(buffer.timestamps.is_sorted());
        assert_eq!(memory.points(), 105);
        let points = read(&memory, id, 0, 999);
        assert_eq!(points.len(), 105);
        assert_eq!(
            points
                .iter()
                .find(|point| point.timestamp == 197)
                .map(|point| point.value),
            Some(3.0)
        );
    }

    fn read(memory: &Memory, id: SeriesId, start: i64, end: i64) -> Vec<Point> {
        let mut points = Vec::new();
        for segment in memory.sealed() {
            segment.read(id, start, end, &mut points);
        }
        memory.active().read(id, start, end, &mut points);
        merge(&mut points);
        points
    }

    /// `LAST` leaves out the notes that a series ended, so the copy for it needs as many values without them.
    #[test]
    fn a_copy_for_the_last_values_goes_past_notes_that_a_series_ended() {
        const END: f64 = f64::from_bits(STALE_MARKER);
        let mut memory = Memory::new(MemoryLimits::default());
        let id = SeriesId(1);
        for (time, value) in [(10, 1.0), (11, 2.0), (12, END), (13, END), (14, 3.0)] {
            insert(&mut memory, id, time, value);
        }
        // These came late.
        for (time, value) in [(5, 4.0), (6, 5.0), (8, END), (9, END)] {
            insert_late(&mut memory, id, time, value);
        }
        let copied = |last| {
            let mut copy = Segment::default();
            copy.copy_last(memory.active(), id, 0, 99, last);
            let mut points = Vec::new();
            copy.read(id, 0, 99, &mut points);
            // Late points come after the others.
            let mut times: Vec<_> = points.into_iter().map(|point| point.timestamp).collect();
            times.sort_unstable();
            times
        };
        assert_eq!(copied(0), []);
        // Each part keeps enough by itself, since either can hold the newest values.
        assert_eq!(copied(1), [6, 8, 9, 14]);
        assert_eq!(copied(2), [5, 6, 8, 9, 11, 12, 13, 14]);
        assert_eq!(copied(3), [5, 6, 8, 9, 10, 11, 12, 13, 14]);
        assert_eq!(copied(usize::MAX), [5, 6, 8, 9, 10, 11, 12, 13, 14]);
    }

    fn timestamp() -> impl Strategy<Value = i64> {
        prop_oneof![
            8 => 0_i64..60,
            1 => Just(i64::MIN),
            1 => Just(i64::MAX),
        ]
    }

    proptest! {
        /// Whatever the order of writes and wherever segments are sealed, reads return what one
        /// ordered map per series would.
        #[test]
        fn matches_an_ordered_map(
            writes in prop::collection::vec((0_u64..3, timestamp(), -9_i32..9), 0..300),
            segment_points in 1_usize..80,
            ranges in prop::collection::vec((timestamp(), timestamp()), 1..20),
        ) {
            let limits = MemoryLimits { segment_points, ..MemoryLimits::default() };
            let mut memory = Memory::new(limits);
            let mut expected: BTreeMap<(u64, i64), f64> = BTreeMap::new();
            for (id, timestamp, value) in writes {
                let value = f64::from(value);
                insert(&mut memory, SeriesId(id), timestamp, value);
                expected.insert((id, timestamp), value);
                prop_assert!(memory.active().points < segment_points);
            }
            for id in 0..3 {
                for &(start, end) in &ranges {
                    let (start, end) = (start.min(end), start.max(end));
                    let points: Vec<_> = expected
                        .range((id, start)..=(id, end))
                        .map(|(&(_, timestamp), &value)| Point::new(timestamp, value))
                        .collect();
                    prop_assert_eq!(read(&memory, SeriesId(id), start, end), points);
                }
            }
        }
    }

    /// Creates a series through the path that writes take.
    fn create(memory: &mut Memory, number: usize) -> Result<SeriesId, &'static str> {
        let series: SeriesKey = format!(
            r#"cpu{{host="web-{number:06}",region="eu-{}"}}"#,
            number % 3
        )
        .parse()
        .unwrap();
        let records = [WalRecord {
            series,
            point: Point::new(0, 1.0),
        }];
        let mut created = Vec::new();
        let resolved = memory.resolve((&records, &[]), 0, false, &mut created);
        resolved
            .map(|resolved| resolved[0].0)
            .map_err(|error| error.code())
    }

    /// Series that come and go near the limit are never refused while they fit: what removed series leave behind is
    /// compacted away first. One that really doesn't fit still is.
    #[test]
    fn series_that_come_and_go_near_the_limit_are_not_refused() {
        let limits = MemoryLimits {
            total_bytes: 1024 * 1024,
            ..MemoryLimits::default()
        };
        let mut memory = Memory::new(limits);
        memory.limit_series(IndexLimits::default());
        let mut live = VecDeque::new();
        let fill = |memory: &mut Memory, live: &mut VecDeque<SeriesId>, next: &mut usize| loop {
            match create(memory, *next) {
                Ok(id) => live.push_back(id),
                Err(code) => break code,
            }
            *next += 1;
        };
        let mut next = 0;
        assert_eq!(
            fill(&mut memory, &mut live, &mut next),
            "SERIES_MEMORY_LIMIT"
        );
        let most = live.len();
        assert!(most > 500, "{most}");

        // Removed series that are not compacted yet take less than an eighth of the series, so a quarter is enough room.
        while live.len() > most / 4 * 3 {
            memory.index.remove(live.pop_front().unwrap());
        }
        for _ in 0..10 * most {
            let id =
                create(&mut memory, next).unwrap_or_else(|code| panic!("series {next}: {code}"));
            next += 1;
            live.push_back(id);
            memory.index.remove(live.pop_front().unwrap());
        }

        assert_eq!(
            fill(&mut memory, &mut live, &mut next),
            "SERIES_MEMORY_LIMIT"
        );
        let again = live.len();
        assert!(
            (most / 8 * 7..=most / 8 * 9).contains(&again),
            "{again} of {most}"
        );
    }

    #[test]
    fn a_sealed_segment_does_not_change() {
        let limits = MemoryLimits {
            segment_points: 2,
            ..MemoryLimits::default()
        };
        let mut memory = Memory::new(limits);
        let id = SeriesId(0);
        insert(&mut memory, id, 1, 1.0);
        insert(&mut memory, id, 2, 1.0);
        let sealed = memory.sealed();
        assert_eq!(sealed.len(), 1);

        insert(&mut memory, id, 1, 9.0);
        let mut before = Vec::new();
        sealed[0].read(id, 0, 9, &mut before);
        assert_eq!(before, [Point::new(1, 1.0), Point::new(2, 1.0)]);
        assert_eq!(
            read(&memory, id, 0, 9),
            [Point::new(1, 9.0), Point::new(2, 1.0)]
        );
    }

    #[test]
    fn segments_are_sealed_by_size() {
        let limits = MemoryLimits {
            segment_bytes: 64 * 1024,
            ..MemoryLimits::default()
        };
        let mut memory = Memory::new(limits);
        for timestamp in 0..100_000 {
            // Half of the points arrive late.
            let timestamp = if timestamp % 2 == 0 {
                timestamp
            } else {
                -timestamp
            };
            insert(&mut memory, SeriesId(0), timestamp, 1.0);
            // A buffer that doubles can pass the limit by as much again.
            assert!(memory.active().bytes() < 2 * limits.segment_bytes);
        }
        assert!(memory.sealed().len() > 20);
        assert_eq!(memory.points(), 100_000);
        assert!(memory.bytes() >= 100_000 * 16);
    }

    #[test]
    fn sealed_segments_give_back_unused_space_in_parts() {
        let mut memory = Memory::new(MemoryLimits::default());
        let ids: Vec<_> = (0..100).map(SeriesId).collect();
        // One more than a power of two, so that each buffer has much left over.
        for timestamp in 0..1025 {
            for &id in &ids {
                insert(&mut memory, id, timestamp, 1.0);
            }
        }
        insert_late(&mut memory, ids[0], -5, 2.0);
        memory.seal(None, None, None);
        let before = memory.bytes();
        let unused = memory.with_unused();
        assert_eq!(unused.len(), 1);
        let number = unused[0].0;
        // A query that reads the segment keeps it as it is.
        assert!(!memory.release_unused(number, &ids));
        assert_eq!(memory.bytes(), before);
        drop(unused);

        assert!(memory.release_unused(number, &ids[..50]));
        let half = memory.bytes();
        assert!(half < before);
        // Series that the segment doesn't have don't matter.
        assert!(memory.release_unused(number, &ids[50..]));
        assert!(memory.release_unused(number, &[SeriesId(1000)]));
        memory.note_no_unused(number);
        assert!(memory.with_unused().is_empty());
        assert!(!memory.release_unused(number + 1, &ids));

        // Both parts gave back the same, and what is counted is what the buffers have.
        assert_eq!(half - memory.bytes(), before - half);
        let segment = &memory.sealed()[0];
        let counted: usize = segment.series.values().map(super::Buffer::bytes).sum();
        assert_eq!(segment.buffer_bytes, counted);
        assert!(counted < 100 * 1025 * 16 + 100, "{counted}");
        assert_eq!(read(&memory, ids[0], -5, 2000).len(), 1026);
        assert_eq!(read(&memory, ids[99], -5, 2000).len(), 1025);
    }

    /// Writes and queries wait while a segment is sealed, so that must not touch each series.
    #[test]
    fn sealing_leaves_the_buffers_of_the_series_alone() {
        let mut memory = Memory::new(MemoryLimits::default());
        for timestamp in 0..5 {
            insert(&mut memory, SeriesId(0), timestamp, 1.0);
        }
        let capacity = |segment: &Segment| segment.series[&SeriesId(0)].timestamps.capacity();
        let before = capacity(memory.active());
        assert!(before > 5);
        memory.seal(None, None, None);
        assert_eq!(capacity(&memory.sealed()[0]), before);
        // An empty one has nothing to give back.
        memory.seal(None, None, None);
        assert_eq!(memory.with_unused().len(), 1);
    }

    #[test]
    fn writing_a_segment_counts_by_series_until_it_is_done() {
        let limits = MemoryLimits {
            total_bytes: 1 << 20,
            ..MemoryLimits::default()
        };
        let mut memory = Memory::new(limits);
        for id in 0..1000 {
            insert(&mut memory, SeriesId(id), 0, 1.0);
        }
        let before = memory.bytes();
        assert!(memory.can_write_active());
        let working = memory.start_work(1000);
        let work = 1000 * super::WORK_BYTES_PER_SERIES;
        assert_eq!(memory.counted_bytes(), before + work);
        // Writes still have the same room, since merges are what makes some.
        assert_eq!(memory.bytes(), before);
        memory.end_work(working);
        assert_eq!(memory.counted_bytes(), before);

        // A segment of these series no longer fits while something else takes most of the memory.
        let other =
            memory.start_work((limits.total_bytes - before) / super::WORK_BYTES_PER_SERIES - 100);
        assert!(!memory.can_write_active());
        memory.end_work(other);
        assert!(memory.can_write_active());
    }

    #[test]
    fn a_segment_that_a_query_reads_counts_until_the_query_ends() {
        let mut memory = Memory::new(MemoryLimits::default());
        for id in 0..100 {
            insert(&mut memory, SeriesId(id), 0, 1.0);
        }
        memory.seal(None, None, None);
        let with_points = memory.counted_bytes();
        // A query holds the sealed segment while it is moved to disk.
        let read = memory.sealed();
        memory.release_oldest(None);
        assert!(memory.bytes() < with_points);
        assert_eq!(memory.counted_bytes(), with_points);
        drop(read);
        assert!(memory.counted_bytes() < with_points);

        // Without a query, it leaves at once.
        insert(&mut memory, SeriesId(0), 1, 1.0);
        memory.seal(None, None, None);
        memory.release_oldest(None);
        assert_eq!(memory.counted_bytes(), memory.bytes());
    }
}
