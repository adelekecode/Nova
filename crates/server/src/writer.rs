//! Group commit: one task makes every client's writes durable, sharing each synchronization.
//!
//! Synchronizing the log costs about the same however much it covers. Writes that arrive while one
//! synchronization is running therefore wait in a queue and are all committed by the next. The
//! writer never waits for more writes to arrive, so grouping adds no delay of its own: a write
//! waits for at most the group in progress and then its own, unless the queue holds more than one
//! full group.
//!
//! With [`Durability::Always`], every write is a group of its own.
//!
//! With [`Durability::Fast`], a request that arrives while no other write is waiting or being stored doesn't need
//! the writer. Its connection stores it at once, if the engine can do that without waiting, which saves waking the
//! writer and being woken by it. Under load, writes still queue and form groups.

use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use nova_engine::{DirectCommit, Durability, EngineError, PackedWrite, PreparedWrite};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot},
    task::{self, JoinHandle},
};

use crate::{Monitor, SharedEngine, logins::Origin, new_series::NewSeries};

/// Most writes committed together. Each takes at most about 32 KiB in the log, so this also bounds
/// the log space one group uses. Connections wait for queue space beyond it.
const MAX_GROUP_WRITES: usize = 1024;

/// Most memory that the writes in the queue and those being stored take, in units of [`MEMORY_UNIT`] bytes.
/// Connections wait for it. Ordinary writes need far less, even if the queue is full.
const MAX_QUEUED_UNITS: u32 = 64 * 1024;
const MEMORY_UNIT: usize = 1024;

/// What the writer is asked to do.
enum Queued {
    Write(QueuedWrite),
    /// Start a new log if memory or the log is full. A write that didn't need the writer can leave them so.
    Chore,
}

struct QueuedWrite {
    write: PreparedWrite,
    payment: Payment,
    /// Its part of the memory, until it is stored.
    memory: Option<OwnedSemaphorePermit>,
    reply: oneshot::Sender<Result<(), CommitError>>,
}

/// Series that were taken from the budget of an address, because a write could create them.
#[derive(Clone, Copy)]
pub struct Payment {
    pub origin: Origin,
    pub series: usize,
}

/// The writes of one request, in order.
///
/// Names with many short labels take far more memory than the client sent. So if a request has to wait without a
/// part of the memory for writes, it is packed until it has one.
#[derive(Debug)]
pub enum Parts {
    Ready(Vec<PreparedWrite>),
    Packed(Vec<PackedWrite>),
}

impl Parts {
    pub fn pack(self) -> Self {
        match self {
            Self::Ready(writes) => {
                Self::Packed(writes.into_iter().map(PreparedWrite::pack).collect())
            }
            packed @ Self::Packed(_) => packed,
        }
    }

    pub fn unpack(self) -> Result<Vec<PreparedWrite>, CommitError> {
        match self {
            Self::Ready(writes) => Ok(writes),
            Self::Packed(writes) => {
                let writes = writes.into_iter().map(PackedWrite::unpack);
                writes.collect::<Result<_, _>>().map_err(CommitError::from)
            }
        }
    }

    pub const fn len(&self) -> usize {
        match self {
            Self::Ready(writes) => writes.len(),
            Self::Packed(writes) => writes.len(),
        }
    }

    /// Estimates the memory that they take as they are, in bytes.
    pub fn memory_bytes(&self) -> usize {
        match self {
            Self::Ready(writes) => writes.iter().map(PreparedWrite::memory_bytes).sum(),
            Self::Packed(writes) => writes.iter().map(PackedWrite::memory_bytes).sum(),
        }
    }

    /// Returns what each needs of the memory for writes while it is stored.
    fn units(&self) -> Vec<u32> {
        let units = |bytes: usize| u32::try_from(bytes.div_ceil(MEMORY_UNIT)).unwrap_or(u32::MAX);
        match self {
            Self::Ready(writes) => {
                let bytes = writes.iter().map(PreparedWrite::memory_bytes);
                bytes.map(units).collect()
            }
            Self::Packed(writes) => {
                let bytes = writes.iter().map(PackedWrite::prepared_bytes);
                bytes.map(units).collect()
            }
        }
    }
}

/// A handle for submitting writes. The writer stops once every handle is dropped.
#[derive(Clone)]
pub struct WriteQueue {
    sender: mpsc::Sender<Queued>,
    memory: Arc<Semaphore>,
    /// How much there is of it in all.
    max_units: u32,
    flow: Arc<Flow>,
    /// Only with [`Durability::Fast`].
    direct: Option<Arc<Direct>>,
}

/// What the writer and the connections that store writes themselves share.
#[derive(Default)]
struct Flow {
    /// Writes that were submitted and haven't been answered yet. Only a request that finds none may be stored without
    /// the writer, so that writes still take effect in the order in which [`WriteQueue::submit`] returned.
    in_flight: AtomicUsize,
    /// Set when storing a write failed halfway, so that memory may not match the log. Every later write is refused.
    stopped: AtomicBool,
}

/// Stores a write at once, or gives it back unchanged if that would have to wait, as
/// [`Engine::try_commit`](nova_engine::Engine::try_commit) does.
pub type TryCommit =
    Box<dyn Fn(PreparedWrite) -> Result<DirectCommit, PreparedWrite> + Send + Sync>;

/// Stores the writes of requests that arrive while no other write is waiting.
struct Direct {
    try_commit: TryCommit,
    new_series: Arc<NewSeries>,
    monitor: Arc<Monitor>,
}

/// Holds the count of writes in flight up for a request, until it is dropped.
struct InFlight<'a>(&'a Flow);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Stops all writes if storing one ends halfway, as when the writer stops.
struct Halfway<'a> {
    flow: &'a Flow,
    monitor: &'a Monitor,
    is_finished: bool,
}

impl Halfway<'_> {
    fn finished(mut self) {
        self.is_finished = true;
    }
}

impl Drop for Halfway<'_> {
    fn drop(&mut self) {
        if !self.is_finished {
            self.flow.stopped.store(true, Ordering::Release);
            self.monitor.report_writer_stopped();
        }
    }
}

/// Why a write was not committed.
#[derive(Clone, Debug)]
pub enum CommitError {
    /// The write was refused, or the group containing it failed. Either way it was not kept.
    Failed(Arc<EngineError>),
    /// The writer stopped before reporting a result.
    Stopped,
}

impl CommitError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Failed(error) => error.code(),
            Self::Stopped => "IO",
        }
    }
}

impl From<EngineError> for CommitError {
    fn from(error: EngineError) -> Self {
        Self::Failed(Arc::new(error))
    }
}

impl fmt::Display for CommitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failed(error) => error.fmt(formatter),
            Self::Stopped => formatter.write_str("the server stopped accepting writes"),
        }
    }
}

impl WriteQueue {
    /// Starts the writer on a thread where blocking on the disk doesn't hold up connections.
    pub fn start(
        engine: SharedEngine,
        monitor: Arc<Monitor>,
        new_series: Arc<NewSeries>,
    ) -> (Self, JoinHandle<()>) {
        let direct = Arc::clone(&engine);
        let try_commit: TryCommit = Box::new(move |write| direct.try_commit(write));
        Self::start_with(engine, monitor, new_series, Some(try_commit))
    }

    /// Does the same as [`WriteQueue::start`]. With [`Durability::Fast`], a request that arrives alone is stored
    /// with `try_commit` if that doesn't have to wait.
    fn start_with(
        engine: SharedEngine,
        monitor: Arc<Monitor>,
        new_series: Arc<NewSeries>,
        try_commit: Option<TryCommit>,
    ) -> (Self, JoinHandle<()>) {
        let (sender, receiver) = mpsc::channel(MAX_GROUP_WRITES);
        let max_units = max_units(engine.limits().memory.total_bytes);
        let durability = engine.durability();
        let max_writes = match durability {
            Durability::Always => 1,
            Durability::Group | Durability::Fast => MAX_GROUP_WRITES,
        };
        let direct = try_commit
            .filter(|_| durability == Durability::Fast)
            .map(|try_commit| {
                Arc::new(Direct {
                    try_commit,
                    new_series: Arc::clone(&new_series),
                    monitor: Arc::clone(&monitor),
                })
            });
        let flow = Arc::new(Flow::default());
        let writer_flow = Arc::clone(&flow);
        let writer = task::spawn_blocking(move || {
            // Also when a panic ends it. Every later write is then refused.
            let _stopped = ReportStopped(&monitor);
            commit_groups(receiver, max_writes, &new_series, &writer_flow, |writes| {
                engine.commit(writes)
            });
        });
        let queue = Self::new(sender, max_units, flow, direct);
        (queue, writer)
    }

    fn new(
        sender: mpsc::Sender<Queued>,
        max_units: u32,
        flow: Arc<Flow>,
        direct: Option<Arc<Direct>>,
    ) -> Self {
        Self {
            sender,
            memory: Arc::new(Semaphore::new(max_units as usize)),
            max_units,
            flow,
            direct,
        }
    }

    /// Queues the writes of a request, and returns what became of each. Writes take effect in the order in which
    /// this returned.
    pub async fn submit(
        &self,
        parts: Parts,
        payments: Vec<Payment>,
    ) -> Vec<Result<Commit, CommitError>> {
        let units = parts.units();
        if self.flow.stopped.load(Ordering::Acquire) {
            return units.iter().map(|_| Err(CommitError::Stopped)).collect();
        }
        let all = units.iter().copied().fold(0, u32::saturating_add);
        // A request that takes more than there is has to wait until it is alone.
        let all = all.min(self.max_units);
        let memory = Arc::clone(&self.memory).try_acquire_many_owned(all);
        let is_at_once = memory.is_ok();
        let (parts, memory) = if let Ok(memory) = memory {
            (parts, Ok(memory))
        } else {
            let parts = parts.pack();
            let memory = Arc::clone(&self.memory).acquire_many_owned(all).await;
            (parts, memory.map_err(|_| CommitError::Stopped))
        };
        let ready = memory.and_then(|memory| Ok((parts.unpack()?, memory)));
        let (mut writes, mut memory) = match ready {
            Ok(ready) => ready,
            Err(error) => return units.iter().map(|_| Err(error.clone())).collect(),
        };
        // Held until the write is queued, if it was given back, so that no other request can go first.
        let mut held = None;
        if is_at_once
            && let Some(direct) = &self.direct
            && let ([_], [payment]) = (&writes[..], &payments[..])
        {
            let (write, payment) = (writes.remove(0), *payment);
            match self.commit_at_once(direct, write, payment) {
                Ok(commit) => return vec![Ok(commit)],
                Err((write, in_flight)) => (writes, held) = (vec![write], in_flight),
            }
        }
        let mut commits = Vec::with_capacity(writes.len());
        for ((write, payment), units) in writes.into_iter().zip(payments).zip(units) {
            let (reply, result) = oneshot::channel();
            let queued = QueuedWrite {
                write,
                payment,
                memory: memory.split(memory.num_permits().min(units as usize)),
                reply,
            };
            // The writer counts it down once it has answered.
            self.flow.in_flight.fetch_add(1, Ordering::AcqRel);
            let sent = self.sender.send(Queued::Write(queued)).await;
            if sent.is_err() {
                self.flow.in_flight.fetch_sub(1, Ordering::AcqRel);
            }
            commits.push(
                sent.map(|()| Commit(Waiting::Queued(result)))
                    .map_err(|_| CommitError::Stopped),
            );
        }
        drop(held);
        commits
    }

    /// Stores the only write of a request without the writer, if no other write is in flight and the engine can do it
    /// without waiting. Otherwise gives it back, with the count of writes in flight still held up if it was taken.
    fn commit_at_once<'a>(
        &'a self,
        direct: &'a Direct,
        write: PreparedWrite,
        payment: Payment,
    ) -> Result<Commit, (PreparedWrite, Option<InFlight<'a>>)> {
        let flow = &*self.flow;
        let is_alone = flow
            .in_flight
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire);
        if is_alone.is_err() {
            return Err((write, None));
        }
        let in_flight = InFlight(flow);
        let halfway = Halfway {
            flow,
            monitor: &direct.monitor,
            is_finished: false,
        };
        let DirectCommit { result, is_full } = match (direct.try_commit)(write) {
            Ok(commit) => commit,
            Err(write) => {
                halfway.finished();
                return Err((write, Some(in_flight)));
            }
        };
        // Such a write never creates series.
        direct.new_series.settle(payment.origin, payment.series, 0);
        halfway.finished();
        drop(in_flight);
        direct.monitor.metrics.writes_without_writer.increment();
        if is_full {
            // If the queue is full, the writer starts a new log after its next group anyway.
            let _ = self.sender.try_send(Queued::Chore);
        }
        Ok(Commit(Waiting::Done(result.map_err(CommitError::from))))
    }
}

/// Returns how much memory writes can take until they are stored, with a limit on all memory of the engine.
fn max_units(total_bytes: usize) -> u32 {
    let units = total_bytes / 16 / MEMORY_UNIT;
    u32::try_from(units).map_or(MAX_QUEUED_UNITS, |units| {
        units.clamp(1024, MAX_QUEUED_UNITS)
    })
}

/// A write that is being stored.
pub struct Commit(Waiting);

enum Waiting {
    /// It was stored without the writer, or refused.
    Done(Result<(), CommitError>),
    Queued(oneshot::Receiver<Result<(), CommitError>>),
}

impl Commit {
    /// Waits until the write is visible, and durable unless the mode is [`Durability::Fast`].
    pub async fn wait(self) -> Result<(), CommitError> {
        match self.0 {
            Waiting::Done(result) => result,
            Waiting::Queued(result) => result.await.map_err(|_| CommitError::Stopped)?,
        }
    }
}

struct ReportStopped<'a>(&'a Monitor);

impl Drop for ReportStopped<'_> {
    fn drop(&mut self) {
        self.0.report_writer_stopped();
    }
}

/// Commits everything waiting in the queue in groups, until the queue is closed and empty.
fn commit_groups(
    mut queue: mpsc::Receiver<Queued>,
    max_writes: usize,
    new_series: &NewSeries,
    flow: &Flow,
    mut commit: impl FnMut(Vec<PreparedWrite>) -> Result<Vec<Result<usize, EngineError>>, EngineError>,
) {
    let mut group = Vec::new();
    while queue.blocking_recv_many(&mut group, max_writes) > 0 {
        let has_chore = group.iter().any(|queued| matches!(queued, Queued::Chore));
        let (writes, replies): (Vec<_>, Vec<_>) = group
            .drain(..)
            .filter_map(|queued| match queued {
                Queued::Write(queued) => Some(queued),
                Queued::Chore => None,
            })
            .map(|queued| (queued.write, (queued.payment, queued.reply, queued.memory)))
            .unzip();
        // Writes that a connection stored halfway may not have reached memory.
        if flow.stopped.load(Ordering::Acquire) {
            for (_, reply, _) in replies {
                let _ = reply.send(Err(CommitError::Stopped));
                flow.in_flight.fetch_sub(1, Ordering::AcqRel);
            }
            continue;
        }
        // Committing writes starts a new log if needed, and so does committing none.
        if writes.is_empty() && has_chore {
            let _ = commit(Vec::new());
            continue;
        }
        let refused = CommitError::from;
        let results = match commit(writes) {
            Ok(results) => results
                .into_iter()
                .map(|result| result.map_err(refused))
                .collect(),
            Err(error) => vec![Err(refused(error)); replies.len()],
        };
        for ((payment, reply, _memory), result) in replies.into_iter().zip(results) {
            let created = result.as_ref().copied().unwrap_or(0);
            new_series.settle(payment.origin, payment.series, created);
            let result = result.map(drop);
            // The client may have disconnected while its write was in progress.
            let _ = reply.send(result);
            flow.in_flight.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use nova_engine::{DirectCommit, EngineError, PreparedWrite};
    use nova_types::Point;
    use tokio::{
        sync::{Semaphore, mpsc, oneshot},
        task, time,
    };

    use super::{
        Commit, CommitError, Direct, Flow, MAX_GROUP_WRITES, MEMORY_UNIT, Parts, Payment, Queued,
        QueuedWrite, TryCommit, WriteQueue, commit_groups, max_units,
    };
    use crate::{Monitor, ServerLimits, logins::Origin, new_series::NewSeries};

    type Reply = oneshot::Receiver<Result<(), CommitError>>;

    fn origin() -> Origin {
        Origin::new([10, 0, 0, 1].into())
    }

    /// Queues writes, and returns what the writer shares with those who queued them.
    fn queue_writes(count: usize) -> (mpsc::Receiver<Queued>, Flow, Vec<Reply>) {
        let (sender, receiver) = mpsc::channel(count);
        let replies = (0..count)
            .map(|_| {
                let series = "cpu".parse().unwrap();
                let write = PreparedWrite::point(series, Point::new(100, 1.5)).unwrap();
                let (reply, result) = oneshot::channel();
                let payment = Payment {
                    origin: origin(),
                    series: 1,
                };
                let memory = Arc::new(Semaphore::new(1)).try_acquire_owned();
                let queued = QueuedWrite {
                    write,
                    payment,
                    memory: memory.ok(),
                    reply,
                };
                assert!(sender.try_send(Queued::Write(queued)).is_ok());
                result
            })
            .collect();
        let flow = Flow {
            in_flight: AtomicUsize::new(count),
            ..Flow::default()
        };
        (receiver, flow, replies)
    }

    async fn stored(commits: Vec<Result<Commit, CommitError>>) -> usize {
        let count = commits.len();
        for commit in commits {
            commit.unwrap().wait().await.unwrap();
        }
        count
    }

    #[tokio::test]
    async fn writes_wait_for_the_memory_of_those_before() {
        let write = |labels: usize| {
            let labels: Vec<_> = (0..labels).map(|label| format!("l{label}=\"1\"")).collect();
            let series = format!("cpu{{{}}}", labels.join(",")).parse().unwrap();
            PreparedWrite::point(series, Point::new(100, 1.5)).unwrap()
        };
        let payment = Payment {
            origin: origin(),
            series: 0,
        };
        // Short labels take far more memory than in the log.
        let large = write(32);
        assert!(large.memory_bytes() > 2048, "{}", large.memory_bytes());
        let max_units = u32::try_from(large.memory_bytes().div_ceil(MEMORY_UNIT)).unwrap();

        let (sender, receiver) = mpsc::channel(MAX_GROUP_WRITES);
        let queue = WriteQueue::new(sender, max_units, Arc::default(), None);
        let flow = Arc::clone(&queue.flow);
        let one = |write| queue.submit(Parts::Ready(vec![write]), vec![payment]);
        let first = one(large).await;
        // There is a lot of room in the queue, but no memory.
        let mut second = Box::pin(one(write(3)));
        let pause = Duration::from_millis(20);
        assert!(time::timeout(pause, &mut second).await.is_err());

        let writer = task::spawn_blocking(move || {
            let mut found = Vec::new();
            commit_groups(
                receiver,
                MAX_GROUP_WRITES,
                &NewSeries::new(1),
                &flow,
                |writes| {
                    found.extend(writes.iter().map(|write| (write.points(), name(write))));
                    Ok(writes.iter().map(|_| Ok(0)).collect())
                },
            );
            found
        });
        assert_eq!(stored(first).await, 1);
        assert_eq!(stored(second.await).await, 1);
        // One that takes more than there is doesn't wait forever.
        let batch = |points: i64| {
            let points = (0..points).map(|time| ("cpu".parse().unwrap(), Point::new(time, 1.0)));
            PreparedWrite::batch(points).unwrap()
        };
        let parts = Parts::Ready(vec![batch(101), batch(102), batch(103)]);
        assert!(parts.memory_bytes() > max_units as usize * MEMORY_UNIT);
        let commits = queue.submit(parts, vec![payment; 3]).await;
        assert_eq!(stored(commits).await, 3);
        assert_eq!(queue.memory.available_permits(), max_units as usize);

        drop(queue);
        // What had to wait is still complete, and in order.
        let found = writer.await.unwrap();
        let points: Vec<_> = found.iter().map(|(points, _)| *points).collect();
        assert_eq!(points, [1, 1, 101, 102, 103]);
        assert_eq!(found[1].1, r#"cpu{l0="1",l1="1",l2="1"}"#);
    }

    fn name(write: &PreparedWrite) -> String {
        write.series().next().unwrap().to_string()
    }

    /// Counting the text of such a write would be no limit.
    #[test]
    fn many_short_labels_count_with_the_memory_that_they_take() {
        const LABELS: usize = 26;
        let labels: Vec<_> = ('a'..='z').map(|name| format!("{name}=\"1\"")).collect();
        let series = |number: usize| format!("m{number}{{{}}}", labels.join(","));
        let batch = |count: usize| {
            let records = (0..count).map(|number| {
                let series = series(number).parse().unwrap();
                (series, Point::new(1, 1.0))
            });
            PreparedWrite::batch(records)
        };
        // As many as fit into one write.
        let count = (1..1_000).find(|&count| batch(count + 1).is_err());
        let count = count.unwrap();
        let text: usize = (0..count).map(|number| series(number).len()).sum();
        let write = batch(count).unwrap();
        let memory = write.memory_bytes();
        // Two strings for each label, and the pieces of memory with their texts.
        let labels = count * LABELS * (48 + 2 * 16);
        assert!(labels > 150_000, "{count} series");
        assert!(memory >= labels && memory > 10 * text, "{memory} {text}");

        // While it waits, it takes no more than its text.
        let packed = Parts::Ready(vec![write]).pack();
        let bytes = packed.memory_bytes();
        assert!(bytes <= text + 20 * count, "{bytes} {text}");
        let writes = packed.unpack().unwrap();
        assert_eq!(writes[0].memory_bytes(), memory);
        assert!(writes[0].series().eq(batch(count).unwrap().series()));
    }

    #[test]
    fn small_servers_keep_less_memory_for_waiting_writes() {
        for (total, units) in [
            (0, 1024),
            (64 * 1024 * 1024, 4 * 1024),
            (2 * 1024 * 1024 * 1024, 64 * 1024),
            (usize::MAX, 64 * 1024),
        ] {
            assert_eq!(max_units(total), units, "{total}");
        }
    }

    #[test]
    fn waiting_writes_share_commits_up_to_the_group_limit() {
        let (queue, flow, replies) = queue_writes(MAX_GROUP_WRITES + 10);
        let mut groups = Vec::new();

        commit_groups(
            queue,
            MAX_GROUP_WRITES,
            &NewSeries::new(1),
            &flow,
            |writes| {
                groups.push(writes.len());
                Ok(writes.iter().map(|_| Ok(0)).collect())
            },
        );

        assert_eq!(groups, [MAX_GROUP_WRITES, 10]);
        assert_eq!(flow.in_flight.load(Ordering::Acquire), 0);
        for mut reply in replies {
            assert!(matches!(reply.try_recv(), Ok(Ok(()))));
        }
    }

    #[test]
    fn every_write_in_a_failed_group_is_refused_and_later_groups_continue() {
        let (queue, flow, mut replies) = queue_writes(MAX_GROUP_WRITES + 10);
        let mut failures = 1;

        commit_groups(
            queue,
            MAX_GROUP_WRITES,
            &NewSeries::new(1),
            &flow,
            |writes| {
                if failures > 0 {
                    failures -= 1;
                    return Err(EngineError::InvalidRange);
                }
                Ok(writes.iter().map(|_| Ok(0)).collect())
            },
        );

        for (index, reply) in replies.iter_mut().enumerate() {
            let result = reply.try_recv().expect("every write gets a reply");
            assert_eq!(result.is_err(), index < MAX_GROUP_WRITES, "write {index}");
        }
    }

    #[test]
    fn a_refused_write_does_not_affect_the_rest_of_its_group() {
        let (queue, flow, mut replies) = queue_writes(3);
        commit_groups(queue, MAX_GROUP_WRITES, &NewSeries::new(1), &flow, |_| {
            Ok(vec![Ok(0), Err(EngineError::InvalidRange), Ok(0)])
        });
        let refused = replies
            .iter_mut()
            .map(|reply| reply.try_recv().expect("every write gets a reply").is_err());
        assert!(refused.eq([false, true, false]));
    }

    /// What a stand-in for the engine's `try_commit` did.
    #[derive(Default)]
    struct TryCommits {
        /// The series of each write that it stored.
        stored: Vec<String>,
        /// How often it was asked.
        asked: usize,
    }

    /// Gives back so many writes, stores the others, and says whether that filled memory.
    fn try_commit(
        give_back: usize,
        is_full: bool,
    ) -> (TryCommit, Arc<std::sync::Mutex<TryCommits>>) {
        let found = Arc::new(std::sync::Mutex::new(TryCommits::default()));
        let seen = Arc::clone(&found);
        let try_commit: TryCommit = Box::new(move |write: PreparedWrite| {
            let mut seen = seen.lock().unwrap();
            seen.asked += 1;
            if seen.asked <= give_back {
                return Err(write);
            }
            seen.stored.push(name(&write));
            Ok(DirectCommit {
                result: Ok(()),
                is_full,
            })
        });
        (try_commit, found)
    }

    /// A queue whose writer doesn't run until the test starts it.
    fn queue_with(try_commit: TryCommit) -> (WriteQueue, mpsc::Receiver<Queued>, Arc<Monitor>) {
        let (sender, receiver) = mpsc::channel(MAX_GROUP_WRITES);
        let monitor = Arc::new(Monitor::default());
        let direct = Direct {
            try_commit,
            new_series: Arc::new(NewSeries::new(1)),
            monitor: Arc::clone(&monitor),
        };
        let queue = WriteQueue::new(sender, 1024, Arc::default(), Some(Arc::new(direct)));
        (queue, receiver, monitor)
    }

    fn point(series: &str) -> Parts {
        let write = PreparedWrite::point(series.parse().unwrap(), Point::new(100, 1.5));
        Parts::Ready(vec![write.unwrap()])
    }

    fn payment() -> Vec<Payment> {
        vec![Payment {
            origin: origin(),
            series: 0,
        }]
    }

    /// Runs the writer until the queue is dropped, and returns the series of each write in each group it committed.
    fn writer(
        receiver: mpsc::Receiver<Queued>,
        flow: Arc<Flow>,
    ) -> task::JoinHandle<Vec<Vec<String>>> {
        task::spawn_blocking(move || {
            let mut groups = Vec::new();
            commit_groups(
                receiver,
                MAX_GROUP_WRITES,
                &NewSeries::new(1),
                &flow,
                |writes| {
                    groups.push(writes.iter().map(name).collect());
                    Ok(writes.iter().map(|_| Ok(0)).collect())
                },
            );
            groups
        })
    }

    #[tokio::test]
    async fn a_write_that_arrives_alone_does_not_wait_for_the_writer() {
        let (try_commit, found) = try_commit(0, false);
        let (queue, receiver, monitor) = queue_with(try_commit);
        // Nothing runs the writer, so a queued write would never be stored.
        let commits = queue.submit(point("cpu"), payment()).await;
        let stored = time::timeout(Duration::from_secs(5), stored(commits)).await;
        assert_eq!(stored.unwrap(), 1);
        assert_eq!(found.lock().unwrap().stored, ["cpu"]);
        assert_eq!(monitor.metrics.writes_without_writer.get(), 1);
        assert_eq!(queue.flow.in_flight.load(Ordering::Acquire), 0);
        let flow = Arc::clone(&queue.flow);
        drop(queue);
        assert!(writer(receiver, flow).await.unwrap().is_empty());
    }

    /// A write that was given back waits for the writer, and so does every later one until it has been answered.
    #[tokio::test]
    async fn writes_never_overtake_those_that_wait_for_the_writer() {
        let (try_commit, found) = try_commit(1, false);
        let (queue, receiver, monitor) = queue_with(try_commit);
        let first = queue.submit(point("first"), payment()).await;
        let second = queue.submit(point("second"), payment()).await;
        // The second wasn't even offered, as the first was in flight.
        assert_eq!(found.lock().unwrap().asked, 1);
        assert_eq!(queue.flow.in_flight.load(Ordering::Acquire), 2);

        let groups = writer(receiver, Arc::clone(&queue.flow));
        assert_eq!(stored(first).await + stored(second).await, 2);
        assert_eq!(queue.flow.in_flight.load(Ordering::Acquire), 0);
        // Once they are answered, the next one is alone again.
        assert_eq!(
            stored(queue.submit(point("third"), payment()).await).await,
            1
        );
        assert_eq!(found.lock().unwrap().stored, ["third"]);
        assert_eq!(monitor.metrics.writes_without_writer.get(), 1);
        drop(queue);
        let groups = groups.await.unwrap().concat();
        assert_eq!(groups, ["first", "second"]);
    }

    /// Only the engine's own grouping keeps several writes of one request together.
    #[tokio::test]
    async fn a_request_with_several_writes_waits_for_the_writer() {
        let (try_commit, found) = try_commit(0, false);
        let (queue, receiver, monitor) = queue_with(try_commit);
        let write =
            |series: &str| PreparedWrite::point(series.parse().unwrap(), Point::new(1, 1.0));
        let parts = Parts::Ready(vec![write("a").unwrap(), write("b").unwrap()]);
        let groups = writer(receiver, Arc::clone(&queue.flow));
        let commits = queue.submit(parts, vec![payment()[0]; 2]).await;
        assert_eq!(stored(commits).await, 2);
        assert_eq!(found.lock().unwrap().asked, 0);
        assert_eq!(monitor.metrics.writes_without_writer.get(), 0);
        drop(queue);
        assert_eq!(groups.await.unwrap().concat(), ["a", "b"]);
    }

    /// The writer starts a new log, as it does after its own groups, by committing nothing.
    #[tokio::test]
    async fn a_write_that_fills_memory_wakes_the_writer() {
        let (try_commit, _found) = try_commit(0, true);
        let (queue, receiver, _monitor) = queue_with(try_commit);
        assert_eq!(stored(queue.submit(point("cpu"), payment()).await).await, 1);
        let flow = Arc::clone(&queue.flow);
        drop(queue);
        assert_eq!(
            writer(receiver, flow).await.unwrap(),
            [Vec::<String>::new()]
        );
    }

    /// Memory may not match the log then, as when the writer stops halfway.
    #[tokio::test]
    async fn a_write_stored_halfway_stops_all_writes() {
        let directory = tempfile::tempdir().unwrap();
        let engine = Arc::new(nova_engine::Engine::open(directory.path()).unwrap());
        let try_commit: TryCommit = Box::new(|_| panic!("a planted failure"));
        let (queue, receiver, monitor) = queue_with(try_commit);
        monitor.start(&engine, ServerLimits::default(), None);
        assert!(monitor.health().is_ok());
        let halfway = queue.clone();
        let stopped = task::spawn(async move { halfway.submit(point("cpu"), payment()).await });
        assert!(stopped.await.is_err_and(|error| error.is_panic()));
        assert!(monitor.health().is_err());
        let refused = queue.submit(point("cpu"), payment()).await;
        assert!(matches!(refused[..], [Err(CommitError::Stopped)]));

        // A write that was already queued is refused by the writer.
        let (sender, receiver_two) = mpsc::channel(1);
        let (reply, mut result) = oneshot::channel();
        let queued = QueuedWrite {
            write: PreparedWrite::point("cpu".parse().unwrap(), Point::new(1, 1.0)).unwrap(),
            payment: payment()[0],
            memory: None,
            reply,
        };
        sender.try_send(Queued::Write(queued)).ok().unwrap();
        drop(sender);
        queue.flow.in_flight.fetch_add(1, Ordering::AcqRel);
        let flow = Arc::clone(&queue.flow);
        drop(queue);
        assert!(writer(receiver_two, flow).await.unwrap().is_empty());
        assert!(matches!(result.try_recv(), Ok(Err(CommitError::Stopped))));
        drop(receiver);
    }

    /// With the engine's own `try_commit`.
    #[tokio::test]
    async fn the_engine_stores_a_lone_write_without_the_writer() {
        let directory = tempfile::tempdir().unwrap();
        let options = nova_engine::EngineOptions {
            durability: nova_engine::Durability::Fast,
            ..nova_engine::EngineOptions::default()
        };
        let engine = nova_engine::Engine::open_with_options(directory.path(), options);
        let engine = Arc::new(engine.unwrap());
        let monitor = Arc::new(Monitor::default());
        let new_series = Arc::new(NewSeries::new(1));
        let (queue, task) =
            WriteQueue::start(Arc::clone(&engine), Arc::clone(&monitor), new_series);
        // The first creates the series, which only the writer does.
        for time in 1..=3 {
            let write = PreparedWrite::point("cpu".parse().unwrap(), Point::new(time, 1.5));
            let commits = queue
                .submit(Parts::Ready(vec![write.unwrap()]), payment())
                .await;
            assert_eq!(stored(commits).await, 1);
        }
        assert_eq!(monitor.metrics.writes_without_writer.get(), 2);
        let points = engine.range(&"cpu".parse().unwrap(), 0, 9).unwrap();
        assert_eq!(points.len(), 3);
        drop(queue);
        task.await.unwrap();
    }

    /// Only with `fast`. Otherwise a connection would synchronize the log alone, instead of a group.
    #[tokio::test]
    async fn only_fast_writes_go_without_the_writer() {
        for (durability, without_writer) in [
            (nova_engine::Durability::Fast, 1),
            (nova_engine::Durability::Group, 0),
            (nova_engine::Durability::Always, 0),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let options = nova_engine::EngineOptions {
                durability,
                ..nova_engine::EngineOptions::default()
            };
            let engine = nova_engine::Engine::open_with_options(directory.path(), options);
            let engine = Arc::new(engine.unwrap());
            let monitor = Arc::new(Monitor::default());
            let (try_commit, found) = try_commit(0, false);
            let new_series = Arc::new(NewSeries::new(1));
            let (queue, task) = WriteQueue::start_with(
                Arc::clone(&engine),
                Arc::clone(&monitor),
                new_series,
                Some(try_commit),
            );
            assert_eq!(stored(queue.submit(point("cpu"), payment()).await).await, 1);
            assert_eq!(
                found.lock().unwrap().stored.len(),
                without_writer,
                "{durability:?}"
            );
            let written = monitor.metrics.writes_without_writer.get();
            assert_eq!(written, without_writer as u64, "{durability:?}");
            drop(queue);
            task.await.unwrap();
        }
    }
}
