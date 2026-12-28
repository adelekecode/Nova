//! What the query engine needs from storage.

use std::borrow::Cow;

use nova_types::{SeriesKey, is_stale_marker};

use crate::{Incomplete, Runs, Selection, SourceError, TimeRange, aggregate::Summary};

/// A fixed view of stored data.
///
/// # Guarantees
///
/// Every call on one source must see the same data, whatever is written, flushed, or compacted in
/// the meantime. A source should achieve that without blocking writes for as long as it exists,
/// because a query may run until its deadline.
///
/// A failure must be reported as an error, never as missing series, chunks, or points.
pub trait Source {
    /// Identifies a series in this source.
    type Series;
    /// Identifies a chunk in this source.
    type Chunk;

    /// Finds every series that is selected, each exactly once and in any order.
    ///
    /// The search should stop once it has found `limit` series. The query is refused in that case,
    /// so it does not matter which ones are returned.
    ///
    /// # Errors
    ///
    /// Returns an error if the selection is invalid or the series cannot be read.
    fn find_series(
        &self,
        selection: &Selection,
        limit: usize,
    ) -> Result<Vec<(SeriesKey, Self::Series)>, SourceError>;

    /// Returns how many series [`Source::find_series`] can return at most, without finding them, so that the memory
    /// of the list counts before it is made. It may be more than it then returns, but never fewer.
    fn most_series(&self, selection: &Selection, limit: usize) -> usize;

    /// Returns the part of a range in which a series has points to show. Those outside it are left out,
    /// even if a chunk holds them. By default that is the whole range.
    fn visible_range(&self, _series: &Self::Series, range: TimeRange) -> TimeRange {
        range
    }

    /// Returns the parts of a range in which a series may have points that can't be read at all, not even as a
    /// chunk, with how many points there can be at most, if that is known. By default there are none.
    ///
    /// The result lists them as [`Incomplete`](crate::Incomplete). A chunk that can't be read is
    /// [`SourceError::lost`](crate::SourceError::lost) instead.
    fn missing(&self, _series: &Self::Series, _range: TimeRange) -> Vec<(TimeRange, Option<u64>)> {
        Vec::new()
    }

    /// Returns series that are selected and may have points in a range that can't be read at all, but that
    /// [`Source::find_series`] doesn't find. If nothing says which series they are, one without labels stands for all
    /// those of a metric. By default there are none.
    fn lost_series(&self, _selection: &Selection, _range: TimeRange) -> Vec<Incomplete> {
        Vec::new()
    }

    /// Describes every chunk of a series that may hold points in a range, without reading them.
    ///
    /// Chunks are listed from oldest to newest by when they were written. They may overlap in time,
    /// and where several hold the same timestamp, the one listed last wins. Chunks outside the
    /// range may be included.
    ///
    /// # Errors
    ///
    /// Returns an error if the descriptions cannot be read.
    fn chunks(
        &self,
        series: &Self::Series,
        range: TimeRange,
    ) -> Result<Vec<ChunkInfo<Self::Chunk>>, SourceError>;

    /// Returns the parts of a chunk in which its points must be left out, for example because they were
    /// deleted. They are in order and don't overlap. By default there are none.
    ///
    /// Such a chunk is still read and described as a whole. Its statistics are not used.
    fn hidden<'a>(&'a self, _chunk: &'a Self::Chunk) -> &'a [TimeRange] {
        &[]
    }

    /// Reads all points of a chunk, including any outside the queried range.
    ///
    /// Deadlines and cancellation are not checked during this call, so chunks should be small.
    ///
    /// # Errors
    ///
    /// Returns an error if the chunk cannot be read or is damaged. A query goes on without it if the error is
    /// [`SourceError::lost`](crate::SourceError::lost).
    fn read(&self, chunk: &Self::Chunk) -> Result<Columns<'_>, SourceError>;

    /// Reads all points of a chunk like [`Source::read`], but may return them as runs of timestamps at a regular
    /// interval and of repeated values, if the chunk stores them so. Aggregations read this way the chunks that overlap
    /// no other and have nothing hidden, and add up the runs without unpacking them.
    ///
    /// A source that stores no runs returns `self.read(chunk).map(Contents::Columns)`. This and
    /// [`Source::recycle`] have no default, so that a source that wraps another can't leave them out by mistake and
    /// make its queries take the slow way.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Source::read`].
    fn read_runs(&self, chunk: &Self::Chunk) -> Result<Contents<'_>, SourceError>;

    /// Takes back the columns of a chunk that a query no longer needs, so that the next chunk can be read into
    /// their memory. A source that doesn't reuse them drops them.
    fn recycle(&self, columns: Columns<'_>);
}

/// A chunk's points, from [`Source::read_runs`].
#[derive(Clone, Debug, PartialEq)]
pub enum Contents<'a> {
    Columns(Columns<'a>),
    Runs(Runs),
}

/// Describes a chunk, which holds at least one point.
///
/// A query that reads the chunk fails if its contents do not match the description.
#[derive(Clone, Debug, PartialEq)]
pub struct ChunkInfo<C> {
    /// Identifies the chunk for [`Source::read`].
    pub chunk: C,
    /// Timestamp of the chunk's first point.
    pub first_timestamp: i64,
    /// Timestamp of the chunk's last point.
    pub last_timestamp: i64,
    /// Number of points in the chunk.
    pub count: u64,
    /// Precomputed values that can answer some queries without reading the chunk.
    pub statistics: Option<Statistics>,
}

/// Precomputed values that cover all points of a chunk.
///
/// They must equal what [`Statistics::of`] returns for the chunk's values, except that the sum may
/// have been rounded differently. Queries that need a value that is `None` read the chunk instead.
///
/// Values that only say that the series ended ([`nova_types::STALE_MARKER`]) are counted, and otherwise left out.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Statistics {
    /// The smallest value, ignoring NaN unless every value is NaN.
    pub min: f64,
    /// The largest value, ignoring NaN unless every value is NaN.
    pub max: f64,
    /// The sum of all values, including NaN.
    pub sum: Option<f64>,
    /// The value at the chunk's first timestamp, also if it says that the series ended. No query uses it yet.
    pub first_value: Option<f64>,
    /// The value at the chunk's last timestamp, also if it says that the series ended.
    pub last_value: Option<f64>,
    /// How many values say that the series ended.
    pub ends: Option<u64>,
}

impl Statistics {
    /// Computes the statistics of a chunk's values, or `None` if there are none.
    #[must_use]
    pub fn of(values: &[f64]) -> Option<Self> {
        let mut summary = Summary::default();
        for &value in values.iter().filter(|&&value| !is_stale_marker(value)) {
            // A slice cannot hold more values than a count can.
            summary.merge(&Summary::of_value(value)).ok()?;
        }
        Some(Self {
            min: summary.min,
            max: summary.max,
            sum: Some(summary.sum.value()),
            first_value: Some(*values.first()?),
            last_value: Some(*values.last()?),
            ends: Some(
                values
                    .iter()
                    .filter(|&&value| is_stale_marker(value))
                    .count() as u64,
            ),
        })
    }
}

/// A chunk's points as separate columns of equal length, in strictly ascending timestamp order.
#[derive(Clone, Debug, PartialEq)]
pub struct Columns<'a> {
    /// Timestamps in milliseconds.
    pub timestamps: Cow<'a, [i64]>,
    /// The value at each timestamp.
    pub values: Cow<'a, [f64]>,
}
