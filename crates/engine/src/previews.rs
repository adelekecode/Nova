//! What a command that removes points would do, without doing it.
//!
//! Which series and times a command concerns is decided by the same code as when it is carried out. The points are then
//! counted by a query, so they are those that clients could read. `docs/rfcs/0027-previews-and-record.md` describes this.

use std::{
    collections::HashSet,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use nova_query::{
    Aggregation, Cancellation, Execution, Function, Limits, Operation, Query, QueryError,
    Selection, SystemClock, TimeRange,
};
use nova_types::{MetricName, Retention, Selector, SeriesId, SeriesKey};
use thiserror::Error;

use crate::{
    Engine, EngineError,
    commands::Command,
    deletions::Deletions,
    retention::Cutoffs,
    view::{Found, View, Visible},
};

/// How many series are counted at once. Their recent points are copied, and writes wait while that happens.
const SERIES_PER_PART: usize = 1000;

/// What a command would do to the points that exist now.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Preview {
    /// Series that would lose at least one point.
    pub series: u64,
    /// Points that can be read now, and couldn't be afterwards.
    pub points: u64,
    /// Segments on disk that have any of these points.
    pub segments: u64,
    /// Bytes of the blocks in them that have no other points.
    pub bytes: u64,
    /// Points that have expired, and could be read again.
    pub returning_points: u64,
    /// Rollups whose values would be deleted or calculated again.
    pub rollups: u64,
    /// Periods of these rollups that a deletion covers whole, and whose values would go, counted once for each rollup.
    /// Only those between the earliest and the latest point of the database are counted, but not all need to have
    /// values.
    pub periods_removed: u64,
    /// Periods that a deletion covers in part, whose values would be calculated again from the points that are left.
    pub periods_recalculated: u64,
    /// Blocks that can't be read. Their points aren't counted.
    pub blocks_lost: u64,
}

/// Why there is no preview.
#[derive(Debug, Error)]
pub enum PreviewError {
    /// The command would be refused as well.
    #[error(transparent)]
    Refused(#[from] EngineError),
    /// Counting takes more than a query may, or failed.
    #[error(transparent)]
    Query(#[from] QueryError),
}

impl PreviewError {
    /// A stable, machine-readable identifier for this error.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Refused(error) => error.code(),
            Self::Query(error) => error.code(),
        }
    }
}

/// The part of one series to count, or nothing if it has none.
type Part = Option<TimeRange>;

impl Engine {
    /// Shows what [`Engine::delete_series`] would delete.
    ///
    /// Points that are written or removed meanwhile may be counted or not. The limits are those of a query, and apply to
    /// everything together, except for the number of series.
    ///
    /// # Errors
    ///
    /// Returns an error if the deletion would be refused, or a limit is exceeded.
    pub fn preview_delete_series(
        &self,
        series: SeriesKey,
        start: i64,
        end: i64,
        limits: &Limits,
        cancellation: &Cancellation,
    ) -> Result<Preview, PreviewError> {
        let command = Command::DeleteSeries { series, start, end };
        self.preview_deletion(&command, Counting::new(limits, cancellation))
    }

    /// Shows what [`Engine::delete_matching`] would delete. See [`Engine::preview_delete_series`].
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Engine::preview_delete_series`], or another one if the selector is invalid.
    pub fn preview_delete_matching(
        &self,
        selector: Selector,
        start: i64,
        end: i64,
        limits: &Limits,
        cancellation: &Cancellation,
    ) -> Result<Preview, PreviewError> {
        let command = Command::DeleteMatching {
            selector: selector.normalized(),
            start,
            end,
        };
        self.preview_deletion(&command, Counting::new(limits, cancellation))
    }

    /// Shows which points would expire at once with a new or changed rule, or could be read again, as after
    /// [`Engine::set_retention`]. See [`Engine::preview_delete_series`].
    ///
    /// # Errors
    ///
    /// Returns an error if the rule would be refused, or a limit is exceeded.
    pub fn preview_set_retention(
        &self,
        selector: Selector,
        retention: Retention,
        limits: &Limits,
        cancellation: &Cancellation,
    ) -> Result<Preview, PreviewError> {
        let command = Command::SetRetention {
            selector: selector.normalized(),
            retention,
        };
        let counting = Counting::new(limits, cancellation);
        // Setting a rule always changes something.
        Ok(self.preview_rules(&command, counting)?.unwrap_or_default())
    }

    /// Does the same for [`Engine::remove_retention`]. Returns `None` if there is no such rule.
    ///
    /// # Errors
    ///
    /// Returns an error if the other rules can't stay without this one, or a limit is exceeded.
    pub fn preview_remove_retention(
        &self,
        selector: Selector,
        limits: &Limits,
        cancellation: &Cancellation,
    ) -> Result<Option<Preview>, PreviewError> {
        let command = Command::RemoveRetention {
            selector: selector.normalized(),
        };
        self.preview_rules(&command, Counting::new(limits, cancellation))
    }

    fn preview_deletion(
        &self,
        command: &Command,
        mut counting: Counting<'_>,
    ) -> Result<Preview, PreviewError> {
        let shared = &self.shared;
        let (target, start, end) = shared.checked_deletion(command)?;
        let values = shared.values_of(&target, start, end);
        values.check_frozen(shared.lock_files().store.rollups())?;
        let range = TimeRange::new(start, end)?;
        let cutoffs = shared.visible();
        let lost = self.count(target.metric(), &cutoffs, &mut counting, |key| {
            target.includes(key).then_some(range)
        })?;
        let (periods_removed, periods_recalculated) = values.periods(shared.read_memory().span());
        Ok(Preview {
            rollups: values.rollups() as u64,
            periods_removed,
            periods_recalculated,
            ..lost
        })
    }

    fn preview_rules(
        &self,
        command: &Command,
        mut counting: Counting<'_>,
    ) -> Result<Option<Preview>, PreviewError> {
        let (Command::SetRetention { selector, .. } | Command::RemoveRetention { selector }) =
            command
        else {
            return Ok(None);
        };
        let rules = self.shared.rules.get();
        let change = |rules: &mut Vec<_>, rollups: &mut _| command.change_rules(rules, rollups);
        let Some((changed, _)) = self.shared.rules.changed(&rules, change)? else {
            return Ok(None);
        };
        // Both at the same moment, so that only the rules make a difference.
        let now = self.shared.now().wall;
        let (before, after) = (Cutoffs::new(rules, now), Cutoffs::new(changed, now));
        // What is visible with one of them, and has expired with the other.
        let only_with = |one: &Cutoffs, other: &Cutoffs, key: &SeriesKey| {
            let (first, end) = (one.of(key), other.of(key));
            TimeRange::new(first, end.saturating_sub(1))
                .ok()
                .filter(|_| first < end)
        };
        // A rule only applies to series of its metric.
        let metric = &selector.metric;
        let lost = self.count(metric, &before, &mut counting, |key| {
            only_with(&before, &after, key)
        })?;
        let returning = self.count(metric, &after, &mut counting, |key| {
            only_with(&after, &before, key)
        })?;
        Ok(Some(Preview {
            returning_points: returning.points,
            blocks_lost: lost.blocks_lost + returning.blocks_lost,
            ..lost
        }))
    }

    /// Counts the points in some part of each series of a metric that can be read with some limits on their age.
    fn count(
        &self,
        metric: &MetricName,
        cutoffs: &Cutoffs,
        counting: &mut Counting<'_>,
        part: impl Fn(&SeriesKey) -> Part,
    ) -> Result<Preview, PreviewError> {
        let selector = Selector {
            metric: metric.clone(),
            matchers: Vec::new(),
        };
        let ids = self
            .shared
            .read_memory()
            .index
            .select_without_patterns(&selector);
        let mut total = Preview::default();
        let mut segments = HashSet::new();
        for ids in ids.chunks(SERIES_PER_PART) {
            let counted = self.count_some(ids, cutoffs, counting, &part, &mut segments)?;
            total.series += counted.series;
            total.points += counted.points;
            total.bytes += counted.bytes;
            total.blocks_lost += counted.blocks_lost;
        }
        total.segments = segments.len() as u64;
        Ok(total)
    }

    fn count_some(
        &self,
        ids: &[SeriesId],
        cutoffs: &Cutoffs,
        counting: &mut Counting<'_>,
        part: impl Fn(&SeriesKey) -> Part,
        segments: &mut HashSet<PathBuf>,
    ) -> Result<Preview, PreviewError> {
        let limits = counting.left()?;
        let mut execution = Execution::new(&limits, &SystemClock, counting.cancellation);
        let deletions = self.shared.deletions();
        let found = self.find(ids, cutoffs, &deletions, part);
        execution.check().map_err(|error| counting.explain(error))?;
        if found.is_empty() {
            return Ok(Preview::default());
        }
        let memory = self.shared.read_memory();
        let found = found.into_iter();
        let view = View::capture(&memory, found, usize::MAX, &deletions, &mut execution)?;
        drop(memory);
        let bytes = view.measure_disk(segments);
        // The view decides which series and times these are.
        let selection = Selection::Series(Vec::new());
        let range = TimeRange::new(i64::MIN, i64::MAX)?;
        let counts = Operation::Aggregate(Aggregation {
            function: Function::Count,
            bucket_width: None,
            group_by: None,
        });
        let query = Query::new(selection, range, counts)?;
        let result = self.run_view(&view, &query, execution);
        let result = result.map_err(|error| counting.explain(error))?;
        counting.points_scanned += result.explain.points_scanned;
        let points = result.series.iter().flat_map(|series| &series.points);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "it is a number of points"
        )]
        let points = points.map(|point| point.value as u64).sum();
        Ok(Preview {
            series: result.series.len() as u64,
            points,
            bytes,
            blocks_lost: result.explain.chunks_lost,
            ..Preview::default()
        })
    }

    /// Returns those of some series that have a part to count.
    fn find(
        &self,
        ids: &[SeriesId],
        cutoffs: &Cutoffs,
        deletions: &Deletions,
        part: impl Fn(&SeriesKey) -> Part,
    ) -> Vec<Found> {
        let memory = self.shared.read_memory();
        let keys = ids.iter();
        let keys = keys.filter_map(|&id| Some((id, memory.index.shared_key(id)?)));
        let keys: Vec<(SeriesId, Arc<SeriesKey>)> = keys.collect();
        // Comparing them with regular expressions can take long.
        drop(memory);
        let found = keys.into_iter().filter_map(|(id, key)| {
            Some(Found {
                id,
                range: part(&key)?,
                visible: Visible::new(&key, cutoffs, deletions),
                key,
            })
        });
        found.collect()
    }
}

/// What all parts of a preview may use together.
struct Counting<'a> {
    limits: &'a Limits,
    cancellation: &'a Cancellation,
    started: Instant,
    points_scanned: u64,
}

impl<'a> Counting<'a> {
    fn new(limits: &'a Limits, cancellation: &'a Cancellation) -> Self {
        Self {
            limits,
            cancellation,
            started: Instant::now(),
            points_scanned: 0,
        }
    }

    /// Returns what is left for the next part.
    fn left(&self) -> Result<Limits, QueryError> {
        let timeout = self.limits.timeout.saturating_sub(self.started.elapsed());
        if timeout == Duration::ZERO {
            return Err(QueryError::DeadlineExceeded(self.limits.timeout));
        }
        Ok(Limits {
            // Each part has few enough.
            max_series: SERIES_PER_PART,
            max_points_scanned: self
                .limits
                .max_points_scanned
                .saturating_sub(self.points_scanned),
            timeout,
            ..*self.limits
        })
    }

    /// Names the limit for everything, and not what was left of it.
    fn explain(&self, error: QueryError) -> QueryError {
        match error {
            QueryError::DeadlineExceeded(_) => QueryError::DeadlineExceeded(self.limits.timeout),
            QueryError::ScanLimit(_) => QueryError::ScanLimit(self.limits.max_points_scanned),
            other => other,
        }
    }
}

#[cfg(test)]
mod tests;
