//! Group commit: one task makes every client's writes durable, sharing each synchronization.
//!
//! Synchronizing the log costs about the same however much it covers. Writes that arrive while one
//! synchronization is running therefore wait in a queue and are all committed by the next. The
//! writer never waits for more writes to arrive, so grouping adds no delay of its own: a write
//! waits for at most the group in progress and then its own.
//!
//! A group takes everything that waits, however many writes that is. Only memory bounds it: each write reserves
//! the memory that it takes until it is stored (see [`MAX_QUEUED_UNITS`]), and its part of the log is never larger.
//! A limit on the number of writes would instead let the synchronizations decide how many writes there can be in a
//! second: with 1,024 writes a group and 5 ms a synchronization, about 200,000 however many clients wait.
//!
//! With [`Durability::Always`], every write is a group of its own.
//!
//! A connection hands over all writes of a pipeline that have arrived together as one message (see [`Collector`]), so
//! that they are stored in one group, with one synchronization, and its thread wakes the writer only once.

use std::{collections::VecDeque, fmt, mem, sync::Arc};

use nova_engine::{Durability, EngineError, PackedWrite, PreparedWrite};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot},
    task::{self, JoinHandle},
};

use crate::{Monitor, SharedEngine};

/// Most memory that the writes in the queue and those being stored take, in units of [`MEMORY_UNIT`] bytes.
/// Connections wait for it. This also bounds how many messages wait in the queue, since each holds some of it, and the
/// log space of a group, since a write takes no more there.
const MAX_QUEUED_UNITS: u32 = 64 * 1024;
const MEMORY_UNIT: usize = 1024;

/// Writes that are stored one after the other, in the same group unless it is full.
struct QueuedWrites {
    writes: Vec<PreparedWrite>,
    /// Their part of the memory, until they are stored.
    memory: Option<OwnedSemaphorePermit>,
    reply: Reply,
}

enum Reply {
    /// What became of the only one.
    One(oneshot::Sender<Result<(), CommitError>>),
    /// What became of each, in order.
    All(oneshot::Sender<Vec<Result<(), CommitError>>>),
    /// Nobody waits for the answers anymore.
    Nobody,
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
    sender: mpsc::UnboundedSender<QueuedWrites>,
    memory: Arc<Semaphore>,
    /// How much there is of it in all.
    max_units: u32,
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
    pub fn start(engine: SharedEngine, monitor: Arc<Monitor>) -> (Self, JoinHandle<()>) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let max_units = max_units(engine.limits().memory.total_bytes);
        let max_writes = match engine.durability() {
            Durability::Always => 1,
            Durability::Group | Durability::Unsafe => usize::MAX,
        };
        let writer = task::spawn_blocking(move || {
            // Also when a panic ends it. Every later write is then refused.
            let _stopped = ReportStopped(&monitor);
            commit_groups(receiver, max_writes, |writes| engine.commit(writes));
        });
        let queue = Self {
            sender,
            memory: Arc::new(Semaphore::new(max_units as usize)),
            max_units,
        };
        (queue, writer)
    }

    /// Queues the writes of a request, and returns what became of each. Writes take effect in the order in which
    /// this returned. Connections use a [`Collector`] instead.
    #[cfg(any(feature = "http", test))]
    pub async fn submit(&self, parts: Parts) -> Vec<Result<Commit, CommitError>> {
        let units = parts.units();
        let (writes, mut memory) = match self.reserve(parts, &units, || {}).await {
            Ok(ready) => ready,
            Err(error) => return units.iter().map(|_| Err(error.clone())).collect(),
        };
        let mut commits = Vec::with_capacity(writes.len());
        for (write, units) in writes.into_iter().zip(units) {
            let (reply, result) = oneshot::channel();
            let queued = QueuedWrites {
                writes: vec![write],
                memory: memory.split(memory.num_permits().min(units as usize)),
                reply: Reply::One(reply),
            };
            let sent = self.sender.send(queued);
            commits.push(
                sent.map(|()| Commit(result))
                    .map_err(|_| CommitError::Stopped),
            );
        }
        commits
    }

    /// Takes the memory that writes need until they are stored, if there is enough without waiting. Otherwise, returns
    /// the writes.
    fn try_reserve(
        &self,
        parts: Parts,
        units: &[u32],
    ) -> Result<Result<(Vec<PreparedWrite>, OwnedSemaphorePermit), CommitError>, Parts> {
        let memory = Arc::clone(&self.memory).try_acquire_many_owned(self.units_of_all(units));
        match memory {
            Ok(memory) => Ok(parts.unpack().map(|writes| (writes, memory))),
            Err(_) => Err(parts),
        }
    }

    /// Returns how much of the memory writes take together. One that takes more than there is has to wait until it is
    /// alone.
    fn units_of_all(&self, units: &[u32]) -> u32 {
        units
            .iter()
            .copied()
            .fold(0, u32::saturating_add)
            .min(self.max_units)
    }

    /// Takes the memory that writes need until they are stored. Before waiting for it, `before_waiting` runs, and the
    /// writes are packed.
    async fn reserve(
        &self,
        parts: Parts,
        units: &[u32],
        before_waiting: impl FnOnce(),
    ) -> Result<(Vec<PreparedWrite>, OwnedSemaphorePermit), CommitError> {
        let all = self.units_of_all(units);
        let memory = Arc::clone(&self.memory).try_acquire_many_owned(all);
        let (parts, memory) = if let Ok(memory) = memory {
            (parts, memory)
        } else {
            let parts = parts.pack();
            before_waiting();
            let memory = Arc::clone(&self.memory).acquire_many_owned(all).await;
            (parts, memory.map_err(|_| CommitError::Stopped)?)
        };
        Ok((parts.unpack()?, memory))
    }
}

/// What became of the writes of a message.
enum Results {
    /// Of its only one, which needs no list.
    One(oneshot::Receiver<Result<(), CommitError>>),
    /// Of each, in order, and how many there are.
    All(usize, oneshot::Receiver<Vec<Result<(), CommitError>>>),
}

/// A write that a [`Collector`] has. [`Collector::next`] says what became of it.
#[derive(Debug)]
pub struct Collected;

/// Collects the writes of one connection, and hands them over to the writer together.
///
/// Each still succeeds or fails by itself, and they take effect in the order in which they were added. Their memory is
/// reserved while they are collected, so a client can't take more by sending many.
pub struct Collector {
    queue: WriteQueue,
    writes: Vec<PreparedWrite>,
    memory: Option<OwnedSemaphorePermit>,
    /// What became of the writes that were handed over, for each message, in order.
    handed_over: VecDeque<Results>,
    /// What became of the writes of the first message that were not asked about yet.
    results: VecDeque<Result<(), CommitError>>,
}

impl Collector {
    pub fn new(queue: &WriteQueue) -> Self {
        Self {
            queue: queue.clone(),
            writes: Vec::new(),
            memory: None,
            handed_over: VecDeque::new(),
            results: VecDeque::new(),
        }
    }

    /// Adds the writes of a request. What became of each comes from [`Collector::next`], unless it fails at once.
    pub async fn add(&mut self, parts: Parts) -> Vec<Result<Collected, CommitError>> {
        let units = parts.units();
        let ready = match self.queue.try_reserve(parts, &units) {
            Ok(ready) => ready,
            Err(parts) => {
                let queue = self.queue.clone();
                // Those collected so far must not hold memory that this one waits for.
                queue.reserve(parts, &units, || self.hand_over()).await
            }
        };
        let (writes, memory) = match ready {
            Ok(ready) => ready,
            Err(error) => return units.iter().map(|_| Err(error.clone())).collect(),
        };
        let count = writes.len();
        // Mostly, there is nothing yet, and they need not be copied.
        if self.writes.is_empty() {
            self.writes = writes;
        } else {
            self.writes.extend(writes);
        }
        match &mut self.memory {
            Some(held) => held.merge(memory),
            None => self.memory = Some(memory),
        }
        (0..count).map(|_| Ok(Collected)).collect()
    }

    /// Hands over what was collected to the writer.
    pub fn hand_over(&mut self) {
        if self.writes.is_empty() {
            return;
        }
        let count = self.writes.len();
        let (queued, results) = if count == 1 {
            let (reply, result) = oneshot::channel();
            (self.take(Reply::One(reply)), Results::One(result))
        } else {
            let (reply, result) = oneshot::channel();
            (self.take(Reply::All(reply)), Results::All(count, result))
        };
        // If the writer has stopped, the reply never comes, which says so.
        let _ = self.queue.sender.send(queued);
        self.handed_over.push_back(results);
    }

    /// Returns what became of the next collected write, in the order in which they were added. Hands over what was
    /// collected if that is needed.
    pub async fn next(&mut self) -> Result<(), CommitError> {
        if self.results.is_empty() {
            if self.handed_over.is_empty() {
                self.hand_over();
            }
            match self.handed_over.pop_front() {
                None => return Err(CommitError::Stopped),
                Some(Results::One(result)) => {
                    return result.await.unwrap_or(Err(CommitError::Stopped));
                }
                Some(Results::All(count, result)) => {
                    let results = result.await.unwrap_or_default();
                    self.results = results.into();
                    self.results.resize(count, Err(CommitError::Stopped));
                }
            }
        }
        self.results
            .pop_front()
            .unwrap_or(Err(CommitError::Stopped))
    }

    /// Takes what was collected, as a message for the writer.
    fn take(&mut self, reply: Reply) -> QueuedWrites {
        QueuedWrites {
            writes: mem::take(&mut self.writes),
            memory: self.memory.take(),
            reply,
        }
    }
}

impl Drop for Collector {
    /// The client sent these writes, and the server has accepted them, so they are stored even if nobody waits for
    /// the answer anymore.
    fn drop(&mut self) {
        if !self.writes.is_empty() {
            let queued = self.take(Reply::Nobody);
            let _ = self.queue.sender.send(queued);
        }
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
#[cfg(any(feature = "http", test))]
pub struct Commit(oneshot::Receiver<Result<(), CommitError>>);

#[cfg(any(feature = "http", test))]
impl Commit {
    /// Waits until the write is visible, and durable unless the mode is [`Durability::Unsafe`].
    pub async fn wait(self) -> Result<(), CommitError> {
        self.0.await.map_err(|_| CommitError::Stopped)?
    }
}

struct ReportStopped<'a>(&'a Monitor);

impl Drop for ReportStopped<'_> {
    fn drop(&mut self) {
        self.0.report_writer_stopped();
    }
}

/// Commits everything waiting in the queue in groups of at most `max_writes`, until the queue is closed and empty.
/// The writes of one message stay together unless they are more than that.
fn commit_groups(
    mut queue: mpsc::UnboundedReceiver<QueuedWrites>,
    max_writes: usize,
    mut commit: impl FnMut(Vec<PreparedWrite>) -> Result<Vec<Result<usize, EngineError>>, EngineError>,
) {
    let mut next = None;
    // Kept from one group to the next, so that most need no memory of their own.
    let mut group = Vec::new();
    let mut replies = Vec::new();
    let mut results = Vec::new();
    loop {
        let Some(first) = next.take().or_else(|| queue.blocking_recv()) else {
            break;
        };
        let mut count = first.writes.len();
        group.push(first);
        while count < max_writes {
            let Ok(queued) = queue.try_recv() else {
                break;
            };
            // A message that doesn't fit starts the next group, unless it is too large for any.
            if count + queued.writes.len() > max_writes && queued.writes.len() <= max_writes {
                next = Some(queued);
                break;
            }
            count += queued.writes.len();
            group.push(queued);
        }
        let mut writes = Vec::new();
        for queued in group.drain(..) {
            replies.push((queued.writes.len(), queued.reply, queued.memory));
            // The writes of the only message need not be copied.
            if writes.is_empty() {
                writes = queued.writes;
            } else {
                writes.extend(queued.writes);
            }
        }
        while !writes.is_empty() {
            let rest = writes.split_off(writes.len().min(max_writes));
            let size = writes.len();
            match commit(mem::replace(&mut writes, rest)) {
                Ok(stored) => results.extend(
                    stored
                        .into_iter()
                        .map(|result| result.map_err(CommitError::from)),
                ),
                Err(error) => {
                    let error = CommitError::from(error);
                    results.extend((0..size).map(|_| Err(error.clone())));
                }
            }
        }
        let mut stored = results.drain(..);
        for (size, reply, _memory) in replies.drain(..) {
            let mut answers = stored.by_ref().take(size).map(|result| result.map(drop));
            // The client may have disconnected while its write was in progress.
            match reply {
                Reply::One(reply) => {
                    let _ = reply.send(answers.next().unwrap_or(Err(CommitError::Stopped)));
                }
                Reply::All(reply) => {
                    let _ = reply.send(answers.collect());
                }
                Reply::Nobody => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use nova_engine::{EngineError, PreparedWrite};
    use nova_types::Point;
    use tokio::{
        sync::{Semaphore, mpsc, oneshot},
        task, time,
    };

    use super::{
        Collector, Commit, CommitError, MEMORY_UNIT, Parts, QueuedWrites, Reply, WriteQueue,
        commit_groups, max_units,
    };

    type Answer = oneshot::Receiver<Result<(), CommitError>>;

    /// A limit for the tests of groups that have one.
    const LIMIT: usize = 1024;

    fn queue_writes(count: usize) -> (mpsc::UnboundedReceiver<QueuedWrites>, Vec<Answer>) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let replies = (0..count)
            .map(|_| {
                let series = "cpu".parse().unwrap();
                let write = PreparedWrite::point(series, Point::new(100, 1.5)).unwrap();
                let (reply, result) = oneshot::channel();
                let memory = Arc::new(Semaphore::new(1)).try_acquire_owned();
                let queued = QueuedWrites {
                    writes: vec![write],
                    memory: memory.ok(),
                    reply: Reply::One(reply),
                };
                assert!(sender.send(queued).is_ok());
                result
            })
            .collect();
        (receiver, replies)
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
        // Short labels take far more memory than in the log.
        let large = write(32);
        assert!(large.memory_bytes() > 2048, "{}", large.memory_bytes());
        let max_units = u32::try_from(large.memory_bytes().div_ceil(MEMORY_UNIT)).unwrap();

        let (sender, receiver) = mpsc::unbounded_channel();
        let queue = WriteQueue {
            sender,
            memory: Arc::new(Semaphore::new(max_units as usize)),
            max_units,
        };
        let one = |write| queue.submit(Parts::Ready(vec![write]));
        let first = one(large).await;
        // There is no memory left.
        let mut second = Box::pin(one(write(3)));
        let pause = Duration::from_millis(20);
        assert!(time::timeout(pause, &mut second).await.is_err());

        let writer = task::spawn_blocking(move || {
            let mut found = Vec::new();
            commit_groups(receiver, LIMIT, |writes| {
                found.extend(writes.iter().map(|write| (write.points(), name(write))));
                Ok(writes.iter().map(|_| Ok(0)).collect())
            });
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
        let commits = queue.submit(parts).await;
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
        let (queue, replies) = queue_writes(LIMIT + 10);
        let mut groups = Vec::new();

        commit_groups(queue, LIMIT, |writes| {
            groups.push(writes.len());
            Ok(writes.iter().map(|_| Ok(0)).collect())
        });

        assert_eq!(groups, [LIMIT, 10]);
        for mut reply in replies {
            assert!(matches!(reply.try_recv(), Ok(Ok(()))));
        }
    }

    #[test]
    fn every_write_in_a_failed_group_is_refused_and_later_groups_continue() {
        let (queue, mut replies) = queue_writes(LIMIT + 10);
        let mut failures = 1;

        commit_groups(queue, LIMIT, |writes| {
            if failures > 0 {
                failures -= 1;
                return Err(EngineError::InvalidRange);
            }
            Ok(writes.iter().map(|_| Ok(0)).collect())
        });

        for (index, reply) in replies.iter_mut().enumerate() {
            let result = reply.try_recv().expect("every write gets a reply");
            assert_eq!(result.is_err(), index < LIMIT, "write {index}");
        }
    }

    #[test]
    fn a_refused_write_does_not_affect_the_rest_of_its_group() {
        let (queue, mut replies) = queue_writes(3);
        commit_groups(queue, LIMIT, |_| {
            Ok(vec![Ok(0), Err(EngineError::InvalidRange), Ok(0)])
        });
        let refused = replies
            .iter_mut()
            .map(|reply| reply.try_recv().expect("every write gets a reply").is_err());
        assert!(refused.eq([false, true, false]));
    }

    /// A write that tells itself apart by its series.
    fn write(number: i64) -> PreparedWrite {
        let series = format!("s{number}").parse().unwrap();
        PreparedWrite::point(series, Point::new(1, 1.0)).unwrap()
    }

    fn number(write: &PreparedWrite) -> i64 {
        let name = name(write);
        let digits = name[1..].split('{').next().unwrap();
        digits.parse().unwrap()
    }

    fn test_queue(max_units: u32) -> (WriteQueue, mpsc::UnboundedReceiver<QueuedWrites>) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let queue = WriteQueue {
            sender,
            memory: Arc::new(Semaphore::new(max_units as usize)),
            max_units,
        };
        (queue, receiver)
    }

    /// Stores writes as the test says, and returns the timestamps of each group.
    fn writer(
        receiver: mpsc::UnboundedReceiver<QueuedWrites>,
        max_writes: usize,
        refused: &'static [i64],
    ) -> task::JoinHandle<Vec<Vec<i64>>> {
        task::spawn_blocking(move || {
            let mut groups = Vec::new();
            commit_groups(receiver, max_writes, |writes| {
                let timestamps: Vec<_> = writes.iter().map(number).collect();
                let results = timestamps.iter().map(|timestamp| {
                    if refused.contains(timestamp) {
                        Err(EngineError::InvalidRange)
                    } else {
                        Ok(0)
                    }
                });
                let results = results.collect();
                groups.push(timestamps);
                Ok(results)
            });
            groups
        })
    }

    #[tokio::test]
    async fn the_writes_of_a_pipeline_are_stored_together_and_answered_in_order() {
        let (queue, receiver) = test_queue(1024);
        let mut collector = Collector::new(&queue);
        let mut collected = Vec::new();
        for writes in [vec![write(1)], vec![write(2), write(3)], vec![write(4)]] {
            collected.extend(collector.add(Parts::Ready(writes)).await);
        }
        assert!(collected.iter().all(Result::is_ok));
        // Nothing reaches the writer before it is handed over.
        let writer = writer(receiver, LIMIT, &[3]);
        let mut results = Vec::new();
        for _ in 0..4 {
            results.push(collector.next().await.is_ok());
        }
        assert_eq!(results, [true, true, false, true]);
        collector.add(Parts::Ready(vec![write(5)])).await;
        assert!(collector.next().await.is_ok());
        drop((collector, queue));
        assert_eq!(writer.await.unwrap(), [vec![1, 2, 3, 4], vec![5]]);
    }

    #[tokio::test]
    async fn writes_that_were_collected_are_stored_without_anyone_waiting() {
        let (queue, receiver) = test_queue(1024);
        let mut collector = Collector::new(&queue);
        collector.add(Parts::Ready(vec![write(1), write(2)])).await;
        let writer = writer(receiver, LIMIT, &[]);
        drop((collector, queue));
        assert_eq!(writer.await.unwrap(), [vec![1, 2]]);
    }

    #[tokio::test]
    async fn collected_writes_do_not_hold_the_memory_that_the_next_waits_for() {
        let large = |number| {
            let labels: Vec<_> = (0..32).map(|label| format!("l{label}=\"1\"")).collect();
            let series = format!("s{number}{{{}}}", labels.join(","))
                .parse()
                .unwrap();
            PreparedWrite::point(series, Point::new(1, 1.0)).unwrap()
        };
        let units = u32::try_from(large(1).memory_bytes().div_ceil(MEMORY_UNIT)).unwrap();
        let (queue, receiver) = test_queue(units);
        let writer = writer(receiver, LIMIT, &[]);
        let mut collector = Collector::new(&queue);
        collector.add(Parts::Ready(vec![large(1)])).await;
        let next = collector.add(Parts::Ready(vec![large(2)]));
        let added = time::timeout(Duration::from_secs(10), next).await;
        assert!(
            added
                .expect("the first is handed over")
                .iter()
                .all(Result::is_ok)
        );
        assert!(collector.next().await.is_ok());
        assert!(collector.next().await.is_ok());
        drop((collector, queue));
        assert_eq!(writer.await.unwrap(), [vec![1], vec![2]]);
    }

    #[test]
    fn groups_keep_their_limit_whatever_the_messages() {
        let (sender, receiver) = mpsc::unbounded_channel();
        let message = |timestamps: std::ops::Range<i64>| {
            let writes: Vec<_> = timestamps.map(write).collect();
            let (reply, _) = oneshot::channel();
            let queued = QueuedWrites {
                writes,
                memory: None,
                reply: Reply::All(reply),
            };
            assert!(sender.send(queued).is_ok());
        };
        // Too large for one group, then two that don't fit into one together.
        message(0..1030);
        message(1030..1530);
        message(1530..2130);
        drop(sender);
        let mut sizes = Vec::new();
        commit_groups(receiver, LIMIT, |writes| {
            sizes.push(writes.len());
            Ok(writes.iter().map(|_| Ok(0)).collect())
        });
        assert_eq!(sizes, [1024, 6, 500, 600]);

        // Without a limit, a group takes all that waits.
        let (sender, receiver) = mpsc::unbounded_channel();
        for timestamps in [0..1030, 1030..1530, 1530..2130] {
            let writes: Vec<_> = timestamps.map(write).collect();
            let (reply, _) = oneshot::channel();
            let queued = QueuedWrites {
                writes,
                memory: None,
                reply: Reply::All(reply),
            };
            assert!(sender.send(queued).is_ok());
        }
        drop(sender);
        let mut sizes = Vec::new();
        commit_groups(receiver, usize::MAX, |writes| {
            sizes.push(writes.len());
            Ok(writes.iter().map(|_| Ok(0)).collect())
        });
        assert_eq!(sizes, [2130]);

        // Every write by itself where each needs its own synchronization.
        let (sender, receiver) = mpsc::unbounded_channel();
        let (reply, _) = oneshot::channel();
        let queued = QueuedWrites {
            writes: vec![write(1), write(2), write(3)],
            memory: None,
            reply: Reply::All(reply),
        };
        assert!(sender.send(queued).is_ok());
        drop(sender);
        let mut sizes = Vec::new();
        commit_groups(receiver, 1, |writes| {
            sizes.push(writes.len());
            Ok(writes.iter().map(|_| Ok(0)).collect())
        });
        assert_eq!(sizes, [1, 1, 1]);
    }
}
