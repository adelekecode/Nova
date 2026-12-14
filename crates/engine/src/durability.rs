//! When writes reach the disk, and the thread that synchronizes those that were acknowledged before.
//!
//! RFC 0007 describes what each mode guarantees.

use std::{
    fmt, io,
    str::FromStr,
    sync::Arc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use nova_storage::WalError;
use thiserror::Error;
use tracing::warn;

use crate::{ActiveLog, Shared, checkpoint::Stage};

/// When a write is acknowledged.
///
/// The end of the process never loses an acknowledged write. The modes differ in what happens when the
/// machine loses power or its operating system fails.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Durability {
    /// After a synchronization of its own. No acknowledged write is lost, and a failed synchronization
    /// refuses only one write.
    Always,
    /// After a synchronization that it shares with other writes. No acknowledged write is lost.
    #[default]
    Group,
    /// Before it is synchronized. Acknowledged writes can be lost, up to those of a period that
    /// [`EngineOptions::max_unsynced`](crate::EngineOptions::max_unsynced) limits.
    Unsafe,
}

impl Durability {
    const ALL: [Self; 3] = [Self::Always, Self::Group, Self::Unsafe];

    /// Returns the name that [`Durability::from_str`] accepts.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::Group => "group",
            Self::Unsafe => "unsafe",
        }
    }
}

impl fmt::Display for Durability {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

/// The name of a durability mode was not known.
#[derive(Debug, Error, Eq, PartialEq)]
#[error("durability must be always, group, or unsafe")]
pub struct UnknownDurability;

impl FromStr for Durability {
    type Err = UnknownDurability;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        let mut modes = Self::ALL.into_iter();
        modes
            .find(|mode| mode.name() == name)
            .ok_or(UnknownDurability)
    }
}

/// When the oldest writes were added that may not be durable. Only changed while the log is locked.
#[derive(Debug, Default)]
pub struct Unsynced {
    waiting: Option<Instant>,
    /// Those that the background thread is synchronizing.
    in_progress: Option<Instant>,
}

impl Unsynced {
    pub fn oldest(&self) -> Option<Instant> {
        // Writes in progress are always older than waiting ones.
        self.in_progress.or(self.waiting)
    }

    fn add(&mut self, time: Instant) {
        self.waiting.get_or_insert(time);
    }

    fn start(&mut self) -> bool {
        self.in_progress = self.waiting.take();
        self.in_progress.is_some()
    }

    fn fail(&mut self) {
        self.waiting = self.oldest();
        self.in_progress = None;
    }
}

impl Shared {
    /// Returns for how long acknowledged writes have not been durable.
    pub fn unsynced_for(&self) -> Duration {
        let oldest = self.lock_unsynced().oldest();
        oldest.map_or(Duration::ZERO, |time| time.elapsed())
    }

    /// Records writes that were added to the log but not synchronized.
    pub fn add_unsynced(&self, since: Instant) {
        self.lock_unsynced().add(since);
    }

    /// Synchronizes the log before more writes are added, if earlier ones must not wait any longer.
    ///
    /// This keeps the promise of [`Durability::Unsafe`] however slow the disk is. While the disk
    /// fails, it refuses writes.
    pub fn sync_if_due(&self, log: &mut ActiveLog, points: usize) -> Result<(), WalError> {
        // Without room, the next writes can wait for long while they keep the log locked.
        if log.is_suspect
            || self.unsynced_for() >= self.max_unsynced
            || !self.read_memory().has_room_for(points)
        {
            self.sync_log(log)?;
        }
        Ok(())
    }

    /// Makes everything in the log durable.
    pub fn sync_log(&self, log: &mut ActiveLog) -> Result<(), WalError> {
        self.sync_contents(log)?;
        if log.is_suspect {
            // Some systems drop what they failed to write, and then report success. The points are
            // still in memory, so moving them to a segment stores them again.
            self.replace_log(log);
        }
        Ok(())
    }

    /// Does the same as [`Shared::sync_log`], but relies on the system's word after a failure.
    pub fn sync_contents(&self, log: &mut ActiveLog) -> Result<(), WalError> {
        if !log.is_suspect && self.lock_unsynced().oldest().is_none() {
            return Ok(());
        }
        let started = Instant::now();
        let result = self.reach(Stage::LogSync).and_then(|()| log.wal.flush());
        self.finish_sync(log, started, &result);
        if result.is_ok() {
            *self.lock_unsynced() = Unsynced::default();
        }
        result
    }

    /// Synchronizes the log without keeping it locked, so that writes can go on.
    fn sync_in_background(&self) {
        let mut log = self.lock_log();
        if log.is_suspect {
            // This was reported, and is tried again.
            let _ = self.sync_log(&mut log);
            return;
        }
        if !self.lock_unsynced().start() {
            return;
        }
        let number = log.number;
        let syncer = log.wal.syncer();
        drop(log);

        let started = Instant::now();
        let result = self.reach(Stage::LogSync).and_then(|()| syncer.sync());
        let mut log = self.lock_log();
        // Otherwise the log was synchronized and replaced in the meantime, and its points are moving to
        // a segment.
        if log.number == number {
            self.finish_sync(&mut log, started, &result);
        }
    }

    fn finish_sync(&self, log: &mut ActiveLog, started: Instant, result: &Result<(), WalError>) {
        if let Err(error) = result {
            warn!(%error, "failed to synchronize the log; writes are refused until it succeeds");
            log.is_suspect = true;
            self.lock_unsynced().fail();
            self.metrics.log_sync_failures.increment();
        } else {
            self.lock_unsynced().in_progress = None;
            self.metrics.log_sync_seconds.record(started.elapsed());
        }
        self.lock_failures().sync = result.as_ref().err().map(ToString::to_string);
    }
}

/// Starts the thread that synchronizes the log while writes don't wait for it.
pub fn start_syncer(shared: Arc<Shared>) -> io::Result<JoinHandle<()>> {
    // Half of the limit for waiting, and half for the disk. Writes only wait if that isn't enough.
    let period = (shared.max_unsynced / 2).max(Duration::from_millis(1));
    thread::Builder::new()
        .name("nova-log-sync".into())
        .spawn(move || {
            while !shared.signals.wait_for_stop(period) {
                shared.sync_in_background();
            }
            let _ = shared.sync_log(&mut shared.lock_log());
        })
}

#[cfg(test)]
mod tests;
