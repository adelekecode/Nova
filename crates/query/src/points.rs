//! Reading the points of a series one after the other, for calculations that are done elsewhere.

use nova_types::{Point, SeriesKey};

use crate::{
    Execution, QueryError, Source, TimeRange,
    merge::{Merge, Piece},
};

/// Visits the points of one series from the oldest to the newest, without keeping them.
///
/// Each timestamp comes once, with the value that was written last. Points that the source hides are
/// left out, and nothing else is: values that have a special meaning are for the caller to interpret.
///
/// Chunks are read once their time is reached. The memory for them counts towards the limits of the
/// execution, and [`SeriesPoints::close`] gives it back.
pub struct SeriesPoints<'a, S: Source>(Merge<'a, S>);

impl<'a, S: Source> SeriesPoints<'a, S> {
    /// Starts to read the points of a series in a range.
    ///
    /// # Errors
    ///
    /// Returns an error if the source cannot describe the series or does so wrongly, if a limit is
    /// exceeded, or if the query is cancelled.
    pub fn open(
        source: &'a S,
        key: &'a SeriesKey,
        series: &S::Series,
        range: TimeRange,
        execution: &mut Execution,
    ) -> Result<Self, QueryError> {
        Merge::open_points(source, (key, series), range, execution.budget()).map(Self)
    }

    /// Returns the next point, or `None` after the last one.
    ///
    /// # Errors
    ///
    /// Returns an error if a chunk cannot be read or is damaged, if a limit is exceeded, or if the query
    /// is cancelled.
    pub fn next(&mut self, execution: &mut Execution) -> Result<Option<Point>, QueryError> {
        Ok(match self.0.next(execution.budget())? {
            Some(Piece::Point(point)) => Some(point),
            Some(Piece::Statistics { .. }) => unreachable!("every point was asked for"),
            None => None,
        })
    }

    /// Leaves out the points before a timestamp that were not returned yet. Chunks that only have such
    /// points are not read. Going back is not possible, and does nothing.
    pub fn skip_to(&mut self, timestamp: i64, execution: &mut Execution) {
        self.0.skip_to(timestamp, execution.budget());
    }

    /// Ends reading before or after the last point, and gives back the memory.
    pub fn close(self, execution: &mut Execution) {
        self.0.close(execution.budget());
    }
}
