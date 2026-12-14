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
    sync::{mpsc, oneshot},
    task::{self, JoinHandle},
};

use crate::{Monitor, SharedEngine, logins::Origin, new_series::NewSeries};

/// Most writes committed together. Each takes at most about 16 KiB in the log, so this also bounds
/// the memory and log space one group uses. Connections wait for queue space beyond it.
const MAX_GROUP_WRITES: usize = 1024;

struct QueuedWrite {
    write: PreparedWrite,
    payment: Payment,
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
        (Self { sender }, writer)
    }

    /// Queues a write. Writes take effect in the order in which this returned.
    pub async fn submit(
        &self,
        write: PreparedWrite,
        payment: Payment,
    ) -> Result<Commit, CommitError> {
        let (reply, result) = oneshot::channel();
        self.sender
            .send(QueuedWrite {
                write,
                payment,
                reply,
            })
            .await
            .map_err(|_| CommitError::Stopped)?;
        Ok(Commit(result))
    }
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
            .map(|queued| (queued.write, (queued.payment, queued.reply)))
            .unzip();
        let refused = |error| CommitError::Failed(Arc::new(error));
        let results = match commit(writes) {
            Ok(results) => results
                .into_iter()
                .map(|result| result.map_err(refused))
                .collect(),
            Err(error) => vec![Err(refused(error)); replies.len()],
        };
        for ((payment, reply), result) in replies.into_iter().zip(results) {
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
    use nova_engine::{EngineError, PreparedWrite};
    use nova_types::Point;
    use tokio::sync::{mpsc, oneshot};

    use super::{CommitError, MAX_GROUP_WRITES, Payment, QueuedWrite, commit_groups};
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
                let queued = QueuedWrite {
                    write,
                    payment,
                    reply,
                };
                assert!(sender.try_send(queued).is_ok());
                result
            })
            .collect();
        (receiver, replies)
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
