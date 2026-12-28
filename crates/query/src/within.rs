//! Some ranges of another source, so that a query of many of them reads each chunk only once.

use nova_types::SeriesKey;

use crate::{
    ChunkInfo, Columns, Contents, Incomplete, Selection, Source, SourceError, TimeRange,
    memory::{joined, touching},
};

/// Another source, without the points between some ranges. A query has to begin with the first range and end with the last
/// one, since what comes before and after them isn't left out.
pub struct Within<'a, S> {
    inner: &'a S,
    /// What lies between the ranges, in order.
    gaps: Vec<TimeRange>,
}

impl<'a, S: Source> Within<'a, S> {
    /// Takes ranges that are in order and don't overlap.
    pub fn new(inner: &'a S, ranges: &[TimeRange]) -> Self {
        let gaps = ranges.windows(2).filter_map(|pair| {
            let start = pair[0].end().checked_add(1)?;
            TimeRange::new(start, pair[1].start().checked_sub(1)?).ok()
        });
        Self {
            inner,
            gaps: gaps.collect(),
        }
    }

    /// Returns the parts of a range that aren't left out.
    fn parts(&self, range: TimeRange) -> Vec<TimeRange> {
        without(&[range], touching(&self.gaps, range).to_vec())
    }
}

/// A chunk of a [`Within`], with what is left out of it if that is more than the other source says.
pub struct WithinChunk<C> {
    chunk: C,
    hidden: Option<Vec<TimeRange>>,
}

impl<S: Source> Source for Within<'_, S> {
    type Series = S::Series;
    type Chunk = WithinChunk<S::Chunk>;

    fn find_series(
        &self,
        selection: &Selection,
        limit: usize,
    ) -> Result<Vec<(SeriesKey, Self::Series)>, SourceError> {
        self.inner.find_series(selection, limit)
    }

    fn most_series(&self, selection: &Selection, limit: usize) -> usize {
        self.inner.most_series(selection, limit)
    }

    fn visible_range(&self, series: &Self::Series, range: TimeRange) -> TimeRange {
        self.inner.visible_range(series, range)
    }

    fn missing(&self, series: &Self::Series, range: TimeRange) -> Vec<(TimeRange, Option<u64>)> {
        let missing = self.inner.missing(series, range).into_iter();
        let parts = missing.flat_map(|(range, points)| {
            let parts = self.parts(range).into_iter();
            parts.map(move |part| (part, points))
        });
        parts.collect()
    }

    fn lost_series(&self, selection: &Selection, range: TimeRange) -> Vec<Incomplete> {
        let lost = self.inner.lost_series(selection, range).into_iter();
        let parts = lost.flat_map(|lost| {
            let parts = self.parts(lost.range).into_iter();
            parts.map(move |range| Incomplete {
                range,
                ..lost.clone()
            })
        });
        parts.collect()
    }

    fn chunks(
        &self,
        series: &Self::Series,
        range: TimeRange,
    ) -> Result<Vec<ChunkInfo<Self::Chunk>>, SourceError> {
        let chunks = self.inner.chunks(series, range)?.into_iter();
        let chunks = chunks.filter_map(|info| {
            let span = TimeRange::new(info.first_timestamp, info.last_timestamp).ok();
            let gaps = span.map_or(&[][..], |span| touching(&self.gaps, span));
            if let (Some(span), [gap]) = (span, gaps)
                && gap.start() <= span.start()
                && span.end() <= gap.end()
            {
                return None;
            }
            let hidden = (!gaps.is_empty()).then(|| {
                let mut hidden = gaps.to_vec();
                hidden.extend_from_slice(self.inner.hidden(&info.chunk));
                joined(hidden)
            });
            Some(ChunkInfo {
                chunk: WithinChunk {
                    chunk: info.chunk,
                    hidden,
                },
                first_timestamp: info.first_timestamp,
                last_timestamp: info.last_timestamp,
                count: info.count,
                statistics: info.statistics,
            })
        });
        Ok(chunks.collect())
    }

    fn hidden<'a>(&'a self, chunk: &'a Self::Chunk) -> &'a [TimeRange] {
        match &chunk.hidden {
            Some(hidden) => hidden,
            None => self.inner.hidden(&chunk.chunk),
        }
    }

    fn read(&self, chunk: &Self::Chunk) -> Result<Columns<'_>, SourceError> {
        self.inner.read(&chunk.chunk)
    }

    fn read_runs(&self, chunk: &Self::Chunk) -> Result<Contents<'_>, SourceError> {
        self.inner.read_runs(&chunk.chunk)
    }

    fn recycle(&self, columns: Columns<'_>) {
        self.inner.recycle(columns);
    }
}

/// Returns what is left of ranges, which are in order and don't overlap, without some others.
#[must_use]
pub fn without(ranges: &[TimeRange], gaps: Vec<TimeRange>) -> Vec<TimeRange> {
    let gaps = joined(gaps);
    let mut left = Vec::with_capacity(ranges.len());
    for range in ranges {
        let mut start = Some(range.start());
        for gap in touching(&gaps, *range) {
            if let Some(from) = start.filter(|from| *from < gap.start()) {
                left.extend(TimeRange::new(from, gap.start() - 1).ok());
            }
            start = gap.end().checked_add(1);
        }
        left.extend(start.and_then(|from| TimeRange::new(from, range.end()).ok()));
    }
    left
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ranges(ranges: &[(i64, i64)]) -> Vec<TimeRange> {
        let ranges = ranges.iter();
        ranges
            .map(|&(start, end)| TimeRange::new(start, end).unwrap())
            .collect()
    }

    #[test]
    fn gaps_are_taken_out_of_every_range() {
        let from = ranges(&[(0, 9), (20, 29), (40, 49), (60, i64::MAX)]);
        for (gaps, left) in [
            (&[][..], &[(0, 9), (20, 29), (40, 49), (60, i64::MAX)][..]),
            (
                &[(5, 24), (22, 23), (28, 41)],
                &[(0, 4), (25, 27), (42, 49), (60, i64::MAX)],
            ),
            (
                &[(70, i64::MAX), (i64::MIN, 0), (3, 4), (6, 6)],
                &[(1, 2), (5, 5), (7, 9), (20, 29), (40, 49), (60, 69)],
            ),
            (
                &[(10, 19), (30, 39)],
                &[(0, 9), (20, 29), (40, 49), (60, i64::MAX)],
            ),
            (&[(i64::MIN, i64::MAX)], &[]),
        ] {
            assert_eq!(without(&from, ranges(gaps)), ranges(left), "{gaps:?}");
        }
    }
}
