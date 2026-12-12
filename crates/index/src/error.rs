//! Index errors.

use std::{io, path::PathBuf};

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
    #[error("metric {metric} has reached the limit of {limit} series per metric")]
    MetricSeriesLimit {
        /// The metric.
        metric: MetricName,
        /// The configured limit.
        limit: usize,
    },
    /// A label name has as many distinct values as it may.
    #[error("label {label} has reached the limit of {limit} distinct values per label")]
    LabelValuesLimit {
        /// The label name.
        label: String,
        /// The configured limit.
        limit: usize,
    },
    /// A matcher's regular expression is malformed or too large.
    #[error("invalid regular expression for label {label:?}: {reason}")]
    InvalidRegex {
        /// The label name in the matcher.
        label: String,
        /// What is wrong, on one line.
        reason: String,
    },
    /// An I/O operation failed.
    #[error("I/O error on index snapshot {}: {source}", .path.display())]
    Io {
        /// The snapshot.
        path: PathBuf,
        /// What went wrong.
        source: io::Error,
    },
    /// A snapshot is damaged, so none of it was loaded.
    #[error("index snapshot {} is damaged: {reason}", .path.display())]
    Damaged {
        /// The snapshot.
        path: PathBuf,
        /// What is wrong with it.
        reason: &'static str,
    },
    /// An intact snapshot uses a format version this build does not know.
    #[error("index snapshot {} uses unsupported format version {version}", .path.display())]
    UnsupportedVersion {
        /// The snapshot.
        path: PathBuf,
        /// The version in its header.
        version: u32,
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
            Self::Io { .. } => "IO",
            Self::Damaged { .. } => "CORRUPT",
            Self::UnsupportedVersion { .. } => "UNSUPPORTED_VERSION",
        }
    }
}
