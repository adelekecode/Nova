//! Limits on what a query may use, and the running total of what it has used.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use nova_types::SeriesKey;

use crate::{Explain, QueryError, TimeRange};

/// Points of a series that could be in an answer, but can't be read. The answer goes on without them, so a sum or a
/// count over this time can be too small, and an earlier value of a point can show instead of the one that was lost.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Incomplete {
    /// The series itself, also when the answer has groups.
    pub series: SeriesKey,
    /// The time in which points are missing, within the range of the query.
    pub range: TimeRange,
    /// How many points are missing at most, if that is known.
    pub points: Option<u64>,
}

/// How many points to process between looking at the clock and the cancellation.
const POINTS_PER_CHECK: u64 = 4096;

/// The most a single query may use. Exceeding any limit fails the query.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    /// Series the selector may match.
    pub max_series: usize,
    /// Points in the chunks that have to be read. Chunks answered from statistics are free.
    pub max_points_scanned: u64,
    /// Points in the result, over all series.
    pub max_result_points: u64,
    /// Estimated bytes held at once for the lists of series that are found, chunks, and results, each counted before
    /// it is made. A source counts what it holds for the query, such as its own list of the series, and not the
    /// memory that it keeps anyway.
    pub max_memory_bytes: u64,
    /// How long the query may run. This is checked between chunks and regularly within them, so a
    /// query can overrun by the time it takes to read one chunk.
    pub timeout: Duration,
}

/// Conservative starting values for a machine with a few gigabytes of memory.
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_series: 10_000,
            max_points_scanned: 50_000_000,
            max_result_points: 1_000_000,
            max_memory_bytes: 256 * 1024 * 1024,
            timeout: Duration::from_secs(30),
        }
    }
}

/// Tells the time, so that tests can control it.
pub trait Clock {
    /// The current time, which never goes backwards.
    fn now(&self) -> Instant;
}

/// The operating system's monotonic clock.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// Stops a running query from another thread, and says how much memory it holds. Clones control the same query.
#[derive(Clone, Debug, Default)]
pub struct Cancellation(Arc<Shared>);

#[derive(Debug, Default)]
struct Shared {
    cancelled: AtomicBool,
    memory_bytes: AtomicU64,
}

impl Cancellation {
    /// Creates a cancellation that has not been requested yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Asks the query to stop. This cannot be undone.
    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::Relaxed);
    }

    /// Returns whether the query was asked to stop.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::Relaxed)
    }

    /// Returns the memory that the query holds now, as it counts it toward `max_memory_bytes`.
    #[must_use]
    pub fn memory_bytes(&self) -> u64 {
        self.0.memory_bytes.load(Ordering::Relaxed)
    }

    /// Shows the memory that the query holds now, for work that doesn't count it with a [`Budget`].
    pub fn show_memory(&self, bytes: u64) {
        self.0.memory_bytes.store(bytes, Ordering::Relaxed);
    }
}

/// Tracks what a running query uses. Anything that would exceed a limit is refused before it
/// happens.
pub struct Budget<'a> {
    limits: &'a Limits,
    clock: &'a dyn Clock,
    cancellation: &'a Cancellation,
    started: Instant,
    points_until_check: u64,
    memory_bytes: u64,
    /// Whether the query gave its answer, which keeps the memory of the answer counted.
    answered: bool,
    pub explain: Explain,
    /// What the answer lacks.
    pub incomplete: Vec<Incomplete>,
}

/// A query that ends without an answer has given back all its memory, so it shows that it holds none.
impl Drop for Budget<'_> {
    fn drop(&mut self) {
        if !self.answered {
            self.memory_bytes = 0;
            self.show_memory();
        }
    }
}

impl<'a> Budget<'a> {
    pub fn new(limits: &'a Limits, clock: &'a dyn Clock, cancellation: &'a Cancellation) -> Self {
        Self {
            limits,
            clock,
            cancellation,
            started: clock.now(),
            points_until_check: POINTS_PER_CHECK,
            memory_bytes: 0,
            answered: false,
            explain: Explain::default(),
            incomplete: Vec::new(),
        }
    }

    /// Notes that points of a series that could be in the answer can't be read.
    pub fn add_incomplete(
        &mut self,
        series: &SeriesKey,
        range: TimeRange,
        points: Option<u64>,
    ) -> Result<(), QueryError> {
        let bytes = size_of::<Incomplete>() + series.metric.as_str().len();
        let labels = series
            .labels
            .iter()
            .map(|(name, value)| name.len() + value.len());
        self.hold_memory((bytes + labels.sum::<usize>()) as u64)?;
        self.incomplete.push(Incomplete {
            series: series.clone(),
            range,
            points,
        });
        Ok(())
    }

    /// Fails if the query was cancelled or has run out of time.
    pub fn check(&self) -> Result<(), QueryError> {
        if self.cancellation.is_cancelled() {
            return Err(QueryError::Cancelled);
        }
        let elapsed = self.clock.now().saturating_duration_since(self.started);
        if elapsed >= self.limits.timeout {
            return Err(QueryError::DeadlineExceeded(self.limits.timeout));
        }
        Ok(())
    }

    /// Counts a processed point, running [`Budget::check`] every so often.
    pub fn tick(&mut self) -> Result<(), QueryError> {
        self.work(1)
    }

    /// Like [`Budget::tick`], for many points or values at once.
    pub fn work(&mut self, values: u64) -> Result<(), QueryError> {
        if values < self.points_until_check {
            self.points_until_check -= values;
            return Ok(());
        }
        self.points_until_check = POINTS_PER_CHECK;
        self.check()
    }

    /// Accounts for a chunk that is about to be read.
    pub fn scan_chunk(&mut self, points: u64) -> Result<(), QueryError> {
        let limit = self.limits.max_points_scanned;
        let total = self.explain.points_scanned.saturating_add(points);
        if total > limit {
            return Err(QueryError::ScanLimit(limit));
        }
        self.explain.points_scanned = total;
        self.explain.chunks_read += 1;
        Ok(())
    }

    /// Accounts for a point that is about to be added to the result.
    pub fn return_point(&mut self) -> Result<(), QueryError> {
        self.return_points(1)
    }

    /// Accounts for points that are about to be added to the result.
    pub fn return_points(&mut self, count: u64) -> Result<(), QueryError> {
        let limit = self.limits.max_result_points;
        let total = self.explain.points_returned.saturating_add(count);
        if total > limit {
            return Err(QueryError::ResultLimit(limit));
        }
        self.explain.points_returned = total;
        Ok(())
    }

    pub fn hold_memory(&mut self, bytes: u64) -> Result<(), QueryError> {
        let limit = self.limits.max_memory_bytes;
        let total = self.memory_bytes.saturating_add(bytes);
        if total > limit {
            return Err(QueryError::MemoryLimit(limit));
        }
        self.memory_bytes = total;
        self.explain.peak_memory_bytes = self.explain.peak_memory_bytes.max(total);
        self.show_memory();
        Ok(())
    }

    /// Gives back memory taken with [`Budget::hold_memory`].
    pub fn release_memory(&mut self, bytes: u64) {
        self.memory_bytes -= bytes;
        self.show_memory();
    }

    /// Ends the query with its answer, whose memory stays counted, and returns what it did and what the answer lacks.
    pub fn answer(mut self) -> (Explain, Vec<Incomplete>) {
        self.answered = true;
        (
            std::mem::take(&mut self.explain),
            std::mem::take(&mut self.incomplete),
        )
    }

    /// Lets others see through the cancellation how much the query holds.
    fn show_memory(&self) {
        self.cancellation.show_memory(self.memory_bytes);
    }
}
