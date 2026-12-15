//! Runs queries on threads of their own, a few at a time.
//!
//! A query can take long and use much memory. Limiting how many run at once bounds their total use
//! of both, and leaves processor time for writes. Others wait their turn.

use std::{
    num::NonZeroUsize,
    sync::Arc,
    time::{Duration, Instant},
};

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
        }
    }

    /// Returns the same queue, with less time for each query. It never has more than usual.
    #[cfg_attr(not(feature = "http"), allow(dead_code))]
    pub fn within(&self, time: Duration) -> Self {
        let mut queries = self.clone();
        queries.limits.timeout = time.min(self.limits.timeout);
        queries
    }

    /// Returns the response to a query. Dropping the future stops the query.
    pub async fn answer(&self, command: QueryCommand, answer: Answer) -> Result<String, Refusal> {
        self.answer_with(command, move |result, started| match answer {
            Answer::Result => write_result(&result.series),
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
    pub cancellation: Cancellation,
    monitor: Arc<Monitor>,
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
        self.count_scanned(result.explain.points_scanned);
        Ok(result)
    }

    /// Counts the points that a successful query read.
    pub fn count_scanned(&self, points: u64) {
        self.monitor.metrics.query_points_scanned.add(points);
    }
}

fn validate(command: QueryCommand) -> Result<Query, QueryError> {
    let range = TimeRange::new(command.start, command.end)?;
    Query::new(command.selector, range, command.operation)
}

fn explain(result: &QueryResult, started: Instant) -> String {
    let explain = &result.explain;
    format!(
        "EXPLAIN series_considered={} chunks_read={} chunks_pruned={} chunks_from_statistics={} points_scanned={} points_returned={} peak_memory_bytes={} duration_us={}",
        explain.series_considered,
        explain.chunks_read,
        explain.chunks_pruned,
        explain.chunks_from_statistics,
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
mod tests {
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    use nova_engine::{Engine, EngineLimits, MemoryLimits, PreparedWrite};
    use nova_protocol::{Command, QueryCommand, parse};
    use nova_query::Limits;
    use nova_types::{Point, SeriesKey};
    use tempfile::tempdir;
    use tokio::{
        task,
        time::{sleep, timeout},
    };

    use super::{Answer, Queries};

    fn command(text: &str) -> QueryCommand {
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
}
