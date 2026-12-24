//! Runs queries a few at a time, on threads of their own unless they are short.
//!
//! A query can take long and use much memory. Limiting how many run at once bounds their total use
//! of both, and leaves processor time for writes. Others wait their turn.

use std::{
    borrow::Cow,
    fmt::{self, Write},
    mem,
    num::NonZeroUsize,
    str::FromStr,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use nova_engine::{EngineError, MemoryUse, MergePreview, Names, Preview, RangePoints};
use nova_protocol::{
    DeleteCommand, DeleteTarget, ListCommand, NameList, PreviewCommand, QueryCommand, TopCommand,
    resp::Reply, write_list, write_result, write_top,
};
use nova_query::{Cancellation, Incomplete, Limits, Query, QueryError, QueryResult, TimeRange};
use nova_types::{Point, Selector, SeriesKey};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    task,
    time::timeout,
};

use crate::{
    MAX_WAITING_BYTES, Monitor, SharedEngine,
    commands::{Refusal, unknown_rule},
    connection::{Held, Unsent},
    users::View,
    waiting::{Asked, WaitingReads},
};

/// The most bytes that a point takes in the answer to a query or to `RANGE`, as text. A timestamp has up to 20
/// characters, and a value up to 24.
pub const TEXT_POINT_BYTES: u64 = 48;
/// The same in JSON.
#[cfg(feature = "http")]
pub const JSON_POINT_BYTES: u64 = 56;
/// The same for clients of Redis, while both the reply and what is sent of it exist.
pub const REPLY_POINT_BYTES: u64 = 160;
/// Why a finished query was refused if the answers that other clients don't read leave no room for its answer.
pub const NO_ROOM: &str = "there is no room for the answer, because of those that other clients don't read; try again later";
/// Why a query was stopped while it ran.
pub const STOPPED: &str =
    "memory is short on this machine, so the query was stopped; try again later";
/// What a point takes in a result.
const RESULT_POINT_BYTES: u64 = mem::size_of::<Point>() as u64;
/// What a series takes in an answer, without its name and its points.
const SERIES_BYTES: u64 = 32;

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
    /// Answers that wait for clients, of which those of queries are a part.
    unsent: Arc<Unsent>,
    /// Those of the user who asks, if it logged in.
    user: Option<Arc<Unsent>>,
    /// The only metrics that the user who asks may use, if there is a limit.
    view: Option<Arc<View>>,
    /// How long a finished query waits for room for its answer.
    wait: Duration,
    /// How much memory those that wait for their turn may take together while memory isn't short.
    max_waiting: usize,
    /// How many can run at once while memory isn't short.
    concurrency: usize,
    /// Turns that are taken away while memory is short.
    withheld: Arc<Mutex<Withheld>>,
    /// Those that run, oldest first.
    running: Arc<Mutex<Vec<Running>>>,
    next_id: Arc<AtomicU64>,
}

#[derive(Default)]
struct Withheld {
    permits: Vec<OwnedSemaphorePermit>,
    wanted: usize,
}

struct Running {
    id: u64,
    cancellation: Cancellation,
    stopped: Arc<AtomicBool>,
}

/// Forgets a query that ran.
struct Ran<'a> {
    running: &'a Mutex<Vec<Running>>,
    id: u64,
}

impl Drop for Ran<'_> {
    fn drop(&mut self) {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        running.retain(|query| query.id != self.id);
    }
}

/// What an answer takes in memory until it is sent.
pub trait Measured {
    fn answer_bytes(&self) -> usize;
}

impl Measured for String {
    fn answer_bytes(&self) -> usize {
        self.len()
    }
}

impl Measured for Reply {
    /// The reply itself, and what is sent of it, which both exist while it is written.
    fn answer_bytes(&self) -> usize {
        let text = |text: usize| 2 * text + 24;
        mem::size_of::<Self>()
            + match self {
                Self::Simple(text_) | Self::Error(text_) | Self::Bulk(text_) => text(text_.len()),
                Self::Bytes(bytes) | Self::Written(bytes) => text(bytes.len()),
                Self::Integer(_) | Self::Double(_) | Self::Null => 32,
                Self::Array(items) => 24 + items.iter().map(Self::answer_bytes).sum::<usize>(),
                Self::Map(entries) => {
                    let entry =
                        |(name, value): &(Self, Self)| name.answer_bytes() + value.answer_bytes();
                    24 + entries.iter().map(entry).sum::<usize>()
                }
            }
    }
}

/// An answer, and the memory that is taken for it until the client has it.
pub struct Answered<T> {
    pub answer: T,
    pub room: Held,
}

impl Queries {
    pub fn new(
        engine: SharedEngine,
        max_concurrent: usize,
        limits: Limits,
        monitor: Arc<Monitor>,
    ) -> Self {
        let concurrency = max_concurrent.clamp(1, Semaphore::MAX_PERMITS);
        let permits = Arc::new(Semaphore::new(concurrency));
        #[cfg(test)]
        let _ = monitor.turns.set(Arc::clone(&permits));
        Self {
            engine,
            permits,
            limits,
            monitor,
            incomplete: IncompleteAnswers::default(),
            unsent: Arc::default(),
            max_waiting: WaitingReads::share(MAX_WAITING_BYTES),
            user: None,
            view: None,
            wait: Duration::from_secs(60),
            concurrency,
            withheld: Arc::default(),
            running: Arc::default(),
            next_id: Arc::default(),
        }
    }

    /// Lets half as many queries run at once for each step, but always one, while memory is short. Those that run
    /// already finish. See [`Queries::keep_concurrency`].
    pub fn set_concurrency(&self, steps: u8) {
        let allowed = (self.concurrency >> steps).max(1);
        let mut withheld = self.withheld.lock().unwrap_or_else(PoisonError::into_inner);
        let wanted = self.concurrency - allowed;
        withheld.wanted = wanted;
        withheld.permits.truncate(wanted);
    }

    /// Takes away the turns of queries that [`Queries::set_concurrency`] wants, as those that run end.
    pub fn keep_concurrency(&self) {
        let mut withheld = self.withheld.lock().unwrap_or_else(PoisonError::into_inner);
        while withheld.permits.len() < withheld.wanted {
            let Ok(permit) = Arc::clone(&self.permits).try_acquire_owned() else {
                return;
            };
            withheld.permits.push(permit);
        }
    }

    /// Stops the query that holds the most memory, or the one that runs longest of those that hold the most, if it holds
    /// more than a quarter of `max_query_memory_bytes`. It answers with `MEMORY_LIMIT`.
    pub fn stop_largest(&self) {
        // That is all that one query may hold while memory is shortest. Stopping one that holds less would refuse a
        // client and free little, and those that run then keep within it.
        let large = self.limits.max_memory_bytes / 4;
        let running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        let candidates = running.iter().filter(|query| {
            !query.stopped.load(Ordering::Relaxed) && query.cancellation.memory_bytes() > large
        });
        let largest = candidates.fold(None, |largest: Option<&Running>, query| match largest {
            Some(other)
                if other.cancellation.memory_bytes() >= query.cancellation.memory_bytes() =>
            {
                Some(other)
            }
            _ => Some(query),
        });
        if let Some(query) = largest {
            query.stopped.store(true, Ordering::Relaxed);
            query.cancellation.cancel();
        }
    }

    /// Counts answers in `unsent`, and lets a finished query wait for room as long as `wait`.
    #[must_use]
    pub fn with_answers(self, unsent: Arc<Unsent>, wait: Duration) -> Self {
        Self {
            max_waiting: WaitingReads::share(unsent.most()),
            unsent,
            wait,
            ..self
        }
    }

    /// Returns the same queue, whose answers also count for a user, if there is one, and which only finds the metrics
    /// that it may use, if there is a limit.
    pub fn for_user(&self, user: Option<&Arc<Unsent>>, view: Option<&Arc<View>>) -> Cow<'_, Self> {
        if user.is_none() && view.is_none() {
            return Cow::Borrowed(self);
        }
        Cow::Owned(Self {
            user: user.cloned(),
            view: view.cloned(),
            ..self.clone()
        })
    }

    /// Returns the only metrics that the user who asks may use, if there is a limit.
    pub fn view(&self) -> Option<&View> {
        self.view.as_deref()
    }

    /// Sets what queries answer if points that they need can't be read.
    #[must_use]
    pub fn with_incomplete_answers(self, incomplete: IncompleteAnswers) -> Self {
        Self { incomplete, ..self }
    }

    /// Returns the same queue, with less time for each query. It never has more than usual.
    #[cfg_attr(not(feature = "http"), allow(dead_code))]
    pub fn within(&self, time: Duration) -> Self {
        let mut queries = self.clone();
        queries.limits.timeout = time.min(self.limits.timeout);
        queries
    }

    /// Returns the response to a query. Dropping the future stops the query.
    ///
    /// While it waits for its turn, this and the methods below count what the client asked for, and `input` bytes with
    /// the text of it.
    pub async fn answer(
        &self,
        command: QueryCommand,
        input: usize,
        answer: Answer,
    ) -> Result<Answered<String>, Refusal> {
        self.answer_with(
            command,
            input,
            TEXT_POINT_BYTES,
            move |result, started| match answer {
                Answer::Result => write_result(&result.series, &result.incomplete),
                Answer::Explanation => explain(result, started),
            },
        )
        .await
    }

    /// Runs a query, and returns what becomes of its result and of when it started. Each point of the result can
    /// take `point_bytes` in what becomes of it. Dropping the future stops the query.
    pub async fn answer_with<T: Measured + Send + 'static>(
        &self,
        command: QueryCommand,
        input: usize,
        point_bytes: u64,
        write: impl FnOnce(&QueryResult, Instant) -> T + Send + 'static,
    ) -> Result<Answered<T>, Refusal> {
        let query = validate(command)?;
        self.run(query, input, move |reader, query| {
            reader.answer(&query, point_bytes, write)
        })
        .await
    }

    /// Does the same as [`Queries::answer_with`] for a query that is only read once it is its turn, since it can take
    /// many times as much memory as its text. What `read` holds is free again after that.
    #[cfg(feature = "http")]
    pub async fn answer_later<T: Measured + Send + 'static>(
        &self,
        read: impl FnOnce() -> Result<Query, Refusal> + Send + 'static,
        point_bytes: u64,
        write: impl FnOnce(&QueryResult, Instant) -> T + Send + 'static,
    ) -> Result<Answered<T>, Refusal> {
        self.run((), 0, move |reader, ()| {
            let query = read()?;
            // It was checked when it arrived, with the same metrics. A second reading is checked again.
            if let nova_query::Selection::Matching(selector) = query.selection()
                && !reader.allows(selector.metric.as_str())
            {
                return Err(crate::users::metric_not_allowed(selector.metric.as_str()));
            }
            reader.answer(&query, point_bytes, write)
        })
        .await
    }

    /// Returns the response to `RANGE`, which has the same limits as a query. Dropping the future stops the read.
    pub async fn range(
        &self,
        series: SeriesKey,
        start: i64,
        end: i64,
        input: usize,
    ) -> Result<Answered<String>, Refusal> {
        // A mistake doesn't wait for a turn.
        if start > end {
            let error = EngineError::InvalidRange;
            return Err(Refusal::new(error.code(), error));
        }
        self.run(series, input, move |runner, series| {
            runner.range(&series, start, end)
        })
        .await
    }

    /// Returns the response to a request for a list. Dropping the future stops the work.
    pub async fn list(
        &self,
        command: ListCommand,
        input: usize,
    ) -> Result<Answered<String>, Refusal> {
        self.run(command, input, move |runner, command| {
            let ListCommand {
                listed,
                after,
                limit,
            } = command;
            let limit = runner.names(limit, DEFAULT_LIST_LIMIT);
            let (limits, cancellation) = (&runner.limits, &runner.cancellation);
            let after = after.as_deref();
            let engine = &runner.engine;
            let found = match &runner.view {
                Some(view) => {
                    let metrics = |metric: &str| view.allows(metric);
                    engine.list_of(&listed, after, limit, limits, cancellation, &metrics)
                }
                None => engine.list(&listed, after, limit, limits, cancellation),
            };
            let Names { names, has_more } =
                found.map_err(|error| Refusal::new(error.code(), error))?;
            Ok(write_list(&NameList { names, has_more }))
        })
        .await
    }

    /// Returns the response to a request for the largest names. Dropping the future stops the work.
    pub async fn top(
        &self,
        command: TopCommand,
        input: usize,
    ) -> Result<Answered<String>, Refusal> {
        self.run(command, input, move |runner, TopCommand { kind, limit }| {
            let limit = runner.names(limit, DEFAULT_TOP_LIMIT);
            let (limits, cancellation) = (&runner.limits, &runner.cancellation);
            let engine = &runner.engine;
            let found = match &runner.view {
                Some(view) => {
                    let metrics = |metric: &str| view.allows(metric);
                    engine.largest_of(&kind, limit, limits, cancellation, &metrics)
                }
                None => engine.largest(&kind, limit, limits, cancellation),
            };
            let names = found.map_err(|error| Refusal::new(error.code(), error))?;
            Ok(write_top(&kind, &names))
        })
        .await
    }

    /// Counts what a command would remove, without carrying it out. Dropping the future stops the work.
    pub async fn preview(
        &self,
        command: PreviewCommand,
        input: usize,
    ) -> Result<Answered<String>, Refusal> {
        self.run(command, input, QueryRunner::preview).await
    }

    /// Returns how much memory the database or some series use. Dropping the future stops the work.
    pub async fn memory(
        &self,
        selector: Option<Selector>,
        input: usize,
    ) -> Result<Answered<String>, Refusal> {
        self.run(selector, input, move |runner, selector| {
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

    /// Runs something that reads much data, on a thread of its own when it is its turn. Dropping the future stops
    /// its queries.
    ///
    /// The turn ends once there is room for the answer among those that wait for clients, so answers that aren't
    /// counted there are bounded by the number of queries that run at once.
    pub async fn run<A: Asked + Send + 'static, T: Measured + Send + 'static>(
        &self,
        asked: A,
        input: usize,
        work: impl FnOnce(&QueryRunner, A) -> Result<T, Refusal> + Send + 'static,
    ) -> Result<Answered<T>, Refusal> {
        let permit = self.wait_for_turn(&asked, input).await?;
        let turn = self.start();
        let work = move |runner: &QueryRunner| work(runner, asked);
        let (answer, permit) = apart(turn.runner.clone(), permit, work).await;
        self.finish(answer, &turn.stopped, permit).await
    }

    /// Runs a short read on this thread when it is its turn, without the cost of handing it to another one. It has
    /// the same turns and limits as [`Queries::run`], except that it may scan at most [`POINTS_HERE`] points here. One
    /// that needs more starts again on a thread of its own, so that it doesn't hold up others that this thread serves.
    pub async fn run_here<A: Asked + Send + 'static, T: Measured + Send + 'static>(
        &self,
        asked: A,
        input: usize,
        work: impl Fn(&QueryRunner, &A) -> Result<T, Refusal> + Send + 'static,
    ) -> Result<Answered<T>, Refusal> {
        let permit = self.wait_for_turn(&asked, input).await?;
        let turn = self.start();
        let work = move |runner: &QueryRunner| work(runner, &asked);
        let mut here = turn.runner.clone();
        here.limits.max_points_scanned = here.limits.max_points_scanned.min(POINTS_HERE);
        let answer = {
            let _running = here.monitor.metrics.queries_running.enter();
            work(&here)
        };
        let is_longer = matches!(&answer, Err(refusal) if refusal.code == SCAN_LIMIT);
        if is_longer && here.limits.max_points_scanned < turn.runner.limits.max_points_scanned {
            let (answer, permit) = apart(turn.runner.clone(), permit, work).await;
            return self.finish(answer, &turn.stopped, permit).await;
        }
        self.finish(answer, &turn.stopped, permit).await
    }

    /// Waits for a turn to run a query. The turns are never closed, so a permit is always given.
    /// Whoever has to wait is counted until then, or refused if there is no room.
    async fn wait_for_turn(&self, asked: &impl Asked, input: usize) -> Result<Permit, Refusal> {
        // A free turn is taken without a clock or a timer. When others wait, none is free.
        if let Ok(permit) = Arc::clone(&self.permits).try_acquire_owned() {
            self.monitor.metrics.query_wait.record(Duration::ZERO);
            return Ok(Some(permit));
        }
        let monitor = &self.monitor;
        let limit = monitor.pressure.shared_bytes(self.max_waiting);
        let _waits = monitor
            .waiting_reads
            .enter(asked.heap_bytes() + input, limit)?;
        let arrived = Instant::now();
        let waiting = Arc::clone(&self.permits).acquire_owned();
        let permit = timeout(self.limits.timeout, waiting).await;
        self.monitor.metrics.query_wait.record(arrived.elapsed());
        permit
            .map_err(|_| {
                let message = format!(
                    "query waited for more than {:?} for others to finish",
                    self.limits.timeout
                );
                Refusal::new("DEADLINE_EXCEEDED", message)
            })
            .map(Result::ok)
    }

    /// Notes a query that starts, so that it can be stopped while memory is short.
    fn start(&self) -> Turn<'_> {
        let cancellation = CancelOnDrop(Cancellation::new());
        let stopped = Arc::new(AtomicBool::new(false));
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Running {
                id,
                cancellation: cancellation.0.clone(),
                stopped: Arc::clone(&stopped),
            });
        let runner = QueryRunner {
            engine: Arc::clone(&self.engine),
            limits: self.monitor.pressure.query_limits(self.limits),
            cancellation: cancellation.0.clone(),
            monitor: Arc::clone(&self.monitor),
            incomplete: self.incomplete,
            view: self.view.clone(),
        };
        Turn {
            runner,
            stopped,
            _cancellation: cancellation,
            _ran: Ran {
                running: &self.running,
                id,
            },
        }
    }

    /// Ends the turn of a query once there is room for its answer.
    async fn finish<T: Measured>(
        &self,
        answer: Result<T, Refusal>,
        stopped: &AtomicBool,
        permit: Permit,
    ) -> Result<Answered<T>, Refusal> {
        if stopped.load(Ordering::Relaxed) {
            return Err(Refusal::new("MEMORY_LIMIT", STOPPED));
        }
        let answer = answer?;
        let (user, bytes) = (self.user.as_ref(), answer.answer_bytes());
        let room = self.unsent.hold_for(user, bytes, self.wait).await;
        drop(permit);
        let Some(room) = room else {
            return Err(Refusal::new("MEMORY_LIMIT", NO_ROOM));
        };
        Ok(Answered { answer, room })
    }
}

/// How many points a read may scan on the thread of its client's connection, which takes about a millisecond at
/// most. Reads of one series rarely need more.
pub const POINTS_HERE: u64 = 100_000;

/// The code of the refusal of a query that would scan too many points.
const SCAN_LIMIT: &str = QueryError::ScanLimit(0).code();

/// A turn to run a query.
type Permit = Option<OwnedSemaphorePermit>;

/// A query that runs. It is forgotten and stopped when this is dropped.
struct Turn<'a> {
    runner: QueryRunner,
    stopped: Arc<AtomicBool>,
    _cancellation: CancelOnDrop,
    _ran: Ran<'a>,
}

/// Runs a query on a thread of its own, which the permit is kept for.
async fn apart<T: Send + 'static>(
    runner: QueryRunner,
    permit: Permit,
    work: impl FnOnce(&QueryRunner) -> Result<T, Refusal> + Send + 'static,
) -> (Result<T, Refusal>, Permit) {
    let response = task::spawn_blocking(move || {
        // The permit also covers formatting, while there are two copies of the result.
        let _running = runner.monitor.metrics.queries_running.enter();
        (work(&runner), permit)
    });
    response
        .await
        .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
}

/// Runs queries on the thread it is used on.
#[derive(Clone)]
pub struct QueryRunner {
    pub engine: SharedEngine,
    pub limits: Limits,
    pub cancellation: Cancellation,
    monitor: Arc<Monitor>,
    incomplete: IncompleteAnswers,
    /// The only metrics that the user who asks may use, if there is a limit.
    pub view: Option<Arc<View>>,
}

impl QueryRunner {
    /// Returns whether the user who asks may use a metric.
    pub fn allows(&self, metric: &str) -> bool {
        self.view.as_ref().is_none_or(|view| view.allows(metric))
    }

    /// Runs a query, and returns what becomes of its result. See [`Queries::answer_with`].
    fn answer<T>(
        &self,
        query: &Query,
        point_bytes: u64,
        write: impl FnOnce(&QueryResult, Instant) -> T,
    ) -> Result<T, Refusal> {
        let started = Instant::now();
        let result = self.query(query)?;
        self.check_answer(&result, point_bytes)?;
        Ok(write(&result, started))
    }

    /// Reads the points of one series from `start` to `end` and returns the response to `RANGE`.
    fn range(&self, series: &SeriesKey, start: i64, end: i64) -> Result<String, Refusal> {
        let refuse = |error: QueryError| Refusal::new(error.code(), error);
        let max_points = self.limits.max_result_points;
        let read = self.engine.start_range(series, start, end);
        let read = read.map_err(|error| Refusal::new(error.code(), error))?;
        let points = read.finish_at_most(usize::try_from(max_points).unwrap_or(usize::MAX));
        let points = points.map_err(|error| Refusal::new(error.code(), error))?;
        let RangePoints { points, incomplete } =
            points.ok_or_else(|| refuse(QueryError::ResultLimit(max_points)))?;
        self.check_incomplete(&incomplete)?;
        // Values are written in full, so a point can take hundreds of bytes. They are counted as they are written.
        let max_bytes = self.limits.max_memory_bytes;
        let result_bytes = (points.len() as u64).saturating_mul(RESULT_POINT_BYTES);
        let capacity = points
            .len()
            .saturating_mul(24)
            .min(usize::try_from(max_bytes).unwrap_or(0));
        // So that a read of one series isn't stopped first while memory is short, when others hold more.
        self.cancellation
            .show_memory(result_bytes.saturating_add(capacity as u64));
        let mut answer = String::with_capacity(capacity + 32);
        let _ = write!(answer, "POINTS {}", points.len());
        for (number, Point { timestamp, value }) in points.iter().enumerate() {
            let separator = if number == 0 { ' ' } else { ';' };
            let _ = write!(answer, "{separator}{timestamp} {value}");
            if result_bytes.saturating_add(answer.len() as u64) > max_bytes {
                return Err(refuse(QueryError::MemoryLimit(max_bytes)));
            }
        }
        if points.is_empty() {
            answer.push(' ');
        }
        Ok(answer)
    }

    /// Counts what a command would remove, and returns the answer to `EXPLAIN` before it.
    fn preview(&self, command: PreviewCommand) -> Result<String, Refusal> {
        let (engine, limits, cancellation) = (&self.engine, &self.limits, &self.cancellation);
        let Preview {
            series,
            points,
            segments,
            bytes,
            returning_points,
            rollups,
            periods_removed,
            periods_recalculated,
            blocks_lost,
        } = match command {
            PreviewCommand::Delete(DeleteCommand { target, start, end }) => match target {
                DeleteTarget::Series(series) => {
                    engine.preview_delete_series(series, start, end, limits, cancellation)
                }
                DeleteTarget::Matching(selector) => {
                    engine.preview_delete_matching(selector, start, end, limits, cancellation)
                }
            },
            PreviewCommand::SetRetention {
                selector,
                retention,
            } => engine.preview_set_retention(selector, retention, limits, cancellation),
            PreviewCommand::RemoveRetention { selector } => engine
                .preview_remove_retention(selector, limits, cancellation)?
                .ok_or_else(unknown_rule)
                .map(Ok)?,
            PreviewCommand::Merge => {
                let MergePreview {
                    merges,
                    segments,
                    points,
                    bytes,
                } = engine.preview_merge();
                return Ok(format!(
                    "EXPLAIN merges={merges} segments={segments} points={points} bytes={bytes}"
                ));
            }
        }?;
        Ok(format!(
            "EXPLAIN series={series} points={points} segments={segments} bytes={bytes} \
             returning_points={returning_points} rollups={rollups} blocks_lost={blocks_lost} \
             periods_removed={periods_removed} periods_recalculated={periods_recalculated}"
        ))
    }

    /// Returns how many names to answer with at most.
    fn names(&self, asked: Option<NonZeroUsize>, default: usize) -> usize {
        let limit = asked.map_or(default, NonZeroUsize::get);
        limit.min(self.limits.max_series.max(1))
    }

    /// Refuses a result if it would take more memory than a query may, together with its answer, in which each
    /// point takes `point_bytes`.
    pub fn check_answer(&self, result: &QueryResult, point_bytes: u64) -> Result<(), Refusal> {
        let points: u64 = result
            .series
            .iter()
            .map(|series| series.points.len() as u64)
            .sum();
        let names: u64 = (result.series.iter())
            .map(|series| series.key.to_string().len() as u64 + SERIES_BYTES)
            .sum();
        let answer = points.saturating_mul(point_bytes).saturating_add(names);
        let max_bytes = self.limits.max_memory_bytes;
        if result.explain.peak_memory_bytes.saturating_add(answer) > max_bytes {
            let error = QueryError::MemoryLimit(max_bytes);
            return Err(Refusal::new(error.code(), error));
        }
        Ok(())
    }

    pub fn query(&self, query: &Query) -> Result<QueryResult, Refusal> {
        let result = self.engine.query(query, &self.limits, &self.cancellation);
        let result = result.map_err(|error| Refusal::new(error.code(), error))?;
        self.count_scanned(result.explain.points_scanned);
        self.check_incomplete(&result.incomplete)?;
        Ok(result)
    }

    /// Counts an answer that lacks points, and refuses it if the setting says so.
    pub fn check_incomplete(&self, incomplete: &[Incomplete]) -> Result<(), Refusal> {
        let Some(first) = incomplete.first() else {
            return Ok(());
        };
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
        Ok(())
    }

    /// Does what [`QueryRunner::check_incomplete`] does for a search that didn't name its metrics. It may also lack
    /// series that nobody knows, because a segment that had them can't be read.
    pub fn check_found(
        &self,
        incomplete: &[Incomplete],
        lacks_series: bool,
    ) -> Result<(), Refusal> {
        if !incomplete.is_empty() || !lacks_series {
            return self.check_incomplete(incomplete);
        }
        self.monitor.metrics.incomplete_answers.add(1);
        if self.incomplete == IncompleteAnswers::Refuse {
            let message = "a segment can't be read, so series may be missing, and answers aren't given without them";
            return Err(Refusal::new("INCOMPLETE", message));
        }
        Ok(())
    }

    /// Counts the points that a successful query read.
    pub fn count_scanned(&self, points: u64) {
        self.monitor.metrics.query_points_scanned.add(points);
    }
}

/// Returns the query that a command asks for.
pub fn validate(command: QueryCommand) -> Result<Query, Refusal> {
    let query = TimeRange::new(command.start, command.end)
        .and_then(|range| Query::new(command.selector, range, command.operation));
    query.map_err(|error| Refusal::new(error.code(), error))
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
        sync::{Arc, Mutex},
        thread,
        time::{Duration, Instant},
    };

    use nova_engine::{Engine, EngineLimits, MemoryLimits, PreparedWrite};
    use nova_protocol::{Command, QueryCommand, parse, parse_result};
    use nova_query::{Cancellation, Limits, QueryResult};
    use nova_storage::Segment;
    use nova_types::{Point, SeriesKey};
    use tempfile::{TempDir, tempdir};
    use tokio::{
        task,
        time::{sleep, timeout},
    };

    use std::sync::Barrier;

    use super::{
        Answer, IncompleteAnswers, NO_ROOM, POINTS_HERE, Queries, QueryRunner, Running, STOPPED,
        SharedEngine, Unsent, validate,
    };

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
            let answer = queries.answer(command("QUERY cpu 0 1"), 0, Answer::Result);
            let answer = answer.await;
            answer.map_or_else(|refusal| refusal.to_string(), |answered| answered.answer)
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

    /// Returns the memory that a query holds when it is done.
    fn held_by(engine: &SharedEngine, query: &str) -> u64 {
        let runner = QueryRunner {
            engine: Arc::clone(engine),
            limits: Limits::default(),
            cancellation: Cancellation::new(),
            monitor: Arc::default(),
            incomplete: IncompleteAnswers::Answer,
            view: None,
        };
        runner.query(&validate(command(query)).unwrap()).unwrap();
        runner.cancellation.memory_bytes()
    }

    fn with_points(count: i64) -> (TempDir, SharedEngine) {
        let directory = tempdir().unwrap();
        let engine = Engine::open(directory.path()).unwrap();
        let cpu: SeriesKey = "cpu".parse().unwrap();
        let batches = (0..(count + 499) / 500).map(|batch| {
            let times = batch * 500..((batch + 1) * 500).min(count);
            PreparedWrite::batch(times.map(|time| (cpu.clone(), Point::new(time, 1.5)))).unwrap()
        });
        engine.commit(batches.collect()).unwrap();
        (directory, Arc::new(engine))
    }

    /// A short read runs on the thread it is asked on. One that scans more points starts again on a thread of its
    /// own, and answers the same.
    #[tokio::test]
    async fn only_short_reads_run_here() {
        let count = i64::try_from(POINTS_HERE).unwrap() * 2;
        let (_directory, engine) = with_points(count);
        let queries = Queries::new(engine, 1, Limits::default(), Arc::default());
        let here = thread::current().id();
        let read = async |end: i64| {
            let threads = Arc::new(Mutex::new(Vec::new()));
            let tried = Arc::clone(&threads);
            let answer = queries.run_here((), 0, move |runner, ()| {
                tried.lock().unwrap().push(thread::current().id());
                let query = validate(command(&format!("QUERY cpu 0 {end}"))).unwrap();
                let result = runner.query(&query)?;
                Ok(result.series[0].points.len().to_string())
            });
            let answer = answer.await.unwrap().answer;
            let threads = threads.lock().unwrap().clone();
            (answer, threads)
        };

        let (answer, threads) = read(999).await;
        assert_eq!((answer.as_str(), threads), ("1000", vec![here]));
        let (answer, threads) = read(count).await;
        assert_eq!(answer, count.to_string());
        assert_eq!(threads.len(), 2);
        assert_eq!(threads[0], here);
        assert_ne!(threads[1], here);
    }

    /// Each value is written so that it reads back the same, however small, large, or odd it is.
    #[tokio::test]
    async fn a_range_writes_every_value_exactly() {
        let directory = tempdir().unwrap();
        let engine = Engine::open(directory.path()).unwrap();
        let values = [-0.0, 1e300, f64::NAN, 0.1 + 0.2, -5e-324];
        let points = values
            .iter()
            .zip(-2..)
            .map(|(&value, time)| ("cpu".parse().unwrap(), Point::new(time, value)));
        engine
            .commit(vec![PreparedWrite::batch(points).unwrap()])
            .unwrap();
        let queries = Queries::new(Arc::new(engine), 1, Limits::default(), Arc::default());
        let answer = queries
            .range("cpu".parse().unwrap(), i64::MIN, i64::MAX, 0)
            .await;
        assert_eq!(
            answer.unwrap().answer,
            // Very large and very small values are written with all their digits.
            format!(
                "POINTS 5 -2 -0;-1 {};0 NaN;1 0.30000000000000004;2 {}",
                1e300, -5e-324
            )
        );
    }

    #[tokio::test]
    async fn a_range_has_the_limits_of_a_query() {
        let (_directory, engine) = with_points(10);
        let limits = |max_result_points, max_memory_bytes| Limits {
            max_result_points,
            max_memory_bytes,
            ..Limits::default()
        };
        let range = async |limits, start| {
            let queries = Queries::new(Arc::clone(&engine), 1, limits, Arc::default());
            let answer = queries.range("cpu".parse().unwrap(), start, 99, 0).await;
            answer.map_or_else(|refusal| refusal.to_string(), |answered| answered.answer)
        };
        assert_eq!(
            range(limits(10, 1024), 7).await,
            "POINTS 3 7 1.5;8 1.5;9 1.5"
        );
        assert_eq!(range(limits(10, 1024), 50).await, "POINTS 0 ");
        assert_eq!(
            range(limits(9, 1024), 0).await,
            "ERR RESULT_LIMIT query returns more than the maximum of 9 points"
        );
        // 16 bytes for each point, and the 69 of the answer.
        assert!(
            range(limits(10, 160 + 69), 0)
                .await
                .starts_with("POINTS 10 0 1.5;1 1.5;")
        );
        assert!(
            range(limits(10, 160 + 68), 0)
                .await
                .starts_with("ERR MEMORY_LIMIT")
        );
    }

    #[tokio::test]
    async fn the_answer_of_a_query_counts_against_its_memory() {
        let (_directory, engine) = with_points(1000);
        let answer = async |max_memory_bytes, point_bytes| {
            let limits = Limits {
                max_memory_bytes,
                ..Limits::default()
            };
            let queries = Queries::new(Arc::clone(&engine), 1, limits, Arc::default());
            let query = command("QUERY cpu 0 99999");
            let peak = |result: &QueryResult, _| result.explain.peak_memory_bytes.to_string();
            let answer = queries.answer_with(query, 0, point_bytes, peak).await;
            answer.map_or_else(
                |refusal| refusal.code.to_owned(),
                |answered| answered.answer,
            )
        };
        let peak: u64 = answer(1 << 20, 0).await.parse().unwrap();
        assert_eq!(answer(peak + 999, 0).await, peak.to_string());
        // The result fits, but not its answer with it.
        assert_eq!(answer(peak + 999, 1).await, "MEMORY_LIMIT");
    }

    #[tokio::test]
    async fn a_finished_query_waits_for_room_for_its_answer() {
        let (_directory, engine) = with_points(20_000);
        let unsent = Arc::new(Unsent::new(1 << 20));
        let queries = Queries::new(engine, 1, Limits::default(), Arc::default())
            .with_answers(Arc::clone(&unsent), Duration::from_millis(50));
        let range = async || {
            let answer = queries.range("cpu".parse().unwrap(), 0, 99_999, 0).await;
            answer.map(|answered| answered.answer.len())
        };
        let bytes = range().await.unwrap();
        assert!(bytes > 128 * 1024, "{bytes}");

        // Others take all room, and the turn to go on without. The first 64 KiB of an answer are free.
        let room = unsent
            .hold((1 << 20) + (64 << 10), Duration::ZERO)
            .await
            .unwrap();
        let turn = unsent.hold(1 << 20, Duration::from_secs(1)).await.unwrap();
        let refusal = range().await.unwrap_err();
        assert_eq!((refusal.code, &*refusal.message), ("MEMORY_LIMIT", NO_ROOM));
        // Its turn ended, so the next query can run.
        assert_eq!(queries.permits.available_permits(), 1);
        drop(turn);
        assert_eq!(range().await.unwrap(), bytes);
        drop(room);
    }

    #[tokio::test]
    async fn fewer_queries_run_while_memory_is_short() {
        let (_directory, engine) = with_points(10);
        let queries = Queries::new(engine, 4, Limits::default(), Arc::default());
        let available = || queries.permits.available_permits();
        queries.set_concurrency(1);
        queries.keep_concurrency();
        assert_eq!(available(), 2);
        let running = Arc::clone(&queries.permits)
            .acquire_many_owned(2)
            .await
            .unwrap();
        queries.set_concurrency(2);
        queries.keep_concurrency();
        assert_eq!(available(), 0);
        // Those that run finish, and then their turns are taken away.
        drop(running);
        queries.keep_concurrency();
        assert_eq!(available(), 1);
        queries.set_concurrency(0);
        assert_eq!(available(), 4);
    }

    #[tokio::test]
    async fn the_largest_query_can_be_stopped() {
        let (_directory, engine) = with_points(1000);
        let held = held_by(&engine, "QUERY cpu 0 99999");
        // So that the query holds more than a quarter of what it may.
        let limits = Limits {
            max_memory_bytes: 2 * held,
            ..Limits::default()
        };
        let queries = Queries::new(engine, 2, limits, Arc::default());
        let (started, release) = (Arc::new(Barrier::new(2)), Arc::new(Barrier::new(2)));
        let running = {
            let (queries, started, release) =
                (queries.clone(), Arc::clone(&started), Arc::clone(&release));
            task::spawn(async move {
                let stop = move |runner: &QueryRunner| {
                    let query = validate(command("QUERY cpu 0 99999")).unwrap();
                    let answer = runner.query(&query).map(|_| String::new());
                    started.wait();
                    release.wait();
                    answer
                };
                queries
                    .run((), 0, move |runner, ()| stop(runner))
                    .await
                    .map(|_| ())
            })
        };
        task::spawn_blocking(move || started.wait()).await.unwrap();
        queries.stop_largest();
        release.wait();
        let refusal = running.await.unwrap().unwrap_err();
        assert_eq!((refusal.code, &*refusal.message), ("MEMORY_LIMIT", STOPPED));
        assert!(queries.running.lock().unwrap().is_empty());
    }

    #[test]
    fn the_query_that_holds_the_most_is_stopped_first() {
        let (_directory, engine) = with_points(1000);
        let limits = Limits {
            max_memory_bytes: 2 * held_by(&engine, "QUERY cpu 0 999"),
            ..Limits::default()
        };
        let queries = Queries::new(Arc::clone(&engine), 4, limits, Arc::default());
        // Each holds its result at the end, so the one with more points holds more.
        let ran = |end: i64| {
            let runner = QueryRunner {
                engine: Arc::clone(&engine),
                limits: Limits::default(),
                cancellation: Cancellation::new(),
                monitor: Arc::default(),
                incomplete: IncompleteAnswers::Answer,
                view: None,
            };
            let query = validate(command(&format!("QUERY cpu 0 {end}"))).unwrap();
            runner.query(&query).unwrap();
            runner.cancellation
        };
        let (small, large, smaller) = (ran(9), ran(999), ran(0));
        assert!(large.memory_bytes() > small.memory_bytes());
        for (id, cancellation) in [&small, &large, &smaller].into_iter().enumerate() {
            queries.running.lock().unwrap().push(Running {
                id: id as u64,
                cancellation: cancellation.clone(),
                stopped: Arc::default(),
            });
        }
        queries.stop_largest();
        let cancelled = [&small, &large, &smaller].map(Cancellation::is_cancelled);
        assert_eq!(cancelled, [false, true, false]);
        // The others hold too little to be stopped: they would free little, and their clients would get nothing.
        queries.stop_largest();
        let cancelled = [&small, &large, &smaller].map(Cancellation::is_cancelled);
        assert_eq!(cancelled, [false, true, false]);
    }

    #[test]
    fn a_read_of_one_series_shows_what_it_holds() {
        let (_directory, engine) = with_points(1000);
        let limits = Limits {
            max_memory_bytes: 64 * 1024,
            ..Limits::default()
        };
        let queries = Queries::new(Arc::clone(&engine), 4, limits, Arc::default());
        let runner = |cancellation: &Cancellation| QueryRunner {
            engine: Arc::clone(&engine),
            limits: Limits::default(),
            cancellation: cancellation.clone(),
            monitor: Arc::default(),
            incomplete: IncompleteAnswers::Answer,
            view: None,
        };
        let (range, query) = (Cancellation::new(), Cancellation::new());
        let cpu: SeriesKey = "cpu".parse().unwrap();
        let answer = runner(&range).range(&cpu, 0, 999).unwrap();
        assert!(answer.starts_with("POINTS 1000 "));
        let few = validate(command("QUERY cpu 0 9")).unwrap();
        runner(&query).query(&few).unwrap();
        assert!(range.memory_bytes() > query.memory_bytes());
        // So the read is stopped first, not the query that started before it and holds less.
        for (id, cancellation) in [&query, &range].into_iter().enumerate() {
            queries.running.lock().unwrap().push(Running {
                id: id as u64,
                cancellation: cancellation.clone(),
                stopped: Arc::default(),
            });
        }
        queries.stop_largest();
        assert_eq!([query.is_cancelled(), range.is_cancelled()], [false, true]);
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
        // Enough points that the query takes many times longer than stopping it, also on a busy machine.
        let writes = (0..4_000).map(|batch| {
            let times = batch * 600..(batch + 1) * 600;
            PreparedWrite::batch(times.map(|time| (cpu.clone(), Point::new(time, 1.0)))).unwrap()
        });
        engine.commit(writes.collect()).unwrap();

        let queries = Queries::new(engine, 1, Limits::default(), Arc::default());
        let query = command("QUERY cpu 0 600000 AVG EVERY 1000");
        let started = Instant::now();
        let explained = queries.answer(query.clone(), 0, Answer::Explanation).await;
        assert!(explained.is_ok());
        let full = started.elapsed();

        let running = {
            let queries = queries.clone();
            task::spawn(async move { queries.answer(query, 0, Answer::Result).await })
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

    /// Returns an engine without a segment and the copy of its index, the only one that had `mem{host="a"}`.
    pub(crate) async fn with_lost_segment() -> (TempDir, Arc<Engine>) {
        let directory = tempdir().unwrap();
        let limits = EngineLimits {
            memory: MemoryLimits {
                segment_points: 100,
                ..MemoryLimits::default()
            },
            ..EngineLimits::default()
        };
        let engine = Engine::open_with_limits(directory.path(), limits).unwrap();
        let mem: SeriesKey = r#"mem{host="a"}"#.parse().unwrap();
        let points = (0..100).map(|time| (mem.clone(), Point::new(time, 1.0)));
        engine
            .commit(vec![PreparedWrite::batch(points).unwrap()])
            .unwrap();
        while engine.disk_segment_count() == 0 {
            sleep(Duration::from_millis(1)).await;
        }
        drop(engine);
        for file in std::fs::read_dir(directory.path().join("segments")).unwrap() {
            let path = file.unwrap().path();
            let extension = path.extension().and_then(|extension| extension.to_str());
            if matches!(extension, Some("seg" | "index")) {
                std::fs::remove_file(path).unwrap();
            }
        }
        let engine = Engine::open_with_limits(directory.path(), limits).unwrap();
        (directory, Arc::new(engine))
    }

    #[tokio::test]
    async fn answers_say_which_points_they_lack() {
        let (_directory, engine) = with_damaged_block(0).await;
        let cpu: SeriesKey = "cpu".parse().unwrap();
        let queries = Queries::new(engine, 1, Limits::default(), Arc::default());
        let query = || command("QUERY cpu 0 1000");
        let answer = queries
            .answer(query(), 0, Answer::Result)
            .await
            .unwrap()
            .answer;
        let parsed = parse_result(&answer).unwrap();
        let [missing] = &parsed.incomplete[..] else {
            panic!("{answer}");
        };
        assert_eq!(missing.series, cpu);
        let explained = queries
            .answer(query(), 0, Answer::Explanation)
            .await
            .unwrap()
            .answer;
        assert!(explained.contains(" chunks_lost=1 "), "{explained}");
        let refusing = queries
            .clone()
            .with_incomplete_answers(IncompleteAnswers::Refuse);
        let Err(refusal) = refusing.answer(query(), 0, Answer::Result).await else {
            panic!("an incomplete answer");
        };
        assert_eq!(refusal.code, "INCOMPLETE");
        assert_eq!(queries.monitor.metrics.incomplete_answers.get(), 3);
    }

    #[tokio::test]
    async fn the_newest_points_say_that_newer_ones_are_missing() {
        let (_directory, engine) = with_damaged_block(1).await;
        let queries = Queries::new(engine, 1, Limits::default(), Arc::default());
        let answer = queries
            .answer(command("QUERY cpu 0 1000 LAST 2"), 0, Answer::Result)
            .await
            .unwrap()
            .answer;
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
        let refused = refusing.answer(command("QUERY cpu 0 1000 LAST 2"), 0, Answer::Result);
        let Err(refusal) = refused.await else {
            panic!("an incomplete answer");
        };
        assert_eq!(refusal.code, "INCOMPLETE");
    }
}
