//! A source whose points are all in memory, such as values that were calculated for a query.

use std::borrow::Cow;

use nova_types::{Point, SeriesKey};

use crate::{ChunkInfo, Columns, Selection, Source, SourceError, TimeRange};

/// Series whose points are in memory, each as one chunk. Every series is found, whatever the selection.
pub struct MemorySource {
    series: Vec<(SeriesKey, Vec<i64>, Vec<f64>)>,
}

impl MemorySource {
    /// Creates a source from the points of each series, in ascending order of their timestamps, each timestamp once.
    #[must_use]
    pub fn new(series: Vec<(SeriesKey, Vec<Point>)>) -> Self {
        let series = series.into_iter().map(|(key, points)| {
            let timestamps = points.iter().map(|point| point.timestamp).collect();
            let values = points.iter().map(|point| point.value).collect();
            (key, timestamps, values)
        });
        Self {
            series: series.collect(),
        }
    }
}

impl Source for MemorySource {
    type Series = usize;
    type Chunk = usize;

    fn find_series(
        &self,
        _selection: &Selection,
        limit: usize,
    ) -> Result<Vec<(SeriesKey, usize)>, SourceError> {
        let all = self.series.iter().enumerate();
        Ok(all
            .map(|(index, (key, ..))| (key.clone(), index))
            .take(limit)
            .collect())
    }

    fn chunks(
        &self,
        &series: &usize,
        _range: TimeRange,
    ) -> Result<Vec<ChunkInfo<usize>>, SourceError> {
        let (_, timestamps, _) = &self.series[series];
        let (Some(&first_timestamp), Some(&last_timestamp)) =
            (timestamps.first(), timestamps.last())
        else {
            return Ok(Vec::new());
        };
        Ok(vec![ChunkInfo {
            chunk: series,
            first_timestamp,
            last_timestamp,
            count: timestamps.len() as u64,
            statistics: None,
        }])
    }

    fn read(&self, &series: &usize) -> Result<Columns<'_>, SourceError> {
        let (_, timestamps, values) = &self.series[series];
        Ok(Columns {
            timestamps: Cow::Borrowed(timestamps),
            values: Cow::Borrowed(values),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Aggregation, Cancellation, Function, Limits, Operation, Query, SystemClock, execute,
    };

    #[test]
    fn points_in_memory_are_queried_as_stored_ones() {
        let key: SeriesKey = "cpu".parse().unwrap();
        let points = [(0, 1.0), (10, 3.0), (20, 5.0)].map(|(time, value)| Point::new(time, value));
        let source = MemorySource::new(vec![(key.clone(), points.to_vec())]);
        let operation = Operation::Aggregate(Aggregation {
            function: Function::Avg,
            bucket_width: Some(20),
            group_by: None,
        });
        let range = TimeRange::new(0, 39).unwrap();
        let query = Query::new(Selection::Series(vec![key]), range, operation).unwrap();
        let (limits, cancellation) = (Limits::default(), Cancellation::new());
        let result = execute(&query, &source, &limits, &SystemClock, &cancellation).unwrap();
        let [series] = &result.series[..] else {
            panic!("{result:?}");
        };
        let found: Vec<_> = series
            .points
            .iter()
            .map(|point| (point.timestamp, point.value))
            .collect();
        assert_eq!(found, [(0, 2.0), (20, 5.0)]);
    }
}
