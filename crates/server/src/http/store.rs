//! Storing the points of one request, which can be more than one record of the log holds.

use std::collections::VecDeque;

use nova_engine::PreparedWrite;

use crate::{
    Services,
    commands::Refusal,
    writer::{Commit, CommitError, Parts},
};

/// Most parts of one request that wait to be stored at the same time. Each is at most as large as a record.
const MAX_WAITING: usize = 64;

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

/// No series are created while the machine is short of memory. That passes by itself.
const MEMORY_SHORT: &str = "MEMORY_SHORT";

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
}

impl<'a> Writer<'a> {
    pub const fn new(services: &'a Services) -> Self {
        Self { services }
    }

    /// Stores all points, and waits for that.
    ///
    /// If some can't be stored because they would create too many series, all others are. After any other failure,
    /// nothing more is tried, since the client has to send everything again anyway.
    pub async fn store<S: Source>(&self, source: &mut S) -> Outcome {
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
    async fn store_series<S: Source>(&self, source: &mut S, part: &S::Part, outcome: &mut Outcome) {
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
                    // If others need fewer series but this one only has to wait, sending all of it again helps.
                    if outcome.limit.is_none() || error.code() == MEMORY_SHORT {
                        outcome.limit = Some(error.into());
                    }
                }
                Err(error) => {
                    outcome.failure.get_or_insert_with(|| error.into());
                }
            }
        }
    }

    /// Queues a write.
    async fn submit(&self, write: Result<PreparedWrite, Refusal>) -> Result<Commit, Refusal> {
        let parts = Parts::Ready(vec![write?]);
        let mut commits = self.services.queue.submit(parts).await;
        let commit = commits.pop().unwrap_or(Err(CommitError::Stopped));
        commit.map_err(Refusal::from)
    }
}

/// Whether a write was refused only because of the series that it would create, so that all other points can be stored.
fn is_limit(error: &CommitError) -> bool {
    matches!(
        error.code(),
        "SERIES_LIMIT"
            | "METRIC_SERIES_LIMIT"
            | "LABEL_VALUES_LIMIT"
            | "SERIES_MEMORY_LIMIT"
            | MEMORY_SHORT
    )
}
