//! Shared domain types used across Nova.

mod ascending;
mod bounds;
mod marker;
mod retention;
mod runs;
mod series;
pub mod slot;
mod sum;

use std::{borrow::Borrow, fmt, sync::Arc};

pub use ascending::is_strictly_ascending;
pub use bounds::Bounds;
pub use marker::{STALE_MARKER, is_stale_marker};
pub use retention::{InvalidRetention, Retention};
pub use runs::{TimeRun, ValueRun};
pub use series::{
    ADDED_SERIES_BYTES, Counted, IdHasher, IdMap, InvalidLabels, InvalidSelector, InvalidSeries,
    Keep, LabelFilter, LabelMatcher, LabelSet, Listed, MAX_LABELS, MAX_STORED_LABELS,
    MAX_STORED_SERIES_BYTES, MAX_WRITTEN_SERIES_BYTES, MatchKind, NameKind, RESERVED_LABEL,
    STORED_LABEL_BYTES, Selector, SeriesId, SeriesKey, SeriesText, ShareKeys, StoredText, cut,
    escape, is_plain_label_name, is_valid_label_name, label_name, parse_label_names, quote,
    shortened, unquote, write_label_names,
};
pub use sum::Sum;

/// A single time-series sample.
#[derive(Clone, Debug, PartialEq)]
pub struct Point {
    /// Unix timestamp in milliseconds.
    pub timestamp: i64,
    /// Floating-point sample value.
    pub value: f64,
}

impl Point {
    /// Creates a point.
    #[must_use]
    pub const fn new(timestamp: i64, value: f64) -> Self {
        Self { timestamp, value }
    }
}

/// A validated metric name. A copy shares the text, so that it takes no allocation.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct MetricName(Arc<str>);

impl MetricName {
    /// Creates a metric name containing ASCII letters, digits, `_`, `-`, `.`, or `:`. It has no limit of its own,
    /// only that of the whole series, which it can't be longer than. See [`SeriesKey::check_written`].
    ///
    /// # Errors
    ///
    /// Returns [`InvalidMetricName`] when the value is empty, longer than [`MAX_STORED_SERIES_BYTES`], or contains
    /// unsupported characters.
    pub fn new(value: impl Into<String>) -> Result<Self, InvalidMetricName> {
        let value = value.into();
        if value.len() > MAX_STORED_SERIES_BYTES || !Self::has_valid_characters(&value) {
            return Err(InvalidMetricName);
        }
        Ok(Self(value.into()))
    }

    fn has_valid_characters(name: &str) -> bool {
        let mut bytes = name.bytes();
        !name.is_empty()
            && bytes.all(|byte| byte.is_ascii_alphanumeric() || b"_-.:".contains(&byte))
    }

    /// Returns the metric name as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for MetricName {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for MetricName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Error returned when a metric name is invalid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidMetricName;

impl fmt::Display for InvalidMetricName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(
            "metric names must not be empty, and contain only letters, digits, _, -, ., or :",
        )
    }
}

impl std::error::Error for InvalidMetricName {}

#[cfg(test)]
mod tests {
    use super::{MAX_STORED_SERIES_BYTES, MetricName};

    #[test]
    fn validates_metric_names() {
        assert!(MetricName::new("system.cpu:usage").is_ok());
        assert!(MetricName::new("").is_err());
        assert!(MetricName::new("spaces are invalid").is_err());
    }

    #[test]
    fn enforces_metric_name_length_limit() {
        assert!(MetricName::new("a".repeat(MAX_STORED_SERIES_BYTES)).is_ok());
        assert!(MetricName::new("a".repeat(MAX_STORED_SERIES_BYTES + 1)).is_err());
    }
}
