//! Answers the time-series commands of Redis.

use std::{
    collections::HashMap,
    fmt::Write as _,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use nova_engine::{Description, Engine, EngineError, Latest, PreparedWrite};
use nova_protocol::{
    resp::{Reply, Version, Writer},
    timeseries::{CreateOptions, NewPoint, RangeOptions, Search, ShownLabels, TimeSeriesCommand},
};
use nova_query::{Aggregation, Function, Operation, Query, QueryError, Selection, TimeRange};
use nova_types::{Point, SeriesKey};
use tokio::task;

use crate::{
    SharedEngine,
    commands::Refusal,
    monitor::RequestKind,
    queries::{Answered, Queries, QueryRunner, REPLY_POINT_BYTES},
    rollups::RuleCommand,
    waiting::Asked,
    writer::Parts,
};

/// A command that can be carried out.
pub enum Prepared {
    /// Creates a series.
    Create(SeriesKey, CreateOptions),
    /// Writes points. The series has to be created first if there is something to say about it.
    Write {
        create: Option<(SeriesKey, CreateOptions)>,
        writes: Writes,
    },
    Read(Read),
    /// Adds or removes a rule from one series into another.
    Rule(RuleCommand),
}

/// A command that only reads.
pub enum Read {
    One(SeriesKey, Wanted),
    Many(Search, Wanted),
    /// `TS.INFO`.
    Info(SeriesKey),
}

/// Which points to read.
#[derive(Clone, Debug)]
pub enum Wanted {
    /// With `latest`, the value of the period of a rule that hasn't ended counts.
    Newest {
        latest: bool,
    },
    Range(RangeOptions),
}

/// Points to write, in parts that are stored as a whole each.
pub struct Writes {
    pub parts: Parts,
    pub answer: WriteAnswer,
}

impl Writes {
    /// Makes them take less memory while they wait.
    pub fn pack(self) -> Self {
        Self {
            parts: self.parts.pack(),
            answer: self.answer,
        }
    }

    /// Returns an answer that takes its turn after those of earlier writes.
    pub const fn known(answer: Result<Reply, Refusal>) -> Self {
        Self {
            parts: Parts::Ready(Vec::new()),
            answer: WriteAnswer::Known(answer),
        }
    }
}

/// What to answer once all parts are stored.
pub enum WriteAnswer {
    /// Nothing was left to store.
    Known(Result<Reply, Refusal>),
    Ok,
    Timestamp(i64),
    /// One answer for each point. Every part covers the given number of those that aren't errors yet.
    Each(Vec<Result<i64, Refusal>>, Vec<usize>),
}

impl Prepared {
    pub fn kind(command: &TimeSeriesCommand) -> RequestKind {
        match command {
            TimeSeriesCommand::Create { .. } => RequestKind::Create,
            TimeSeriesCommand::Add { .. } => RequestKind::Write,
            TimeSeriesCommand::AddMany(_) => RequestKind::Batch,
            TimeSeriesCommand::Get(..)
            | TimeSeriesCommand::Range(..)
            | TimeSeriesCommand::Info(_) => RequestKind::Range,
            TimeSeriesCommand::GetMany(..) | TimeSeriesCommand::RangeMany(..) => RequestKind::Query,
            TimeSeriesCommand::CreateRule(_) | TimeSeriesCommand::DeleteRule { .. } => {
                RequestKind::Rollup
            }
        }
    }

    pub fn new(command: TimeSeriesCommand) -> Result<Self, Refusal> {
        Ok(match command {
            TimeSeriesCommand::Create { series, options } => Self::Create(series, options),
            TimeSeriesCommand::Add {
                series,
                timestamp,
                value,
                options,
            } => {
                let timestamp = timestamp.unwrap_or_else(now);
                let is_described = options != CreateOptions::default();
                let create = is_described.then(|| (series.clone(), options));
                let write = PreparedWrite::point(series, Point::new(timestamp, value))?;
                Self::Write {
                    create,
                    writes: Writes {
                        parts: Parts::Ready(vec![write]),
                        answer: WriteAnswer::Timestamp(timestamp),
                    },
                }
            }
            TimeSeriesCommand::AddMany(points) => Self::Write {
                create: None,
                writes: write_many(points),
            },
            TimeSeriesCommand::Get(series, latest) => {
                Self::Read(Read::One(series, Wanted::Newest { latest }))
            }
            TimeSeriesCommand::Range(series, options) => {
                Self::Read(Read::One(series, Wanted::Range(options)))
            }
            TimeSeriesCommand::GetMany(search, latest) => {
                Self::Read(Read::Many(search, Wanted::Newest { latest }))
            }
            TimeSeriesCommand::RangeMany(search, options) => {
                Self::Read(Read::Many(search, Wanted::Range(options)))
            }
            TimeSeriesCommand::Info(series) => Self::Read(Read::Info(series)),
            TimeSeriesCommand::CreateRule(rule) => Self::Rule(RuleCommand::Create(rule)),
            TimeSeriesCommand::DeleteRule {
                source,
                destination,
            } => Self::Rule(RuleCommand::Delete {
                source,
                destination,
            }),
        })
    }
}

/// Returns the present time in milliseconds since 1970.
fn now() -> i64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
}

fn write_many(points: Vec<Result<NewPoint, nova_protocol::timeseries::TimeSeriesError>>) -> Writes {
    let now = now();
    let mut answers = Vec::with_capacity(points.len());
    let mut valid = Vec::with_capacity(points.len());
    for point in points {
        answers.push(match point {
            Ok(point) => {
                let write = point.at(now);
                valid.push((write.series, Point::new(write.timestamp, write.value)));
                Ok(write.timestamp)
            }
            Err(error) => Err(error.into()),
        });
    }
    let mut parts = Vec::new();
    let mut sizes = Vec::new();
    // Until no part is too large to be stored as a whole. The order doesn't change.
    let mut left = vec![valid.as_slice()];
    while let Some(points) = left.pop() {
        if points.is_empty() {
            continue;
        }
        match PreparedWrite::batch(points.iter().cloned()) {
            Ok(write) => {
                parts.push(write);
                sizes.push(points.len());
            }
            Err(error) if points.len() == 1 => {
                // Every point before this one is in a part already.
                let stored: usize = sizes.iter().sum();
                let mut waiting = answers.iter_mut().filter(|answer| answer.is_ok());
                if let Some(answer) = waiting.nth(stored) {
                    *answer = Err(error.into());
                }
            }
            Err(_) => {
                let (first, second) = points.split_at(points.len() / 2);
                left.extend([second, first]);
            }
        }
    }
    Writes {
        parts: Parts::Ready(parts),
        answer: WriteAnswer::Each(answers, sizes),
    }
}

impl WriteAnswer {
    /// Returns the answer, given what became of each part. Errors that are only a part of the answer are
    /// given to `count_error` too.
    pub fn finish(
        self,
        parts: Vec<Result<(), Refusal>>,
        count_error: impl Fn(&'static str),
    ) -> Result<Reply, Refusal> {
        let (answers, sizes) = match self {
            Self::Known(answer) => return answer,
            Self::Ok => {
                return parts
                    .into_iter()
                    .collect::<Result<(), _>>()
                    .map(|()| Reply::ok());
            }
            Self::Timestamp(timestamp) => {
                let stored = parts.into_iter().collect::<Result<(), _>>();
                return stored.map(|()| Reply::Integer(timestamp));
            }
            Self::Each(answers, sizes) => (answers, sizes),
        };
        let results = parts.into_iter().zip(sizes);
        let mut results = results.flat_map(|(result, size)| std::iter::repeat_n(result, size));
        let answers = answers.into_iter().map(|answer| {
            let answer = answer.and_then(|timestamp| {
                let stored = results.next().unwrap_or(Ok(()));
                stored.map(|()| Reply::Integer(timestamp))
            });
            answer.unwrap_or_else(|refusal| {
                count_error(refusal.code);
                Reply::Error(refusal.to_resp())
            })
        });
        Ok(Reply::Array(answers.collect()))
    }
}

/// Creates series, and returns what became of each.
pub async fn create(
    engine: &SharedEngine,
    series: Vec<(SeriesKey, CreateOptions)>,
) -> Vec<Result<(), EngineError>> {
    let engine = Arc::clone(engine);
    let series = series.into_iter().map(|(series, options)| {
        let description = Description {
            retention: options.retention,
            labels: options.labels,
        };
        (series, description)
    });
    let series: Vec<_> = series.collect();
    // This blocks on the disk.
    let create = move || engine.create_many_series(series);
    task::spawn_blocking(create)
        .await
        .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
}

impl Asked for Read {
    fn heap_bytes(&self) -> usize {
        match self {
            Self::One(series, _) | Self::Info(series) => series.heap_bytes(),
            Self::Many(search, _) => search.heap_bytes(),
        }
    }
}

/// Carries out a command that only reads. Its text takes `input` bytes meanwhile.
pub async fn read(
    command: Read,
    queries: &Queries,
    input: usize,
    version: Version,
) -> Result<Answered<Reply>, Refusal> {
    // A read of one series is short, so it is done here, without the cost of handing it to another thread.
    if matches!(command, Read::One(..) | Read::Info(_)) {
        return queries
            .run_here(command, input, move |runner, command| {
                answer(runner, command, version)
            })
            .await;
    }
    queries
        .run(command, input, move |runner, command| {
            answer(runner, &command, version)
        })
        .await
}

/// Reads what a command asks for.
fn answer(runner: &QueryRunner, command: &Read, version: Version) -> Result<Reply, Refusal> {
    let engine = &runner.engine;
    let (limits, cancellation) = (&runner.limits, &runner.cancellation);
    let refuse = |error: QueryError| Refusal::new(error.code(), error);
    // The newest point of each series is usually known without a query.
    match command {
        Read::One(series, wanted @ Wanted::Newest { latest }) => {
            check_exists(runner, series)?;
            let destination = engine.latest_of_destination(series, *latest, limits, cancellation);
            if let Some((point, incomplete)) = destination.map_err(refuse)? {
                runner.check_incomplete(&incomplete)?;
                let mut writer = Writer::new(version, 64);
                wanted.write_points(&mut writer, point.as_slice());
                return Ok(writer.finish());
            }
            let read = engine.latest(series, limits, cancellation);
            let read = read.map_err(refuse)?;
            runner.count_scanned(read.points_scanned);
            runner.check_incomplete(&read.incomplete)?;
            let mut writer = Writer::new(version, 64);
            wanted.write_points(&mut writer, read.latest.as_slice());
            return Ok(writer.finish());
        }
        Read::Many(search, Wanted::Newest { latest }) => {
            let metrics = |metric: &str| runner.allows(metric);
            let read = engine.latest_matching_of(&search.filters, limits, cancellation, &metrics);
            let mut read = read.map_err(refuse)?;
            runner.count_scanned(read.points_scanned);
            // The destinations of rules also have the values of the periods that have ended since the last round.
            for found in &mut read.latest {
                let destination =
                    engine.latest_of_destination(&found.series, *latest, limits, cancellation);
                if let Some((point, incomplete)) = destination.map_err(refuse)? {
                    found.point = point;
                    read.incomplete.extend(incomplete);
                }
            }
            let all_times = TimeRange::new(i64::MIN, i64::MAX).map_err(refuse)?;
            runner.check_found(&read.incomplete, engine.lacks_series(all_times))?;
            return Ok(newest_table(engine, &read.latest, &search.labels, version));
        }
        Read::Info(series) => return info(runner, series, version),
        Read::One(..) | Read::Many(..) => {}
    }
    let (series, wanted, labels) = match command {
        Read::One(series, wanted) => {
            check_exists(runner, series)?;
            (vec![series.clone()], wanted, None)
        }
        Read::Info(_) => unreachable!("answered above"),
        Read::Many(search, wanted) => (
            // One more than allowed, to notice that there are too many.
            engine.find_series_of(
                &search.filters,
                runner.limits.max_series.saturating_add(1),
                &|metric| runner.allows(metric),
            ),
            wanted,
            Some(&search.labels),
        ),
    };
    let max_series = runner.limits.max_series;
    if series.len() > max_series {
        let error = QueryError::SeriesLimit(max_series);
        return Err(Refusal::new(error.code(), error));
    }
    let (mut found, mut missing) = read_ranges(runner, &series, wanted)?;
    // Those that lack points have been counted, and refused if the setting says so.
    if labels.is_some() && missing.is_empty() && !wanted.is_empty() {
        let range = wanted.query(Vec::new()).map_err(refuse)?.range();
        runner.check_found(&[], engine.lacks_series(range))?;
    }
    // Also series without any points.
    let mut points = |series: &SeriesKey| {
        let points = found.remove(series).unwrap_or_default();
        wanted.answered(points, &missing.remove(series).unwrap_or_default())
    };
    let Some(shown) = labels else {
        let points = points(&series[0]);
        // Each point takes about 40 bytes.
        let mut writer = Writer::new(version, points.len().saturating_mul(40) + 16);
        wanted.write_points(&mut writer, &points);
        return Ok(writer.finish());
    };
    let mut table = Table::new(wanted, shown, series.len(), version);
    for series in &series {
        table.row(engine, series, &points(series));
    }
    Ok(table.finish())
}

/// Refuses a series that doesn't exist, as Redis does. If segments can't be read that could have had it, the answer counts
/// as one that lacks points.
fn check_exists(runner: &QueryRunner, series: &SeriesKey) -> Result<(), Refusal> {
    if runner.engine.has_series(series) {
        return Ok(());
    }
    runner.check_incomplete(&runner.engine.missing_points(series))?;
    Err(Refusal::new("ERR", "TSDB: the key does not exist"))
}

/// The points of each series that was read, and the times in which some of them may be missing.
type Ranges = (
    HashMap<SeriesKey, Vec<Point>>,
    HashMap<SeriesKey, Vec<TimeRange>>,
);

/// Reads the points of series, also of the destinations of rules.
fn read_ranges(
    runner: &QueryRunner,
    series: &[SeriesKey],
    wanted: &Wanted,
) -> Result<Ranges, Refusal> {
    let engine = &runner.engine;
    let (limits, cancellation) = (&runner.limits, &runner.cancellation);
    let refuse = |error: QueryError| Refusal::new(error.code(), error);
    let mut found = HashMap::new();
    let mut missing: HashMap<SeriesKey, Vec<TimeRange>> = HashMap::new();
    if !wanted.is_empty() {
        // The destinations of rules also have the values of the periods that have ended since the last round.
        let (destinations, others): (Vec<_>, Vec<_>) = series
            .iter()
            .cloned()
            .partition(|series| engine.is_rule_destination(series));
        let mut results = Vec::new();
        if !others.is_empty() || destinations.is_empty() {
            let query = wanted.query(others);
            let query = query.map_err(|error| Refusal::new(error.code(), error))?;
            results.push(runner.query(&query)?);
        }
        for destination in destinations {
            let query = wanted.query(vec![destination.clone()]);
            let query = query.map_err(|error| Refusal::new(error.code(), error))?;
            let (range, operation) = (query.range(), query.operation());
            let latest = wanted.latest();
            let result = engine.query_destination(
                &destination,
                range,
                operation,
                latest,
                limits,
                cancellation,
            );
            if let Some(result) = result.map_err(refuse)? {
                runner.count_scanned(result.explain.points_scanned);
                runner.check_incomplete(&result.incomplete)?;
                results.push(result);
            }
        }
        for result in results {
            runner.check_answer(&result, REPLY_POINT_BYTES)?;
            for gap in result.incomplete {
                missing.entry(gap.series).or_default().push(gap.range);
            }
            let series = result.series.into_iter();
            found.extend(series.map(|found| (found.key, found.points)));
        }
    }
    Ok((found, missing))
}

/// Answers `TS.INFO` with what Nova knows of the fields of Redis. Those about chunks and memory are left out, since
/// Nova stores points in other ways.
fn info(runner: &QueryRunner, series: &SeriesKey, version: Version) -> Result<Reply, Refusal> {
    let engine = &runner.engine;
    check_exists(runner, series)?;
    let count = Operation::Aggregate(Aggregation {
        function: Function::Count,
        bucket_width: None,
        group_by: None,
    });
    let counted = first_of(runner, series, count)?;
    let first = first_of(runner, series, Operation::First(1))?;
    let (limits, cancellation) = (&runner.limits, &runner.cancellation);
    let refuse = |error: QueryError| Refusal::new(error.code(), error);
    let destination = engine.latest_of_destination(series, false, limits, cancellation);
    let last = if let Some((point, incomplete)) = destination.map_err(refuse)? {
        runner.check_incomplete(&incomplete)?;
        point
    } else {
        let read = engine
            .latest(series, limits, cancellation)
            .map_err(refuse)?;
        runner.count_scanned(read.points_scanned);
        runner.check_incomplete(&read.incomplete)?;
        read.latest
    };
    #[expect(
        clippy::cast_possible_truncation,
        reason = "a count is a whole number below 2^63"
    )]
    let total = counted.map_or(0, |point| point.value as i64);
    let rules = engine.rules_of_series(series);
    let text = |text: &str| Reply::Bulk(text.to_owned());
    // Redis names the fields with short texts.
    let field = |name: &str| Reply::Simple(name.to_owned());
    let integer = |name: &str, value: i64| (field(name), Reply::Integer(value));
    let retention = engine.retention_of(series).millis();
    let retention = retention.map_or(0, |millis| i64::try_from(millis.get()).unwrap_or(i64::MAX));
    // Version 3 has a map from each destination to the rest, as in Redis.
    // A rule into or from a series of a metric that the user may not use is somebody else's.
    let destinations = rules.destinations.iter();
    let destinations = destinations.filter(|rule| runner.allows(rule.destination.metric.as_str()));
    let listed = destinations.map(|rule| {
        let destination = text(&rule.destination.to_string());
        let rest = vec![
            Reply::Integer(rule.width_ms),
            Reply::Simple(function_name(rule.function).to_uppercase()),
            Reply::Integer(0),
        ];
        (destination, rest)
    });
    let listed = match version {
        Version::Two => {
            let rules = listed.map(|(destination, mut rest)| {
                rest.insert(0, destination);
                Reply::Array(rest)
            });
            Reply::Array(rules.collect())
        }
        Version::Three => {
            let rules = listed.map(|(destination, rest)| (destination, Reply::Array(rest)));
            Reply::Map(rules.collect())
        }
    };
    let source = rules
        .source
        .filter(|source| runner.allows(source.metric.as_str()));
    let source = source.map_or(Reply::Null, |source| text(&source.to_string()));
    let fields = vec![
        integer("totalSamples", total),
        integer("firstTimestamp", first.map_or(0, |point| point.timestamp)),
        integer("lastTimestamp", last.map_or(0, |point| point.timestamp)),
        integer("retentionTime", retention),
        (field("duplicatePolicy"), text("last")),
        (
            field("labels"),
            show_labels(engine, series, &ShownLabels::All, version),
        ),
        (field("sourceKey"), source),
        (field("rules"), listed),
    ];
    Ok(Reply::Map(fields))
}

/// Returns the first point that a query of all points of a series answers, as `TS.RANGE` would read it.
fn first_of(
    runner: &QueryRunner,
    series: &SeriesKey,
    operation: Operation,
) -> Result<Option<Point>, Refusal> {
    let range =
        TimeRange::new(i64::MIN, i64::MAX).map_err(|error| Refusal::new(error.code(), error))?;
    let refuse = |error: QueryError| Refusal::new(error.code(), error);
    let (limits, cancellation) = (&runner.limits, &runner.cancellation);
    let destination =
        runner
            .engine
            .query_destination(series, range, &operation, false, limits, cancellation);
    let result = if let Some(result) = destination.map_err(refuse)? {
        runner.count_scanned(result.explain.points_scanned);
        runner.check_incomplete(&result.incomplete)?;
        result
    } else {
        let query = Query::new(Selection::Series(vec![series.clone()]), range, operation);
        runner.query(&query.map_err(refuse)?)?
    };
    let found = result.series.into_iter().find(|found| found.key == *series);
    Ok(found.and_then(|found| found.points.first().cloned()))
}

/// Writes the answer to `TS.MGET`.
fn newest_table(
    engine: &Engine,
    latest: &[Latest],
    shown: &ShownLabels,
    version: Version,
) -> Reply {
    let wanted = Wanted::Newest { latest: false };
    let mut table = Table::new(&wanted, shown, latest.len(), version);
    for Latest { series, point } in latest {
        table.row(engine, series, point.as_slice());
    }
    table.finish()
}

impl Wanted {
    /// Whether the value of the period of a rule that hasn't ended counts.
    const fn latest(&self) -> bool {
        match self {
            Self::Newest { latest } => *latest,
            Self::Range(options) => options.latest,
        }
    }

    /// Whether no point can be in the range. Redis doesn't see a mistake in that.
    const fn is_empty(&self) -> bool {
        matches!(self, Self::Range(options) if options.start > options.end)
    }

    fn query(&self, series: Vec<SeriesKey>) -> Result<Query, QueryError> {
        let (range, operation) = match self {
            Self::Newest { .. } => (TimeRange::new(i64::MIN, i64::MAX)?, Operation::Last(1)),
            Self::Range(options) => {
                let operation = match (options.aggregation, options.count, options.values) {
                    (Some(buckets), ..) => Operation::Aggregate(Aggregation {
                        function: buckets.function,
                        bucket_width: Some(buckets.width),
                        group_by: None,
                    }),
                    (None, Some(count), None) => Operation::First(count),
                    (None, ..) => Operation::Points,
                };
                (TimeRange::new(options.start, options.end)?, operation)
            }
        };
        Query::new(Selection::Series(series), range, operation)
    }

    /// Returns the points of one series as they are answered. Buckets in which points of the series are `missing`
    /// are left out: what they would say, such as a sum or a maximum, could be wrong.
    fn answered(&self, mut points: Vec<Point>, missing: &[TimeRange]) -> Vec<Point> {
        let options = match self {
            Self::Newest { .. } => {
                points.truncate(1);
                return points;
            }
            Self::Range(options) => options,
        };
        let is_wanted = |point: &Point| {
            let mut limits = options.values.iter();
            limits.all(|&(min, max)| min <= point.value && point.value <= max)
        };
        let buckets = options.aggregation;
        let is_whole = |point: &Point| {
            let Some(buckets) = buckets else {
                return true;
            };
            let end = point.timestamp.saturating_add(buckets.width - 1);
            let overlaps =
                |range: &TimeRange| range.start() <= end && point.timestamp <= range.end();
            !missing.iter().any(overlaps)
        };
        let points = points.into_iter().filter(is_whole).filter(is_wanted);
        let points = points.map(|mut point| {
            if let Some(buckets) = buckets {
                point.timestamp = buckets.timestamp(point.timestamp);
            }
            point
        });
        points.take(options.count.unwrap_or(usize::MAX)).collect()
    }

    /// Writes the answered points of one series. The newest point is written on its own, or as nothing.
    fn write_points(&self, writer: &mut Writer, points: &[Point]) {
        if let Self::Newest { .. } = self {
            match points.first() {
                Some(point) => {
                    writer.array(2);
                    writer.integer(point.timestamp);
                    writer.double(point.value);
                }
                None => writer.array(0),
            }
            return;
        }
        writer.array(points.len());
        for point in points {
            writer.array(2);
            writer.integer(point.timestamp);
            writer.double(point.value);
        }
    }

    /// What version 3 says about the aggregation of each series, if anything.
    fn aggregators(&self) -> Option<Reply> {
        let Self::Range(options) = self else {
            return None;
        };
        let names = options
            .aggregation
            .map(|buckets| function_name(buckets.function));
        let names = names.map(|name| Reply::Bulk(name.to_owned()));
        let names = Reply::Array(names.into_iter().collect());
        Some(Reply::Map(vec![(
            Reply::Bulk("aggregators".to_owned()),
            names,
        )]))
    }
}

/// Writes the answer for many series, each with its key, labels and points.
///
/// Version 2 has an array of rows, each with the key, the labels and the points. Version 3 has a map from each key to
/// the labels, what it says about the aggregation if it is a range, and the points.
struct Table<'a> {
    wanted: &'a Wanted,
    writer: Writer,
    aggregators: Option<Reply>,
    shown: &'a ShownLabels,
    key: String,
}

impl<'a> Table<'a> {
    fn new(wanted: &'a Wanted, shown: &'a ShownLabels, rows: usize, version: Version) -> Self {
        // A row without labels takes about 60 bytes, and each point about 40.
        let mut writer = Writer::new(version, rows.saturating_mul(64));
        match version {
            Version::Two => writer.array(rows),
            Version::Three => writer.map(rows),
        }
        let aggregators = (version == Version::Three)
            .then(|| wanted.aggregators())
            .flatten();
        Self {
            wanted,
            writer,
            aggregators,
            shown,
            key: String::new(),
        }
    }

    fn row(&mut self, engine: &Engine, series: &SeriesKey, points: &[Point]) {
        let writer = &mut self.writer;
        let version = writer.version();
        if version == Version::Two {
            writer.array(3);
        }
        self.key.clear();
        let _ = write!(self.key, "{series}");
        writer.bulk(&self.key);
        if version == Version::Three {
            writer.array(2 + usize::from(self.aggregators.is_some()));
        }
        writer.reply(&show_labels(engine, series, self.shown, version));
        if let Some(aggregators) = &self.aggregators {
            writer.reply(aggregators);
        }
        self.wanted.write_points(writer, points);
    }

    fn finish(self) -> Reply {
        self.writer.finish()
    }
}

/// Returns the name that Redis has for a function.
pub const fn function_name(function: Function) -> &'static str {
    match function {
        Function::Min => "min",
        Function::Max => "max",
        Function::Sum => "sum",
        Function::Count => "count",
        Function::Avg => "avg",
        Function::Rate => "rate",
    }
}

fn show_labels(
    engine: &Engine,
    series: &SeriesKey,
    shown: &ShownLabels,
    version: Version,
) -> Reply {
    // Most requests show no labels, and need no description.
    if matches!(shown, ShownLabels::None) {
        return match version {
            Version::Two => Reply::Array(Vec::new()),
            Version::Three => Reply::Map(Vec::new()),
        };
    }
    let description = engine.description(series);
    let described = description
        .iter()
        .flat_map(|description| &description.labels);
    let described = described.map(|(name, value)| (name.as_str(), value.as_str()));
    let mut labels = series.labels.iter().chain(described);
    let text = |text: &str| Reply::Bulk(text.to_owned());
    let labels: Vec<_> = match shown {
        ShownLabels::None => Vec::new(),
        ShownLabels::All => labels
            .map(|(name, value)| (text(name), text(value)))
            .collect(),
        ShownLabels::Some(names) => {
            let labels: HashMap<_, _> = labels.by_ref().collect();
            let names = names.iter();
            names
                .map(|name| {
                    let value = labels.get(name.as_str());
                    (text(name), value.map_or(Reply::Null, |value| text(value)))
                })
                .collect()
        }
    };
    match version {
        Version::Two => {
            let pairs = labels.into_iter();
            Reply::Array(
                pairs
                    .map(|(name, value)| Reply::Array(vec![name, value]))
                    .collect(),
            )
        }
        Version::Three => Reply::Map(labels),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use nova_engine::PreparedWrite;
    use nova_protocol::{
        parse_result,
        resp::{Reply, Version},
        timeseries,
    };
    use nova_query::Limits;
    use nova_types::{Point, SeriesKey};

    use std::collections::HashMap;

    use nova_engine::{Description, Engine};
    use nova_query::{Cancellation, TimeRange};
    use tempfile::tempdir;

    use super::{Prepared, Read, Wanted, function_name, read, show_labels};
    use crate::{
        Monitor,
        queries::{
            Answer, IncompleteAnswers, Queries,
            tests::{command, with_damaged_block, with_lost_segment},
        },
    };

    /// Redis's commands have no place to say that a segment can't be read, and that nobody knows which series it had. So
    /// such answers only count, unless the server is set to refuse them.
    #[tokio::test]
    async fn answers_that_may_lack_series_count_or_are_refused() {
        let (_directory, engine) = with_lost_segment().await;
        let monitor: Arc<Monitor> = Arc::default();
        let queries = Queries::new(engine, 1, Limits::default(), Arc::clone(&monitor));
        let refusing = queries
            .clone()
            .with_incomplete_answers(IncompleteAnswers::Refuse);
        let commands: [(&str, &[&str], bool); 6] = [
            ("TS.GET", &[r#"mem{host="a"}"#], false),
            ("TS.INFO", &[r#"mem{host="a"}"#], false),
            ("TS.RANGE", &[r#"mem{host="a"}"#, "-", "+"], false),
            ("TS.MGET", &["FILTER", "host=a"], true),
            ("TS.MRANGE", &["-", "+", "FILTER", "host=a"], true),
            ("TS.MRANGE", &["9", "8", "FILTER", "host=a"], true),
        ];
        for (number, (name, arguments, is_search)) in commands.into_iter().enumerate() {
            let command = || {
                let command = timeseries::parse(name, arguments).unwrap();
                let Ok(Prepared::Read(command)) = Prepared::new(command) else {
                    unreachable!()
                };
                command
            };
            let before = monitor.metrics.incomplete_answers.get();
            let answer = read(command(), &queries, 0, Version::Two).await;
            let refusal = read(command(), &refusing, 0, Version::Two).await.err();
            let counted = monitor.metrics.incomplete_answers.get() - before;
            if number == 5 {
                // No point can be in this range.
                assert!(answer.is_ok() && refusal.is_none());
                assert_eq!(counted, 0);
                continue;
            }
            match answer {
                Ok(_) => assert!(is_search, "{name}"),
                Err(refusal) => assert_eq!((refusal.code, is_search), ("ERR", false), "{name}"),
            }
            assert_eq!(refusal.unwrap().code, "INCOMPLETE", "{name}");
            assert_eq!(counted, 2, "{name}");
        }
    }

    /// The newest block of a series is damaged, and a later point was written within its time, so only a query can
    /// tell which point is the newest, and it can't read them all. A server that doesn't give such answers refuses
    /// it, and both count it, as they did when `TS.GET` always asked a query.
    #[tokio::test]
    async fn the_newest_point_says_when_it_is_missing() {
        let (_directory, engine) = with_damaged_block(1).await;
        let cpu: SeriesKey = "cpu".parse().unwrap();
        let later = PreparedWrite::batch([(cpu, Point::new(150, 2.0))]).unwrap();
        engine.commit(vec![later]).unwrap();
        let monitor: Arc<Monitor> = Arc::default();
        let queries = Queries::new(engine, 1, Limits::default(), Arc::clone(&monitor));
        let get = || {
            let command = timeseries::parse("TS.GET", &["cpu"]).unwrap();
            let Ok(Prepared::Read(command)) = Prepared::new(command) else {
                unreachable!()
            };
            command
        };
        // The points from 100 to 199 can't be read, of which one may be newer.
        let answer = read(get(), &queries, 0, Version::Two).await.unwrap().answer;
        let expected = Reply::Array(vec![Reply::Integer(150), Reply::Double(2.0)]);
        assert_eq!(
            written(&answer, Version::Two),
            written(&expected, Version::Two)
        );
        let metrics = &monitor.metrics;
        assert_eq!(metrics.incomplete_answers.get(), 1);
        assert!(metrics.query_points_scanned.get() > 0);

        let refusing = queries.with_incomplete_answers(IncompleteAnswers::Refuse);
        let refusal = read(get(), &refusing, 0, Version::Two).await.err().unwrap();
        assert_eq!(refusal.code, "INCOMPLETE");
        assert_eq!(metrics.incomplete_answers.get(), 2);
    }

    // How answers were made before they were written straight, with a reply for each part.
    /// Returns the points of one series as they were answered. Buckets in which points of the series are `missing`
    /// are left out: what they would say, such as a sum or a maximum, could be wrong.
    fn answer(wanted: &Wanted, points: Vec<Point>, missing: &[TimeRange]) -> Reply {
        let sample = |point: &Point| {
            Reply::Array(vec![
                Reply::Integer(point.timestamp),
                Reply::Double(point.value),
            ])
        };
        let options = match wanted {
            Wanted::Newest { .. } => {
                return points.first().map_or(Reply::Array(Vec::new()), sample);
            }
            Wanted::Range(options) => options,
        };
        let is_wanted = |point: &Point| {
            let mut limits = options.values.iter();
            limits.all(|&(min, max)| min <= point.value && point.value <= max)
        };
        let buckets = options.aggregation;
        let is_whole = |point: &Point| {
            let Some(buckets) = buckets else {
                return true;
            };
            let end = point.timestamp.saturating_add(buckets.width - 1);
            let overlaps =
                |range: &TimeRange| range.start() <= end && point.timestamp <= range.end();
            !missing.iter().any(overlaps)
        };
        let points = points.into_iter().filter(is_whole).filter(is_wanted);
        let points = points.map(|mut point| {
            if let Some(buckets) = buckets {
                point.timestamp = buckets.timestamp(point.timestamp);
            }
            point
        });
        let points = points.take(options.count.unwrap_or(usize::MAX));
        Reply::Array(points.map(|point| sample(&point)).collect())
    }

    /// Returns the answer for many series, each with its key, labels, and points.
    fn table(
        wanted: &Wanted,
        rows: impl Iterator<Item = (Reply, Reply, Reply)>,
        version: Version,
    ) -> Reply {
        if version == Version::Two {
            let rows = rows.map(|(key, labels, points)| Reply::Array(vec![key, labels, points]));
            return Reply::Array(rows.collect());
        }
        let aggregators = match wanted {
            Wanted::Newest { .. } => None,
            Wanted::Range(options) => {
                let names = options
                    .aggregation
                    .map(|buckets| function_name(buckets.function));
                let names = names.map(|name| Reply::Bulk(name.to_owned()));
                let names = Reply::Array(names.into_iter().collect());
                Some(Reply::Map(vec![(
                    Reply::Bulk("aggregators".to_owned()),
                    names,
                )]))
            }
        };
        let rows = rows.map(|(key, labels, points)| {
            let parts = [Some(labels), aggregators.clone(), Some(points)];
            (key, Reply::Array(parts.into_iter().flatten().collect()))
        });
        Reply::Map(rows.collect())
    }

    /// What is sent of a reply.
    fn written(reply: &Reply, version: Version) -> String {
        let mut bytes = Vec::new();
        reply.write(version, &mut bytes);
        String::from_utf8(bytes).unwrap()
    }

    /// The answer to a command as it was made before, from a query also for the newest points.
    fn made_before(engine: &Engine, command: &Read, version: Version) -> Reply {
        let (series, wanted, labels) = match command {
            Read::One(series, wanted) => (vec![series.clone()], wanted, None),
            Read::Info(_) => unreachable!("answered above"),
            Read::Many(search, wanted) => (
                engine.find_series(&search.filters, usize::MAX),
                wanted,
                Some(&search.labels),
            ),
        };
        let mut found = HashMap::new();
        let mut missing: HashMap<SeriesKey, Vec<TimeRange>> = HashMap::new();
        if !wanted.is_empty() {
            let query = wanted.query(series.clone()).unwrap();
            let result = engine.query(&query, &Limits::default(), &Cancellation::new());
            let result = result.unwrap();
            for gap in result.incomplete {
                missing.entry(gap.series).or_default().push(gap.range);
            }
            found.extend(
                result
                    .series
                    .into_iter()
                    .map(|found| (found.key, found.points)),
            );
        }
        let mut points = |series: &SeriesKey| {
            let points = found.remove(series).unwrap_or_default();
            answer(wanted, points, &missing.remove(series).unwrap_or_default())
        };
        match labels {
            None => points(&series[0]),
            Some(shown) => {
                let rows = series.into_iter().map(|series| {
                    let labels = show_labels(engine, &series, shown, version);
                    let points = points(&series);
                    (Reply::Bulk(series.to_string()), labels, points)
                });
                table(wanted, rows, version)
            }
        }
    }

    /// Checks that each command is answered with the same bytes as before, in both versions.
    async fn answers_as_before(engine: &Arc<Engine>, commands: &[&str]) {
        let queries = Queries::new(Arc::clone(engine), 1, Limits::default(), Arc::default());
        for text in commands {
            let words: Vec<_> = text.split(' ').collect();
            let command = || {
                let command = timeseries::parse(words[0], &words[1..]).unwrap();
                let Ok(Prepared::Read(command)) = Prepared::new(command) else {
                    unreachable!()
                };
                command
            };
            for version in [Version::Two, Version::Three] {
                let answer = read(command(), &queries, 0, version).await.unwrap().answer;
                assert!(matches!(answer, Reply::Written(_)), "{text}");
                let expected = made_before(engine, &command(), version);
                assert_eq!(
                    written(&answer, version),
                    written(&expected, version),
                    "{text} {version:?}"
                );
            }
        }
    }

    /// Answers are written as the replies for their parts were, with or without labels, also for a series without
    /// points.
    #[tokio::test]
    async fn answers_are_written_as_their_replies_were() {
        let directory = tempdir().unwrap();
        let engine = Arc::new(Engine::open(directory.path()).unwrap());
        let labels = [("region", "eu"), ("host", "b")];
        let labels = labels.map(|(name, value)| (name.to_owned(), value.to_owned()));
        let described = Description {
            retention: None,
            labels: labels.to_vec(),
        };
        engine
            .create_series("mem".parse().unwrap(), described)
            .unwrap();
        let keys = [
            r#"cpu{host="a",region="eu"}"#,
            r#"cpu{host="c",region="eu"}"#,
            r#"cpu{region="us"}"#,
        ];
        let points = keys.iter().zip(1_i32..).flat_map(|(key, step)| {
            let key: SeriesKey = key.parse().unwrap();
            (0..20).map(move |time| {
                let value = f64::from(time * step) / 4.0 - 3.0;
                (key.clone(), Point::new(i64::from(time) * 5, value))
            })
        });
        engine
            .commit(vec![PreparedWrite::batch(points).unwrap()])
            .unwrap();
        let one = r#"cpu{host="a",region="eu"}"#;
        let commands = [
            format!("TS.GET {one}"),
            "TS.GET mem".to_owned(),
            format!("TS.RANGE {one} - +"),
            format!("TS.RANGE {one} 10 60 COUNT 3"),
            format!("TS.RANGE {one} - + FILTER_BY_VALUE -1 1"),
            format!("TS.RANGE {one} - + AGGREGATION avg 20"),
            format!("TS.RANGE {one} 200 300"),
            "TS.RANGE mem - +".to_owned(),
            "TS.MGET FILTER region=eu".to_owned(),
            "TS.MGET WITHLABELS FILTER region=eu".to_owned(),
            "TS.MGET SELECTED_LABELS host missing FILTER region=eu".to_owned(),
            "TS.MRANGE - + FILTER region=eu".to_owned(),
            "TS.MRANGE - + WITHLABELS AGGREGATION max 30 FILTER region=eu".to_owned(),
            "TS.MRANGE 0 40 SELECTED_LABELS host COUNT 2 FILTER region=(eu,us)".to_owned(),
        ];
        let commands: Vec<_> = commands.iter().map(String::as_str).collect();
        answers_as_before(&engine, &commands).await;
    }

    /// Buckets that lack points are left out as before.
    #[tokio::test]
    async fn answers_without_some_points_are_written_as_before() {
        let (_directory, engine) = with_damaged_block(0).await;
        let commands = [
            "TS.RANGE cpu 0 199",
            "TS.RANGE cpu 0 199 AGGREGATION sum 75",
            "TS.RANGE cpu 0 199 AGGREGATION count 10",
            "TS.GET cpu",
        ];
        answers_as_before(&engine, &commands).await;
    }

    #[tokio::test]
    async fn buckets_with_missing_points_are_left_out() {
        let (_directory, engine) = with_damaged_block(0).await;
        let queries = Queries::new(engine, 1, Limits::default(), Arc::default());
        let answer = queries
            .answer(command("QUERY cpu 0 199"), 0, Answer::Result)
            .await
            .unwrap()
            .answer;
        let [missing] = &parse_result(&answer).unwrap().incomplete[..] else {
            panic!("{answer}");
        };

        let words = ["cpu", "0", "199", "AGGREGATION", "sum", "75"];
        let command = timeseries::parse("TS.RANGE", &words).unwrap();
        let Ok(Prepared::Read(command)) = Prepared::new(command) else {
            unreachable!()
        };
        let answer = read(command, &queries, 0, Version::Two)
            .await
            .unwrap()
            .answer;
        // Each time from 0 to 199 has the value 1, so the sum of a bucket is the number of its times.
        let whole = [(0, 75.0), (75, 75.0), (150, 50.0)];
        let range = missing.range;
        let expected = whole
            .into_iter()
            .filter(|&(start, _)| start + 74 < range.start() || range.end() < start)
            .map(|(start, sum)| Reply::Array(vec![Reply::Integer(start), Reply::Double(sum)]));
        let expected = Reply::Array(expected.collect());
        assert_eq!(
            written(&answer, Version::Two),
            written(&expected, Version::Two),
            "points from {} to {} are missing",
            range.start(),
            range.end()
        );
    }
}
