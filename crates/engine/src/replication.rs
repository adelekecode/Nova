//! What the engine does for replication (RFC 0021): it gives each change a position, keeps logs for replicas that were
//! away, reads what is durable for them, and stores what a primary sent.
//!
//! A position is the number of changes since the stream began. Each log that is written with replication turned on
//! says at its beginning how many came before it, so the position of every write follows from its place.

use std::{
    path::Path,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering::Relaxed},
    },
};

use nova_storage::{Change, LogPosition, LogSync, Wal, WalError, WalFrame, read_changes};
use tracing::{info, warn};

use crate::{
    ActiveLog, Engine, EngineError, Origin, PreparedWrite, Shared,
    commands::{Command, Record},
    last_change::LastChange,
    logged::Logged,
    logs,
    rollups::Rounds,
};

/// How to give changes positions. See [`EngineOptions::replication`](crate::EngineOptions::replication).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReplicationOptions {
    /// The ID of the stream. Logs of another stream don't count.
    pub stream: [u8; 16],
    /// The current term: its number and ID. New logs belong to it.
    pub term: (u64, [u8; 16]),
    /// The position at which to begin if no log says where the stream is, as after a copy.
    pub start: u64,
    /// How many bytes of logs to keep for replicas that were away, once their points are in segments.
    pub keep_log_bytes: u64,
}

/// Where the next change to read is.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChangeCursor {
    /// How many changes came before it.
    pub position: u64,
    log: u64,
    offset: u64,
}

/// What a [`Shared`] keeps for replication.
pub struct Replication {
    pub options: ReplicationOptions,
    /// The logs that readers look at without locking the log. Both change together, so that no reader sees the newer
    /// log without the one before it.
    logs: Mutex<DurableLogs>,
    /// Called whenever more may be durable.
    notify: OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// The position after the last change in the log, or [`UNKNOWN`] while the stream has no position. Set with the
    /// log locked whenever that changes, so that it can be read while a write holds the log for as long as the disk
    /// takes.
    end: AtomicU64,
}

/// The logs that [`Replication::frontier`] reads.
struct DurableLogs {
    /// The log that takes writes, and how far it is durable.
    active: (u64, LogSync),
    /// The log before the one that takes writes, while it isn't durable through its end. Until then, readers go no
    /// further than it is durable, and nothing of the newer log.
    pending: Option<(u64, LogSync)>,
}

/// What [`Replication::end`] holds while the stream has no position.
const UNKNOWN: u64 = u64::MAX;

/// Returns the position after the last change in a log, or [`UNKNOWN`].
fn end_of(log: &ActiveLog) -> u64 {
    log.position
        .map_or(UNKNOWN, |position| position + log.changes)
}

/// Why changes can't be read from the logs. A replica then needs a copy.
const GAP: EngineError = EngineError::Wal(WalError::Corrupt("the logs for replication have a gap"));

impl Replication {
    pub fn new(
        options: ReplicationOptions,
        log: &ActiveLog,
        pending: Option<(u64, LogSync)>,
    ) -> Self {
        Self {
            options,
            logs: Mutex::new(DurableLogs {
                active: (log.number, log.wal.syncer()),
                pending,
            }),
            notify: OnceLock::new(),
            end: AtomicU64::new(end_of(log)),
        }
    }

    /// Notes where the log ends now. The caller holds the log.
    pub fn note_end(&self, log: &ActiveLog) {
        self.end
            .store(end_of(log), std::sync::atomic::Ordering::Release);
    }

    /// Returns the position after the last change in the log, without waiting for it.
    fn end(&self) -> Option<u64> {
        let end = self.end.load(std::sync::atomic::Ordering::Acquire);
        (end != UNKNOWN).then_some(end)
    }

    /// Returns what a [`Shared`] keeps: set with options, empty without.
    pub fn lock_for(
        options: Option<ReplicationOptions>,
        log: &ActiveLog,
        previous: Option<&crate::PendingLog>,
    ) -> OnceLock<Self> {
        let replication = OnceLock::new();
        if let Some(options) = options {
            let pending = crate::PendingLog::of(previous);
            let _ = replication.set(Self::new(options, log, pending));
        }
        replication
    }

    pub fn notify(&self) {
        if let Some(notify) = self.notify.get() {
            notify();
        }
    }

    /// Notes a new log, and the log before it while that isn't durable through its end. The caller holds the log.
    pub fn note_new_log(&self, log: &ActiveLog, pending: Option<(u64, LogSync)>) {
        *self.lock_logs() = DurableLogs {
            active: (log.number, log.wal.syncer()),
            pending,
        };
        self.note_end(log);
        self.notify();
    }

    /// Notes that the log before the one that takes writes is durable through its end, and the newer one has the mark.
    pub fn note_previous_durable(&self) {
        self.lock_logs().pending = None;
        self.notify();
    }

    fn lock_logs(&self) -> std::sync::MutexGuard<'_, DurableLogs> {
        self.logs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Returns the number of the log that takes writes, and how much of it is durable.
    fn frontier(&self) -> (u64, u64) {
        let logs = self.lock_logs();
        let (number, syncer) = logs.pending.as_ref().unwrap_or(&logs.active);
        (*number, syncer.synced_bytes())
    }

    /// Returns what the first frame of a new log says.
    pub fn new_position(&self, log: &ActiveLog) -> Option<LogPosition> {
        let (term_number, term_id) = log.term;
        log.position.map(|position| LogPosition {
            stream: self.options.stream,
            term_number,
            term_id,
            position: position + log.changes,
        })
    }
}

/// Counts the writes in a log.
fn count_writes(path: &Path) -> Result<u64, WalError> {
    let mut writes = 0;
    read_changes(path, 0, u64::MAX, |_, change| {
        writes += u64::from(matches!(change, Change::Write(_)));
        true
    })?;
    Ok(writes)
}

/// Returns where the stream ends according to the newest log of it before `before`, if any. Only logs that `logged` lacks
/// are read whole.
fn end_of_earlier_logs(
    directory: &Path,
    stream: [u8; 16],
    before: u64,
    logged: &Logged,
) -> Result<Option<u64>, EngineError> {
    let numbers = logs::all_numbers(directory).map_err(WalError::from)?;
    for number in numbers.into_iter().rev().filter(|&number| number < before) {
        let Some(path) = logs::find(directory, number) else {
            continue;
        };
        if let Ok(Some(position)) = Wal::read_position(&path)
            && position.stream == stream
        {
            let changes = match logged.get(&number) {
                Some(notes) => notes.changes,
                None => count_writes(&path)?,
            };
            return Ok(Some(position.position + changes));
        }
    }
    Ok(None)
}

/// What an engine knows about the primary that it follows, and about the last change of a limit.
#[derive(Debug)]
pub struct Following {
    /// Whether a primary sends the changes. Rollups aren't calculated then, because their values come as writes.
    is_on: AtomicBool,
    /// The primary's clock as it last said, in Unix milliseconds. Points only expire up to there while following.
    primary_time: AtomicI64,
    /// The position after the last change of a rule, a rollup or a deletion. Before an engine knows, the end of the
    /// stream at its start counts.
    last_limit_change: AtomicU64,
    /// How many terms this engine began since it opened. Each begins the wait before points expire again, because the
    /// clock and the limits of a new primary only count from then on.
    terms_begun: AtomicU64,
    /// What the log said about finished rounds of rollups.
    pub rounds: Rounds,
}

impl Following {
    pub fn new(is_on: bool) -> Self {
        Self {
            is_on: AtomicBool::new(is_on),
            primary_time: AtomicI64::new(i64::MIN),
            last_limit_change: AtomicU64::new(0),
            terms_begun: AtomicU64::new(0),
            rounds: Rounds::default(),
        }
    }
}

impl Shared {
    /// Returns how to keep logs for replicas, with replication.
    pub fn keep_logs(&self) -> Option<logs::Keep<'_>> {
        self.replication.get().map(|replication| logs::Keep {
            bytes: replication.options.keep_log_bytes,
            closed: &self.closed_logs,
        })
    }

    /// Makes everything in the log durable, and returns the position after it. With `close`, closes writes first.
    ///
    /// Some systems drop what they failed to write, and then report success. So a log that a failure may have cost
    /// something is replaced, and the position is returned only once its points are in segments. Until then, a loss
    /// of power could take changes that a primary counts as stored here.
    fn trusted_position(&self, close: bool) -> Result<Option<u64>, EngineError> {
        let mut log = self.lock_log();
        log.is_closed |= close;
        if log.is_suspect {
            self.leave_suspect_log(&mut log)?;
        } else {
            self.sync_contents(&mut log)?;
        }
        let position = log.position.map(|position| position + log.changes);
        let doubted_before = log.doubted_before;
        drop(log);
        if self.lock_files().store.first_log() < doubted_before {
            self.signals.request();
            self.wait_until_saved(
                doubted_before,
                || Ok(()),
                |failure| {
                    WalError::Io(std::io::Error::other(format!(
                        "a failure may have cost the log changes, and their points can't be moved from memory to \
                         disk: {failure}"
                    )))
                    .into()
                },
            )?;
        }
        Ok(position)
    }

    /// Returns how many terms this engine began since it opened.
    pub fn terms_begun(&self) -> u64 {
        self.following.terms_begun.load(Relaxed)
    }

    pub fn is_following(&self) -> bool {
        self.following.is_on.load(Relaxed)
    }

    /// Notes that the log has a command that changes which points are kept.
    pub fn note_limit_change(&self, log: &ActiveLog) {
        let after = log.position.map_or(0, |position| position + log.changes);
        self.following.last_limit_change.store(after, Relaxed);
    }

    /// Returns the latest time up to which points may expire: the primary's clock while following.
    pub fn removal_time(&self) -> Option<i64> {
        if !self.is_following() {
            return Some(i64::MAX);
        }
        let time = self.following.primary_time.load(Relaxed);
        Some(time).filter(|time| *time > i64::MIN)
    }

    /// Returns the time at which points arrive now, by the clock that decides when they expire. On a follower, its
    /// primary took them a little earlier.
    pub(crate) fn arrival_time(&self) -> Option<i64> {
        Some(self.now().wall.min(self.removal_time()?))
    }

    /// Notes that everything so far came before the end of the log.
    fn note_opened(&self, log: &ActiveLog) {
        if let Some(end) = log.end_position() {
            self.following.rounds.open_at(end);
        }
    }

    /// Returns the position after a command that is carried out next, or zero without replication.
    pub(crate) fn position_after(
        &self,
        log: &ActiveLog,
        record: Record<'_>,
    ) -> Result<u64, EngineError> {
        let is_logged = matches!(record, Record::Logged);
        if !is_logged && self.replication.get().is_none() {
            return Ok(0);
        }
        if let Some(end) = log.end_position() {
            return Ok(end + u64::from(!is_logged));
        }
        // At a start, the last command is carried out before the log has its position.
        let path = logs::path(&self.directory, log.number);
        Ok(match Wal::read_position(&path)? {
            Some(at) if is_logged => at.position + count_writes(&path)?,
            _ => 0,
        })
    }

    /// Notes where the log ends now, with replication. The caller holds the log.
    pub(crate) fn note_end(&self, log: &ActiveLog) {
        if let Some(replication) = self.replication.get() {
            replication.note_end(log);
        }
    }

    /// Finds out where the log that takes writes is in the stream when the engine opens. If it doesn't say, or belongs to
    /// another term, a new log begins, or before the next write if it can't now. A command at the end of the last log that
    /// the files lack is carried out first.
    pub fn start_positions(
        &self,
        options: Option<ReplicationOptions>,
        logged: &Logged,
    ) -> Result<(), EngineError> {
        // Before a new term can start a new log, which would hide the last command.
        self.finish_last_command(logged)?;
        let Some(options) = options else {
            return Ok(());
        };
        let mut log = self.lock_log();
        let path = logs::path(&self.directory, log.number);
        let at = Wal::read_position(&path)
            .ok()
            .flatten()
            .filter(|position| position.stream == options.stream);
        log.term = options.term;
        if let Some(at) = at {
            log.position = Some(at.position);
            (log.changes, log.last_change) =
                self.note_logged_rounds(log.number, options.stream, logged)?;
            if at.term_number == options.term.0 && at.term_id == options.term.1 {
                self.note_end(&log);
                self.note_opened(&log);
                self.note_limit_change(&log);
                return Ok(());
            }
        } else {
            let end = end_of_earlier_logs(&self.directory, options.stream, log.number, logged)?;
            log.position = Some(end.unwrap_or(options.start));
            log.changes = 0;
        }
        self.note_end(&log);
        self.note_opened(&log);
        if log.unfinished.is_some() {
            // A new log would hide the command from the next start. It begins once the command is carried out, and
            // nothing can be written before that.
            log.after_unfinished.is_new_log_due = true;
            self.note_limit_change(&log);
            return Ok(());
        }
        // On a disk that is full for a moment, the start goes on, and so does everything but writes: they wait until the
        // new log exists, so that nothing goes into this one under the new term. Writes and the thread that synchronizes
        // try it again, as after a command that the log has, but not its file.
        if let Err(error) = self.try_replace_log(&mut log) {
            warn!(%error, "failed to begin the log of this term; writes wait until it works, and it is tried again");
            log.after_unfinished.is_new_log_due = true;
        }
        self.note_limit_change(&log);
        info!(
            position = log.position,
            log = log.number,
            "changes have positions for replication"
        );
        Ok(())
    }
}

impl Engine {
    /// Gives changes positions from now on, in the stream of `options`, for an engine that was opened without. A new
    /// log begins, which says so. A replica does this once it knows the stream of its primary.
    ///
    /// # Errors
    ///
    /// Returns an error if positions were given already, or the new log can't be created.
    pub fn start_replication(&self, options: ReplicationOptions) -> Result<(), EngineError> {
        {
            let log = self.shared.lock_log();
            let pending = crate::PendingLog::of(self.shared.lock_previous().as_ref());
            if self
                .shared
                .replication
                .set(Replication::new(options, &log, pending))
                .is_err()
            {
                return Err(WalError::Corrupt("replication has begun already").into());
            }
        }
        self.shared.start_positions(Some(options), &Logged::new())
    }

    /// Returns how many changes the stream has, as far as this engine wrote them, or `None` without replication.
    #[must_use]
    pub fn replication_position(&self) -> Option<u64> {
        self.shared.replication.get()?.end()
    }

    /// Calls `notify` whenever more changes may be durable. Only the first call counts.
    pub fn on_durable_changes(&self, notify: Box<dyn Fn() + Send + Sync>) {
        if let Some(replication) = self.shared.replication.get() {
            let _ = replication.notify.set(notify);
        }
    }

    /// Returns where the change after `after` begins, so that [`Engine::read_changes`] goes on from there. Returns `None`
    /// if the logs for it are gone, or never had positions, so that a replica needs a copy.
    ///
    /// # Errors
    ///
    /// Returns an error if a log can't be read.
    pub fn find_change(&self, after: u64) -> Result<Option<ChangeCursor>, EngineError> {
        // A log may go while it is read, once its points are in segments. The search then starts again, and finds
        // that it is gone.
        for _ in 0..3 {
            match self.try_find_change(after) {
                Err(EngineError::Wal(WalError::Io(error)))
                    if error.kind() == std::io::ErrorKind::NotFound => {}
                found => return found,
            }
        }
        self.try_find_change(after)
    }

    fn try_find_change(&self, after: u64) -> Result<Option<ChangeCursor>, EngineError> {
        let Some(replication) = self.shared.replication.get() else {
            return Ok(None);
        };
        let directory = &self.shared.directory;
        let (active, synced) = replication.frontier();
        let numbers = logs::all_numbers(directory).map_err(WalError::from)?;
        for number in numbers.into_iter().rev().filter(|&number| number <= active) {
            let Some(path) = logs::find(directory, number) else {
                return Ok(None);
            };
            let Some(position) = Wal::read_position(&path)?
                .filter(|position| position.stream == replication.options.stream)
            else {
                return Ok(None);
            };
            if position.position > after {
                continue;
            }
            let until = if number == active { synced } else { u64::MAX };
            let mut left = after - position.position;
            let mut offset = 0;
            if left > 0 {
                read_changes(&path, 0, until, |end, change| {
                    if matches!(change, Change::Write(_)) {
                        left -= 1;
                        if left == 0 {
                            offset = end;
                            return false;
                        }
                    }
                    true
                })?;
            }
            // The replica says that it has changes that this server doesn't.
            if left > 0 {
                return Ok(None);
            }
            return Ok(Some(ChangeCursor {
                position: after,
                log: number,
                offset,
            }));
        }
        Ok(None)
    }

    /// Adds the payloads of durable changes after `cursor` to `out`, until they have about `max_bytes` or none are left,
    /// and moves the cursor past them.
    ///
    /// # Errors
    ///
    /// Returns an error if a log can't be read, or the logs have a gap: then a replica needs a copy.
    pub fn read_changes(
        &self,
        cursor: &mut ChangeCursor,
        max_bytes: usize,
        out: &mut Vec<Vec<u8>>,
    ) -> Result<(), EngineError> {
        let Some(replication) = self.shared.replication.get() else {
            return Ok(());
        };
        let directory = &self.shared.directory;
        let mut bytes = 0;
        loop {
            let (active, synced) = replication.frontier();
            if cursor.log > active {
                return Err(GAP);
            }
            let path = logs::find(directory, cursor.log).ok_or(GAP)?;
            let until = if cursor.log == active {
                synced
            } else {
                u64::MAX
            };
            let mut gap = false;
            let mut full = false;
            let read = read_changes(&path, cursor.offset, until, |after, change| {
                match change {
                    Change::Position(position) => {
                        if position.stream != replication.options.stream
                            || position.position != cursor.position
                        {
                            gap = true;
                            return false;
                        }
                    }
                    Change::Write(payload) => {
                        bytes += payload.len();
                        out.push(payload.to_vec());
                        cursor.position += 1;
                    }
                }
                cursor.offset = after;
                full = bytes >= max_bytes;
                !full
            });
            let end = match read {
                // The log was moved or deleted before it was opened, so nothing of it was read. It is elsewhere now, or
                // there is a gap.
                Err(WalError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                    continue;
                }
                read => read?,
            };
            if gap {
                return Err(GAP);
            }
            cursor.offset = end;
            if full || cursor.log == active {
                return Ok(());
            }
            // A closed log was read to its end, and the next one goes on from there.
            cursor.log += 1;
            cursor.offset = 0;
        }
    }

    /// Returns the CRC-32 of the payload of the change at `position`, the last one of the first `position` changes, if
    /// the logs still have it, or it is the last one of the newest log that was deleted.
    ///
    /// # Errors
    ///
    /// Returns an error if a log can't be read.
    pub fn change_checksum(&self, position: u64) -> Result<Option<u32>, EngineError> {
        if let Some(checksum) = self.logged_checksum(position)? {
            return Ok(Some(checksum));
        }
        let Some(replication) = self.shared.replication.get() else {
            return Ok(None);
        };
        // Read each time, since it is only needed when servers connect, and changes rarely.
        let last = nova_storage::on_disk(|| LastChange::read(&self.shared.directory));
        let fits = last.filter(|last| {
            last.stream == replication.options.stream
                && last.position == position
                && self
                    .replication_position()
                    .is_some_and(|end| position <= end)
        });
        Ok(fits.map(|last| last.checksum))
    }

    fn logged_checksum(&self, position: u64) -> Result<Option<u32>, EngineError> {
        let Some(after) = position.checked_sub(1) else {
            return Ok(None);
        };
        let Some(mut cursor) = self.find_change(after)? else {
            return Ok(None);
        };
        let mut payloads = Vec::new();
        match self.read_changes(&mut cursor, 1, &mut payloads) {
            Ok(()) => Ok(payloads.first().map(|payload| crc32fast::hash(payload))),
            Err(error) if error.code() == "CORRUPT" => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Stores changes that a primary sent, in order, each as its own write, and makes them durable. They count as
    /// changes of this engine's stream too. Returns the position after them.
    ///
    /// A change that can't be stored stops the rest: nothing after it is stored either, so that none is skipped.
    ///
    /// After an error, some of the changes may be stored already: the error can come from making them durable, after
    /// they were written. The caller goes on from [`Engine::replication_position`] and sends only what follows it, not
    /// all of them again.
    ///
    /// # Errors
    ///
    /// Returns an error if a payload isn't a valid write, or a change can't be stored now, as when the disk is full.
    pub fn apply_changes(&self, payloads: &[Vec<u8>]) -> Result<u64, EngineError> {
        let shared = &self.shared;
        let mut log = shared.lock_log();
        let mut left = payloads;
        while let Some((payload, later)) = left.split_first() {
            left = later;
            let frame = WalFrame::from_payload(payload)?;
            if let Some(command) = frame.command() {
                let command = Command::decode(command)?;
                // A deletion waits for points to reach the disk, without the log.
                drop(log);
                if command.deletes() {
                    // Those that follow it directly are stored together with it, whether the primary did that or not.
                    let mut deletions = vec![(command, Record::Given(payload))];
                    while let Some((payload, later)) = left.split_first()
                        && let Some(command) = deletion_in(payload)
                    {
                        deletions.push((command, Record::Given(payload)));
                        left = later;
                    }
                    let deletions = deletions.iter().map(|(command, record)| (command, *record));
                    let results = shared.delete_many(&deletions.collect::<Vec<_>>());
                    results.into_iter().collect::<Result<(), _>>()?;
                } else {
                    shared.run(&command, Record::Given(payload))?;
                }
                log = shared.lock_log();
                continue;
            }
            let write = PreparedWrite {
                records: frame.records()?,
                frame,
                hints: Vec::new(),
            };
            let mut results = shared.store_writes(&mut log, vec![write], Origin::Replica)?;
            if let Some(Err(error)) = results.pop() {
                return Err(error);
            }
        }
        drop(log);
        let position = shared.trusted_position(false)?.unwrap_or(0);
        Ok(position)
    }

    /// Makes everything that was written durable, and returns the position after it.
    ///
    /// # Errors
    ///
    /// Returns an error if the log can't be synchronized.
    pub fn durable_position(&self) -> Result<Option<u64>, EngineError> {
        self.shared.trusted_position(false)
    }

    /// Begins a new term: a new log starts, which says so. Returns the position at which it begins.
    ///
    /// # Errors
    ///
    /// Returns an error without replication, or if the new log can't be created.
    pub fn start_term(&self, number: u64, id: [u8; 16]) -> Result<u64, EngineError> {
        if self.shared.replication.get().is_none() {
            return Err(WalError::Corrupt("replication is off").into());
        }
        let mut log = self.shared.lock_log();
        // The new log mustn't follow one whose last command a start would then not find.
        self.shared.finish_command(&mut log)?;
        log.term = (number, id);
        self.shared.try_replace_log(&mut log)?;
        self.shared.following.terms_begun.fetch_add(1, Relaxed);
        Ok(log.position.unwrap_or(0))
    }

    /// Refuses every later write and command, except those of a primary, until [`Engine::open_writes`]. Those that
    /// hold the log already finish first. Returns the position after the last change, which is durable then.
    ///
    /// A primary does this before it hands over to a replica, so that nothing is written after the last change that it
    /// sends. Writes refused this way fail with [`EngineError::Closed`].
    ///
    /// # Errors
    ///
    /// Returns an error without replication, or if the log can't be synchronized. Writes are closed even then.
    pub fn close_writes(&self) -> Result<u64, EngineError> {
        if self.shared.replication.get().is_none() {
            return Err(WalError::Corrupt("replication is off").into());
        }
        Ok(self.shared.trusted_position(true)?.unwrap_or(0))
    }

    /// Accepts writes again after [`Engine::close_writes`].
    pub fn open_writes(&self) {
        self.shared.lock_log().is_closed = false;
    }

    /// Sets whether a primary sends this engine its changes. While it does, rollups aren't calculated, because their
    /// values come from the primary as writes, and points expire only as far as the primary's clock has come. A
    /// replica that becomes the primary calculates the values that are missing.
    ///
    /// An engine that follows a primary from its start has to know that before: see
    /// [`EngineOptions::is_following`](crate::EngineOptions::is_following).
    pub fn set_following(&self, is_following: bool) {
        // A round looks at this with the log locked, right before it stores values. So one that still goes on stores
        // none after this, whenever it began.
        let log = self.shared.lock_log();
        self.shared.following.is_on.store(is_following, Relaxed);
        drop(log);
        self.shared.rollup_signals.request();
        self.shared.signals.request();
    }

    /// Notes the time on the primary's clock, in Unix milliseconds, which it sends while it is connected. Until a
    /// follower knows it, none of its points expire.
    pub fn note_primary_time(&self, millis: i64) {
        self.shared.following.primary_time.store(millis, Relaxed);
    }

    /// Returns the position after the last change of a rule, a rollup or a deletion. A replica that hasn't reached it
    /// doesn't remove points by the primary's clock yet, because it may still lack a longer limit.
    #[must_use]
    pub fn last_limit_change(&self) -> u64 {
        self.shared.following.last_limit_change.load(Relaxed)
    }

    /// Returns how many bytes the logs that are kept for replicas take.
    #[must_use]
    pub fn kept_log_bytes(&self) -> u64 {
        logs::kept_bytes(&self.shared.directory)
    }
}

/// Returns the deletion that a change is, or `None` if it is something else or can't be read.
fn deletion_in(payload: &[u8]) -> Option<Command> {
    let frame = WalFrame::from_payload(payload).ok()?;
    let command = Command::decode(frame.command()?).ok()?;
    command.deletes().then_some(command)
}

/// One line of what a change of the replication stream did: a command that a person can send again, or a note that
/// starts with `#` for what can't be sent as one.
#[derive(Clone, Debug, PartialEq)]
pub struct ChangeLine {
    pub text: String,
    /// The time of the point that a `WRITE` writes.
    pub timestamp: Option<i64>,
}

/// Describes one change, as [`Engine::read_changes`] returns it: a `WRITE` for each of its points, or the command that
/// it is. Nothing is applied.
///
/// # Errors
///
/// Returns an error if the change is damaged, or a newer version of Nova wrote a kind that this one doesn't know.
pub fn describe_change(payload: &[u8]) -> Result<Vec<ChangeLine>, EngineError> {
    let frame = WalFrame::from_payload(payload)?;
    let Some(command) = frame.command() else {
        return Ok(frame
            .records()?
            .into_iter()
            .map(|record| ChangeLine {
                text: format!(
                    "WRITE {} {} {}",
                    record.series, record.point.timestamp, record.point.value
                ),
                timestamp: Some(record.point.timestamp),
            })
            .collect());
    };
    Ok(vec![ChangeLine {
        text: command_text(&Command::decode(command)?),
        timestamp: None,
    }])
}

/// Returns a command as a person can send it again, or a note that starts with `#` if it can't be sent as one.
pub(crate) fn command_text(command: &Command) -> String {
    let range = |start: i64, end: i64| {
        if (start, end) == (i64::MIN, i64::MAX) {
            "ALL".to_owned()
        } else {
            format!("{start} {end}")
        }
    };
    match command {
        Command::DeleteSeries { series, start, end } => {
            format!("DELETE {series} {}", range(*start, *end))
        }
        Command::DeleteMatching {
            selector,
            start,
            end,
        } => format!("DELETE MATCHING {selector} {}", range(*start, *end)),
        Command::SetRetention {
            selector,
            retention,
        } => format!("RETENTION SET {selector} {retention}"),
        Command::RemoveRetention { selector } => format!("RETENTION REMOVE {selector}"),
        Command::SetRollup { rollup, .. } => format!(
            "# the rollup {} of {} was added or changed",
            rollup.name, rollup.selector
        ),
        Command::RemoveRollup { name } => format!("# the rollup {name} was removed"),
        Command::CreateSeries { series } => {
            let names: Vec<_> = series.iter().map(|(key, _)| key.to_string()).collect();
            format!("# described: {}", names.join(", "))
        }
        Command::FinishRound(round) => format!(
            "# the values of the rollup {} have every change up to {}",
            round.name, round.covered
        ),
    }
}

#[cfg(test)]
pub mod tests;
