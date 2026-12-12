use crate::TimeRange;

/// A bucket's inclusive time span.
pub struct Bucket {
    /// Also the timestamp of the bucket's result.
    pub start: i64,
    pub end: i64,
}

impl Bucket {
    /// Returns the bucket that holds a timestamp: the whole range when there is no width, otherwise
    /// the span of `width` milliseconds that starts at a multiple of `width`.
    ///
    /// The first and last buckets of the timeline end at the limits of `i64`.
    pub const fn containing(timestamp: i64, width: Option<i64>, range: TimeRange) -> Self {
        let Some(width) = width else {
            return Self {
                start: range.start(),
                end: range.end(),
            };
        };
        let offset = timestamp.rem_euclid(width);
        Self {
            start: timestamp.saturating_sub(offset),
            end: timestamp.saturating_add(width - 1 - offset),
        }
    }
}
