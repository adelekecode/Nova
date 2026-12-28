//! A source with points of one series that were calculated for a query, such as periods of a rollup, next to those that
//! another source has.

use std::borrow::Cow;

use nova_types::{Point, SeriesKey};

use crate::{ChunkInfo, Columns, Contents, Incomplete, Selection, Source, SourceError, TimeRange};

/// Another source, and points of one series that it lacks or that replace some that it has. Those that it has are read as
/// usual, chunk by chunk, so a query needs no more memory than without the added points. Points of the other source after
/// its visible range stay left out.
pub struct WithPoints<'a, S> {
    inner: &'a S,
    key: SeriesKey,
    timestamps: Vec<i64>,
    values: Vec<f64>,
    /// Where the points of the other source don't count, in order and without overlaps.
    replaced: Vec<TimeRange>,
}

impl<'a, S: Source> WithPoints<'a, S> {
    /// Adds points of a series, in ascending order of their timestamps, each timestamp once. What the other source has
    /// of the series in the `replaced` ranges is left out. These are in order and don't overlap.
    #[must_use]
    pub fn new(inner: &'a S, key: SeriesKey, points: &[Point], replaced: Vec<TimeRange>) -> Self {
        Self {
            inner,
            key,
            replaced,
            timestamps: points.iter().map(|point| point.timestamp).collect(),
            values: points.iter().map(|point| point.value).collect(),
        }
    }

    const fn has_points(&self) -> bool {
        !self.timestamps.is_empty()
    }
}

/// A series of a [`WithPoints`]: that of the other source, if it has it, whether it is the one with the added points,
/// and whether there are any.
pub struct WithSeries<T> {
    inner: Option<T>,
    is_changed: bool,
    added: bool,
}

/// A chunk of a [`WithPoints`]: one of the other source, with what is left out of it if that is more than it says, or
/// the added points.
pub enum WithChunk<C> {
    Inner(C, Option<Vec<TimeRange>>),
    Added,
}

impl<S: Source> Source for WithPoints<'_, S> {
    type Series = WithSeries<S::Series>;
    type Chunk = WithChunk<S::Chunk>;

    fn find_series(
        &self,
        selection: &Selection,
        limit: usize,
    ) -> Result<Vec<(SeriesKey, Self::Series)>, SourceError> {
        let found = self.inner.find_series(selection, limit)?;
        let has_key = found.iter().any(|(key, _)| *key == self.key);
        let mut found: Vec<_> = found
            .into_iter()
            .map(|(key, series)| {
                let is_changed = key == self.key;
                (
                    key,
                    WithSeries {
                        inner: Some(series),
                        is_changed,
                        added: is_changed && self.has_points(),
                    },
                )
            })
            .collect();
        let is_selected = matches!(selection, Selection::Series(keys) if keys.contains(&self.key));
        if !has_key && is_selected && self.has_points() && found.len() < limit {
            let series = WithSeries {
                inner: None,
                is_changed: true,
                added: true,
            };
            found.push((self.key.clone(), series));
        }
        Ok(found)
    }

    fn most_series(&self, selection: &Selection, limit: usize) -> usize {
        let inner = self.inner.most_series(selection, limit);
        inner.saturating_add(1).min(limit.max(inner))
    }

    fn visible_range(&self, series: &Self::Series, range: TimeRange) -> TimeRange {
        let Some(inner) = &series.inner else {
            return range;
        };
        let visible = self.inner.visible_range(inner, range);
        if series.added {
            // The added points can come after it.
            TimeRange::new(visible.start(), range.end()).unwrap_or(visible)
        } else {
            visible
        }
    }

    fn missing(&self, series: &Self::Series, range: TimeRange) -> Vec<(TimeRange, Option<u64>)> {
        let inner = series.inner.as_ref();
        inner.map_or_else(Vec::new, |inner| self.inner.missing(inner, range))
    }

    fn lost_series(&self, selection: &Selection, range: TimeRange) -> Vec<Incomplete> {
        self.inner.lost_series(selection, range)
    }

    fn chunks(
        &self,
        series: &Self::Series,
        range: TimeRange,
    ) -> Result<Vec<ChunkInfo<Self::Chunk>>, SourceError> {
        let mut chunks = Vec::new();
        if let Some(inner) = &series.inner {
            let visible_end = self.inner.visible_range(inner, range).end();
            for chunk in self.inner.chunks(inner, range)? {
                let mut left_out = Vec::new();
                if series.is_changed
                    && let Ok(span) = TimeRange::new(chunk.first_timestamp, chunk.last_timestamp)
                {
                    left_out.extend_from_slice(touching(&self.replaced, span));
                }
                // Since the visible range is wider now, what came after it has to be left out in another way.
                if series.added && chunk.last_timestamp > visible_end {
                    left_out.extend(TimeRange::new(visible_end.saturating_add(1), i64::MAX).ok());
                }
                let hidden = (!left_out.is_empty()).then(|| {
                    left_out.extend_from_slice(self.inner.hidden(&chunk.chunk));
                    joined(left_out)
                });
                chunks.push(ChunkInfo {
                    chunk: WithChunk::Inner(chunk.chunk, hidden),
                    first_timestamp: chunk.first_timestamp,
                    last_timestamp: chunk.last_timestamp,
                    count: chunk.count,
                    statistics: chunk.statistics,
                });
            }
        }
        if let (true, Some(&first_timestamp), Some(&last_timestamp)) = (
            series.added,
            self.timestamps.first(),
            self.timestamps.last(),
        ) {
            chunks.push(ChunkInfo {
                chunk: WithChunk::Added,
                first_timestamp,
                last_timestamp,
                count: self.timestamps.len() as u64,
                statistics: None,
            });
        }
        Ok(chunks)
    }

    fn hidden<'a>(&'a self, chunk: &'a Self::Chunk) -> &'a [TimeRange] {
        match chunk {
            WithChunk::Inner(chunk, None) => self.inner.hidden(chunk),
            WithChunk::Inner(_, Some(hidden)) => hidden,
            WithChunk::Added => &[],
        }
    }

    fn read(&self, chunk: &Self::Chunk) -> Result<Columns<'_>, SourceError> {
        match chunk {
            WithChunk::Inner(chunk, _) => self.inner.read(chunk),
            WithChunk::Added => Ok(Columns {
                timestamps: Cow::Borrowed(&self.timestamps),
                values: Cow::Borrowed(&self.values),
            }),
        }
    }

    fn read_runs(&self, chunk: &Self::Chunk) -> Result<Contents<'_>, SourceError> {
        match chunk {
            WithChunk::Inner(chunk, _) => self.inner.read_runs(chunk),
            WithChunk::Added => self.read(chunk).map(Contents::Columns),
        }
    }

    fn recycle(&self, columns: Columns<'_>) {
        // The added points are borrowed, and the other source has no use for them.
        self.inner.recycle(columns);
    }
}

/// Returns those ranges that share a timestamp with another one. They are in order and don't overlap.
pub fn touching(ranges: &[TimeRange], other: TimeRange) -> &[TimeRange] {
    let first = ranges.partition_point(|range| range.end() < other.start());
    let ranges = &ranges[first..];
    &ranges[..ranges.partition_point(|range| range.start() <= other.end())]
}

/// Returns the same ranges in order and without overlaps.
pub fn joined(mut ranges: Vec<TimeRange>) -> Vec<TimeRange> {
    ranges.sort_unstable_by_key(|range| range.start());
    let mut joined: Vec<TimeRange> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match joined.last_mut() {
            Some(last) if range.start() <= last.end() => {
                if let Ok(both) = TimeRange::new(last.start(), last.end().max(range.end())) {
                    *last = both;
                }
            }
            _ => joined.push(range),
        }
    }
    joined
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Aggregation, Cancellation, Function, Limits, Operation, Query, SystemClock, execute,
    };

    /// One chunk of one series, with points that only show up to a time.
    struct Stored {
        key: SeriesKey,
        timestamps: Vec<i64>,
        values: Vec<f64>,
        visible_end: i64,
    }

    impl Source for Stored {
        type Series = ();
        type Chunk = ();

        fn find_series(
            &self,
            selection: &Selection,
            _limit: usize,
        ) -> Result<Vec<(SeriesKey, ())>, SourceError> {
            let is_selected =
                matches!(selection, Selection::Series(keys) if keys.contains(&self.key));
            Ok(is_selected
                .then(|| (self.key.clone(), ()))
                .into_iter()
                .collect())
        }

        fn most_series(&self, _selection: &Selection, _limit: usize) -> usize {
            1
        }

        fn visible_range(&self, (): &(), range: TimeRange) -> TimeRange {
            TimeRange::new(range.start(), range.end().min(self.visible_end)).unwrap_or(range)
        }

        fn chunks(&self, (): &(), _range: TimeRange) -> Result<Vec<ChunkInfo<()>>, SourceError> {
            Ok(vec![ChunkInfo {
                chunk: (),
                first_timestamp: self.timestamps[0],
                last_timestamp: *self.timestamps.last().unwrap(),
                count: self.timestamps.len() as u64,
                statistics: None,
            }])
        }

        fn read(&self, (): &()) -> Result<Columns<'_>, SourceError> {
            Ok(Columns {
                timestamps: Cow::Borrowed(&self.timestamps),
                values: Cow::Borrowed(&self.values),
            })
        }

        fn read_runs(&self, (): &()) -> Result<Contents<'_>, SourceError> {
            self.read(&()).map(Contents::Columns)
        }

        fn recycle(&self, columns: Columns<'_>) {
            drop(columns);
        }
    }

    fn run(source: &impl Source, key: &SeriesKey, operation: Operation) -> Vec<(i64, f64)> {
        let range = TimeRange::new(0, 99).unwrap();
        let query = Query::new(Selection::Series(vec![key.clone()]), range, operation).unwrap();
        let (limits, cancellation) = (Limits::default(), Cancellation::new());
        let result = execute(&query, source, &limits, &SystemClock, &cancellation).unwrap();
        let points = result.series.iter().flat_map(|series| &series.points);
        points.map(|point| (point.timestamp, point.value)).collect()
    }

    /// The added points come after the visible ones, and a stored point after those stays left out.
    #[test]
    fn added_points_are_queried_with_the_stored_ones() {
        let key: SeriesKey = "cpu".parse().unwrap();
        let stored = Stored {
            key: key.clone(),
            timestamps: vec![0, 10, 20, 30],
            values: vec![1.0, 3.0, 5.0, 100.0],
            visible_end: 29,
        };
        let added = [(30, 7.0), (40, 9.0)].map(|(time, value)| Point::new(time, value));
        let source = WithPoints::new(&stored, key.clone(), &added, Vec::new());
        assert_eq!(
            run(&source, &key, Operation::Points),
            [(0, 1.0), (10, 3.0), (20, 5.0), (30, 7.0), (40, 9.0)]
        );
        let average = Operation::Aggregate(Aggregation {
            function: Function::Avg,
            bucket_width: Some(20),
            group_by: None,
        });
        assert_eq!(
            run(&source, &key, average),
            [(0, 2.0), (20, 6.0), (40, 9.0)]
        );
        // Without stored points, and without added ones.
        let empty = Stored {
            key: "other".parse().unwrap(),
            ..stored
        };
        let source = WithPoints::new(&empty, key.clone(), &added, Vec::new());
        assert_eq!(
            run(&source, &key, Operation::Points),
            [(30, 7.0), (40, 9.0)]
        );
        let stored = Stored {
            key: key.clone(),
            ..empty
        };
        let source = WithPoints::new(&stored, key.clone(), &[], Vec::new());
        assert_eq!(
            run(&source, &key, Operation::Points),
            [(0, 1.0), (10, 3.0), (20, 5.0)]
        );
    }

    /// Added points replace stored ones or lie between them, and a replaced range can be left without any.
    #[test]
    fn added_points_can_replace_stored_ones() {
        let key: SeriesKey = "cpu".parse().unwrap();
        let stored = Stored {
            key: key.clone(),
            timestamps: vec![0, 10, 20, 30, 40],
            values: vec![1.0, 2.0, 3.0, 4.0, 5.0],
            visible_end: 39,
        };
        let range = |start, end| TimeRange::new(start, end).unwrap();
        let added = [(10, 20.0), (15, 7.0)].map(|(time, value)| Point::new(time, value));
        let source = WithPoints::new(
            &stored,
            key.clone(),
            &added,
            vec![range(10, 15), range(30, 30)],
        );
        assert_eq!(
            run(&source, &key, Operation::Points),
            [(0, 1.0), (10, 20.0), (15, 7.0), (20, 3.0)]
        );
        assert_eq!(run(&source, &key, Operation::Last(1)), [(20, 3.0)]);
        // Without added points.
        let source = WithPoints::new(&stored, key.clone(), &[], vec![range(20, 30)]);
        assert_eq!(run(&source, &key, Operation::Points), [(0, 1.0), (10, 2.0)]);
        // Another series keeps its points.
        let other: SeriesKey = "other".parse().unwrap();
        let source = WithPoints::new(&stored, other, &added, vec![range(0, 99)]);
        assert_eq!(run(&source, &key, Operation::Points).len(), 4);
    }
}
