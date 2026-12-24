//! Index errors.

use nova_types::MetricName;
use thiserror::Error;

/// Index errors.
#[derive(Debug, Error)]
pub enum IndexError {
    /// The index holds as many series as it may.
    #[error("the limit of {limit} series is reached")]
    SeriesLimit {
        /// The configured limit.
        limit: usize,
    },
    /// A metric has as many series as it may.
    #[error("metric {} has reached the limit of {limit} series per metric", nova_types::shortened(metric.as_str()))]
    MetricSeriesLimit {
        /// The metric.
        metric: MetricName,
        /// The configured limit.
        limit: usize,
    },
    /// A label name has as many distinct values as it may.
    #[error(
        "label {} has reached the limit of {limit} distinct values per label",
        nova_types::shortened(label)
    )]
    LabelValuesLimit {
        /// The label name.
        label: String,
        /// The configured limit.
        limit: usize,
    },
    /// A matcher's regular expression is malformed or too large.
    #[error(
        "invalid regular expression for label \"{}\": {reason}",
        nova_types::shortened(label)
    )]
    InvalidRegex {
        /// The label name in the matcher.
        label: String,
        /// What is wrong, on one line.
        reason: String,
    },
}

impl IndexError {
    /// A stable, machine-readable identifier for this error, suitable for wire responses and
    /// client-side matching. Unlike the [`std::fmt::Display`] message, this string does not
    /// change across releases.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::SeriesLimit { .. } => "SERIES_LIMIT",
            Self::MetricSeriesLimit { .. } => "METRIC_SERIES_LIMIT",
            Self::LabelValuesLimit { .. } => "LABEL_VALUES_LIMIT",
            Self::InvalidRegex { .. } => "INVALID_REGEX",
        }
    }
}
