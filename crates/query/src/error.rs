use std::{error::Error, fmt, time::Duration};

use nova_types::SeriesKey;
use thiserror::Error;

/// Why a query was rejected or could not be completed. No partial result exists in any case.
#[derive(Debug, Error)]
pub enum QueryError {
    /// The time range is inverted.
    #[error("range start must be less than or equal to range end")]
    InvalidRange,
    /// The last zero points were requested.
    #[error("the number of points must be at least 1")]
    InvalidLast,
    /// The bucket width is zero or negative.
    #[error("bucket width must be at least 1 millisecond")]
    InvalidBucket,
    /// A matcher names an invalid label.
    #[error("invalid label name in selector: {0:?}")]
    InvalidMatcher(String),
    /// A label to group by is invalid or listed twice.
    #[error("invalid or repeated label name in grouping: \"{}\"", nova_types::shortened(.0))]
    InvalidGrouping(String),
    /// The source failed.
    #[error(transparent)]
    Source(#[from] SourceError),
    /// The source returned data that breaks its guarantees, as damaged storage can.
    #[error("corrupt data in series {}: {problem}", nova_types::cut(&series.to_string()))]
    Corrupt {
        /// The affected series.
        series: SeriesKey,
        /// What is wrong.
        problem: &'static str,
    },
    /// A count does not fit in 64 bits.
    #[error("the number of points is too large to count")]
    CountOverflow,
    /// The selector matches more series than allowed.
    #[error("query matches more than the maximum of {0} series")]
    SeriesLimit(usize),
    /// The query has to read more points than allowed.
    #[error("query scans more than the maximum of {0} points")]
    ScanLimit(u64),
    /// The result has more points than allowed.
    #[error("query returns more than the maximum of {0} points")]
    ResultLimit(u64),
    /// The query needs more memory than allowed.
    #[error("query needs more than the maximum of {0} bytes of memory")]
    MemoryLimit(u64),
    /// The query ran for longer than allowed.
    #[error("query exceeded its time limit of {0:?}")]
    DeadlineExceeded(Duration),
    /// The query was cancelled.
    #[error("query was cancelled")]
    Cancelled,
    /// A query by the name of a rollup asks for something that can't be calculated from what the rollup keeps.
    #[error("{0}")]
    NotInRollup(String),
    /// The buckets of a query by the name of a rollup don't consist of whole periods.
    #[error(
        "EVERY must be a multiple of {width} milliseconds, the length of the periods of `{name}`, such as {width} or {}",
        width.saturating_mul(60)
    )]
    RollupBucket {
        /// The name of the rollup.
        name: String,
        /// The length of its periods in milliseconds.
        width: i64,
    },
}

impl QueryError {
    /// A stable, machine-readable identifier for this error, suitable for wire responses and
    /// client-side matching. Unlike the [`std::fmt::Display`] message, this string does not
    /// change across releases.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidRange => "INVALID_RANGE",
            Self::InvalidLast => "INVALID_LAST",
            Self::InvalidBucket | Self::RollupBucket { .. } => "INVALID_BUCKET",
            Self::InvalidMatcher(_) => "INVALID_MATCHER",
            Self::InvalidGrouping(_) => "INVALID_GROUPING",
            Self::Source(error) => error.code(),
            Self::Corrupt { .. } => "CORRUPT",
            Self::CountOverflow => "COUNT_OVERFLOW",
            Self::SeriesLimit(_) => "SERIES_LIMIT",
            Self::ScanLimit(_) => "SCAN_LIMIT",
            Self::ResultLimit(_) => "RESULT_LIMIT",
            Self::MemoryLimit(_) => "MEMORY_LIMIT",
            Self::DeadlineExceeded(_) => "DEADLINE_EXCEEDED",
            Self::Cancelled => "CANCELLED",
            Self::NotInRollup(_) => "NOT_IN_ROLLUP",
        }
    }
}

/// A failure inside a [`Source`](crate::Source), such as an I/O error or an invalid regular
/// expression in a selector.
#[derive(Debug)]
pub struct SourceError {
    code: &'static str,
    error: Box<dyn Error + Send + Sync>,
    is_lost: bool,
}

impl SourceError {
    /// Wraps a source's own error, keeping that error's stable code.
    #[must_use]
    pub fn new(code: &'static str, error: impl Into<Box<dyn Error + Send + Sync>>) -> Self {
        Self {
            code,
            error: error.into(),
            is_lost: false,
        }
    }

    /// Says that the points of a chunk can't be read, so that the query goes on without them. The result then lists
    /// them as [`Incomplete`](crate::Incomplete).
    #[must_use]
    pub fn lost(code: &'static str, error: impl Into<Box<dyn Error + Send + Sync>>) -> Self {
        Self {
            is_lost: true,
            ..Self::new(code, error)
        }
    }

    /// Returns whether the query goes on without the chunk, see [`SourceError::lost`].
    #[must_use]
    pub const fn is_lost(&self) -> bool {
        self.is_lost
    }

    /// Returns the source's own error.
    #[must_use]
    pub fn cause(&self) -> &(dyn Error + Send + Sync + 'static) {
        &*self.error
    }

    /// The code given to [`SourceError::new`].
    #[must_use]
    pub const fn code(&self) -> &'static str {
        self.code
    }
}

impl fmt::Display for SourceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(formatter)
    }
}

impl Error for SourceError {
    // The wrapped error is already the message, so the chain continues with its cause.
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.error.source()
    }
}
