//! Group commit: one task makes every client's writes durable, sharing each synchronization.
//!
//! Synchronizing the log costs about the same however much it covers. Writes that arrive while one
//! synchronization is running therefore wait in a queue and are all committed by the next. The
//! writer never waits for more writes to arrive, so grouping adds no delay of its own: a write
//! waits for at most the group in progress and then its own, unless the queue holds more than one
//! full group.

use std::{fmt, sync::Arc};

use nova_engine::{EngineError, PreparedWrite};
use tokio::{
    sync::{mpsc, oneshot},
    task::{self, JoinHandle},
};

use crate::SharedEngine;

/// Most writes committed together. Each takes at most about 1 KiB, so this also bounds the memory
/// and log space one group uses. Connections wait for queue space beyond it.
const MAX_GROUP_WRITES: usize = 1024;

struct QueuedWrite {
    write: PreparedWrite,
    reply: oneshot::Sender<Result<(), CommitError>>,
}

/// A handle for submitting writes. The writer stops once every handle is dropped.
#[derive(Clone)]
pub struct WriteQueue {
    sender: mpsc::Sender<QueuedWrite>,
}

/// Why a write was not committed.
#[derive(Clone, Debug)]
pub enum CommitError {
    /// The group containing the write failed, and none of it was kept.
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
    pub fn start(engine: SharedEngine) -> (Self, JoinHandle<()>) {
        let (sender, receiver) = mpsc::channel(MAX_GROUP_WRITES);
        let writer =
            task::spawn_blocking(move || commit_groups(receiver, |writes| engine.commit(writes)));
        (Self { sender }, writer)
    }

    /// Waits until a write is durable and visible.
    pub async fn commit(&self, write: PreparedWrite) -> Result<(), CommitError> {
        let (reply, result) = oneshot::channel();
        self.sender
            .send(QueuedWrite { write, reply })
            .await
            .map_err(|_| CommitError::Stopped)?;
        result.await.map_err(|_| CommitError::Stopped)?
    }
}

/// Commits everything waiting in the queue as one group, until the queue is closed and empty.
fn commit_groups(
    mut queue: mpsc::Receiver<QueuedWrite>,
    mut commit: impl FnMut(Vec<PreparedWrite>) -> Result<(), EngineError>,
) {
    let mut group = Vec::new();
    while queue.blocking_recv_many(&mut group, MAX_GROUP_WRITES) > 0 {
        let (writes, replies): (Vec<_>, Vec<_>) = group
            .drain(..)
            .map(|queued| (queued.write, queued.reply))
            .unzip();
        let result = commit(writes).map_err(|error| CommitError::Failed(Arc::new(error)));
        for reply in replies {
            // The client may have disconnected while its write was in progress.
            let _ = reply.send(result.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use nova_engine::{EngineError, PreparedWrite};
    use nova_types::{MetricName, Point};
    use tokio::sync::{mpsc, oneshot};

    use super::{CommitError, MAX_GROUP_WRITES, QueuedWrite, commit_groups};

    type Reply = oneshot::Receiver<Result<(), CommitError>>;

    fn queue_writes(count: usize) -> (mpsc::Receiver<QueuedWrite>, Vec<Reply>) {
        let (sender, receiver) = mpsc::channel(count);
        let replies = (0..count)
            .map(|_| {
                let metric = MetricName::new("cpu").unwrap();
                let write = PreparedWrite::point(metric, Point::new(100, 1.5)).unwrap();
                let (reply, result) = oneshot::channel();
                assert!(sender.try_send(QueuedWrite { write, reply }).is_ok());
                result
            })
            .collect();
        (receiver, replies)
    }

    #[test]
    fn waiting_writes_share_commits_up_to_the_group_limit() {
        let (queue, replies) = queue_writes(MAX_GROUP_WRITES + 10);
        let mut groups = Vec::new();

        commit_groups(queue, |writes| {
            groups.push(writes.len());
            Ok(())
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

        commit_groups(queue, |_| {
            if failures > 0 {
                failures -= 1;
                return Err(EngineError::InvalidRange);
            }
            Ok(())
        });

        for (index, reply) in replies.iter_mut().enumerate() {
            let result = reply.try_recv().expect("every write gets a reply");
            assert_eq!(result.is_err(), index < MAX_GROUP_WRITES, "write {index}");
        }
    }
}
