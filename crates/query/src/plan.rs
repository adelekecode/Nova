//! Deciding what to do with each chunk of a series before reading any of them.

use nova_types::is_stale_marker;

use crate::{ChunkInfo, Function, Operation, Query, TimeRange, bucket::Bucket};

/// A chunk that overlaps the queried range.
pub struct PlannedChunk<C> {
    pub info: ChunkInfo<C>,
    /// Of two chunks that hold the same timestamp, the one with the higher precedence wins.
    pub precedence: usize,
    /// Whether the chunk's statistics answer the query as well as its points would.
    pub use_statistics: bool,
}

/// Selects the chunks that overlap the part of the queried range that a series is visible in, and those
/// that need not be read. Without a query, every point is needed, so statistics are never enough.
///
/// Fails with a description of the problem if a chunk's description is impossible.
pub fn plan<C>(
    query: Option<&Query>,
    range: TimeRange,
    chunks: Vec<ChunkInfo<C>>,
) -> Result<Vec<PlannedChunk<C>>, &'static str> {
    let mut planned = Vec::with_capacity(chunks.len());
    for (precedence, info) in chunks.into_iter().enumerate() {
        validate(&info)?;
        if info.first_timestamp <= range.end() && info.last_timestamp >= range.start() {
            planned.push(PlannedChunk {
                use_statistics: query.is_some_and(|query| statistics_suffice(query, range, &info)),
                info,
                precedence,
            });
        }
    }

    // Statistics cover every point of a chunk, so they are wrong if a newer chunk overwrites one of
    // them, or if the chunk overwrites points of an older one.
    planned.sort_unstable_by_key(|chunk| chunk.info.first_timestamp);
    let mut previous_end: Option<i64> = None;
    for index in 0..planned.len() {
        let next_start = planned.get(index + 1).map(|next| next.info.first_timestamp);
        let chunk = &mut planned[index];
        let (start, end) = (chunk.info.first_timestamp, chunk.info.last_timestamp);
        let overlaps = previous_end.is_some_and(|previous| previous >= start)
            || next_start.is_some_and(|next| next <= end);
        chunk.use_statistics &= !overlaps;
        previous_end = previous_end.max(Some(end));
    }
    Ok(planned)
}

fn validate<C>(info: &ChunkInfo<C>) -> Result<(), &'static str> {
    if info.first_timestamp > info.last_timestamp {
        return Err("chunk ends before it starts");
    }
    let span = info.last_timestamp.abs_diff(info.first_timestamp);
    let Some(intervals) = info.count.checked_sub(1) else {
        return Err("chunk has no points");
    };
    if intervals > span || (intervals == 0 && span > 0) {
        return Err("chunk has an impossible number of points for its time span");
    }
    if let Some(statistics) = &info.statistics
        && (statistics.min > statistics.max || statistics.min.is_nan() != statistics.max.is_nan())
    {
        return Err("chunk statistics contradict each other");
    }
    let ends = info.statistics.and_then(|statistics| statistics.ends);
    if ends.is_some_and(|ends| ends > info.count) {
        return Err("chunk has more ends than points");
    }
    Ok(())
}

/// Returns whether a chunk's statistics can replace its points, if no other chunk overlaps it.
fn statistics_suffice<C>(query: &Query, range: TimeRange, info: &ChunkInfo<C>) -> bool {
    let Some(statistics) = &info.statistics else {
        return false;
    };
    if !range.contains(info.first_timestamp) || !range.contains(info.last_timestamp) {
        return false;
    }
    match query.operation() {
        Operation::Points | Operation::First(_) => false,
        // If the series ended there, the last real value is somewhere before.
        Operation::Last(count) => {
            *count == 1
                && statistics
                    .last_value
                    .is_some_and(|value| !is_stale_marker(value))
        }
        Operation::Aggregate(aggregation) => {
            let known = match aggregation.function {
                // Without any number, the chunk can be one that doesn't count at all.
                Function::Min | Function::Max => {
                    statistics.ends.is_some() || !statistics.min.is_nan()
                }
                Function::Count => statistics.ends.is_some(),
                Function::Sum | Function::Avg => {
                    statistics.sum.is_some() && statistics.ends.is_some()
                }
                // Statistics do not tell whether the values decreased within the chunk.
                Function::Rate => false,
            };
            let width = aggregation.bucket_width;
            let bucket = Bucket::containing(info.first_timestamp, width, query.range());
            known && info.last_timestamp <= bucket.end
        }
    }
}
