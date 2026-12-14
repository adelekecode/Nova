//! Group commit: one task makes every client's writes durable, sharing each synchronization.
//!
//! Synchronizing the log costs about the same however much it covers. Writes that arrive while one
//! synchronization is running therefore wait in a queue and are all committed by the next. The
//! writer never waits for more writes to arrive, so grouping adds no delay of its own: a write
//! waits for at most the group in progress and then its own, unless the queue holds more than one
//! full group.
//!
//! With [`Durability::Always`], every write is a group of its own.

use std::{fmt, sync::Arc};

use nova_engine::{Durability, EngineError, PreparedWrite};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot},
    task::{self, JoinHandle},
};

use crate::{Monitor, SharedEngine, logins::Origin, new_series::NewSeries};

/// Most writes committed together. Each takes at most about 16 KiB in the log, so this also bounds
/// the log space one group uses. Connections wait for queue space beyond it.
const MAX_GROUP_WRITES: usize = 1024;

/// Most memory that the writes in the queue and those being stored take, in units of [`MEMORY_UNIT`] bytes.
/// Connections wait for it. Ordinary writes need far less, even if the queue is full.
const MAX_QUEUED_UNITS: u32 = 64 * 1024;
const MEMORY_UNIT: usize = 1024;

struct QueuedWrite {
    write: PreparedWrite,
    payment: Payment,
    /// Its part of the memory, until it is stored.
    memory: OwnedSemaphorePermit,
    reply: oneshot::Sender<Result<(), CommitError>>,
}

/// Series that were taken from the budget of an address, because a write could create them.
#[derive(Clone, Copy)]
pub struct Payment {
    pub origin: Origin,
    pub series: usize,
}

/// A handle for submitting writes. The writer stops once every handle is dropped.
#[derive(Clone)]
pub struct WriteQueue {
    sender: mpsc::Sender<QueuedWrite>,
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
        let (sender, receiver) = mpsc::channel(MAX_GROUP_WRITES);
        let max_units = max_units(engine.limits().memory.total_bytes);
        let max_writes = match engine.durability() {
            Durability::Always => 1,
            Durability::Group | Durability::Unsafe => MAX_GROUP_WRITES,
        };
        let writer = task::spawn_blocking(move || {
            // Also when a panic ends it. Every later write is then refused.
            let _stopped = ReportStopped(&monitor);
            commit_groups(receiver, max_writes, &new_series, |writes| {
                engine.commit(writes)
            });
        });
        let queue = Self {
            sender,
            memory: Arc::new(Semaphore::new(max_units as usize)),
            max_units,
        };
        (queue, writer)
    }

    /// Queues a write. Writes take effect in the order in which this returned.
    pub async fn submit(
        &self,
        write: PreparedWrite,
        payment: Payment,
    ) -> Result<Commit, CommitError> {
        let units = write.memory_bytes().div_ceil(MEMORY_UNIT);
        // One that takes more than there is has to wait until it is alone.
        let units = u32::try_from(units).map_or(self.max_units, |units| units.min(self.max_units));
        let memory = Arc::clone(&self.memory).acquire_many_owned(units).await;
        let (reply, result) = oneshot::channel();
        self.sender
            .send(QueuedWrite {
                write,
                payment,
                memory: memory.map_err(|_| CommitError::Stopped)?,
                reply,
            })
            .await
            .map_err(|_| CommitError::Stopped)?;
        Ok(Commit(result))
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
pub struct Commit(oneshot::Receiver<Result<(), CommitError>>);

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

/// Commits everything waiting in the queue in groups, until the queue is closed and empty.
fn commit_groups(
    mut queue: mpsc::Receiver<QueuedWrite>,
    max_writes: usize,
    new_series: &NewSeries,
    mut commit: impl FnMut(Vec<PreparedWrite>) -> Result<Vec<Result<usize, EngineError>>, EngineError>,
) {
    let mut group = Vec::new();
    while queue.blocking_recv_many(&mut group, max_writes) > 0 {
        let (writes, replies): (Vec<_>, Vec<_>) = group
            .drain(..)
            .map(|queued| (queued.write, (queued.payment, queued.reply, queued.memory)))
            .unzip();
        let refused = |error| CommitError::Failed(Arc::new(error));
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
        CommitError, MAX_GROUP_WRITES, MEMORY_UNIT, Payment, QueuedWrite, WriteQueue,
        commit_groups, max_units,
    };
    use crate::{logins::Origin, new_series::NewSeries};

    type Reply = oneshot::Receiver<Result<(), CommitError>>;

    fn origin() -> Origin {
        Origin::new([10, 0, 0, 1].into())
    }

    fn queue_writes(count: usize) -> (mpsc::Receiver<QueuedWrite>, Vec<Reply>) {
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
                    memory: memory.unwrap(),
                    reply,
                };
                assert!(sender.try_send(queued).is_ok());
                result
            })
            .collect();
        (receiver, replies)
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
        let queue = WriteQueue {
            sender,
            memory: Arc::new(Semaphore::new(max_units as usize)),
            max_units,
        };
        let first = queue.submit(large, payment).await.unwrap();
        // There is a lot of room in the queue, but no memory.
        let mut second = Box::pin(queue.submit(write(0), payment));
        let pause = Duration::from_millis(20);
        assert!(time::timeout(pause, &mut second).await.is_err());

        let writer = task::spawn_blocking(move || {
            commit_groups(receiver, MAX_GROUP_WRITES, &NewSeries::new(1), |writes| {
                Ok(writes.iter().map(|_| Ok(0)).collect())
            });
        });
        first.wait().await.unwrap();
        second.await.unwrap().wait().await.unwrap();
        // One that takes more than there is doesn't wait forever.
        let batch = (0..100).map(|time| ("cpu".parse().unwrap(), Point::new(time, 1.0)));
        let batch = PreparedWrite::batch(batch).unwrap();
        assert!(batch.memory_bytes() > max_units as usize * MEMORY_UNIT);
        let stored = queue.submit(batch, payment).await.unwrap();
        stored.wait().await.unwrap();
        drop(queue);
        writer.await.unwrap();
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
        let memory = batch(count).unwrap().memory_bytes();
        // Two strings for each label, and the pieces of memory with their texts.
        let labels = count * LABELS * (48 + 2 * 16);
        assert!(labels > 150_000, "{count} series");
        assert!(memory >= labels && memory > 10 * text, "{memory} {text}");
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
        let (queue, replies) = queue_writes(MAX_GROUP_WRITES + 10);
        let mut groups = Vec::new();

        commit_groups(queue, MAX_GROUP_WRITES, &NewSeries::new(1), |writes| {
            groups.push(writes.len());
            Ok(writes.iter().map(|_| Ok(0)).collect())
        });

        assert_eq!(groups, [MAX_GROUP_WRITES, 10]);
        for mut reply in replies {
            assert!(matches!(reply.try_recv(), Ok(Ok(()))));
        }
    }

    #[test]
    fn every_write_in_a_failed_group_is_refused_and_later_groups_continue() {
        let (queue, mut replies) = queue_writes(MAX_GROUP_WRITES + 10);
        let mut failures = 1;

        commit_groups(queue, MAX_GROUP_WRITES, &NewSeries::new(1), |writes| {
            if failures > 0 {
                failures -= 1;
                return Err(EngineError::InvalidRange);
            }
            Ok(writes.iter().map(|_| Ok(0)).collect())
        });

        for (index, reply) in replies.iter_mut().enumerate() {
            let result = reply.try_recv().expect("every write gets a reply");
            assert_eq!(result.is_err(), index < MAX_GROUP_WRITES, "write {index}");
        }
    }

    #[test]
    fn a_refused_write_does_not_affect_the_rest_of_its_group() {
        let (queue, mut replies) = queue_writes(3);
        commit_groups(queue, MAX_GROUP_WRITES, &NewSeries::new(1), |_| {
            Ok(vec![Ok(0), Err(EngineError::InvalidRange), Ok(0)])
        });
        let refused = replies
            .iter_mut()
            .map(|reply| reply.try_recv().expect("every write gets a reply").is_err());
        assert!(refused.eq([false, true, false]));
    }
}
