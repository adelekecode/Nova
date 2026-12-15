use std::fmt;

/// What a query did and what it cost. Displays as one line per value.
///
/// Every chunk the source listed is counted as either read, pruned, or answered from statistics.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Explain {
    /// Series that matched the selector.
    pub series_considered: u64,
    /// Chunks whose points were read.
    pub chunks_read: u64,
    /// Chunks skipped because they lie outside the range, or because newer chunks already held
    /// enough of the last points.
    pub chunks_pruned: u64,
    /// Chunks whose statistics were used instead of their points.
    pub chunks_from_statistics: u64,
    /// Chunks that couldn't be read, so that the query went on without them.
    pub chunks_lost: u64,
    /// Points in the chunks that were read, including those outside the range or overwritten.
    pub points_scanned: u64,
    /// Points in the result.
    pub points_returned: u64,
    /// The most memory held at once, as estimated for the memory limit.
    pub peak_memory_bytes: u64,
}

impl fmt::Display for Explain {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(formatter, "series considered: {}", self.series_considered)?;
        writeln!(formatter, "chunks read: {}", self.chunks_read)?;
        writeln!(formatter, "chunks pruned: {}", self.chunks_pruned)?;
        writeln!(
            formatter,
            "chunks answered from statistics: {}",
            self.chunks_from_statistics
        )?;
        if self.chunks_lost > 0 {
            writeln!(formatter, "chunks lost: {}", self.chunks_lost)?;
        }
        writeln!(formatter, "points scanned: {}", self.points_scanned)?;
        writeln!(formatter, "points returned: {}", self.points_returned)?;
        write!(
            formatter,
            "estimated peak memory: {} bytes",
            self.peak_memory_bytes
        )
    }
}
