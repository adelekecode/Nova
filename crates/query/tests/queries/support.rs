use std::{
    borrow::Cow,
    cell::Cell,
    fmt,
    time::{Duration, Instant},
};

use nova_query::{
    Aggregation, Cancellation, ChunkInfo, Clock, Columns, Contents, Function, Limits, Operation,
    Query, QueryError, QueryResult, Runs, Selection, SeriesResult, Source, SourceError, Statistics,
    TimeRange, execute,
};
use nova_types::{LabelSet, MatchKind, MetricName, Point, Selector, SeriesKey, TimeRun, ValueRun};

/// A chunk whose description can be made to disagree with its contents.
#[derive(Clone, Debug)]
pub struct TestChunk {
    pub first_timestamp: i64,
    pub last_timestamp: i64,
    pub count: u64,
    pub statistics: Option<Statistics>,
    pub timestamps: Vec<i64>,
    pub values: Vec<f64>,
}

impl TestChunk {
    /// Creates a chunk without statistics from points in ascending order.
    pub fn new(points: &[(i64, f64)]) -> Self {
        let (timestamps, values): (Vec<i64>, Vec<f64>) = points.iter().copied().unzip();
        Self {
            first_timestamp: timestamps[0],
            last_timestamp: timestamps[timestamps.len() - 1],
            count: timestamps.len() as u64,
            statistics: None,
            timestamps,
            values,
        }
    }

    pub fn with_statistics(mut self) -> Self {
        self.statistics = Statistics::of(&self.values);
        self
    }
}

pub type TestSeries = (SeriesKey, Vec<TestChunk>);

/// Series with their chunks from oldest to newest.
pub struct TestSource {
    pub series: Vec<TestSeries>,
    /// Runs whenever a chunk is read.
    pub on_read: Box<dyn Fn()>,
    /// Runs before the series are found.
    pub on_find: Box<dyn Fn()>,
    /// The first timestamp to show, for each series. All are shown if there is none.
    pub visible_from: Vec<i64>,
    /// What to leave out of each chunk of each series. Nothing is if it is missing.
    pub hidden: Vec<Vec<Vec<TimeRange>>>,
    /// Chunks that can't be read, as the series and the chunk.
    pub lost: Vec<(usize, usize)>,
    /// What each series may have that can't be read at all.
    pub missing: Vec<Vec<(TimeRange, Option<u64>)>>,
    /// Whether every series is found, whatever the selection, as a view of the engine does.
    pub finds_all: bool,
    /// Whether chunks are read as runs where they can be.
    pub runs: bool,
    /// How many columns queries gave back.
    pub recycled: std::cell::Cell<u64>,
}

impl TestSource {
    pub fn new(series: Vec<TestSeries>) -> Self {
        Self {
            series,
            on_read: Box::new(|| ()),
            on_find: Box::new(|| ()),
            visible_from: Vec::new(),
            hidden: Vec::new(),
            lost: Vec::new(),
            missing: Vec::new(),
            finds_all: false,
            runs: false,
            recycled: std::cell::Cell::new(0),
        }
    }

    /// Creates a source with one series that has no labels.
    pub fn single(chunks: Vec<TestChunk>) -> Self {
        Self::new(vec![(key(&[]), chunks)])
    }
}

impl Source for TestSource {
    type Series = usize;
    type Chunk = (usize, usize);

    fn most_series(&self, _selection: &Selection, limit: usize) -> usize {
        self.series.len().min(limit)
    }

    fn find_series(
        &self,
        selection: &Selection,
        limit: usize,
    ) -> Result<Vec<(SeriesKey, usize)>, SourceError> {
        (self.on_find)();
        if self.finds_all {
            let all = self.series.iter().enumerate();
            return Ok(all
                .map(|(index, (key, _))| (key.clone(), index))
                .take(limit)
                .collect());
        }
        let Selection::Matching(selector) = selection else {
            return Err(SourceError::new("UNSUPPORTED", "not with conditions"));
        };
        if selector
            .matchers
            .iter()
            .any(|matcher| matcher.kind != MatchKind::Equal)
        {
            return Err(SourceError::new(
                "UNSUPPORTED",
                "only equality is supported",
            ));
        }
        Ok(self
            .series
            .iter()
            .enumerate()
            .filter(|(_, (key, _))| {
                key.metric == selector.metric
                    && selector.matchers.iter().all(|matcher| {
                        key.labels.get(&matcher.name) == Some(matcher.value.as_str())
                    })
            })
            .map(|(index, (key, _))| (key.clone(), index))
            .take(limit)
            .collect())
    }

    fn visible_range(&self, &series: &usize, range: TimeRange) -> TimeRange {
        let start = self.visible_from.get(series).copied();
        let start = start.unwrap_or(i64::MIN).max(range.start());
        TimeRange::new(start.min(range.end()), range.end()).unwrap()
    }

    fn chunks(
        &self,
        &series: &usize,
        _range: TimeRange,
    ) -> Result<Vec<ChunkInfo<(usize, usize)>>, SourceError> {
        Ok(self.series[series]
            .1
            .iter()
            .enumerate()
            .map(|(index, chunk)| ChunkInfo {
                chunk: (series, index),
                first_timestamp: chunk.first_timestamp,
                last_timestamp: chunk.last_timestamp,
                count: chunk.count,
                statistics: chunk.statistics,
            })
            .collect())
    }

    fn hidden<'a>(&'a self, &(series, index): &'a (usize, usize)) -> &'a [TimeRange] {
        let ranges = self.hidden.get(series).and_then(|chunks| chunks.get(index));
        ranges.map_or(&[], Vec::as_slice)
    }

    fn missing(&self, &series: &usize, _range: TimeRange) -> Vec<(TimeRange, Option<u64>)> {
        self.missing.get(series).cloned().unwrap_or_default()
    }

    fn read(&self, &(series, index): &(usize, usize)) -> Result<Columns<'_>, SourceError> {
        (self.on_read)();
        if self.lost.contains(&(series, index)) {
            return Err(SourceError::lost("CORRUPT", "the chunk is damaged"));
        }
        let chunk = &self.series[series].1[index];
        // Alternates between both kinds of columns, as memory and disk would.
        Ok(if index.is_multiple_of(2) {
            Columns {
                timestamps: Cow::Borrowed(&chunk.timestamps),
                values: Cow::Borrowed(&chunk.values),
            }
        } else {
            Columns {
                timestamps: Cow::Owned(chunk.timestamps.clone()),
                values: Cow::Owned(chunk.values.clone()),
            }
        })
    }

    fn recycle(&self, columns: Columns<'_>) {
        drop(columns);
        self.recycled.set(self.recycled.get() + 1);
    }

    fn read_runs(&self, chunk: &(usize, usize)) -> Result<Contents<'_>, SourceError> {
        let columns = self.read(chunk)?;
        if !self.runs {
            return Ok(Contents::Columns(columns));
        }
        Ok(Contents::Runs(runs_of(
            &columns.timestamps,
            &columns.values,
        )))
    }
}

/// Returns points as runs of timestamps at a regular interval and of values with the same bits.
pub fn runs_of(timestamps: &[i64], values: &[f64]) -> Runs {
    let mut time_runs: Vec<TimeRun> = Vec::new();
    for &timestamp in timestamps {
        match time_runs.last_mut() {
            Some(run) if run.len == 1 => {
                run.step = timestamp - run.first;
                run.len = 2;
            }
            Some(run) if run.last() == Some(timestamp - run.step) => run.len += 1,
            _ => time_runs.push(TimeRun {
                first: timestamp,
                step: 0,
                len: 1,
            }),
        }
    }
    let mut value_runs: Vec<ValueRun> = Vec::new();
    for &value in values {
        match value_runs.last_mut() {
            Some(run) if run.value.to_bits() == value.to_bits() => run.len += 1,
            _ => value_runs.push(ValueRun { value, len: 1 }),
        }
    }
    Runs {
        timestamps: time_runs,
        values: value_runs,
    }
}

/// A clock that stands still until it is told to advance.
pub struct TestClock(Cell<Instant>);

impl TestClock {
    pub fn new() -> Self {
        Self(Cell::new(Instant::now()))
    }

    pub fn advance(&self, duration: Duration) {
        self.0.set(self.0.get() + duration);
    }
}

impl Clock for TestClock {
    fn now(&self) -> Instant {
        self.0.get()
    }
}

pub fn metric() -> MetricName {
    MetricName::new("requests").unwrap()
}

pub fn key(labels: &[(&str, &str)]) -> SeriesKey {
    SeriesKey::new(metric(), LabelSet::new(labels.iter().copied()).unwrap())
}

pub fn selector() -> Selector {
    Selector {
        metric: metric(),
        matchers: Vec::new(),
    }
}

pub fn query((start, end): (i64, i64), operation: Operation) -> Query {
    Query::new(selector(), TimeRange::new(start, end).unwrap(), operation).unwrap()
}

/// An aggregation of each series separately.
pub const fn aggregation(function: Function, bucket_width: Option<i64>) -> Operation {
    Operation::Aggregate(Aggregation {
        function,
        bucket_width,
        group_by: None,
    })
}

pub fn grouped(function: Function, bucket_width: Option<i64>, labels: &[&str]) -> Operation {
    Operation::Aggregate(Aggregation {
        function,
        bucket_width,
        group_by: Some(labels.iter().map(|&label| label.to_owned()).collect()),
    })
}

pub fn run_with(
    query: &Query,
    source: &TestSource,
    limits: &Limits,
) -> Result<QueryResult, QueryError> {
    execute(
        query,
        source,
        limits,
        &TestClock::new(),
        &Cancellation::new(),
    )
}

pub fn run(query: &Query, source: &TestSource) -> QueryResult {
    run_with(query, source, &Limits::default()).unwrap()
}

/// Returns the points of a result that has exactly one series.
pub fn only_points(result: QueryResult) -> Vec<(i64, f64)> {
    let [series]: [SeriesResult; 1] = result.series.try_into().unwrap();
    pairs(&series.points)
}

pub fn pairs(points: &[Point]) -> Vec<(i64, f64)> {
    points
        .iter()
        .map(|point| (point.timestamp, point.value))
        .collect()
}

/// Returns results in a form that can be compared even if they contain NaN.
pub fn printed(value: &impl fmt::Debug) -> String {
    format!("{value:?}")
}
