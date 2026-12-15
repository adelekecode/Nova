use std::sync::Arc;

use nova_types::{Point, SeriesKey};

/// Where the series and points of a query come from, and what it may use.
///
/// Each number of a selector is an index of [`Query::wanted`](crate::Query::wanted), and each number of a
/// series is one of [`Data::series`] for this selector.
///
/// # Guarantees
///
/// Every call has to see the data as it was at the same moment. Otherwise `a / b` could divide by a value that
/// was written later. A failure has to be an error. Points that can't be read may only be left out if whoever asked
/// learns which, so that the answer can say what it lacks.
pub trait Data {
    /// Why something can't be read, or which limit was exceeded.
    type Error;

    /// The series that fit a selector, each once. The order decides how sums are rounded, so it should always
    /// be the same.
    fn series(&self, selector: usize) -> &[Arc<SeriesKey>];

    /// Starts to read a series, from the first time that is wanted for its selector. Whatever was read before
    /// is no longer needed.
    ///
    /// # Errors
    ///
    /// Returns an error if it can't be read.
    fn open(&mut self, selector: usize, series: usize) -> Result<(), Self::Error>;

    /// Returns the next point of the series that was opened last, or `None` if there is none until the last
    /// time that is wanted. They are in the order of time, and no time comes twice.
    ///
    /// Points before `from` aren't needed any more, and can be left out. **Stale markers can't:** they say that a
    /// series ended.
    ///
    /// # Errors
    ///
    /// Returns an error if it can't be read, or a limit is exceeded.
    fn next(&mut self, from: i64) -> Result<Option<Point>, Self::Error>;

    /// Says that the series that was opened last isn't needed any more.
    fn close(&mut self);

    /// Asks for memory, in bytes, before it is used.
    ///
    /// # Errors
    ///
    /// Returns an error if the query would need more than it may.
    fn hold(&mut self, bytes: u64) -> Result<(), Self::Error>;

    /// Gives back memory.
    fn release(&mut self, bytes: u64);

    /// Says that some values are about to be computed, so that a long query can be stopped.
    ///
    /// # Errors
    ///
    /// Returns an error if the query should stop.
    fn work(&mut self, values: u64) -> Result<(), Self::Error>;

    /// Says that some values are about to be added to the answer.
    ///
    /// # Errors
    ///
    /// Returns an error if the answer would have more than it may.
    fn answer(&mut self, values: u64) -> Result<(), Self::Error>;
}
