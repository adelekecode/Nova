//! What a query asks for, independent of how it was written or where the data is.

use nova_types::{Selector, is_valid_label_name};

use crate::QueryError;

/// An inclusive range of timestamps.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TimeRange {
    start: i64,
    end: i64,
}

impl TimeRange {
    /// Creates a range that includes both `start` and `end`.
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::InvalidRange`] when `start` is greater than `end`.
    pub const fn new(start: i64, end: i64) -> Result<Self, QueryError> {
        if start > end {
            return Err(QueryError::InvalidRange);
        }
        Ok(Self { start, end })
    }

    /// The first timestamp in the range.
    #[must_use]
    pub const fn start(self) -> i64 {
        self.start
    }

    /// The last timestamp in the range.
    #[must_use]
    pub const fn end(self) -> i64 {
        self.end
    }

    /// Returns whether a timestamp is in the range.
    #[must_use]
    pub const fn contains(self, timestamp: i64) -> bool {
        self.start <= timestamp && timestamp <= self.end
    }
}

/// A validated query.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Query {
    selector: Selector,
    range: TimeRange,
    operation: Operation,
}

/// What to compute from the selected points.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Operation {
    /// Every point of each series.
    Points,
    /// The given number of most recent points of each series, or all of them if there are fewer.
    Last(usize),
    /// A value computed from many points.
    Aggregate(Aggregation),
}

/// How to combine points into values.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Aggregation {
    /// The function to compute.
    pub function: Function,
    /// Width in milliseconds of the time buckets to aggregate separately. Buckets are aligned to
    /// timestamp zero. Without a width, the whole range is one bucket.
    pub bucket_width: Option<i64>,
    /// Labels whose values define the groups to aggregate. An empty list puts every series in one
    /// group, and `None` aggregates each series separately.
    pub group_by: Option<Vec<String>>,
}

/// An aggregate function.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Function {
    /// The smallest value, ignoring NaN unless there is nothing else.
    Min,
    /// The largest value, ignoring NaN unless there is nothing else.
    Max,
    /// The sum of the values.
    Sum,
    /// The number of points.
    Count,
    /// The sum divided by the count.
    Avg,
    /// The increase per second of a counter, treating a decrease as a restart from zero. The rate
    /// of a group is the sum of the rates of its series.
    Rate,
}

impl Query {
    /// Validates a query. Regular expressions in the selector are left for the source to check.
    ///
    /// # Errors
    ///
    /// Returns an error if a label name is invalid or repeated in the grouping, the bucket width is
    /// not positive, or the last zero points are requested.
    pub fn new(
        selector: Selector,
        range: TimeRange,
        operation: Operation,
    ) -> Result<Self, QueryError> {
        if let Some(matcher) = selector
            .matchers
            .iter()
            .find(|matcher| !is_valid_label_name(&matcher.name))
        {
            return Err(QueryError::InvalidMatcher(matcher.name.clone()));
        }
        match &operation {
            Operation::Last(0) => return Err(QueryError::InvalidLast),
            Operation::Points | Operation::Last(_) => {}
            Operation::Aggregate(aggregation) => aggregation.validate()?,
        }
        Ok(Self {
            selector,
            range,
            operation,
        })
    }

    /// The series to read.
    #[must_use]
    pub const fn selector(&self) -> &Selector {
        &self.selector
    }

    /// The timestamps to read.
    #[must_use]
    pub const fn range(&self) -> TimeRange {
        self.range
    }

    /// What to compute.
    #[must_use]
    pub const fn operation(&self) -> &Operation {
        &self.operation
    }
}

impl Aggregation {
    fn validate(&self) -> Result<(), QueryError> {
        if self.bucket_width.is_some_and(|width| width <= 0) {
            return Err(QueryError::InvalidBucket);
        }
        let mut names: Vec<&String> = self.group_by.iter().flatten().collect();
        names.sort_unstable();
        let invalid = names.iter().find(|name| !is_valid_label_name(name));
        let repeated = names.windows(2).find(|pair| pair[0] == pair[1]);
        match invalid.or(repeated.map(|pair| &pair[0])) {
            Some(name) => Err(QueryError::InvalidGrouping((*name).clone())),
            None => Ok(()),
        }
    }
}
