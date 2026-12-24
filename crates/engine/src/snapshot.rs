//! Reading several sets of series as they were at one moment, for calculations that are done elsewhere.
//!
//! What fits is decided by functions of the caller, which can take long for many series. So the index is only locked
//! for a part of them at a time. Identifiers always grow and are never used again. Therefore only the series that got
//! higher ones meanwhile have to be compared before the data is kept, and those are few.

use std::{
    collections::{HashMap, hash_map::Entry},
    ops::ControlFlow,
    sync::Arc,
};

use nova_query::{Execution, QueryError, SeriesPoints, TimeRange};
use nova_types::{MetricName, NameKind, Point, SeriesId, SeriesKey};

use crate::{
    Engine, Shared,
    deletions::Deletions,
    memory::Memory,
    retention::Cutoffs,
    view::{Found, Reader, View, Visible},
};

/// How many names or series to look at before writes get a turn.
const PER_PART: usize = 256;
/// So few new series can be compared while writes wait.
const MAX_LATE_SERIES: u64 = 64;
/// After this many attempts to catch up with new series, writes wait for the rest.
const MAX_ROUNDS: usize = 10;

/// Which series to find, whatever their metric. The caller decides what fits.
#[derive(Clone, Copy)]
pub struct SeriesFilter<'a> {
    /// What all series that fit have in common. The one that fewest series have decides where to search. Without any,
    /// every series is compared.
    pub hints: &'a [Hint<'a>],
    /// Whether a series fits.
    pub fits: &'a dyn Fn(&SeriesKey) -> bool,
}

/// Something that every series has that fits a [`SeriesFilter`].
#[derive(Clone)]
pub enum Hint<'a> {
    /// One of these metrics.
    Metrics(Vec<&'a str>),
    /// This label, with one of these values.
    Label(&'a str, Vec<&'a str>),
    /// A metric with a name for which this is true. It is only used if there is no hint of another kind.
    MetricNames(&'a dyn Fn(&str) -> bool),
}

/// Some series, and which of their points are needed.
#[derive(Clone, Copy)]
pub struct Reading<'a> {
    /// Which series.
    pub filter: SeriesFilter<'a>,
    /// The time of the points.
    pub range: TimeRange,
}

/// Some sets of series, and all that was stored of them at one moment.
///
/// Writes continue while this exists, but the memory and the files that it needs are kept.
pub struct Snapshot<'a> {
    view: View,
    sets: Vec<Set>,
    lacks_series: bool,
    shared: &'a Shared,
}

/// Series, and where each of them is in the view.
type Positions = Vec<(Arc<SeriesKey>, usize)>;

/// The series of one [`Reading`], in the order of their keys.
struct Set {
    keys: Vec<Arc<SeriesKey>>,
    /// Where each of them is in the view.
    positions: Vec<usize>,
    range: TimeRange,
}

impl Engine {
    /// Finds several sets of series, and keeps what is stored of them at this moment. A series can be in more than
    /// one.
    ///
    /// Each set has the series that exist. Not all of them need to have points in the range.
    ///
    /// # Errors
    ///
    /// Returns an error if the sets together have more series than allowed, another limit is exceeded, or the work is
    /// cancelled.
    pub fn snapshot(
        &self,
        readings: &[Reading],
        execution: &mut Execution,
    ) -> Result<Snapshot<'_>, QueryError> {
        let deletions = self.shared.deletions();
        let mut gathered = Gathered {
            readings,
            cutoffs: self.shared.visible(),
            deletions: &deletions,
            max_series: execution.limits().max_series,
            series: Vec::new(),
            positions: HashMap::new(),
            sets: readings.iter().map(|_| Vec::new()).collect(),
            count: 0,
        };
        let mut next = self.shared.read_memory().index.next_id();
        for (set, reading) in readings.iter().enumerate() {
            let filter = &reading.filter;
            let _ = self.search(filter, next, execution, |id, key| {
                gathered.add(set, id, key)?;
                Ok(ControlFlow::Continue(()))
            })?;
        }
        for _ in 0..MAX_ROUNDS {
            let newest = self.shared.read_memory().index.next_id();
            if newest.0 - next.0 <= MAX_LATE_SERIES {
                break;
            }
            let created = (next.0..newest.0).map(SeriesId);
            let _ = self.look_up(created, execution, |id, key| {
                gathered.add_to_all(id, key)?;
                Ok(ControlFlow::Continue(()))
            })?;
            next = newest;
        }
        let memory = self.shared.read_memory();
        for id in (next.0..memory.index.next_id().0).map(SeriesId) {
            if let Some(key) = memory.index.shared_key(id) {
                gathered.add_to_all(id, &key)?;
            }
        }
        let cutoffs = gathered.cutoffs.clone();
        let (mut view, sets) = gathered.keep(&memory, execution)?;
        drop(memory);
        let mut lacks_series = false;
        for Reading { filter, range } in readings {
            let mut metrics = filter.hints.iter().filter_map(|hint| match hint {
                Hint::Metrics(names) => Some(names),
                Hint::Label(..) | Hint::MetricNames(_) => None,
            });
            let Some(names) = metrics.next() else {
                lacks_series |= view.lacks_series(*range);
                continue;
            };
            // Nothing was ever stored under a name that isn't valid.
            for metric in names.iter().filter_map(|name| MetricName::new(*name).ok()) {
                view.note_unknown_series(&metric, *range, Some(&cutoffs));
            }
        }
        for missing in view.take_lost() {
            execution.add_incomplete(&missing)?;
        }
        let sets = sets.into_iter().zip(readings);
        Ok(Snapshot {
            view,
            sets: sets
                .map(|(series, reading)| Set::new(series, reading.range))
                .collect(),
            lacks_series,
            shared: &self.shared,
        })
    }

    /// Calls a function for every series that fits, until it returns [`ControlFlow::Break`].
    ///
    /// Writes never wait for more than a small part of this. The price is that it doesn't show one moment: series that
    /// are created or removed meanwhile can be left out or not.
    ///
    /// # Errors
    ///
    /// Returns an error if the function does, the work takes too long, or it is cancelled.
    pub fn visit_series(
        &self,
        filter: &SeriesFilter,
        execution: &Execution,
        mut found: impl FnMut(&Arc<SeriesKey>) -> Result<ControlFlow<()>, QueryError>,
    ) -> Result<(), QueryError> {
        let next = self.shared.read_memory().index.next_id();
        let _ = self.search(filter, next, execution, |_, key| found(key))?;
        Ok(())
    }

    /// Calls a function for each series with an identifier before `end` that fits.
    fn search(
        &self,
        filter: &SeriesFilter,
        end: SeriesId,
        execution: &Execution,
        mut found: impl FnMut(SeriesId, &Arc<SeriesKey>) -> Result<ControlFlow<()>, QueryError>,
    ) -> Result<ControlFlow<()>, QueryError> {
        // Looks at the series of one metric, or with one value of a label.
        let mut search = |label: Option<&str>, name: &str| {
            let memory = self.shared.read_memory();
            let ids = match label {
                Some(label) => memory.index.ids_with_label(label, name),
                None => memory.index.ids_of_metric(name),
            };
            let ids = ids[..ids.partition_point(|&id| id < end)].to_vec();
            drop(memory);
            self.look_up(ids, execution, |id, key| {
                if (filter.fits)(key) {
                    found(id, key)
                } else {
                    Ok(ControlFlow::Continue(()))
                }
            })
        };
        if let Some((label, mut names)) = self.best_hint(filter.hints) {
            names.sort_unstable();
            names.dedup();
            for name in names {
                if search(label, name)?.is_break() {
                    return Ok(ControlFlow::Break(()));
                }
            }
            return Ok(ControlFlow::Continue(()));
        }
        let can_fit = |name: &str| {
            filter.hints.iter().all(|hint| match hint {
                Hint::MetricNames(fits) => fits(name),
                Hint::Metrics(_) | Hint::Label(..) => true,
            })
        };
        let mut after = None;
        loop {
            execution.check()?;
            let memory = self.shared.read_memory();
            let kind = NameKind::Metric;
            let part = memory.index.names_after(&kind, after.as_deref(), PER_PART);
            drop(memory);
            for metric in part.items.iter().filter(|metric| can_fit(&metric.name)) {
                if search(None, &metric.name)?.is_break() {
                    return Ok(ControlFlow::Break(()));
                }
            }
            if part.next.is_none() {
                return Ok(ControlFlow::Continue(()));
            }
            after = part.next;
        }
    }

    /// Returns the hint that leaves the fewest series to compare, unless none can be looked up: the name of a label,
    /// or none for metrics, and what to look up.
    fn best_hint<'a>(&self, hints: &[Hint<'a>]) -> Option<(Option<&'a str>, Vec<&'a str>)> {
        let memory = self.shared.read_memory();
        let index = &memory.index;
        let sized = hints.iter().filter_map(|hint| match hint {
            Hint::Metrics(names) => {
                let series = names.iter().map(|name| index.ids_of_metric(name).len());
                Some((series.sum::<usize>(), None, names))
            }
            Hint::Label(label, values) => {
                let series = values
                    .iter()
                    .map(|value| index.ids_with_label(label, value).len());
                Some((series.sum(), Some(*label), values))
            }
            Hint::MetricNames(_) => None,
        });
        let (_, label, names) = sized.min_by_key(|(series, ..)| *series)?;
        Some((label, names.clone()))
    }

    /// Calls a function for some series, without those that were removed.
    fn look_up(
        &self,
        ids: impl IntoIterator<Item = SeriesId>,
        execution: &Execution,
        mut found: impl FnMut(SeriesId, &Arc<SeriesKey>) -> Result<ControlFlow<()>, QueryError>,
    ) -> Result<ControlFlow<()>, QueryError> {
        let mut ids = ids.into_iter();
        let mut part: Vec<(SeriesId, Arc<SeriesKey>)> = Vec::with_capacity(PER_PART);
        loop {
            execution.check()?;
            let memory = self.shared.read_memory();
            let mut is_last = true;
            part.extend(ids.by_ref().take(PER_PART).filter_map(|id| {
                is_last = false;
                Some((id, memory.index.shared_key(id)?))
            }));
            drop(memory);
            if is_last {
                return Ok(ControlFlow::Continue(()));
            }
            for (id, key) in part.drain(..) {
                if found(id, &key)?.is_break() {
                    return Ok(ControlFlow::Break(()));
                }
            }
        }
    }
}

/// The series that were found so far.
struct Gathered<'a> {
    readings: &'a [Reading<'a>],
    cutoffs: Cutoffs,
    /// What was deleted when the search began.
    deletions: &'a Deletions,
    max_series: usize,
    /// Each series once, with the range that contains everything that is needed of it.
    series: Vec<Found>,
    positions: HashMap<SeriesId, usize>,
    /// Where the series of each reading are.
    sets: Vec<Vec<usize>>,
    /// How many series the sets have together.
    count: usize,
}

impl Gathered<'_> {
    /// Adds a series to a set, unless all that is needed of it has expired.
    fn add(&mut self, set: usize, id: SeriesId, key: &Arc<SeriesKey>) -> Result<(), QueryError> {
        let range = self.readings[set].range;
        let position = match self.positions.entry(id) {
            Entry::Occupied(entry) => {
                let found = &mut self.series[*entry.get()];
                if found.visible.start > range.end() {
                    return Ok(());
                }
                let (start, end) = (found.range.start(), found.range.end());
                found.range = TimeRange::new(start.min(range.start()), end.max(range.end()))?;
                *entry.get()
            }
            Entry::Vacant(entry) => {
                let visible = Visible::new(key, &self.cutoffs, self.deletions);
                if visible.start > range.end() {
                    return Ok(());
                }
                self.series.push(Found {
                    id,
                    key: Arc::clone(key),
                    visible,
                    range,
                });
                *entry.insert(self.series.len() - 1)
            }
        };
        self.count += 1;
        if self.count > self.max_series {
            return Err(QueryError::SeriesLimit(self.max_series));
        }
        self.sets[set].push(position);
        Ok(())
    }

    /// Adds a series to every set that it fits into.
    fn add_to_all(&mut self, id: SeriesId, key: &Arc<SeriesKey>) -> Result<(), QueryError> {
        for (set, reading) in self.readings.iter().enumerate() {
            if (reading.filter.fits)(key) {
                self.add(set, id, key)?;
            }
        }
        Ok(())
    }

    /// Keeps all that is stored of the series, and returns the sets with their keys.
    fn keep(
        self,
        memory: &Memory,
        execution: &mut Execution,
    ) -> Result<(View, Vec<Positions>), QueryError> {
        // A series that was removed since it was found can exist again with another identifier.
        let exists = |found: &Found| memory.index.key(found.id).is_some();
        let exists: Vec<_> = self.series.iter().map(exists).collect();
        let sets = self.sets.into_iter().map(|positions| {
            let existing = positions.into_iter().filter(|&position| exists[position]);
            let key = |position: usize| Arc::clone(&self.series[position].key);
            existing.map(|position| (key(position), position)).collect()
        });
        let sets = sets.collect();
        let found = self.series.into_iter();
        // None of them is left out, because at least one set needs something of it that hasn't expired.
        let view = View::capture(memory, found, usize::MAX, self.deletions, execution)?;
        Ok((view, sets))
    }
}

impl Set {
    fn new(mut series: Positions, range: TimeRange) -> Self {
        series.sort_unstable();
        let (keys, positions) = series.into_iter().unzip();
        Self {
            keys,
            positions,
            range,
        }
    }
}

impl Snapshot<'_> {
    /// Returns the series of a set, each once, in ascending order.
    ///
    /// # Panics
    ///
    /// If there is no set with this number. They have the order of the readings.
    #[must_use]
    pub fn series(&self, set: usize) -> &[Arc<SeriesKey>] {
        &self.sets[set].keys
    }

    /// Returns whether series may be missing that nobody knows, because segments that had them can't be read. Where the
    /// metric is known, [`Execution::incomplete`] names it instead.
    #[must_use]
    pub const fn lacks_series(&self) -> bool {
        self.lacks_series
    }

    /// Returns something that reads points, and keeps files open for that. It leaves out blocks that can't be read,
    /// as other queries do, and [`Execution::incomplete`] names them.
    #[must_use]
    pub fn reader(&self) -> SnapshotReader<'_> {
        let metrics = &self.shared.metrics;
        let reader = self.view.reader(&metrics.blocks_read).with_gaps(
            &self.shared.gaps,
            &metrics.reads_repeated,
            self.shared.now().wall,
        );
        SnapshotReader {
            snapshot: self,
            reader,
        }
    }
}

/// Reads points from a [`Snapshot`].
pub struct SnapshotReader<'a> {
    snapshot: &'a Snapshot<'a>,
    reader: Reader<'a>,
}

impl Drop for SnapshotReader<'_> {
    /// Wakes the background thread for blocks that it doesn't know can't be read.
    fn drop(&mut self) {
        self.snapshot.shared.report_new_gaps();
    }
}

impl<'a> SnapshotReader<'a> {
    /// Starts to read the points of a series, from the oldest to the newest.
    ///
    /// # Errors
    ///
    /// Returns an error if a limit is exceeded, or the work is cancelled.
    ///
    /// # Panics
    ///
    /// If there is no such set, or it has no series with this number.
    pub fn points(
        &self,
        set: usize,
        series: usize,
        execution: &mut Execution,
    ) -> Result<SnapshotPoints<'_, 'a>, QueryError> {
        let set = &self.snapshot.sets[set];
        let visible = &self.snapshot.view.series()[set.positions[series]];
        let key = &set.keys[series];
        SeriesPoints::open(&self.reader, key, &visible, set.range, execution).map(SnapshotPoints)
    }
}

/// The points of one series, which are read once they are needed.
pub struct SnapshotPoints<'r, 'a>(SeriesPoints<'r, Reader<'a>>);

impl SnapshotPoints<'_, '_> {
    /// Returns the next point, or `None` after the last one. No time comes twice, and what was deleted or has expired
    /// is left out. Values with a special meaning are for the caller to interpret.
    ///
    /// # Errors
    ///
    /// Returns an error if a file can't be read or is damaged, a limit is exceeded, or the work is cancelled.
    pub fn next(&mut self, execution: &mut Execution) -> Result<Option<Point>, QueryError> {
        self.0.next(execution)
    }

    /// Leaves out the points before a time that were not returned yet.
    pub fn skip_to(&mut self, timestamp: i64, execution: &mut Execution) {
        self.0.skip_to(timestamp, execution);
    }

    /// Ends reading, and gives back the memory.
    pub fn close(self, execution: &mut Execution) {
        self.0.close(execution);
    }
}

#[cfg(test)]
mod tests;
