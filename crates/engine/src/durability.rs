//! When writes reach the disk, and the thread that synchronizes those that were acknowledged before.
//!
//! RFC 0007 describes what each mode guarantees.

use std::{
    cell::Cell,
    fmt, io,
    ops::{Deref, DerefMut},
    str::FromStr,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use nova_storage::WalError;
use thiserror::Error;
use tracing::warn;

use crate::{ActiveLog, EngineError, Shared, checkpoint::Stage};

/// When a write is acknowledged.
///
/// The end of the process never loses an acknowledged write. The modes differ in what happens when the
/// machine loses power or its operating system fails. The engine defaults to [`Durability::Group`], so that a program
/// that embeds it loses nothing unless it asks for that; the server defaults to [`Durability::Fast`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Durability {
    /// After a synchronization of its own. No acknowledged write is lost, and a failed synchronization
    /// refuses only one write.
    Always,
    /// After a synchronization that it shares with other writes. No acknowledged write is lost.
    #[default]
    Group,
    /// Before it is synchronized, as Redis does. Losing power loses acknowledged writes, up to those of a period that
    /// [`EngineOptions::max_unsynced`](crate::EngineOptions::max_unsynced) limits. The end of the process loses none.
    Fast,
}

impl Durability {
    const ALL: [Self; 3] = [Self::Always, Self::Group, Self::Fast];
    /// What [`Durability::Fast`] was called before it became the default. [`Durability::from_str`] still accepts it.
    pub const OLD_FAST_NAME: &'static str = "unsafe";

    /// Returns the name that [`Durability::from_str`] accepts.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::Group => "group",
            Self::Fast => "fast",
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
#[error("durability must be always, group, or fast")]
pub struct UnknownDurability;

impl FromStr for Durability {
    type Err = UnknownDurability;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        if name == Self::OLD_FAST_NAME {
            return Ok(Self::Fast);
        }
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

/// Since when the log's disk has kept a write or a synchronization waiting, so that automatic failover notices a disk
/// that hangs (RFC 0026). Read without a lock, since a voter asks twice a second.
///
/// Waits can overlap, since the threads that use the disk don't all keep the log locked. Each kind has a time of its
/// own, so that one that ends never hides another.
///
/// The background threads' work on the disk keeps writes waiting only while the thread that holds the log waits for
/// them, so it counts only then, and only from the later of the two starts.
#[derive(Debug)]
pub struct Busy {
    base: Instant,
    /// For each [`Waiter`], microseconds after `base`, plus 1, when its wait began. 0 while it doesn't wait.
    since: [AtomicU64; 5],
    /// Locked during [`Shared::sync_beside_writes`], before the log, so that only one thread is [`Waiter::Syncer`].
    syncing: Mutex<()>,
    /// How long the longest wait lasted that [`Busy::waited`] reports by itself, in microseconds.
    #[cfg(test)]
    longest: AtomicU64,
}

/// Who waits. Each waits at most once at a time.
#[derive(Clone, Copy, Debug)]
pub enum Waiter {
    /// A store or synchronization of the log while it is locked.
    Log,
    /// A synchronization by a background thread, which doesn't keep the log locked.
    Syncer,
    /// The thread that holds the log, for another thread, such as for room in memory.
    Blocked,
    /// A single operation of the thread that moves points to disk and merges segments.
    Checkpoint,
    /// A single operation of the thread that rolls points up.
    Rollup,
}

impl Default for Busy {
    fn default() -> Self {
        Self {
            base: Instant::now(),
            since: Default::default(),
            syncing: Mutex::default(),
            #[cfg(test)]
            longest: AtomicU64::new(0),
        }
    }
}

impl Busy {
    /// Notes that a wait for the disk begins. It ends when the result is dropped.
    pub fn wait(&self, waiter: Waiter) -> Waiting<'_> {
        self.begin(waiter);
        Waiting { busy: self, waiter }
    }

    /// Notes that a wait begins, which [`Busy::end`] ends.
    pub fn begin(&self, waiter: Waiter) {
        let micros = u64::try_from(self.base.elapsed().as_micros()).unwrap_or(u64::MAX - 1);
        let since = &self.since[waiter as usize];
        debug_assert_eq!(since.load(Ordering::Acquire), 0, "{waiter:?} waits twice");
        since.store(micros + 1, Ordering::Release);
    }

    pub fn end(&self, waiter: Waiter) {
        #[cfg(test)]
        self.note_longest(waiter);
        self.since[waiter as usize].store(0, Ordering::Release);
    }

    /// Notes how long a wait lasted that ends now, if it is the longest. A wait for another thread counts only while
    /// that thread waits for the disk, so it isn't noted.
    #[cfg(test)]
    fn note_longest(&self, waiter: Waiter) {
        let since = self.since[waiter as usize].load(Ordering::Acquire);
        if since != 0 && !matches!(waiter, Waiter::Blocked) {
            let now = u64::try_from(self.base.elapsed().as_micros()).unwrap_or(u64::MAX);
            self.longest
                .fetch_max(now.saturating_sub(since - 1), Ordering::Relaxed);
        }
    }

    /// Returns how long the longest wait lasted that [`Busy::waited`] reports by itself.
    #[cfg(test)]
    pub fn longest(&self) -> Duration {
        Duration::from_micros(self.longest.load(Ordering::Relaxed))
    }

    /// Returns for how long the oldest wait that keeps writes waiting has lasted, and hasn't ended.
    pub fn waited(&self) -> Duration {
        let begun = |waiter: Waiter| match self.since[waiter as usize].load(Ordering::Acquire) {
            0 => None,
            since => Some(since),
        };
        let log = [Waiter::Log, Waiter::Syncer]
            .into_iter()
            .filter_map(begun)
            .min();
        let background = [Waiter::Checkpoint, Waiter::Rollup]
            .into_iter()
            .filter_map(begun)
            .min();
        let blocked = begun(Waiter::Blocked)
            .zip(background)
            .map(|(blocked, disk)| blocked.max(disk));
        match log.into_iter().chain(blocked).min() {
            None => Duration::ZERO,
            Some(since) => self
                .base
                .elapsed()
                .saturating_sub(Duration::from_micros(since - 1)),
        }
    }
}

impl Busy {
    /// Notes a wait for the disk if this thread holds the log, since every write waits then. It ends when the result is
    /// dropped. Only around a single operation on the disk, never one that waits for another thread or notes a wait of
    /// its own.
    pub fn on_disk(&self) -> Option<Waiting<'_>> {
        HOLDS_LOG.get().then(|| self.wait(Waiter::Log))
    }

    /// Notes that this thread waits for another one, if it holds the log. It ends when the result is dropped.
    pub fn on_others(&self) -> Option<Waiting<'_>> {
        HOLDS_LOG.get().then(|| self.wait(Waiter::Blocked))
    }
}

thread_local! {
    /// Whether this thread holds the log.
    static HOLDS_LOG: Cell<bool> = const { Cell::new(false) };
}

/// The locked log. While it is held, [`Busy::on_disk`] counts what this thread does on the disk.
pub(crate) struct LockedLog<'a>(MutexGuard<'a, ActiveLog>);

impl<'a> LockedLog<'a> {
    pub(crate) fn new(log: MutexGuard<'a, ActiveLog>) -> Self {
        HOLDS_LOG.set(true);
        Self(log)
    }
}

impl Deref for LockedLog<'_> {
    type Target = ActiveLog;

    fn deref(&self) -> &ActiveLog {
        &self.0
    }
}

impl DerefMut for LockedLog<'_> {
    fn deref_mut(&mut self) -> &mut ActiveLog {
        &mut self.0
    }
}

impl Drop for LockedLog<'_> {
    fn drop(&mut self) {
        HOLDS_LOG.set(false);
    }
}

/// Notes each single operation of a background thread on the disk.
pub struct BackgroundWatch {
    pub shared: Arc<Shared>,
    pub waiter: Waiter,
}

impl nova_storage::OperationWatch for BackgroundWatch {
    fn begin(&self) {
        self.shared.busy.begin(self.waiter);
        #[cfg(test)]
        if let Some(call) = &self.shared.hook.background_disk {
            call(self.waiter);
        }
    }

    fn end(&self) {
        self.shared.busy.end(self.waiter);
    }
}

/// A wait for the disk, which ends when this is dropped.
pub struct Waiting<'a> {
    busy: &'a Busy,
    waiter: Waiter,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.busy.end(self.waiter);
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
    /// This keeps the promise of [`Durability::Fast`] however slow the disk is. While the disk
    /// fails, it refuses writes.
    pub fn sync_if_due(&self, log: &mut ActiveLog) -> Result<(), EngineError> {
        if log.is_suspect {
            return self.leave_suspect_log(log);
        }
        if self.is_sync_due(log) {
            self.sync_log(log)?;
        }
        Ok(())
    }

    /// Starts a new log if a failure may have cost this one something that wasn't synchronized. Until that works, nothing
    /// may be added: a start cuts the log where something is missing, and would lose every write after it, although those
    /// were synchronized.
    pub fn leave_suspect_log(&self, log: &mut ActiveLog) -> Result<(), EngineError> {
        // A new log must not hide a command that wasn't carried out. Carrying out a deletion starts one itself.
        self.finish_command(log)?;
        if !log.is_suspect {
            return Ok(());
        }
        let result = self.try_replace_log(log);
        if result.is_err() {
            self.metrics.log_failures.increment();
        }
        self.lock_failures().log = result.as_ref().err().map(ToString::to_string);
        result
    }

    /// Notes that adding to the log failed. Some systems drop what they failed to write, and then report success. So
    /// everything that wasn't synchronized before can be gone too, even if that was only a mark.
    pub fn suspect_unsynced(&self, log: &mut ActiveLog) {
        log.is_suspect |= self.lock_unsynced().oldest().is_some() || log.wal.has_unsynced_end();
    }

    /// Returns whether [`Shared::sync_if_due`] would synchronize the log.
    pub fn is_sync_due(&self, log: &ActiveLog) -> bool {
        log.is_suspect || self.unsynced_for() >= self.max_unsynced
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
        if let Err(error) = self.finish_previous(log) {
            let result = Err(error);
            // Only the time of a success counts.
            self.finish_sync(log, Instant::now(), &result);
            return result;
        }
        // A mark for the log before is no write, but the writes after it count only once it is durable.
        if !log.is_suspect && self.lock_unsynced().oldest().is_none() && !log.wal.has_unsynced_end()
        {
            return Ok(());
        }
        let started = Instant::now();
        let waiting = self.busy.wait(Waiter::Log);
        let result = self.reach(Stage::LogSync).and_then(|()| log.wal.flush());
        drop(waiting);
        self.finish_sync(log, started, &result);
        if result.is_ok() {
            *self.lock_unsynced() = Unsynced::default();
        }
        result
    }

    /// Makes the log before durable through its end, if it isn't yet, and notes that in the log that takes writes. The
    /// caller holds that one, so writes wait meanwhile.
    pub fn finish_previous(&self, log: &mut ActiveLog) -> Result<(), WalError> {
        let Some((number, syncer)) = self.previous_to_sync()? else {
            return Ok(());
        };
        let waiting = self.busy.wait(Waiter::Log);
        let result = self.sync_log_before(&syncer);
        drop(waiting);
        self.note_previous_sync(number, result)?;
        self.note_previous(log, number)
    }

    /// Makes the log before durable through its end, if there is one, without the log: the thread that moves points to
    /// disk calls it, and writes can wait for that thread while they hold the log. Returns the number of the log that
    /// is durable now. The mark follows from a thread that holds the log. The wait counts as `waiter`'s, if that is
    /// given.
    ///
    /// A switch wakes the thread that moves points to disk, which usually calls this before the thread that
    /// synchronizes gets to it. So the call there and the one in [`Shared::sync_contents`] both keep writes in the new
    /// log from counting as durable before the log before is, and the power-loss tests only fail once both are gone.
    /// Neither is redundant.
    pub fn sync_previous(&self, waiter: Option<Waiter>) -> Result<Option<u64>, WalError> {
        let Some((number, syncer)) = self.previous_to_sync()? else {
            return Ok(None);
        };
        let waiting = waiter.map(|waiter| self.busy.wait(waiter));
        let result = self.sync_log_before(&syncer);
        drop(waiting);
        self.note_previous_sync(number, result)?;
        Ok(Some(number))
    }

    /// Adds the mark for the log before with that number, which was synchronized, unless another thread holds the log.
    /// The thread that moves points to disk calls it: writes can wait for that thread while they hold the log, and
    /// the mark then follows with the next synchronization that holds it.
    pub fn mark_previous_unless_busy(&self, number: u64) {
        if let Some(mut log) = self.try_lock_log() {
            // A failure makes the log suspect, which writes report.
            let _ = self.note_previous(&mut log, number);
        }
    }

    /// Returns the number of the log before, and what synchronizes it. Fails if a synchronization of it ever failed.
    fn previous_to_sync(&self) -> Result<Option<(u64, nova_storage::LogSync)>, WalError> {
        let mut previous = self.lock_previous();
        let Some(previous) = previous.as_mut() else {
            return Ok(None);
        };
        if previous.syncer.has_failed() {
            previous.note_failure(previous.syncer.has_failed_for_space());
        }
        if previous.failed {
            return Err(previous_failed(previous.failed_full));
        }
        Ok(Some((previous.number, previous.syncer.clone())))
    }

    fn sync_log_before(&self, syncer: &nova_storage::LogSync) -> Result<(), WalError> {
        self.reach(Stage::PreviousLogSync)
            .and_then(|()| syncer.sync())
            // A sync at the same time, from another thread, may have failed.
            .and_then(|()| check_previous(syncer))
    }

    /// Remembers a failed synchronization of the log before with that number: a later success proves nothing.
    fn note_previous_sync(
        &self,
        number: u64,
        result: Result<(), WalError>,
    ) -> Result<(), WalError> {
        if let Err(error) = &result
            && let Some(previous) = self
                .lock_previous()
                .as_mut()
                .filter(|previous| previous.number == number)
        {
            previous.note_failure(error.code() == "DISK_FULL");
        }
        result
    }

    /// Returns whether a synchronization of the log before failed. Its points then go to a segment before anything is
    /// confirmed again.
    pub fn has_failed_previous(&self) -> bool {
        self.lock_previous()
            .as_ref()
            .is_some_and(|previous| previous.failed)
    }

    /// After a synchronization of the log before failed, waits until its points are in segments and it is let go of,
    /// but at most for `limit`, and not at all if the background thread fails or is gone. A new log began with the
    /// failure, and its points are sealed, so only the thread's next checkpoint is needed: nothing starts another log.
    /// Takes no lock while it waits, so writes and the checkpoint go on. Returns whether the log before is in doubt no
    /// longer.
    pub fn wait_for_failed_previous(&self, limit: Duration) -> bool {
        if !self.has_failed_previous() {
            return true;
        }
        let until = Instant::now() + limit;
        self.signals.request();
        while self.has_failed_previous() {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() || self.signals.is_failing_or_stopping() {
                return false;
            }
            self.signals.wait_for_change(left.min(FAILED_PREVIOUS_LOOK));
        }
        true
    }

    /// Lets go of the log before if a synchronization of it failed and the manifest no longer needs it, since its
    /// points are in segments. It never gets the mark. A start doesn't look at it then, as it begins before
    /// `first_log`. Doesn't need the log.
    pub fn release_failed_previous(&self, first_log: u64) {
        let mut previous = self.lock_previous();
        if !previous
            .as_ref()
            .is_some_and(|previous| previous.failed && previous.number < first_log)
        {
            return;
        }
        *previous = None;
        drop(previous);
        warn!(
            "the points of a log whose synchronization failed are in segments now, so writes are confirmed again"
        );
        if let Some(replication) = self.replication.get() {
            replication.note_previous_durable();
        }
    }

    /// Adds the mark that says that the log before is durable through its end, if it is still the one with that number,
    /// which was synchronized. Writes after the mark came later.
    pub fn note_previous(&self, log: &mut ActiveLog, number: u64) -> Result<(), WalError> {
        let mut pending = self.lock_previous();
        if pending
            .as_ref()
            .is_none_or(|previous| previous.number != number)
        {
            return Ok(());
        }
        // A synchronization from another thread may have failed meanwhile.
        if let Some(previous) = pending.as_ref().filter(|previous| previous.failed) {
            return Err(previous_failed(previous.failed_full));
        }
        let Some(previous) = pending.take() else {
            return Ok(());
        };
        drop(pending);
        // Nothing is added to a log that can have lost something. The log before is durable all the same, since its
        // synchronization succeeded and none failed. A start that needs the mark finds that log whole and adds it.
        if log.is_suspect {
            if let Some(replication) = self.replication.get() {
                replication.note_previous_durable();
            }
            return Ok(());
        }
        let before = log.wal.bytes();
        let waiting = self.busy.on_disk();
        let result = log.wal.note_previous(nova_storage::Previous {
            number: previous.number,
            salt: previous.salt,
            len: previous.len,
        });
        drop(waiting);
        if let Err(error) = result {
            self.suspect_unsynced(log);
            *self.lock_previous() = Some(previous);
            return Err(error);
        }
        let bytes = log.wal.bytes() - before;
        self.metrics.log_bytes.add(bytes);
        log.bytes += bytes;
        if let Some(replication) = self.replication.get() {
            replication.note_previous_durable();
        }
        Ok(())
    }

    /// Makes everything durable that the log had before this call, without keeping the log locked, so that writes go on
    /// meanwhile. Only for threads that no write waits for. A failure is noted, so the next write tries again.
    ///
    /// With `is_for_values`, that includes a mark at the end, since values that came before the mark for the log before
    /// count only once that is durable. Otherwise only writes are a reason to synchronize, and a mark follows them. It
    /// is no reason for the next time, or an idle database would synchronize forever.
    ///
    /// Another thread can lock the log and synchronize it at the same time, but only one at a time does it this way.
    pub fn sync_beside_writes(&self, is_for_values: bool) -> Result<(), WalError> {
        let syncing = self.busy.syncing.lock();
        let _syncing = syncing.unwrap_or_else(PoisonError::into_inner);
        // The log before first: the one that takes writes counts as synchronized only after it. A switch can leave
        // another one before the log is locked again.
        let mut log = loop {
            let synced = match self.sync_previous(Some(Waiter::Syncer)) {
                Ok(synced) => synced,
                Err(error) => {
                    let result = Err(error);
                    self.finish_sync(&mut self.lock_log(), Instant::now(), &result);
                    return result;
                }
            };
            let mut log = self.lock_log();
            if let Some(number) = synced
                && let Err(error) = self.note_previous(&mut log, number)
            {
                let result = Err(error);
                self.finish_sync(&mut log, Instant::now(), &result);
                return result;
            }
            if self.lock_previous().is_none() {
                break log;
            }
        };
        if log.is_suspect {
            // This was reported, and is tried again.
            return self.sync_log(&mut log);
        }
        let has_writes = self.lock_unsynced().start();
        let has_mark = is_for_values && log.wal.has_unsynced_end();
        if !has_writes && !has_mark {
            return Ok(());
        }
        let number = log.number;
        let syncer = log.wal.syncer();
        drop(log);

        let started = Instant::now();
        let waiting = self.busy.wait(Waiter::Syncer);
        let result = self.reach(Stage::LogSync).and_then(|()| syncer.sync());
        drop(waiting);
        let mut log = self.lock_log();
        let has_succeeded = result.is_ok();
        // One at the same time, from a thread that held the log, may have failed. The system can tell only one of the
        // two, so this one proves nothing then. That thread has noted it, since it noted it before it let go of the log.
        let result = result.and_then(|()| check_previous(&syncer));
        let is_noted = has_succeeded && result.is_err() && log.is_suspect;
        // Otherwise the log was synchronized and replaced in the meantime, and its points are moving to
        // a segment.
        if log.number == number && !is_noted {
            self.finish_sync(&mut log, started, &result);
            // Writes that follow would add it anyway, but there may be none for a while.
            if result.is_ok() && !is_for_values {
                self.mark_log(&mut log);
            }
        }
        result
    }

    /// Notes in the log how far it was synchronized, if that changed since the last mark.
    pub fn mark_log(&self, log: &mut ActiveLog) {
        // What the system said about it is not to be trusted anymore.
        if log.is_suspect {
            return;
        }
        let before = log.wal.bytes();
        let waiting = self.busy.on_disk();
        let marked = log.wal.mark();
        drop(waiting);
        if let Err(error) = marked {
            warn!(%error, "failed to note in the log how far it was synchronized");
            self.suspect_unsynced(log);
        }
        let bytes = log.wal.bytes() - before;
        self.metrics.log_bytes.add(bytes);
        log.bytes += bytes;
    }

    /// Makes what a start found in the log durable, and notes that in it. A loss of power can't take it anymore then.
    pub fn sync_after_start(&self) {
        let mut log = self.lock_log();
        if let Err(error) = self.finish_previous(&mut log) {
            warn!(%error, "failed to synchronize the log before the last one; writes are refused until it succeeds");
            log.is_suspect = true;
            return;
        }
        // Reading the log can have removed an unfinished write from its end.
        let waiting = self.busy.on_disk();
        let result = log.wal.reread_length().and_then(|()| log.wal.flush());
        drop(waiting);
        log.bytes = log.wal.bytes();
        match result {
            Ok(()) => self.mark_log(&mut log),
            Err(error) => {
                warn!(%error, "failed to synchronize the log; writes are refused until it succeeds");
                log.is_suspect = true;
            }
        }
    }

    fn finish_sync(&self, log: &mut ActiveLog, started: Instant, result: &Result<(), WalError>) {
        if let Err(error) = result {
            warn!(
                %error,
                see = "docs/guides/problems/sync-failed.md",
                "failed to synchronize the log; writes are refused until it succeeds"
            );
            log.is_suspect = true;
            self.lock_unsynced().fail();
            self.metrics.log_sync_failures.increment();
        } else {
            self.lock_unsynced().in_progress = None;
            self.metrics.log_sync_seconds.record(started.elapsed());
            if let Some(replication) = self.replication.get() {
                replication.notify();
            }
        }
        self.lock_failures().sync = result.as_ref().err().map(ToString::to_string);
    }
}

/// Returns an error if a synchronization of the log before ever failed: a later success proves nothing.
fn check_previous(syncer: &nova_storage::LogSync) -> Result<(), WalError> {
    if syncer.has_failed() {
        return Err(previous_failed(syncer.has_failed_for_space()));
    }
    Ok(())
}

/// Why nothing is confirmed while the log before is in doubt. If that is for lack of space, writes are refused as on
/// a full disk: a client that frees space and tries again succeeds once the points are in segments.
fn previous_failed(is_full: bool) -> WalError {
    let kind = if is_full {
        io::ErrorKind::StorageFull
    } else {
        io::ErrorKind::Other
    };
    io::Error::new(
        kind,
        "a synchronization of the log before failed, so writes are confirmed again only once its points are in segments",
    )
    .into()
}

/// How often [`Shared::wait_for_failed_previous`] looks again, in case it missed the thread's news.
const FAILED_PREVIOUS_LOOK: Duration = Duration::from_millis(50);

/// How long [`Engine::flush`](crate::Engine::flush) waits at most for the points of a log whose synchronization
/// failed to reach segments. A server waits as long for its connections to end when it stops, and the two together
/// stay far below the time a service manager gives a stop.
pub const FAILED_PREVIOUS_WAIT: Duration = Duration::from_secs(5);

/// How long a sync may go without a mark when no writes follow. See [`nova_storage::Mark`].
pub const MARK_PERIOD: Duration = Duration::from_secs(1);

/// Starts the thread that synchronizes the log if writes don't wait for that ([`Durability::Fast`]). In any case, it
/// notes in the log how far it was synchronized when no writes follow, and seals the active segment once it is old
/// enough.
pub fn start_syncer(shared: Arc<Shared>) -> io::Result<JoinHandle<()>> {
    let sync = shared.durability == Durability::Fast;
    // Half of the limit for waiting, and half for the disk. Writes only wait if that isn't enough.
    let period = if sync {
        (shared.max_unsynced / 2).max(Duration::from_millis(1))
    } else {
        MARK_PERIOD
    };
    #[cfg(test)]
    let period = shared.hook.mark_period.unwrap_or(period);
    thread::Builder::new()
        .name("nova-log-sync".into())
        .spawn(move || {
            while !shared.signals.wait_for_stop(period) {
                if sync {
                    // A failure was reported, and the next write or the next round here tries again.
                    let _ = shared.sync_beside_writes(false);
                } else {
                    shared.mark_log(&mut shared.lock_log());
                }
                shared.retry_unfinished();
                shared.seal_if_old();
            }
            let _ = shared.sync_log(&mut shared.lock_log());
        })
}

#[cfg(test)]
mod tests;
