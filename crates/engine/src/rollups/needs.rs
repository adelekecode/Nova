//! What rollups still need, so that it can't be removed.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

use nova_storage::{DeletedValues, RollupProgress, Segment, SegmentStore, segment_number};
use nova_types::SeriesKey;

use super::{RollupRule, Rollups};
use crate::{
    Shared,
    deletions::{Deletion, Deletions},
    memory::{RollupPlace, Sealed},
};

/// Which points every rollup has, at one moment. All others must not be removed because they expired.
#[derive(Clone, Debug)]
pub struct Needs {
    rollups: HashMap<u64, Progress>,
    /// Periods that have to be calculated again from the points that a deletion left.
    waiting: Vec<(Arc<Deletion>, DeletedValues)>,
    /// The last deletion that this knows.
    last_deletion: u64,
    /// On a follower, the numbers of the rollups whose rounds points wait for. For the others, only the periods wait that
    /// have to be calculated again. See [`Shared::rollups_waited_for`](crate::Shared::rollups_waited_for).
    told: Option<HashSet<u64>>,
}

/// Since when a rollup can lack points. While the clock only goes forward, it has every point that arrived before it was
/// complete. But if it was complete by a clock that was ahead, or if the clock was set back since, then points arrive at
/// an earlier time than that, also ones that haven't expired. So these times come from the points that it lacks.
#[derive(Clone, Copy, Debug)]
pub struct Lacking {
    /// Every point that arrived before this time is in the rollup, except for those from `oldest` on.
    arrived: i64,
    /// The earliest timestamp of those points of which nobody knows when they arrived.
    oldest: i64,
}

impl Lacking {
    pub const fn new(complete: i64) -> Self {
        Self {
            arrived: complete,
            oldest: i64::MAX,
        }
    }

    /// Returns whether a segment with points that arrived from some time on would change this. If that time is still to
    /// come, the clock was ahead, so it says nothing.
    fn is_changed_by(&self, arrived: Option<i64>, now: i64) -> bool {
        arrived.is_none_or(|arrived| arrived < self.arrived || arrived > now)
    }

    /// Adds a segment that the rollup isn't done with.
    pub fn add(&mut self, arrived: Option<i64>, oldest: Option<i64>, now: i64) {
        match arrived.filter(|arrived| *arrived <= now) {
            Some(arrived) => self.arrived = self.arrived.min(arrived),
            None => self.oldest = self.oldest.min(oldest.unwrap_or(i64::MAX)),
        }
    }
}

#[derive(Clone, Debug)]
struct Progress {
    lacking: Lacking,
    /// The numbers of the segments that it is done with.
    done: HashSet<u64>,
}

impl Needs {
    /// Collects them from the numbers of all segments, oldest first, how many of these each rollup is done with, and what
    /// each lacks, by its number. A follower gives those whose rounds points wait for.
    pub fn new(
        segments: &[u64],
        rollups: &[RollupProgress],
        lacking: &HashMap<u64, Lacking>,
        deletions: &Deletions,
        told: Option<HashSet<u64>>,
    ) -> Self {
        let progress = |rollup: &RollupProgress| {
            let done = segments.iter().zip(0..rollup.done_segments);
            let progress = Progress {
                // One without an entry is new, and has nothing yet.
                lacking: lacking
                    .get(&rollup.number)
                    .copied()
                    .unwrap_or(Lacking::new(i64::MIN)),
                done: done.map(|(number, _)| *number).collect(),
            };
            (rollup.number, progress)
        };
        let waiting = deletions.waiting().flat_map(|deletion| {
            let values = deletion.waiting_values();
            values.map(|values| (Arc::clone(deletion), values.clone()))
        });
        Self {
            rollups: rollups.iter().map(progress).collect(),
            waiting: waiting.collect(),
            last_deletion: deletions.last_id(),
            told,
        }
    }

    /// Returns whether all of this still holds. A rollup never needs more than before, unless points are deleted, or a
    /// follower waits for it only now or isn't one anymore. `told` is as in [`Needs::new`].
    pub fn include(&self, deletions: &Deletions, told: Option<&HashSet<u64>>) -> bool {
        let mut waiting = deletions.waiting();
        let knows_all = match (&self.told, told) {
            (None, _) => true,
            (Some(before), Some(now)) => now.is_subset(before),
            (Some(_), None) => false,
        };
        knows_all && !waiting.any(|deletion| deletion.id() > self.last_deletion)
    }

    /// Notes that a segment was written again. A rollup that was done with it is done with the new one, which has no
    /// other points.
    ///
    /// Without this, all of its points would count as needed. If a newer segment then had to wait until the expired
    /// ones among them are gone, it would be written again without end.
    pub fn note_rewritten(&mut self, segment: &Segment, replacement: &Segment) {
        let numbers = segment_number(segment).zip(segment_number(replacement));
        for progress in self.rollups.values_mut() {
            if let Some((number, new)) = numbers
                && progress.done.contains(&number)
            {
                progress.done.insert(new);
            }
        }
    }

    /// Returns the first timestamp of a series in a segment that one of the rollups that select it needs.
    ///
    /// `cutoff` returns the first timestamp that had not expired when every point before some time was in a rollup. Only
    /// whole periods before that can go. Otherwise, a point that arrives later would change a value that can't be
    /// calculated anymore.
    pub fn first_needed<'a>(
        &self,
        rollups: impl Iterator<Item = &'a Arc<RollupRule>>,
        key: &SeriesKey,
        segment: &Segment,
        cutoff: impl Fn(i64) -> i64,
    ) -> i64 {
        let Some(number) = segment_number(segment) else {
            return i64::MIN;
        };
        // What hasn't expired stays in any case, also if nothing waits for any of the rollups.
        let mut first = cutoff(i64::MAX);
        for rule in rollups {
            // First, since these are calculated from what is left, whoever does that. If only some of their points went,
            // nobody would notice that the value is wrong.
            for (deletion, values) in &self.waiting {
                if values.name == rule.rollup.name && deletion.target().includes(key) {
                    first = first.min(first_waiting(rule, values));
                }
            }
            let is_ignored = |told: &HashSet<u64>| !told.contains(&rule.number);
            if self.told.as_ref().is_some_and(is_ignored) {
                continue;
            }
            let progress = self.rollups.get(&rule.number);
            let Some(progress) = progress.filter(|progress| progress.done.contains(&number)) else {
                return i64::MIN;
            };
            let Lacking { arrived, oldest } = progress.lacking;
            first = first.min(rule.period(cutoff(arrived).min(oldest)));
        }
        first
    }
}

/// Returns the start of the first period that a deletion cut and that has to be calculated again.
pub fn first_waiting(rule: &RollupRule, values: &DeletedValues) -> i64 {
    if values.recalculate_first {
        values.start
    } else {
        rule.period(values.end)
    }
}

/// Until when values can't change anymore, for each rollup by its number.
#[derive(Clone, Debug, Default)]
pub struct Frozen(HashMap<u64, i64>);

impl Frozen {
    /// Adds what is removed from a segment. `from` returns the first timestamp of a series that stays.
    pub fn add(&mut self, rollups: &Rollups, segment: &Segment, from: impl Fn(&SeriesKey) -> i64) {
        if rollups.is_empty() {
            return;
        }
        for series in segment.series() {
            let mut rules = rollups.of(series.key()).peekable();
            if rules.peek().is_none() {
                continue;
            }
            let from = from(series.key());
            let removed = from.checked_sub(1);
            if removed.is_some_and(|last| series.blocks(i64::MIN, last).len() > 0) {
                for rule in rules {
                    let frozen = self.0.entry(rule.number).or_insert(i64::MIN);
                    *frozen = from.max(*frozen);
                }
            }
        }
    }

    /// Returns the numbers of the rollups with their times.
    pub fn iter(&self) -> impl Iterator<Item = (u64, i64)> {
        self.0.iter().map(|(&number, &frozen)| (number, frozen))
    }
}

/// What is known about the segments on disk next to what their files and the manifest have. After a restart, this is
/// lost, and some of it is found out again.
#[derive(Debug, Default)]
pub struct Notes {
    segments: HashMap<u64, Note>,
    /// Those that values are being calculated from.
    in_round: HashSet<PathBuf>,
    /// Those that are being merged or written again.
    in_merge: HashSet<PathBuf>,
    /// While a backup decides what belongs to it, nothing is recorded that relies on values in the current log, because
    /// the backup won't have them.
    pub is_backup_starting: bool,
}

#[derive(Clone, Debug, Default)]
struct Note {
    /// Every point that arrived before this time is in this segment or an earlier one. Not set if nobody knows.
    closed: Option<i64>,
    /// The earliest time that the clock had when one of its points arrived. Not set if nobody knows.
    arrived: Option<i64>,
    /// The position in the stream of replication after the last change in it. Not set if nobody knows.
    end: Option<u64>,
    /// The numbers of rollups that have all of its points, or most of them. The manifest may not say so yet.
    covered: HashSet<u64>,
    /// The numbers of rollups that it has no points for.
    unconcerned: HashSet<u64>,
}

impl Notes {
    /// Notes when a new segment of memory stopped to take points.
    pub fn add(&mut self, segment: &Segment, sealed: &Sealed) {
        if let Some(number) = segment_number(segment) {
            let note = Note {
                closed: sealed.closed,
                arrived: sealed.segment.arrived(),
                end: sealed.end,
                ..Note::default()
            };
            self.segments.insert(number, note);
        }
    }

    /// Notes that some segments, in order, have become another one, or are gone.
    pub fn replace(&mut self, replaced: &[Arc<Segment>], merged: Option<&Segment>) {
        let notes = replaced.iter().map(|segment| {
            let note = segment_number(segment).and_then(|number| self.segments.remove(&number));
            note.unwrap_or_default()
        });
        // Their order is that of their times.
        let note = notes.reduce(|earlier, later| Note {
            closed: later.closed,
            arrived: earlier
                .arrived
                .zip(later.arrived)
                .map(|(earlier, later)| earlier.min(later)),
            end: later.end,
            covered: &earlier.covered & &later.covered,
            unconcerned: &earlier.unconcerned & &later.unconcerned,
        });
        if let (Some(number), Some(note)) = (merged.and_then(segment_number), note) {
            self.segments.insert(number, note);
        }
    }

    pub fn closed(&self, segment: &Segment) -> Option<i64> {
        self.get(segment)?.closed
    }

    /// Returns the earliest time that the clock had when a point of a segment arrived, if it is known.
    fn arrived(&self, segment: &Segment) -> Option<i64> {
        self.get(segment)?.arrived
    }

    fn is_unconcerned(&self, segment: &Segment, rollup: u64) -> bool {
        let note = self.get(segment);
        note.is_some_and(|note| note.unconcerned.contains(&rollup))
    }

    /// Returns the position after the last change in a segment, if it is known.
    pub fn end(&self, segment: &Segment) -> Option<u64> {
        self.get(segment)?.end
    }

    pub fn is_covered(&self, segment: &Segment, rollup: u64) -> bool {
        let note = self.get(segment);
        note.is_some_and(|note| note.covered.contains(&rollup))
    }

    /// Notes that a segment has no points for a rollup.
    pub fn note_unconcerned(&mut self, segment: &Segment, rollup: u64) {
        self.cover(segment, rollup);
        if let Some(number) = segment_number(segment) {
            let note = self.segments.entry(number).or_default();
            note.unconcerned.insert(rollup);
        }
    }

    /// Notes that a rollup has the points of a segment.
    pub fn cover(&mut self, segment: &Segment, rollup: u64) {
        if let Some(number) = segment_number(segment) {
            let note = self.segments.entry(number).or_default();
            note.covered.insert(rollup);
        }
    }

    fn get(&self, segment: &Segment) -> Option<&Note> {
        self.segments.get(&segment_number(segment)?)
    }

    /// Claims segments for calculating values. None of them is replaced until this is called again.
    pub fn start_round(&mut self, segments: &[Arc<Segment>]) {
        self.in_round = paths(segments);
    }

    /// Claims segments for a merge, in the same way.
    pub fn start_merge(&mut self, segments: &[Arc<Segment>]) {
        self.in_merge = paths(segments);
    }

    pub fn is_in_merge(&self, segment: &Segment) -> bool {
        self.in_merge.contains(segment.path())
    }

    pub const fn in_round(&self) -> &HashSet<PathBuf> {
        &self.in_round
    }

    /// Returns whether some segments can become one now. All must be live and follow each other.
    pub fn allow_merge(&self, store: &SegmentStore, segments: &[Arc<Segment>]) -> bool {
        let mut inputs = segments.iter();
        if inputs.any(|segment| self.in_round.contains(segment.path())) {
            return false;
        }
        let is_first = |segment: &Arc<Segment>| segment.path() == segments[0].path();
        let Some(first) = store.segments().iter().position(is_first) else {
            return false;
        };
        let end = first + segments.len();
        !divisions(store)
            .iter()
            .any(|&place| first < place && place < end)
    }
}

fn paths(segments: &[Arc<Segment>]) -> HashSet<PathBuf> {
    let paths = segments.iter().map(|segment| segment.path().to_owned());
    paths.collect()
}

/// Returns the positions of segments that can't be merged with the one before, because a rollup is done only with that,
/// or because one that can't be read belongs between them. They are positions among [`SegmentStore::segments`], which
/// only has those that can be read.
pub fn divisions(store: &SegmentStore) -> BTreeSet<usize> {
    let rollups = store.readable_rollups();
    let done = rollups.iter().map(|rollup| rollup.done_segments);
    done.filter_map(|done| usize::try_from(done).ok())
        .chain(store.unusable_places())
        .filter(|&place| 0 < place && place < store.segments().len())
        .collect()
}

impl Shared {
    /// Returns since when each rollup can lack points, by its number.
    pub fn points_lacking(&self, rollups: &Rollups) -> HashMap<u64, Lacking> {
        let rules = rollups.active();
        rules
            .map(|rule| (rule.number, self.points_lacking_in(rule)))
            .collect()
    }

    /// Mostly, no segment has points from before the rollup was complete, so none is looked into.
    fn points_lacking_in(&self, rule: &RollupRule) -> Lacking {
        let mut lacking = Lacking::new(self.complete_time(rule.number));
        if lacking.arrived == i64::MIN {
            return lacking;
        }
        let now = self.now().wall;
        // In this order, since points go from memory to disk. Those that arrive from now on can't have expired by now.
        let in_memory: Vec<_> = {
            let memory = self.read_memory();
            let segments = memory.newest_first().filter(|segment| !segment.is_empty());
            let times = segments.map(|segment| (segment.arrived(), segment.oldest()));
            times
                .filter(|(arrived, _)| lacking.is_changed_by(*arrived, now))
                .collect()
        };
        if !in_memory.is_empty() && self.has_points_in_memory(rule) {
            for (arrived, oldest) in in_memory {
                lacking.add(arrived, oldest, now);
            }
        }
        let (disk, done) = {
            let memory = self.read_memory();
            let place = RollupPlace::find(memory.rollups(), rule.number);
            (memory.disk(), place.done)
        };
        let on_disk: Vec<_> = {
            let notes = &self.lock_files().notes;
            let left = disk.iter().skip(done);
            let left = left.filter(|segment| !notes.is_unconcerned(segment, rule.number));
            let left = left.map(|segment| (segment, notes.arrived(segment)));
            left.filter(|(_, arrived)| lacking.is_changed_by(*arrived, now))
                .collect()
        };
        // Looking at all series can take long, so not while the files are locked.
        for (segment, arrived) in on_disk {
            if segment.series().any(|series| rule.selects(series.key())) {
                lacking.add(arrived, segment.span().map(|(oldest, _)| oldest), now);
            } else {
                let notes = &mut self.lock_files().notes;
                notes.note_unconcerned(segment, rule.number);
            }
        }
        lacking
    }
}
