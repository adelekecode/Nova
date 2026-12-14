//! What the query engine needs from storage.

use std::borrow::Cow;

use nova_types::{Selector, SeriesKey};

use crate::{SourceError, TimeRange, aggregate::Summary};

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

    /// Finds every series the selector matches, each exactly once and in any order.
    ///
    /// The search should stop once it has found `limit` series. The query is refused in that case,
    /// so it does not matter which ones are returned.
    ///
    /// # Errors
    ///
    /// Returns an error if the selector is invalid or the series cannot be read.
    fn find_series(
        &self,
        selector: &Selector,
        limit: usize,
    ) -> Result<Vec<(SeriesKey, Self::Series)>, SourceError>;

    /// Returns the part of a range in which a series has points to show. Those outside it are left out,
    /// even if a chunk holds them. By default that is the whole range.
    fn visible_range(&self, _series: &Self::Series, range: TimeRange) -> TimeRange {
        range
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

    /// Reads all points of a chunk, including any outside the queried range.
    ///
    /// Deadlines and cancellation are not checked during this call, so chunks should be small.
    ///
    /// # Errors
    ///
    /// Returns an error if the chunk cannot be read or is damaged.
    fn read(&self, chunk: &Self::Chunk) -> Result<Columns<'_>, SourceError>;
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
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Statistics {
    /// The smallest value, ignoring NaN unless every value is NaN.
    pub min: f64,
    /// The largest value, ignoring NaN unless every value is NaN.
    pub max: f64,
    /// The sum of all values, including NaN.
    pub sum: Option<f64>,
    /// The value at the chunk's first timestamp. No query uses it yet.
    pub first_value: Option<f64>,
    /// The value at the chunk's last timestamp.
    pub last_value: Option<f64>,
}

impl Statistics {
    /// Computes the statistics of a chunk's values, or `None` if there are none.
    #[must_use]
    pub fn of(values: &[f64]) -> Option<Self> {
        let mut summary = Summary::default();
        for &value in values {
            // A slice cannot hold more values than a count can.
            summary.merge(&Summary::of_value(value)).ok()?;
        }
        Some(Self {
            min: summary.min,
            max: summary.max,
            sum: Some(summary.sum.value()),
            first_value: Some(*values.first()?),
            last_value: Some(*values.last()?),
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
