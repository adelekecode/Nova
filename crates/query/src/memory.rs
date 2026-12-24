//! A source with points of one series that were calculated for a query, such as the latest periods of a rollup, after
//! those that another source has.

use std::borrow::Cow;

use nova_types::{Point, SeriesKey};

use crate::{ChunkInfo, Columns, Contents, Incomplete, Selection, Source, SourceError, TimeRange};

/// Another source, and points of one series that come after the points that it shows of it. Those are read as usual,
/// chunk by chunk, so a query needs no more memory than without the added points. Points of the other source after
/// its visible range stay left out.
pub struct WithPoints<'a, S> {
    inner: &'a S,
    key: SeriesKey,
    timestamps: Vec<i64>,
    values: Vec<f64>,
}

impl<'a, S: Source> WithPoints<'a, S> {
    /// Adds points of a series, in ascending order of their timestamps, each timestamp once, all after those that the
    /// other source shows of it.
    #[must_use]
    pub fn new(inner: &'a S, key: SeriesKey, points: &[Point]) -> Self {
        Self {
            inner,
            key,
            timestamps: points.iter().map(|point| point.timestamp).collect(),
            values: points.iter().map(|point| point.value).collect(),
        }
    }

    const fn has_points(&self) -> bool {
        !self.timestamps.is_empty()
    }
}

/// A series of a [`WithPoints`]: that of the other source, if it has it, and whether the points are added to it.
pub struct WithSeries<T> {
    inner: Option<T>,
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
                let added = key == self.key && self.has_points();
                (
                    key,
                    WithSeries {
                        inner: Some(series),
                        added,
                    },
                )
            })
            .collect();
        let is_selected = matches!(selection, Selection::Series(keys) if keys.contains(&self.key));
        if !has_key && is_selected && self.has_points() && found.len() < limit {
            let series = WithSeries {
                inner: None,
                added: true,
            };
            found.push((self.key.clone(), series));
        }
        Ok(found)
    }

    fn visible_range(&self, series: &Self::Series, range: TimeRange) -> TimeRange {
        let Some(inner) = &series.inner else {
            return range;
        };
        let visible = self.inner.visible_range(inner, range);
        if series.added {
            // The added points come after it.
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
                // Since the visible range is wider now, what came after it has to be left out in another way.
                let hidden = (series.added && chunk.last_timestamp > visible_end).then(|| {
                    let mut hidden: Vec<_> = self
                        .inner
                        .hidden(&chunk.chunk)
                        .iter()
                        .filter(|hidden| hidden.start() <= visible_end)
                        .filter_map(|hidden| {
                            TimeRange::new(hidden.start(), hidden.end().min(visible_end)).ok()
                        })
                        .collect();
                    hidden.extend(TimeRange::new(visible_end.saturating_add(1), i64::MAX).ok());
                    hidden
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
        let source = WithPoints::new(&stored, key.clone(), &added);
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
        let source = WithPoints::new(&empty, key.clone(), &added);
        assert_eq!(
            run(&source, &key, Operation::Points),
            [(30, 7.0), (40, 9.0)]
        );
        let stored = Stored {
            key: key.clone(),
            ..empty
        };
        let source = WithPoints::new(&stored, key.clone(), &[]);
        assert_eq!(
            run(&source, &key, Operation::Points),
            [(0, 1.0), (10, 3.0), (20, 5.0)]
        );
    }
}
