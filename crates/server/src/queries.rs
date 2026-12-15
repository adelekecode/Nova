//! Runs queries on threads of their own, a few at a time.
//!
//! A query can take long and use much memory. Limiting how many run at once bounds their total use
//! of both, and leaves processor time for writes. Others wait their turn.

use std::{fmt, num::NonZeroUsize, str::FromStr, sync::Arc, time::Instant};

use nova_engine::{MemoryUse, Names};
use nova_protocol::{
    ListCommand, NameList, QueryCommand, TopCommand, write_list, write_result, write_top,
};
use nova_query::{Cancellation, Limits, Query, QueryError, QueryResult, TimeRange};
use nova_types::Selector;
use tokio::{sync::Semaphore, task, time::timeout};

use crate::{Monitor, SharedEngine, commands::Refusal};

/// How many names to list if the client didn't say.
const DEFAULT_LIST_LIMIT: usize = 1_000;
/// How many of the largest names to show if the client didn't say.
const DEFAULT_TOP_LIMIT: usize = 10;

/// What a query answers if points that it needs can't be read.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum IncompleteAnswers {
    /// What there is, and what is missing.
    #[default]
    Answer,
    /// The error `INCOMPLETE`.
    Refuse,
}

impl FromStr for IncompleteAnswers {
    type Err = ();

    fn from_str(text: &str) -> Result<Self, ()> {
        match text {
            "answer" => Ok(Self::Answer),
            "refuse" => Ok(Self::Refuse),
            _ => Err(()),
        }
    }
}

impl fmt::Display for IncompleteAnswers {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Answer => "answer",
            Self::Refuse => "refuse",
        })
    }
}

/// What to answer to a query.
#[derive(Clone, Copy)]
pub enum Answer {
    Result,
    /// What the query cost.
    Explanation,
}

/// A handle for running queries. All clones share one limit on how many run at once.
#[derive(Clone)]
pub struct Queries {
    engine: SharedEngine,
    permits: Arc<Semaphore>,
    limits: Limits,
    monitor: Arc<Monitor>,
    incomplete: IncompleteAnswers,
}

impl Queries {
    pub fn new(
        engine: SharedEngine,
        max_concurrent: usize,
        limits: Limits,
        monitor: Arc<Monitor>,
    ) -> Self {
        let permits = max_concurrent.clamp(1, Semaphore::MAX_PERMITS);
        Self {
            engine,
            permits: Arc::new(Semaphore::new(permits)),
            limits,
            monitor,
            incomplete: IncompleteAnswers::default(),
        }
    }

    /// Sets what queries answer if points that they need can't be read.
    #[must_use]
    pub fn with_incomplete_answers(self, incomplete: IncompleteAnswers) -> Self {
        Self { incomplete, ..self }
    }

    /// Returns the response to a query. Dropping the future stops the query.
    pub async fn answer(&self, command: QueryCommand, answer: Answer) -> Result<String, Refusal> {
        self.answer_with(command, move |result, started| match answer {
            Answer::Result => write_result(&result.series, &result.incomplete),
            Answer::Explanation => explain(result, started),
        })
        .await
    }

    /// Runs a query, and returns what becomes of its result and of when it started. Dropping the future stops the query.
    pub async fn answer_with<T: Send + 'static>(
        &self,
        command: QueryCommand,
        write: impl FnOnce(&QueryResult, Instant) -> T + Send + 'static,
    ) -> Result<T, Refusal> {
        let query = validate(command).map_err(|error| Refusal::new(error.code(), error))?;
        self.run(move |reader| {
            let started = Instant::now();
            Ok(write(&reader.query(&query)?, started))
        })
        .await
    }

    /// Returns the response to a request for a list. Dropping the future stops the work.
    pub async fn list(&self, command: ListCommand) -> Result<String, Refusal> {
        self.run(move |runner| {
            let ListCommand {
                listed,
                after,
                limit,
            } = command;
            let limit = runner.names(limit, DEFAULT_LIST_LIMIT);
            let (limits, cancellation) = (&runner.limits, &runner.cancellation);
            let after = after.as_deref();
            let found = runner
                .engine
                .list(&listed, after, limit, limits, cancellation);
            let Names { names, has_more } =
                found.map_err(|error| Refusal::new(error.code(), error))?;
            Ok(write_list(&NameList { names, has_more }))
        })
        .await
    }

    /// Returns the response to a request for the largest names. Dropping the future stops the work.
    pub async fn top(&self, TopCommand { kind, limit }: TopCommand) -> Result<String, Refusal> {
        self.run(move |runner| {
            let limit = runner.names(limit, DEFAULT_TOP_LIMIT);
            let (limits, cancellation) = (&runner.limits, &runner.cancellation);
            let found = runner.engine.largest(&kind, limit, limits, cancellation);
            let names = found.map_err(|error| Refusal::new(error.code(), error))?;
            Ok(write_top(&kind, &names))
        })
        .await
    }

    /// Returns how much memory the database or some series use. Dropping the future stops the work.
    pub async fn memory(&self, selector: Option<Selector>) -> Result<String, Refusal> {
        self.run(move |runner| {
            let (limits, cancellation) = (&runner.limits, &runner.cancellation);
            let used = runner
                .engine
                .memory_use(selector.as_ref(), limits, cancellation);
            let MemoryUse {
                series,
                index_bytes,
                point_bytes,
                segment_index_bytes,
                description_bytes,
            } = used.map_err(|error| Refusal::new(error.code(), error))?;
            let total = index_bytes + point_bytes + segment_index_bytes + description_bytes;
            Ok(format!(
                "MEMORY series={series} total_bytes={total} index_bytes={index_bytes} \
                 point_bytes={point_bytes} segment_index_bytes={segment_index_bytes} \
                 description_bytes={description_bytes}"
            ))
        })
        .await
    }

    /// Runs something that reads much data, when it is its turn. Dropping the future stops its queries.
    pub async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(&QueryRunner) -> Result<T, Refusal> + Send + 'static,
    ) -> Result<T, Refusal> {
        let arrived = Instant::now();
        let waiting = Arc::clone(&self.permits).acquire_owned();
        let permit = timeout(self.limits.timeout, waiting).await;
        self.monitor.metrics.query_wait.record(arrived.elapsed());
        let Ok(permit) = permit else {
            let message = format!(
                "query waited for more than {:?} for others to finish",
                self.limits.timeout
            );
            return Err(Refusal::new("DEADLINE_EXCEEDED", message));
        };

        let cancellation = CancelOnDrop(Cancellation::new());
        let runner = QueryRunner {
            engine: Arc::clone(&self.engine),
            limits: self.limits,
            cancellation: cancellation.0.clone(),
            monitor: Arc::clone(&self.monitor),
            incomplete: self.incomplete,
        };
        let response = task::spawn_blocking(move || {
            // The permit also covers formatting, while there are two copies of the result.
            let _permit = permit;
            let _running = runner.monitor.metrics.queries_running.enter();
            work(&runner)
        });
        response
            .await
            .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
    }
}

/// Runs queries on the thread it is used on.
pub struct QueryRunner {
    pub engine: SharedEngine,
    pub limits: Limits,
    cancellation: Cancellation,
    monitor: Arc<Monitor>,
    incomplete: IncompleteAnswers,
}

impl QueryRunner {
    /// Returns how many names to answer with at most.
    fn names(&self, asked: Option<NonZeroUsize>, default: usize) -> usize {
        let limit = asked.map_or(default, NonZeroUsize::get);
        limit.min(self.limits.max_series.max(1))
    }

    pub fn query(&self, query: &Query) -> Result<QueryResult, Refusal> {
        let result = self.engine.query(query, &self.limits, &self.cancellation);
        let result = result.map_err(|error| Refusal::new(error.code(), error))?;
        let scanned = result.explain.points_scanned;
        self.monitor.metrics.query_points_scanned.add(scanned);
        if let Some(first) = result.incomplete.first() {
            self.monitor.metrics.incomplete_answers.add(1);
            if self.incomplete == IncompleteAnswers::Refuse {
                let message = format!(
                    "points of {} from {} to {} can't be read, and answers aren't given without them",
                    first.series,
                    first.range.start(),
                    first.range.end(),
                );
                return Err(Refusal::new("INCOMPLETE", message));
            }
        }
        Ok(result)
    }
}

fn validate(command: QueryCommand) -> Result<Query, QueryError> {
    let range = TimeRange::new(command.start, command.end)?;
    Query::new(command.selector, range, command.operation)
}

fn explain(result: &QueryResult, started: Instant) -> String {
    let explain = &result.explain;
    format!(
        "EXPLAIN series_considered={} chunks_read={} chunks_pruned={} chunks_from_statistics={} chunks_lost={} points_scanned={} points_returned={} peak_memory_bytes={} duration_us={}",
        explain.series_considered,
        explain.chunks_read,
        explain.chunks_pruned,
        explain.chunks_from_statistics,
        explain.chunks_lost,
        explain.points_scanned,
        explain.points_returned,
        explain.peak_memory_bytes,
        started.elapsed().as_micros(),
    )
}

/// Stops a query whose client is gone. Nothing else could end it before its time limit, not even a
/// shutdown.
struct CancelOnDrop(Cancellation);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    use nova_engine::{Engine, EngineLimits, MemoryLimits, PreparedWrite};
    use nova_protocol::{Command, QueryCommand, parse, parse_result};
    use nova_query::Limits;
    use nova_storage::Segment;
    use nova_types::{Point, SeriesKey};
    use tempfile::{TempDir, tempdir};
    use tokio::{
        task,
        time::{sleep, timeout},
    };

    use super::{Answer, IncompleteAnswers, Queries};

    pub(crate) fn command(text: &str) -> QueryCommand {
        match parse(text).unwrap() {
            Command::Query(query) => query,
            command => panic!("expected a query, not {command:?}"),
        }
    }

    #[tokio::test]
    async fn queries_wait_for_others_up_to_the_time_limit() {
        let directory = tempdir().unwrap();
        let engine = Arc::new(Engine::open(directory.path()).unwrap());
        let limits = Limits {
            timeout: Duration::from_millis(50),
            ..Limits::default()
        };
        // At least one query can always run.
        let queries = Queries::new(engine, 0, limits, Arc::default());
        let answer = async || {
            let answer = queries.answer(command("QUERY cpu 0 1"), Answer::Result);
            answer.await.unwrap_or_else(|refusal| refusal.to_string())
        };
        assert_eq!(answer().await, "SERIES 0");

        let running = queries.permits.acquire().await.unwrap();
        let refused = timeout(Duration::from_secs(10), answer()).await;
        assert_eq!(
            refused.unwrap(),
            "ERR DEADLINE_EXCEEDED query waited for more than 50ms for others to finish"
        );
        let (response, ()) = tokio::join!(answer(), async {
            sleep(Duration::from_millis(5)).await;
            drop(running);
        });
        assert_eq!(response, "SERIES 0");
        assert_eq!(answer().await, "SERIES 0");
    }

    #[tokio::test]
    async fn a_query_stops_when_its_client_is_gone() {
        let directory = tempdir().unwrap();
        let limits = EngineLimits {
            memory: MemoryLimits {
                segment_points: usize::MAX,
                segment_bytes: usize::MAX,
                ..MemoryLimits::default()
            },
            ..EngineLimits::default()
        };
        let engine = Arc::new(Engine::open_with_limits(directory.path(), limits).unwrap());
        let cpu: SeriesKey = "cpu".parse().unwrap();
        let writes = (0..1_000).map(|batch| {
            let times = batch * 600..(batch + 1) * 600;
            PreparedWrite::batch(times.map(|time| (cpu.clone(), Point::new(time, 1.0)))).unwrap()
        });
        engine.commit(writes.collect()).unwrap();

        let queries = Queries::new(engine, 1, Limits::default(), Arc::default());
        let query = command("QUERY cpu 0 600000 AVG EVERY 1000");
        let started = Instant::now();
        let explained = queries.answer(query.clone(), Answer::Explanation).await;
        assert!(explained.is_ok());
        let full = started.elapsed();

        let running = {
            let queries = queries.clone();
            task::spawn(async move { queries.answer(query, Answer::Result).await })
        };
        while queries.permits.available_permits() > 0 {
            task::yield_now().await;
        }
        let gauge = &queries.monitor.metrics.queries_running;
        let is_counted = async {
            while gauge.get() != 1 {
                task::yield_now().await;
            }
        };
        timeout(Duration::from_secs(10), is_counted).await.unwrap();
        running.abort();
        let aborted = Instant::now();
        let _stopped = queries.permits.acquire().await.unwrap();
        let stopped = aborted.elapsed();
        assert_eq!(gauge.get(), 0);
        assert!(stopped < full / 2, "{stopped:?} of {full:?}");
    }

    /// Returns a database whose series `cpu` has the value 1 at each time from 0 to 199, in two segments: from 0 to 99,
    /// and from 100 to 199. The block in the one at position `damaged` is damaged.
    pub(crate) async fn with_damaged_block(damaged: usize) -> (TempDir, Arc<Engine>) {
        let directory = tempdir().unwrap();
        let limits = EngineLimits {
            memory: MemoryLimits {
                segment_points: 100,
                ..MemoryLimits::default()
            },
            ..EngineLimits::default()
        };
        let engine = Arc::new(Engine::open_with_limits(directory.path(), limits).unwrap());
        let cpu: SeriesKey = "cpu".parse().unwrap();
        for (count, times) in [(1, 0..100), (2, 100..200)] {
            let points = times.map(|time| (cpu.clone(), Point::new(time, 1.0)));
            engine
                .commit(vec![PreparedWrite::batch(points).unwrap()])
                .unwrap();
            while engine.disk_segment_count() < count {
                sleep(Duration::from_millis(1)).await;
            }
        }
        let files = std::fs::read_dir(directory.path().join("segments")).unwrap();
        let mut segments: Vec<_> = files
            .map(|file| file.unwrap().path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "seg"))
            .collect();
        segments.sort();
        let path = &segments[damaged];
        let segment = Segment::open(path).unwrap();
        let series = segment.series().next().unwrap();
        let block = series.blocks(i64::MIN, i64::MAX).next().unwrap();
        let position = usize::try_from(block.file_range().start).unwrap();
        let mut bytes = std::fs::read(path).unwrap();
        bytes[position] ^= 1;
        std::fs::write(path, bytes).unwrap();
        (directory, engine)
    }

    #[tokio::test]
    async fn answers_say_which_points_they_lack() {
        let (_directory, engine) = with_damaged_block(0).await;
        let cpu: SeriesKey = "cpu".parse().unwrap();
        let queries = Queries::new(engine, 1, Limits::default(), Arc::default());
        let query = || command("QUERY cpu 0 1000");
        let answer = queries.answer(query(), Answer::Result).await.unwrap();
        let parsed = parse_result(&answer).unwrap();
        let [missing] = &parsed.incomplete[..] else {
            panic!("{answer}");
        };
        assert_eq!(missing.series, cpu);
        let explained = queries.answer(query(), Answer::Explanation).await.unwrap();
        assert!(explained.contains(" chunks_lost=1 "), "{explained}");
        let refusing = queries
            .clone()
            .with_incomplete_answers(IncompleteAnswers::Refuse);
        let refusal = refusing.answer(query(), Answer::Result).await.unwrap_err();
        assert_eq!(refusal.code, "INCOMPLETE");
        assert_eq!(queries.monitor.metrics.incomplete_answers.get(), 3);
    }

    #[tokio::test]
    async fn the_newest_points_say_that_newer_ones_are_missing() {
        let (_directory, engine) = with_damaged_block(1).await;
        let queries = Queries::new(engine, 1, Limits::default(), Arc::default());
        let answer = queries
            .answer(command("QUERY cpu 0 1000 LAST 2"), Answer::Result)
            .await
            .unwrap();
        let parsed = parse_result(&answer).unwrap();
        let times: Vec<_> = parsed.series[0]
            .points
            .iter()
            .map(|point| point.timestamp)
            .collect();
        assert_eq!(times, [98, 99], "{answer}");
        let [missing] = &parsed.incomplete[..] else {
            panic!("{answer}");
        };
        assert_eq!((missing.range.start(), missing.range.end()), (100, 199));
        let refusing = queries.with_incomplete_answers(IncompleteAnswers::Refuse);
        let refusal = refusing
            .answer(command("QUERY cpu 0 1000 LAST 2"), Answer::Result)
            .await
            .unwrap_err();
        assert_eq!(refusal.code, "INCOMPLETE");
    }
}
