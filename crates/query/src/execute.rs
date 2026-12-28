//! Running a query against a source.

use std::{
    cmp::Ordering,
    collections::{BTreeMap, btree_map::Entry},
};

use nova_types::{Point, SeriesKey, is_stale_marker};

use crate::{
    Aggregation, Cancellation, Clock, Explain, Incomplete, Limits, Operation, Query, QueryError,
    Selection, Source, Summaries, TimeRange,
    aggregate::{Needs, Partial, Summary},
    bucket::Bucket,
    budget::Budget,
    merge::{Direction, Merge, POINT_BYTES, Piece, Run, count_before},
    rollup::{RollupRead, read_rollup},
    runs::Segment,
    summarize::{summarize, whole_periods},
    within::Within,
};

/// Bytes a result point of an aggregation takes while it is computed and returned.
pub const ROW_BYTES: u64 = size_of::<(i64, Summary)>() as u64 + POINT_BYTES;

/// The complete answer to a query.
#[derive(Clone, Debug, PartialEq)]
pub struct QueryResult {
    /// Series or groups with at least one point, in ascending order of their keys.
    pub series: Vec<SeriesResult>,
    /// What the query did and what it cost.
    pub explain: Explain,
    /// Points that could be in the answer, but can't be read. Most answers have none.
    pub incomplete: Vec<Incomplete>,
}

/// The points of one series, or of one group of series.
#[derive(Clone, Debug, PartialEq)]
pub struct SeriesResult {
    /// The series. A group has the queried metric and the labels it was grouped by, without those
    /// its series do not have.
    pub key: SeriesKey,
    /// Points in ascending timestamp order. Aggregated points have the timestamp at which their
    /// bucket starts, which is the start of the range for aggregations without buckets.
    pub points: Vec<Point>,
}

/// A query that is being answered.
///
/// A source may have to work before it can be read, such as to find series or copy points. Creating
/// this first makes the limits apply to that work too.
pub struct Execution<'a> {
    limits: &'a Limits,
    budget: Budget<'a>,
}

impl<'a> Execution<'a> {
    /// Starts the time limit.
    #[must_use]
    pub fn new(limits: &'a Limits, clock: &'a dyn Clock, cancellation: &'a Cancellation) -> Self {
        Self {
            limits,
            budget: Budget::new(limits, clock, cancellation),
        }
    }

    /// Returns the limits.
    #[must_use]
    pub const fn limits(&self) -> &'a Limits {
        self.limits
    }

    /// Checks whether to go on. Long work should call this regularly.
    ///
    /// # Errors
    ///
    /// Returns an error if the query was cancelled or has run out of time.
    pub fn check(&self) -> Result<(), QueryError> {
        self.budget.check()
    }

    /// Accounts for memory that the source holds until the query ends.
    ///
    /// # Errors
    ///
    /// Returns an error if the query would need more memory than allowed.
    pub fn hold_memory(&mut self, bytes: u64) -> Result<(), QueryError> {
        self.budget.hold_memory(bytes)
    }

    /// Gives back memory that was accounted for with [`Execution::hold_memory`], and no more than that.
    pub fn release_memory(&mut self, bytes: u64) {
        self.budget.release_memory(bytes);
    }

    /// Counts values that were processed, and calls [`Execution::check`] every so often.
    ///
    /// # Errors
    ///
    /// Returns an error if the query was cancelled or has run out of time.
    pub fn work(&mut self, values: u64) -> Result<(), QueryError> {
        self.budget.work(values)
    }

    /// Accounts for points that are about to be added to the result.
    ///
    /// # Errors
    ///
    /// Returns an error if the result would have more points than allowed.
    pub fn return_points(&mut self, count: u64) -> Result<(), QueryError> {
        self.budget.return_points(count)
    }

    /// Returns what was done so far and what it cost.
    #[must_use]
    pub const fn explain(&self) -> &Explain {
        &self.budget.explain
    }

    /// Returns the points found so far that could be in the answer, but can't be read.
    #[must_use]
    pub fn incomplete(&self) -> &[Incomplete] {
        &self.budget.incomplete
    }

    /// Notes points that could be in the answer, but can't be read, for a caller that finds the series itself. Each is
    /// only noted once.
    ///
    /// # Errors
    ///
    /// Returns an error if the query would need more memory than allowed.
    pub fn add_incomplete(&mut self, missing: &Incomplete) -> Result<(), QueryError> {
        if self.budget.incomplete.contains(missing) {
            return Ok(());
        }
        self.budget
            .add_incomplete(&missing.series, missing.range, missing.points)
    }

    pub(crate) const fn budget(&mut self) -> &mut Budget<'a> {
        &mut self.budget
    }

    /// Runs a query to completion on the current thread.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`execute`].
    pub fn run<S: Source>(self, query: &Query, source: &S) -> Result<QueryResult, QueryError> {
        run(query, source, self.limits, self.budget)
    }

    /// Runs a query over some ranges of a source whose answer this one needs first, such as for values that are calculated
    /// for it. The ranges are in order and don't overlap, and the range of the query goes from the start of the first to
    /// the end of the last one. Each chunk is read once, however many ranges there are.
    ///
    /// Both queries share the limits. Memory for the answer stays counted, but its points aren't returned. Returns the
    /// answer with what it lacks, which the answer of this query doesn't say.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`execute`].
    pub fn run_first<S: Source>(
        &mut self,
        query: &Query,
        ranges: &[TimeRange],
        source: &S,
    ) -> Result<(Vec<SeriesResult>, Vec<Incomplete>), QueryError> {
        let returned = self.budget.explain.points_returned;
        let said = self.budget.incomplete.len();
        let bytes = ranges_bytes(ranges);
        self.budget.hold_memory(bytes)?;
        let within = Within::new(source, ranges);
        let series = answer(query, &within, self.limits, &mut self.budget)?;
        self.budget.release_memory(bytes);
        self.budget.explain.points_returned = returned;
        Ok((series, self.budget.incomplete.split_off(said)))
    }

    /// Runs a query by the name of a rollup. Its selection lists the series of the points and of the values that it
    /// needs, and its operation is one that [`RollupRead::needs`] accepted. At most `max_series` series of the source
    /// may have either.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`execute`].
    pub fn read_rollup<S: Source>(
        self,
        query: &Query,
        read: &RollupRead,
        max_series: usize,
        source: &S,
    ) -> Result<QueryResult, QueryError> {
        read_rollup(query, read, max_series, source, self.limits, self.budget)
    }

    /// Computes every function that can be combined, for whole periods of `width` milliseconds and in one
    /// pass over the points.
    ///
    /// This covers every period that has a timestamp in `touched`, and each from its start to its end. So no
    /// result is ever about only a part of a period. Periods without points don't appear.
    ///
    /// # Errors
    ///
    /// Returns an error if the width isn't positive, and otherwise the same errors as [`execute`].
    pub fn summarize<S: Source>(
        self,
        selection: impl Into<Selection>,
        touched: TimeRange,
        width: i64,
        source: &S,
    ) -> Result<Summaries, QueryError> {
        let query = whole_periods(selection.into(), touched, width)?;
        summarize(&query, source, self.limits, self.budget)
    }
}

/// Runs a query to completion on the current thread.
///
/// # Errors
///
/// Returns an error if the source fails or returns invalid data, if a limit is exceeded, or if the
/// query is cancelled. There is no partial result.
pub fn execute<S: Source>(
    query: &Query,
    source: &S,
    limits: &Limits,
    clock: &dyn Clock,
    cancellation: &Cancellation,
) -> Result<QueryResult, QueryError> {
    Execution::new(limits, clock, cancellation).run(query, source)
}

fn run<S: Source>(
    query: &Query,
    source: &S,
    limits: &Limits,
    mut budget: Budget,
) -> Result<QueryResult, QueryError> {
    let series = answer(query, source, limits, &mut budget)?;
    let (explain, incomplete) = budget.answer();
    Ok(QueryResult {
        series,
        explain,
        incomplete,
    })
}

fn answer<S: Source>(
    query: &Query,
    source: &S,
    limits: &Limits,
    budget: &mut Budget,
) -> Result<Vec<SeriesResult>, QueryError> {
    let found = find(query, source, limits, budget)?;
    match query.operation() {
        Operation::Points | Operation::First(_) | Operation::Last(_) => {
            select(query, source, &found, budget)
        }
        Operation::Aggregate(aggregation) => aggregate(query, aggregation, source, &found, budget),
    }
}

/// Returns what it takes to read only some ranges: a list of them, one of what is between them, and what each chunk
/// leaves out, while they are put in order.
pub const fn ranges_bytes(ranges: &[TimeRange]) -> u64 {
    4 * size_of_val(ranges) as u64
}

/// Finds the series to read, in ascending order of their keys.
pub fn find<S: Source>(
    query: &Query,
    source: &S,
    limits: &Limits,
    budget: &mut Budget,
) -> Result<Vec<(SeriesKey, S::Series)>, QueryError> {
    budget.check()?;
    // One more than allowed shows that there are too many.
    let limit = limits.max_series.saturating_add(1);
    // The list counts before it is made. Its keys share their names and labels with the source, and count as the
    // query's while it holds them.
    let entry_bytes = size_of::<(SeriesKey, S::Series)>() as u64;
    let most = source.most_series(query.selection(), limit).min(limit);
    let listed = list_bytes(most, entry_bytes);
    budget.hold_memory(listed)?;
    let mut found = source.find_series(query.selection(), limit)?;
    if found.len() > limits.max_series {
        return Err(QueryError::SeriesLimit(limits.max_series));
    }
    let made = list_bytes(found.capacity(), entry_bytes);
    if made > listed {
        budget.hold_memory(made - listed)?;
    } else {
        budget.release_memory(listed - made);
    }
    budget.explain.series_considered = found.len() as u64;
    for (key, _) in &found {
        budget.hold_memory(key_bytes(key) - size_of::<SeriesKey>() as u64)?;
    }
    found.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    if let Some(pair) = found.windows(2).find(|pair| pair[0].0 == pair[1].0) {
        return Err(QueryError::Corrupt {
            series: pair[0].0.clone(),
            problem: "series is listed more than once",
        });
    }
    for lost in source.lost_series(query.selection(), query.range()) {
        budget.add_incomplete(&lost.series, lost.range, lost.points)?;
    }
    Ok(found)
}

/// Returns the points of each series, or only the first or last ones.
fn select<S: Source>(
    query: &Query,
    source: &S,
    found: &[(SeriesKey, S::Series)],
    budget: &mut Budget,
) -> Result<Vec<SeriesResult>, QueryError> {
    let (direction, limit) = match query.operation() {
        Operation::First(count) => (Direction::OldestFirst, *count),
        Operation::Last(count) => (Direction::NewestFirst, *count),
        Operation::Points | Operation::Aggregate(_) => (Direction::OldestFirst, usize::MAX),
    };
    let mut results = Vec::new();
    for series in found {
        let mut merge = Merge::open(query, source, series, direction, budget)?;
        let mut points = Vec::new();
        while points.len() < limit
            && let Some(piece) = merge.next(budget)?
        {
            if piece.is_end() {
                continue;
            }
            budget.return_point()?;
            make_room(&mut points, budget)?;
            points.push(match piece {
                Piece::Point(point) => point,
                Piece::Statistics {
                    last_timestamp,
                    statistics,
                    ..
                } => {
                    let value = statistics
                        .last_value
                        .expect("planned only for a known last value");
                    Point::new(last_timestamp, value)
                }
            });
        }
        merge.close(budget);

        if points.is_empty() {
            continue;
        }
        if direction == Direction::NewestFirst {
            points.reverse();
        }
        budget.hold_memory(key_bytes(&series.0))?;
        results.push(SeriesResult {
            key: series.0.clone(),
            points,
        });
    }
    Ok(results)
}

/// Makes room for one more point in a list, and counts what growing it takes before it grows. A list that only
/// grows when it is full doubles, so up to half of it would be uncounted otherwise.
fn make_room(points: &mut Vec<Point>, budget: &mut Budget) -> Result<(), QueryError> {
    if points.len() < points.capacity() {
        return Ok(());
    }
    let more = points.capacity().max(4);
    budget.hold_memory(more as u64 * POINT_BYTES)?;
    points.reserve_exact(more);
    Ok(())
}

/// Aggregates each series by bucket, and combines the series of each group.
fn aggregate<S: Source>(
    query: &Query,
    aggregation: &Aggregation,
    source: &S,
    found: &[(SeriesKey, S::Series)],
    budget: &mut Budget,
) -> Result<Vec<SeriesResult>, QueryError> {
    let function = aggregation.function;
    let mut groups: BTreeMap<SeriesKey, BTreeMap<i64, Summary>> = BTreeMap::new();
    for series in found {
        let rows = match groups.entry(group_key(&series.0, aggregation.group_by.as_deref())) {
            Entry::Occupied(group) => group.into_mut(),
            Entry::Vacant(group) => {
                budget.hold_memory(key_bytes(group.key()))?;
                group.insert(BTreeMap::new())
            }
        };
        let needs = Needs::of(aggregation.function);
        add_series(query, aggregation, needs, source, series, rows, budget)?;
    }

    Ok(groups
        .into_iter()
        .filter(|(_, rows)| !rows.is_empty())
        .map(|(key, rows)| SeriesResult {
            key,
            points: rows
                .into_iter()
                .map(|(timestamp, summary)| Point::new(timestamp, summary.value(function)))
                .collect(),
        })
        .collect())
}

/// Aggregates one series by bucket, and adds the results to the rows of its group. Only what `needs` asks
/// for, and the count, are correct in them.
pub fn add_series<S: Source>(
    query: &Query,
    aggregation: &Aggregation,
    needs: Needs,
    source: &S,
    series: &(SeriesKey, S::Series),
    rows: &mut BTreeMap<i64, Summary>,
    budget: &mut Budget,
) -> Result<(), QueryError> {
    let parts = Parts {
        start: None,
        convert: |summary| summary,
    };
    add_series_with(
        query,
        aggregation,
        needs,
        parts,
        source,
        series,
        rows,
        budget,
    )
}

/// Where the rows of [`add_series_with`] go, and what becomes of them.
#[derive(Clone, Copy)]
pub struct Parts {
    /// The timestamp of the one bucket of an aggregation without a width, if it isn't the start of the range that is
    /// read.
    pub start: Option<i64>,
    /// Changes each finished row before it is added.
    pub convert: fn(Summary) -> Summary,
}

/// Like [`add_series`], for one part of what the rows need.
#[expect(
    clippy::too_many_arguments,
    reason = "the same as add_series, and one more"
)]
pub fn add_series_with<S: Source>(
    query: &Query,
    aggregation: &Aggregation,
    needs: Needs,
    parts: Parts,
    source: &S,
    series: &(SeriesKey, S::Series),
    rows: &mut BTreeMap<i64, Summary>,
    budget: &mut Budget,
) -> Result<(), QueryError> {
    let mut merge = Merge::open(query, source, series, Direction::OldestFirst, budget)?.read_runs();
    let mut buckets = Buckets {
        range: query.range(),
        aggregation,
        needs,
        parts,
        current: None,
        fresh: rows.is_empty().then(Vec::new),
        rows,
    };
    while let Some(run) = merge.next_run(budget)? {
        match run {
            Run::Statistics {
                first_timestamp,
                count,
                statistics,
            } => {
                // A chunk that only says that the series ended has no bucket.
                if statistics.ends == Some(count) {
                    continue;
                }
                let (_, partial) = buckets.enter(first_timestamp, budget)?;
                partial.add_statistics(count, &statistics)?;
            }
            Run::Points(mut timestamps, mut values) => {
                // The notes that the series ended aren't measurements. They are rare, so the points between them
                // are added at once.
                while let Some(end) = values.iter().position(|value| is_stale_marker(*value)) {
                    buckets.add_points(&timestamps[..end], &values[..end], budget)?;
                    (timestamps, values) = (&timestamps[end + 1..], &values[end + 1..]);
                }
                buckets.add_points(timestamps, values, budget)?;
            }
            Run::Runs(runs) => {
                for segment in runs.segments() {
                    if !is_stale_marker(segment.value) {
                        buckets.add_segment(segment, budget)?;
                    }
                }
            }
        }
    }
    buckets.finish(budget)?;
    buckets.flush(budget)?;
    merge.close(budget);
    Ok(())
}

/// The buckets of one series, one after the other.
struct Buckets<'a> {
    range: TimeRange,
    aggregation: &'a Aggregation,
    needs: Needs,
    parts: Parts,
    current: Option<(Bucket, Partial)>,
    /// The results of the group, by the start of their bucket.
    rows: &'a mut BTreeMap<i64, Summary>,
    /// The results of this series that come after those in `rows`, in ascending order, when the group had none before
    /// this series. Past [`DIRECT_ROWS`] they go into `rows` at once when the series is done, which saves looking up
    /// the place of each one in it.
    fresh: Option<Vec<(i64, Summary)>>,
}

/// Rows of a group up to which each result of a series is looked up in its map. Beyond, a search costs more than
/// keeping results aside and building the map once.
const DIRECT_ROWS: usize = 512;

impl Drop for Buckets<'_> {
    /// Keeps the results of a series that stopped early.
    fn drop(&mut self) {
        if let Some(fresh) = self.fresh.take() {
            put_after(self.rows, fresh);
        }
    }
}

/// Adds results that all come after those of a map to it, building it again at once.
///
/// Collecting the vector into a map reuses its memory, and `append` frees the nodes of both maps as it passes them, so
/// neither copies the results. Building the map sorts them first, which takes up to [`sort_bytes`] of scratch memory.
fn put_after(rows: &mut BTreeMap<i64, Summary>, fresh: Vec<(i64, Summary)>) {
    let mut after: BTreeMap<i64, Summary> = fresh.into_iter().collect();
    rows.append(&mut after);
}

/// Bytes the stable sort of the standard library takes at most for scratch space, which is as much as the results
/// themselves.
const fn sort_bytes(fresh: &[(i64, Summary)]) -> u64 {
    size_of_val(fresh) as u64
}

impl Buckets<'_> {
    /// Returns the bucket that holds a timestamp, after finishing an earlier one.
    fn enter(
        &mut self,
        timestamp: i64,
        budget: &mut Budget,
    ) -> Result<&mut (Bucket, Partial), QueryError> {
        if let Some((bucket, _)) = &self.current
            && timestamp > bucket.end
        {
            self.finish(budget)?;
        }
        let (width, range) = (self.aggregation.bucket_width, self.range);
        Ok(self.current.get_or_insert_with(|| {
            let bucket = Bucket::containing(timestamp, width, range);
            (bucket, Partial::new(self.aggregation.function, self.needs))
        }))
    }

    /// Adds points that follow those before to their buckets.
    fn add_points(
        &mut self,
        mut timestamps: &[i64],
        mut values: &[f64],
        budget: &mut Budget,
    ) -> Result<(), QueryError> {
        while let Some(&first) = timestamps.first() {
            let (bucket, partial) = self.enter(first, budget)?;
            let count = match bucket.end.checked_add(1) {
                Some(end) => count_before(timestamps, end),
                None => timestamps.len(),
            };
            let (in_bucket, rest) = timestamps.split_at(count);
            let (of_bucket, other) = values.split_at(count);
            partial.add_points(in_bucket, of_bucket)?;
            (timestamps, values) = (rest, other);
        }
        Ok(())
    }

    /// Adds points that share a value, at a regular interval, to their buckets without unpacking them.
    fn add_segment(&mut self, mut segment: Segment, budget: &mut Budget) -> Result<(), QueryError> {
        loop {
            let (bucket, partial) = self.enter(segment.first, budget)?;
            let count = match bucket.end.checked_add(1) {
                Some(end) => segment.count_before(end),
                None => segment.len,
            };
            partial.add_segment(&Segment {
                len: count,
                ..segment
            })?;
            if count == segment.len {
                return Ok(());
            }
            segment = segment.after(count);
        }
    }

    /// Adds the current bucket to the results.
    fn finish(&mut self, budget: &mut Budget) -> Result<(), QueryError> {
        if let Some((bucket, partial)) = self.current.take()
            && let Some(summary) = partial.finish()
        {
            let start = match (self.aggregation.bucket_width, self.parts.start) {
                (None, Some(start)) => start,
                _ => bucket.start,
            };
            self.add_row(start, &(self.parts.convert)(summary), budget)?;
        }
        Ok(())
    }

    /// Adds a result to the group.
    fn add_row(
        &mut self,
        timestamp: i64,
        summary: &Summary,
        budget: &mut Budget,
    ) -> Result<(), QueryError> {
        let Some(fresh) = &mut self.fresh else {
            return add_row(self.rows, timestamp, summary, budget);
        };
        if fresh.is_empty() && self.rows.len() < DIRECT_ROWS {
            return add_row(self.rows, timestamp, summary, budget);
        }
        let after = match fresh.last_mut() {
            None => self
                .rows
                .last_key_value()
                .is_none_or(|(&last, _)| timestamp > last),
            Some((last, row)) => match timestamp.cmp(last) {
                Ordering::Greater => true,
                Ordering::Equal => return row.merge(summary),
                Ordering::Less => false,
            },
        };
        if !after {
            self.flush(budget)?;
            return add_row(self.rows, timestamp, summary, budget);
        }
        budget.return_point()?;
        budget.hold_memory(ROW_BYTES)?;
        if fresh.len() == fresh.capacity() {
            let more = fresh.capacity().max(64);
            budget.hold_memory((more * size_of::<(i64, Summary)>()) as u64)?;
            fresh.reserve_exact(more);
        }
        fresh.push((timestamp, *summary));
        Ok(())
    }

    /// Puts the results held aside into the group, all at once.
    fn flush(&mut self, budget: &mut Budget) -> Result<(), QueryError> {
        let Some(fresh) = &self.fresh else {
            return Ok(());
        };
        let scratch = sort_bytes(fresh);
        budget.hold_memory(scratch)?;
        let fresh = self.fresh.take().unwrap_or_default();
        let held = (fresh.capacity() * size_of::<(i64, Summary)>()) as u64;
        put_after(self.rows, fresh);
        budget.release_memory(scratch + held);
        Ok(())
    }
}

fn add_row(
    rows: &mut BTreeMap<i64, Summary>,
    timestamp: i64,
    summary: &Summary,
    budget: &mut Budget,
) -> Result<(), QueryError> {
    match rows.entry(timestamp) {
        Entry::Occupied(mut row) => row.get_mut().merge(summary),
        Entry::Vacant(row) => {
            budget.return_point()?;
            budget.hold_memory(ROW_BYTES)?;
            row.insert(*summary);
            Ok(())
        }
    }
}

/// Returns the key of the group a series belongs to. Without grouping that is its own key.
pub fn group_key(series: &SeriesKey, group_by: Option<&[String]>) -> SeriesKey {
    let Some(names) = group_by else {
        return series.clone();
    };
    let labels = series
        .labels
        .only(|name| names.iter().any(|wanted| wanted == name));
    SeriesKey::new(series.metric.clone(), labels)
}

/// Estimates the memory a key takes.
/// Bytes of a list of `count` entries of `entry_bytes` each.
pub const fn list_bytes(count: usize, entry_bytes: u64) -> u64 {
    (count as u64).saturating_mul(entry_bytes)
}

pub fn key_bytes(key: &SeriesKey) -> u64 {
    let labels: usize = key
        .labels
        .iter()
        .map(|(name, value)| size_of::<(String, String)>() + name.len() + value.len())
        .sum();
    (size_of::<SeriesKey>() + key.metric.as_str().len() + labels) as u64
}
