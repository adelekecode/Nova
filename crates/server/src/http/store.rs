//! Storing the points of one request, which can be more than one record of the log holds.

use std::{collections::VecDeque, time::Duration};

use nova_engine::PreparedWrite;
use tokio::{
    sync::watch,
    time::{Instant, sleep_until},
};

use crate::{
    Services,
    commands::Refusal,
    logins::Origin,
    new_series::NewSeries,
    writer::{Commit, CommitError, Parts, Payment},
};

/// Most parts of one request that wait to be stored at the same time. Each is at most as large as a record.
const MAX_WAITING: usize = 64;

/// How long one request waits in all because its address creates many series. Its body takes memory that others need,
/// and many clients don't wait much longer for an answer.
const MAX_SERIES_WAIT: Duration = Duration::from_secs(10);

/// Points that are read in parts, so that they aren't all in memory twice.
pub trait Source {
    /// Where a part is. It can be read again from there.
    type Part;

    /// Returns the next part, which fits into one record.
    fn next(&mut self) -> Option<Piece<Self::Part>>;

    /// Returns a part again, as one for each of its series.
    fn series(&self, part: &Self::Part) -> Vec<Piece<Self::Part>>;

    /// Is told about a series, and the number of its points, if it would be one too many.
    fn refuse(&mut self, _part: &Self::Part, _points: usize) {}
}

/// Points that are stored together, or not at all.
pub struct Piece<P> {
    pub part: P,
    pub points: usize,
    pub write: Result<PreparedWrite, Refusal>,
}

/// What became of some points.
#[derive(Debug, Default)]
pub struct Outcome {
    /// How many are stored.
    pub stored: usize,
    /// Why not every series could be created, although everything else was tried.
    pub limit: Option<Refusal>,
    /// Why not everything was tried.
    pub failure: Option<Refusal>,
}

/// Passes on the writes of one request.
pub struct Writer<'a> {
    services: &'a Services,
    origin: Origin,
    shutdown: watch::Receiver<bool>,
    /// How much longer it can wait for new series.
    wait_left: Duration,
}

impl<'a> Writer<'a> {
    pub const fn new(
        services: &'a Services,
        origin: Origin,
        shutdown: watch::Receiver<bool>,
    ) -> Self {
        Self {
            services,
            origin,
            shutdown,
            wait_left: MAX_SERIES_WAIT,
        }
    }

    /// Stores all points, and waits for that.
    ///
    /// If some can't be stored because they would create too many series, all others are. After any other failure,
    /// nothing more is tried, since the client has to send everything again anyway.
    pub async fn store<S: Source>(&mut self, source: &mut S) -> Outcome {
        let mut outcome = Outcome::default();
        let mut waiting: VecDeque<(S::Part, usize, Commit)> = VecDeque::new();
        loop {
            if waiting.len() < MAX_WAITING
                && let Some(piece) = source.next()
            {
                match self.submit(piece.write).await {
                    Ok(commit) => waiting.push_back((piece.part, piece.points, commit)),
                    Err(refusal) => {
                        outcome.failure = Some(refusal);
                        break;
                    }
                }
                continue;
            }
            let Some((part, points, commit)) = waiting.pop_front() else {
                return outcome;
            };
            match commit.wait().await {
                Ok(()) => outcome.stored += points,
                Err(error) if is_limit(&error) => {
                    self.store_series(source, &part, &mut outcome).await;
                }
                Err(error) => outcome.failure = Some(error.into()),
            }
            if outcome.failure.is_some() {
                break;
            }
        }
        // Those that were submitted already count if they are stored.
        for (_, points, commit) in waiting {
            if commit.wait().await.is_ok() {
                outcome.stored += points;
            }
        }
        outcome
    }

    /// Stores each series of a part for itself, after there were too many. Some of them may exist already.
    async fn store_series<S: Source>(
        &mut self,
        source: &mut S,
        part: &S::Part,
        outcome: &mut Outcome,
    ) {
        let mut commits = Vec::new();
        for piece in source.series(part) {
            match self.submit(piece.write).await {
                Ok(commit) => commits.push((piece.part, piece.points, commit)),
                Err(refusal) => {
                    outcome.failure = Some(refusal);
                    break;
                }
            }
        }
        for (part, points, commit) in commits {
            match commit.wait().await {
                Ok(()) => outcome.stored += points,
                Err(error) if is_limit(&error) => {
                    source.refuse(&part, points);
                    outcome.limit.get_or_insert_with(|| error.into());
                }
                Err(error) => {
                    outcome.failure.get_or_insert_with(|| error.into());
                }
            }
        }
    }

    /// Queues a write, once its address can create the series in it.
    async fn submit(&mut self, write: Result<PreparedWrite, Refusal>) -> Result<Commit, Refusal> {
        let write = write?;
        let Services {
            engine,
            queue,
            new_series,
            monitor,
            ..
        } = self.services;
        let (series, due) = new_series.pay_for(engine, self.origin, &write);
        let mut paid = Paid {
            new_series,
            payment: Payment {
                origin: self.origin,
                series,
            },
            is_queued: false,
        };
        let mut parts = Parts::Ready(vec![write]);
        // The server only stops once this write is stored, which doesn't take long.
        let is_stopping = *self.shutdown.borrow();
        if let Some(due) = due.filter(|_| !is_stopping) {
            let started = Instant::now();
            let wait = due.saturating_duration_since(started);
            let Some(left) = self.wait_left.checked_sub(wait) else {
                let message = "this address creates more series than max_new_series_per_second; \
                               send everything again later";
                return Err(Refusal::new("DEADLINE_EXCEEDED", message));
            };
            self.wait_left = left;
            parts = parts.pack();
            tokio::select! {
                () = sleep_until(due) => {}
                _ = self.shutdown.wait_for(|stop| *stop) => {}
            }
            monitor.metrics.new_series_wait.add(started.elapsed());
        }
        let mut commits = queue.submit(parts, vec![paid.payment]).await;
        let commit = commits.pop().unwrap_or(Err(CommitError::Stopped))?;
        paid.is_queued = true;
        Ok(commit)
    }
}

/// Gives back what was taken from the budget of an address if the write is never queued, for example because the client
/// leaves.
struct Paid<'a> {
    new_series: &'a NewSeries,
    payment: Payment,
    is_queued: bool,
}

impl Drop for Paid<'_> {
    fn drop(&mut self) {
        if !self.is_queued {
            let Payment { origin, series } = self.payment;
            self.new_series.settle(origin, series, 0);
        }
    }
}

/// Whether a write was refused only because of the series that it would create.
fn is_limit(error: &CommitError) -> bool {
    matches!(
        error.code(),
        "SERIES_LIMIT" | "METRIC_SERIES_LIMIT" | "LABEL_VALUES_LIMIT" | "SERIES_MEMORY_LIMIT"
    )
}
