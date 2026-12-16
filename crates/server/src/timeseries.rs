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
}

/// A command that only reads.
pub enum Read {
    One(SeriesKey, Wanted),
    Many(Search, Wanted),
}

/// Which points to read.
#[derive(Clone, Debug)]
pub enum Wanted {
    Newest,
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
            TimeSeriesCommand::Get(_) | TimeSeriesCommand::Range(..) => RequestKind::Range,
            TimeSeriesCommand::GetMany(_) | TimeSeriesCommand::RangeMany(..) => RequestKind::Query,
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
            TimeSeriesCommand::Get(series) => Self::Read(Read::One(series, Wanted::Newest)),
            TimeSeriesCommand::Range(series, options) => {
                Self::Read(Read::One(series, Wanted::Range(options)))
            }
            TimeSeriesCommand::GetMany(search) => Self::Read(Read::Many(search, Wanted::Newest)),
            TimeSeriesCommand::RangeMany(search, options) => {
                Self::Read(Read::Many(search, Wanted::Range(options)))
            }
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

/// Carries out a command that only reads.
pub async fn read(
    command: Read,
    queries: &Queries,
    version: Version,
) -> Result<Answered<Reply>, Refusal> {
    // A read of one series is short, so it is done here, without the cost of handing it to another thread.
    if matches!(command, Read::One(..)) {
        return queries
            .run_here(move |runner| answer(runner, &command, version))
            .await;
    }
    queries
        .run(move |runner| answer(runner, &command, version))
        .await
}

/// Reads what a command asks for.
fn answer(runner: &QueryRunner, command: &Read, version: Version) -> Result<Reply, Refusal> {
    let engine = &runner.engine;
    let (limits, cancellation) = (&runner.limits, &runner.cancellation);
    let refuse = |error: QueryError| Refusal::new(error.code(), error);
    // The newest point of each series is usually known without a query.
    match command {
        Read::One(series, Wanted::Newest) => {
            if !engine.has_series(series) {
                return Err(Refusal::new("ERR", "TSDB: the key does not exist"));
            }
            let read = engine.latest(series, limits, cancellation);
            let read = read.map_err(refuse)?;
            runner.count_scanned(read.points_scanned);
            runner.check_incomplete(&read.incomplete)?;
            return Ok(Wanted::Newest.answer(read.latest.into_iter().collect(), &[]));
        }
        Read::Many(search, Wanted::Newest) => {
            let read = engine.latest_matching(&search.filters, limits, cancellation);
            let read = read.map_err(refuse)?;
            runner.count_scanned(read.points_scanned);
            runner.check_incomplete(&read.incomplete)?;
            return Ok(newest_table(engine, &read.latest, &search.labels, version));
        }
        Read::One(..) | Read::Many(..) => {}
    }
    let (series, wanted, labels) = match command {
        Read::One(series, wanted) => {
            if !engine.has_series(series) {
                return Err(Refusal::new("ERR", "TSDB: the key does not exist"));
            }
            (vec![series.clone()], wanted, None)
        }
        Read::Many(search, wanted) => (
            // One more than allowed, to notice that there are too many.
            engine.find_series(&search.filters, runner.limits.max_series.saturating_add(1)),
            wanted,
            Some(&search.labels),
        ),
    };
    let max_series = runner.limits.max_series;
    if series.len() > max_series {
        let error = QueryError::SeriesLimit(max_series);
        return Err(Refusal::new(error.code(), error));
    }
    let mut found = HashMap::new();
    let mut missing: HashMap<SeriesKey, Vec<TimeRange>> = HashMap::new();
    if !wanted.is_empty() {
        let query = wanted.query(series.clone());
        let query = query.map_err(|error| Refusal::new(error.code(), error))?;
        let result = runner.query(&query)?;
        runner.check_answer(&result, REPLY_POINT_BYTES)?;
        for gap in result.incomplete {
            missing.entry(gap.series).or_default().push(gap.range);
        }
        let series = result.series.into_iter();
        found.extend(series.map(|found| (found.key, found.points)));
    }
    // Also series without any points.
    let mut points = |series: &SeriesKey| {
        let points = found.remove(series).unwrap_or_default();
        wanted.answer(points, &missing.remove(series).unwrap_or_default())
    };
    Ok(match labels {
        None => points(&series[0]),
        Some(shown) => {
            let rows = series.into_iter().map(|series| {
                let labels = show_labels(engine, &series, shown, version);
                let points = points(&series);
                (Reply::Bulk(series.to_string()), labels, points)
            });
            wanted.table(rows, version)
        }
    })
}

/// Writes the answer to `TS.MGET` as [`Wanted::table`] would, without a reply for each part of it.
fn newest_table(
    engine: &Engine,
    latest: &[Latest],
    shown: &ShownLabels,
    version: Version,
) -> Reply {
    // A row without labels takes about 60 bytes.
    let mut writer = Writer::new(version, latest.len().saturating_mul(64));
    // In version 2 each row is an array of the key, the labels and the point. In version 3 a map takes each key
    // to an array of the labels and the point.
    match version {
        Version::Two => writer.array(latest.len()),
        Version::Three => writer.map(latest.len()),
    }
    let mut key = String::new();
    for Latest { series, point } in latest {
        if version == Version::Two {
            writer.array(3);
        }
        key.clear();
        let _ = write!(key, "{series}");
        writer.bulk(&key);
        if version == Version::Three {
            writer.array(2);
        }
        writer.reply(&show_labels(engine, series, shown, version));
        match point {
            Some(point) => {
                writer.array(2);
                writer.integer(point.timestamp);
                writer.double(point.value);
            }
            None => writer.array(0),
        }
    }
    writer.finish()
}

impl Wanted {
    /// Whether no point can be in the range. Redis doesn't see a mistake in that.
    const fn is_empty(&self) -> bool {
        matches!(self, Self::Range(options) if options.start > options.end)
    }

    fn query(&self, series: Vec<SeriesKey>) -> Result<Query, QueryError> {
        let (range, operation) = match self {
            Self::Newest => (TimeRange::new(i64::MIN, i64::MAX)?, Operation::Last(1)),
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
    fn answer(&self, points: Vec<Point>, missing: &[TimeRange]) -> Reply {
        let sample = |point: &Point| {
            Reply::Array(vec![
                Reply::Integer(point.timestamp),
                Reply::Double(point.value),
            ])
        };
        let options = match self {
            Self::Newest => return points.first().map_or(Reply::Array(Vec::new()), sample),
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
        let points = points.take(options.count.unwrap_or(usize::MAX));
        Reply::Array(points.map(|point| sample(&point)).collect())
    }

    /// Returns the answer for many series, each with its key, labels, and points.
    fn table(&self, rows: impl Iterator<Item = (Reply, Reply, Reply)>, version: Version) -> Reply {
        if version == Version::Two {
            let rows = rows.map(|(key, labels, points)| Reply::Array(vec![key, labels, points]));
            return Reply::Array(rows.collect());
        }
        let aggregators = match self {
            Self::Newest => None,
            Self::Range(options) => {
                let names = options.aggregation.map(|buckets| name(buckets.function));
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
}

/// Returns the name that Redis has for a function.
const fn name(function: Function) -> &'static str {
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

    use nova_engine::{Description, Engine, Latest};
    use nova_query::Cancellation;
    use tempfile::tempdir;

    use super::{Prepared, Read, Wanted, read, show_labels};
    use crate::{
        Monitor,
        queries::{
            Answer, IncompleteAnswers, Queries,
            tests::{command, with_damaged_block},
        },
    };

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
        let answer = read(get(), &queries, Version::Two).await.unwrap().answer;
        let expected = Reply::Array(vec![Reply::Integer(150), Reply::Double(2.0)]);
        assert_eq!(answer, expected);
        let metrics = &monitor.metrics;
        assert_eq!(metrics.incomplete_answers.get(), 1);
        assert!(metrics.query_points_scanned.get() > 0);

        let refusing = queries.with_incomplete_answers(IncompleteAnswers::Refuse);
        let refusal = read(get(), &refusing, Version::Two).await.err().unwrap();
        assert_eq!(refusal.code, "INCOMPLETE");
        assert_eq!(metrics.incomplete_answers.get(), 2);
    }

    /// `TS.MGET` writes its answer as the replies for its parts would be written, with or without labels, in both
    /// versions, also for a series without points.
    #[tokio::test]
    async fn newest_points_are_written_as_their_replies_would_be() {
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
        let points = [
            (r#"cpu{host="a",region="eu"}"#, 5, 1.5),
            (r#"cpu{host="c",region="eu"}"#, 7, -0.25),
            (r#"cpu{region="us"}"#, 9, 2.0),
        ];
        let points = points.map(|(key, time, value)| {
            let key: SeriesKey = key.parse().unwrap();
            (key, Point::new(time, value))
        });
        engine
            .commit(vec![PreparedWrite::batch(points).unwrap()])
            .unwrap();
        let queries = Queries::new(Arc::clone(&engine), 1, Limits::default(), Arc::default());
        let shown: [&[&str]; 3] = [
            &[],
            &["WITHLABELS"],
            &["SELECTED_LABELS", "host", "missing"],
        ];
        for shown in shown {
            let words = [shown, &["FILTER", "region=eu"]].concat();
            let command = || {
                let command = timeseries::parse("TS.MGET", &words).unwrap();
                let Ok(Prepared::Read(command)) = Prepared::new(command) else {
                    unreachable!()
                };
                command
            };
            let Read::Many(search, _) = command() else {
                unreachable!()
            };
            let latest =
                engine.latest_matching(&search.filters, &Limits::default(), &Cancellation::new());
            let latest = latest.unwrap().latest;
            assert_eq!(latest.len(), 3, "{latest:?}");
            for version in [Version::Two, Version::Three] {
                let rows = latest.iter().map(|Latest { series, point }| {
                    let labels = show_labels(&engine, series, &search.labels, version);
                    let points = Wanted::Newest.answer(point.iter().cloned().collect(), &[]);
                    (Reply::Bulk(series.to_string()), labels, points)
                });
                let expected = Wanted::Newest.table(rows, version);
                let answer = read(command(), &queries, version).await.unwrap().answer;
                assert!(matches!(answer, Reply::Written(_)));
                let written = |reply: &Reply| {
                    let mut bytes = Vec::new();
                    reply.write(version, &mut bytes);
                    String::from_utf8(bytes).unwrap()
                };
                assert_eq!(
                    written(&answer),
                    written(&expected),
                    "{words:?} {version:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn buckets_with_missing_points_are_left_out() {
        let (_directory, engine) = with_damaged_block(0).await;
        let queries = Queries::new(engine, 1, Limits::default(), Arc::default());
        let answer = queries
            .answer(command("QUERY cpu 0 199"), Answer::Result)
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
        let Reply::Array(buckets) = read(command, &queries, Version::Two).await.unwrap().answer
        else {
            unreachable!()
        };
        let found: Vec<_> = buckets
            .iter()
            .map(|bucket| match bucket {
                Reply::Array(parts) => match parts[..] {
                    [Reply::Integer(start), Reply::Double(sum)] => (start, sum),
                    _ => panic!("{bucket:?}"),
                },
                _ => panic!("{bucket:?}"),
            })
            .collect();
        // Each time from 0 to 199 has the value 1, so the sum of a bucket is the number of its times.
        let whole = [(0, 75.0), (75, 75.0), (150, 50.0)];
        let range = missing.range;
        let expected: Vec<_> = whole
            .into_iter()
            .filter(|&(start, _)| start + 74 < range.start() || range.end() < start)
            .collect();
        assert_eq!(
            found,
            expected,
            "points from {} to {} are missing",
            range.start(),
            range.end()
        );
    }
}
