//! Nova's single-node time-series engine.

mod backup;
#[cfg(test)]
mod bounded_reads_tests;
mod checkpoint;
mod commands;
mod copies;
mod deletions;
mod descriptions;
#[cfg(test)]
mod direct_tests;
mod discovery;
mod disk;
mod durability;
mod files;
mod gaps;
#[cfg(test)]
mod give_up_tests;
mod last_change;
mod latest;
mod logged;
mod logs;
pub use logs::{KEPT_DIRECTORY_NAME, kept_bytes as kept_log_bytes};
mod losses;
#[cfg(test)]
mod lost_tests;
mod memory;
mod merge_policy;
mod metrics;
mod migrate;
#[cfg(all(test, any(target_os = "linux", target_vendor = "apple")))]
mod power_loss;
mod previews;
#[cfg(all(test, unix))]
mod read_faults_tests;
mod recovery;
mod removal_policy;
mod replication;
mod required;
mod reserve;
mod restore;
mod retention;
mod rollups;
mod segments;
mod snapshot;
mod told;
#[cfg(test)]
mod unusable_retry_tests;
mod utc;
mod view;

use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions, TryLockError},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
        atomic::{AtomicI64, AtomicU64, Ordering::Relaxed},
    },
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime},
};

use backup::Backups;
pub use backup::{
    BackupFailure, BackupReport, BackupStatus, BackupSummary, EndedBackup, RunningBackup,
    WaitingBackup,
};
pub use checkpoint::give_up::{GivenUpSegment, SegmentWait};
use checkpoint::{Checkpointer, Signals, Stage};
pub use commands::NEWEST_COMMAND;
use commands::{Command, Record};
pub use copies::{
    COPIES_DIRECTORY_NAME, CopyFile, INSTALLING_DIRECTORY_NAME,
    MOVING_FILE_NAME as MOVING_COPY_FILE_NAME, ReplicaCopy, SET_ASIDE_DIRECTORY_NAME, check_copy,
    checksum as file_checksum, install_copy, remove_copies, remove_restored_copy, remove_set_aside,
};
pub use deletions::{DeleteRequest, MAX_DELETIONS};
use deletions::{Deletions, Files, Hidden};
pub use descriptions::Description;
use descriptions::Descriptions;
pub use discovery::{MemoryUse, Metrics, Names};
pub use disk::{DiskLimit, DiskLimits, DiskStatus};
use disk::{DiskUse, DiskWatch, Room};
use durability::{Busy, LockedLog, Unsynced, Waiter};
pub use durability::{Durability, UnknownDurability};
pub use files::Bytes;
use gaps::GapBook;
use last_change::{ClosedLogs, Place};
pub use latest::{Latest, LatestRead};
use logged::{LogNotes, Logged};
pub use losses::{Loss, Losses, WaitingSegment, find_losses};
use memory::{Memory, Segment};
pub use memory::{MemoryFull, MemoryLimits};
pub use merge_policy::MergePreview;
use metrics::Failures;
pub use metrics::{DamagedLog, EngineMetrics, EngineStatus};
pub use migrate::{MigrationPlan, MigrationStep, SegmentFormat, migrate, plan_migration};
use nova_index::IndexError;
pub use nova_index::{IndexLimits, key_bytes};
use nova_query::{
    Cancellation, Execution, Incomplete, Limits, Query, QueryError, QueryResult, Selection,
    SystemClock, TimeRange,
};
pub use nova_storage::NEWEST_SEGMENT_VERSION;
/// Makes files and their names durable, for the server's own files.
pub use nova_storage::sync as durable;
pub use nova_storage::{
    Backup, BackupFault, CheckedBackup, CheckedSegment, DamagedRange, EarlierValues,
    GAPS_FILE_NAME, Gap, GapFault, LiveSegment, LogRepair, LogReport, LogStart, LostBlock,
    MisdescribedBlock, RepairOptions, RepairedSegment, SegmentCheck, StorageError, UnclearStart,
    UnknownRecords, check_backup, needs,
};
pub use nova_storage::{DiskSpace, can_link_in, disk_space, read_whole, sync::create_replacing};
use nova_storage::{
    Intact, LogEnd, OpenFiles, RequiredFiles, Segment as DiskSegment, SegmentBlock, SegmentStore,
    StoredRules, Wal, WalError, WalFrame, WalRecord, damaged, heal_copies, read_for_start,
    store_rules, sync,
};
use nova_types::{
    InvalidLabels, LabelFilter, MetricName, Point, Retention, Selector, SeriesId, SeriesKey,
    is_stale_marker,
};
pub use previews::{Preview, PreviewError};
pub use replication::{ChangeCursor, ChangeLine, ReplicationOptions, describe_change};
use replication::{Following, Replication};
pub use required::{LimitFile, MissingFile, find_missing};
use reserve::Reserve;
pub use restore::{
    AllowDamage, AppliedLimit, DamagedBackup, RestoreLogs, RestoreOptions, RestoreReport,
    StillExpired, Stopped, Until, restore, restore_with_logs,
};
use retention::{Cutoffs, Moment, SharedRules};
pub use retention::{MAX_RETENTION_RULES, RetentionRule};
pub use rollups::{
    MAX_ROLLUPS, Rollup, RollupFunctions, RollupOutput, RollupStatus, SeriesRule, SeriesRules,
};
use rollups::{Roller, RollupSignals, Rollups, WaitingRound};
pub use segments::{SegmentInspection, inspect_segments, inspect_segments_with, list_segments};
pub use snapshot::{Hint, Reading, SeriesFilter, Snapshot, SnapshotPoints, SnapshotReader};
use thiserror::Error;
pub use told::{NamesFile, text_for_clients};
use tracing::{error, warn};
pub use utc::UtcTime;
pub use view::FILES_PER_QUERY;
use view::View;

const LOCK_FILE_NAME: &str = "nova.lock";
const SEGMENTS_DIRECTORY_NAME: &str = "segments";
/// Series that a search by labels takes at once while it holds a lock.
const SERIES_PER_LOCK: usize = 1024;
/// Points in memory that [`Engine::seal_now`] moves to disk take at least this much, so that segments aren't tiny.
pub const LEAST_MEMORY_TARGET: usize = 1024 * 1024;
/// A replay looks whether it has to make room each time that it has read this many points.
const REPLAY_CHECK_POINTS: usize = 1024;

/// Durable time-series engine.
///
/// Every write is stored in a log before it is acknowledged, and kept in memory. [`Durability`] decides
/// whether it is also synchronized before. Once a segment of
/// memory is full, a background thread moves it to an immutable file and deletes the log. It also
/// merges small files into larger ones.
///
/// An open engine holds an exclusive lock on its data directory until it is dropped. Dropping it
/// waits for the background threads to stop.
///
/// An engine can be shared between threads. Writes run one at a time, and reads continue while a
/// write is being synchronized.
pub struct Engine {
    shared: Arc<Shared>,
    /// Set until the engine is dropped.
    checkpointer: Option<JoinHandle<()>>,
    /// Synchronizes the log if writes are acknowledged before that. In any case, it notes in the log how far it was
    /// synchronized, and moves points to disk once they are old enough.
    syncer: Option<JoinHandle<()>>,
    /// Calculates rollups.
    roller: Option<JoinHandle<()>>,
}

/// What the engine shares with its background threads.
struct Shared {
    memory: RwLock<Memory>,
    limits: EngineLimits,
    durability: Durability,
    max_unsynced: Duration,
    rules: SharedRules,
    descriptions: Arc<Descriptions>,
    /// Set once a description was added and the manifest was asked to say that they have to exist.
    has_described: OnceLock<()>,
    expiry_delay: Duration,
    opened: Instant,
    /// Locked for the whole of a commit, so points become visible in log order. Never locked by the
    /// thread that moves points to disk, since writers can wait for that while they hold it.
    log: Mutex<ActiveLog>,
    /// The log before the active one, until it is durable through its end and the active one has a mark that says so
    /// (RFC 0012). Until then nothing in the active log counts as synchronized. Locked after the log, and briefly, so
    /// that the thread that moves points to disk can make that log durable without the log.
    previous: Mutex<Option<PendingLog>>,
    /// Locked while sealed segments give back unused memory, see [`Shared::release_unused`].
    releasing: Mutex<()>,
    /// One more than the number of the log whose points the thread that moves points to disk wants moved, or 0. It
    /// notes that when a write holds the log at the time, and the next write that holds the log moves them.
    move_wanted: AtomicU64,
    /// Locked before the memory, and after the log. Never locked while a segment is written, so that deleting doesn't
    /// wait for that.
    files: Mutex<Files>,
    unsynced: Mutex<Unsynced>,
    busy: Busy,
    directory: PathBuf,
    signals: Arc<Signals>,
    rollup_signals: RollupSignals,
    /// Held to note in memory how far a rollup is after a round, its own or one that the store learnt of. A read by the
    /// name of a rollup that had to start again a few times because of that holds it to find its series and take its
    /// view, so that no round is noted in between.
    /// Locked after the files and before the memory.
    round_records: RwLock<()>,
    /// Missing on systems that don't tell how much space is left.
    disk: Option<DiskWatch>,
    /// They also apply to the disk with the backups.
    disk_limits: DiskLimits,
    backups: Backups,
    reserve: Reserve,
    refused: Refused,
    metrics: EngineMetrics,
    /// Points on disk that can't be read.
    gaps: GapBook,
    /// What the background thread found about segments that can't be read.
    waits: Mutex<checkpoint::give_up::Waits>,
    failures: Mutex<Failures>,
    hook: Hook,
    /// Set if changes have positions for replication.
    replication: OnceLock<Replication>,
    /// With it: where the last changes of the logs are that aren't written anymore.
    closed_logs: Arc<ClosedLogs>,
    /// What replication needs to know about the primary, and about changes of limits.
    following: Following,
    /// Held for its lock, and declared last so the log closes before the lock is released.
    _directory_lock: File,
}

/// Size after which a log ends, even if its points don't fill a segment. This bounds what a start has to read.
const MAX_LOG_BYTES: u64 = 1024 * 1024 * 1024;

/// The log that takes new writes.
struct ActiveLog {
    number: u64,
    wal: Wal,
    bytes: u64,
    /// Whether the last attempt to replace it failed, so that this is reported only once.
    is_stuck: bool,
    /// Whether acknowledged writes may be missing from it, because the disk failed. Writes are refused
    /// until it is synchronized, and it is then replaced.
    is_suspect: bool,
    /// With replication: how many changes the stream had before the first one of this log.
    position: Option<u64>,
    /// How many changes were added to the log, as far as this engine knows. Only counts with replication.
    changes: u64,
    /// Where the last of them is, if there are any.
    last_change: Option<Place>,
    /// The number and ID of the term that new logs belong to. Only counts with replication.
    term: (u64, [u8; 16]),
    /// The command that is in the log, but whose file couldn't be stored, or all deletions that failed together. They
    /// are carried out again before anything else is written.
    unfinished: Option<Vec<Command>>,
    /// What waits for [`ActiveLog::unfinished`].
    after_unfinished: AfterUnfinished,
    /// Records of rollups that go into the log with the next points, so that they need no synchronization of their own,
    /// one for each rollup at most. They hold only as long as nothing but points comes after them.
    waiting_rounds: Vec<WaitingRound>,
    /// Set while only a primary may change anything, as while this server hands over to a replica. See
    /// [`Engine::close_writes`].
    is_closed: bool,
    /// The number of the log that replaced the last one that a failure may have cost something. Its changes count as
    /// durable for replication only once every log before this one is in segments. See [`Shared::trusted_position`].
    doubted_before: u64,
}

/// A log that a new one replaced before it was durable through its end.
struct PendingLog {
    number: u64,
    syncer: nova_storage::LogSync,
    salt: u32,
    /// Its length, with the mark that ends it.
    len: u64,
    /// Whether a synchronization of it failed. A later success proves nothing, so it never gets the mark: its points
    /// go to a segment instead, and it is let go once the manifest no longer needs it.
    failed: bool,
    /// Whether every such failure was for lack of space, so that writes are refused as on a full disk until then.
    failed_full: bool,
}

impl PendingLog {
    /// Notes a failed synchronization. A client hears of a full disk only if freeing space is all that is needed.
    fn note_failure(&mut self, is_full: bool) {
        self.failed_full = (!self.failed || self.failed_full) && is_full;
        self.failed = true;
    }

    /// Returns what readers of replication need of a log before.
    fn of(previous: Option<&Self>) -> Option<(u64, nova_storage::LogSync)> {
        previous.map(|previous| (previous.number, previous.syncer.clone()))
    }

    /// Returns the log before the one that takes writes, if a start found it whole but without the mark that says so
    /// in the newer one. The start makes it durable, and adds the mark, before it confirms anything.
    ///
    /// The start can also open a later log, after a log whose start is damaged, after a deletion that needs a newer
    /// log, or when a later log is empty. The process may have ended before the whole log was on the disk, so it is
    /// made durable now, and needs no mark.
    fn unmarked(
        directory: &Path,
        unmarked: Option<nova_storage::Previous>,
        active: u64,
    ) -> Result<Option<Self>, EngineError> {
        let Some(previous) = unmarked else {
            return Ok(None);
        };
        if previous.number + 1 != active {
            Wal::make_durable(logs::path(directory, previous.number))?;
            return Ok(None);
        }
        Ok(Some(Self {
            number: previous.number,
            syncer: Wal::open(logs::path(directory, previous.number))?.syncer(),
            salt: previous.salt,
            len: previous.len,
            failed: false,
            failed_full: false,
        }))
    }
}

impl ActiveLog {
    const fn new(
        number: u64,
        wal: Wal,
        bytes: u64,
        position: Option<u64>,
        term: (u64, [u8; 16]),
    ) -> Self {
        Self {
            number,
            wal,
            bytes,
            is_stuck: false,
            is_suspect: false,
            position,
            changes: 0,
            last_change: None,
            term,
            unfinished: None,
            after_unfinished: AfterUnfinished {
                retry: None,
                is_new_log_due: false,
            },
            waiting_rounds: Vec::new(),
            is_closed: false,
            doubted_before: 0,
        }
    }
}

impl ActiveLog {
    /// Returns whether nothing may be written before [`Shared::finish_command`]: a command that the log has, but not
    /// its file, or the log of a new term waits.
    const fn is_waiting(&self) -> bool {
        self.unfinished.is_some() || self.after_unfinished.is_new_log_due
    }
}

/// What waits until the command that the log has, but not its file, is carried out.
#[derive(Clone, Copy)]
struct AfterUnfinished {
    /// When the thread that synchronizes tries it again, once it has failed there.
    retry: Option<Instant>,
    /// Whether a new log has to begin then, for a term or stream that a start found. Until then nothing can be
    /// written, so nothing goes into this log under the old term.
    is_new_log_due: bool,
}

/// Lets tests observe or fail the steps of a checkpoint.
#[derive(Default)]
struct Hook {
    /// Counts the switches to a new log that had to make the old one durable at once, after a failure.
    #[cfg(test)]
    synced_switches: std::sync::atomic::AtomicUsize,
    /// Counts the starts that removed newer logs after a torn one.
    #[cfg(test)]
    removed_newer_logs: std::sync::atomic::AtomicUsize,
    /// Opens a directory that a restore is still writing, to carry out the changes after its backup.
    is_restoring: bool,
    /// Replaces the time until a log gets a mark while no writes follow.
    #[cfg(test)]
    mark_period: Option<Duration>,
    #[cfg(test)]
    call: Option<Box<dyn Fn(Stage) -> std::io::Result<()> + Send + Sync>>,
    /// Replaces both clocks.
    #[cfg(test)]
    clock: Option<Box<dyn Fn() -> Moment + Send + Sync>>,
    /// Runs when a write has made room for its points, and has not checked yet whether there is still enough.
    #[cfg(test)]
    made_room: Option<Box<dyn Fn() + Send + Sync>>,
    /// Replaces the time between two looks for expired and deleted points.
    #[cfg(test)]
    removal_period: Option<Duration>,
    /// Replaces the time after which a merge that found no room tries again, unless room returns before.
    #[cfg(test)]
    room_period: Option<Duration>,
    /// Replaces the time after which the copy of an index that couldn't be written is tried again.
    #[cfg(test)]
    copies_retry: Option<Duration>,
    /// Replaces the time after which the notes of blocks that can't be read are read again.
    #[cfg(test)]
    notes_period: Option<Duration>,
    /// Replaces looking at the disk.
    #[cfg(test)]
    disk: Option<Box<dyn Fn() -> std::io::Result<DiskUse> + Send + Sync>>,
    /// Replaces looking at the disk with the backups.
    #[cfg(test)]
    backup_disk: Option<Box<dyn Fn() -> nova_storage::DiskSpace + Send + Sync>>,
    /// Runs when an operation of a background thread on the disk begins, and counts already.
    #[cfg(test)]
    background_disk: Option<Box<dyn Fn(Waiter) + Send + Sync>>,
    /// Replaces how the thread that looks at the disk makes room.
    #[cfg(test)]
    room_from_thread: Option<Box<dyn Fn(u64) -> u64 + Send + Sync>>,
    /// Runs when a write tries to make room.
    #[cfg(test)]
    room_from_write: Option<Box<dyn Fn() + Send + Sync>>,
}

/// What an engine accepts before it refuses writes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EngineLimits {
    /// How many series can be created.
    pub series: IndexLimits,
    /// How much memory series and points can use.
    pub memory: MemoryLimits,
}

/// How to open an engine.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EngineOptions {
    /// What the engine accepts.
    pub limits: EngineLimits,
    /// When writes are acknowledged.
    pub durability: Durability,
    /// How far back the acknowledged writes can go that are lost with the machine's power, if the mode
    /// is [`Durability::Fast`]. Writes wait for the disk when it is too slow for this.
    pub max_unsynced: Duration,
    /// How long to keep the points of series that no [`RetentionRule`] matches. Without it, they are kept forever, or
    /// for as long as they were before if the database was restored from a backup.
    pub retention: Option<Retention>,
    /// Reads never return expired points, but they are only deleted once the system's clock and the
    /// limits haven't been changed for this long. Until then, a mistake can be undone.
    pub expiry_delay: Duration,
    /// When the disk counts as almost full.
    pub disk: DiskLimits,
    /// Whether changes get positions for replication, and in which stream. Off by default, which changes nothing.
    pub replication: Option<ReplicationOptions>,
    /// Whether the engine follows a primary from the start. It has to know before it opens, since one that takes itself
    /// for a primary calculates rollups at once, and what it writes then takes the places of its primary's changes. See
    /// [`Engine::set_following`].
    pub is_following: bool,
    /// After how many hours of failed tries a live segment whose file is missing or damaged is given up while the
    /// engine runs, as `nova-server repair --accept-loss` would, except that the notes about its points stay. Only the
    /// hours in which the engine ran and tried count, also across restarts. `None` waits forever. A week by default.
    pub give_up_hours: Option<u32>,
}

impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            limits: EngineLimits::default(),
            durability: Durability::default(),
            max_unsynced: Duration::from_secs(1),
            retention: None,
            expiry_delay: Duration::from_secs(10 * 60),
            disk: DiskLimits::default(),
            replication: None,
            is_following: false,
            give_up_hours: Some(7 * 24),
        }
    }
}

impl From<EngineLimits> for EngineOptions {
    fn from(limits: EngineLimits) -> Self {
        Self {
            limits,
            ..Self::default()
        }
    }
}

/// What becomes of several writes.
struct Resolved {
    /// The points of each write that was accepted.
    accepted: Vec<Vec<(SeriesId, Point)>>,
    /// The series that were created for these, in order.
    created: Vec<SeriesId>,
    /// How many of them each write created, or why it was refused.
    results: Vec<Result<usize, EngineError>>,
    /// Set if one was refused because there was no room.
    refused: Option<MemoryFull>,
}

impl Resolved {
    /// Finds or creates the series of those writes that there is room for. See [`Memory::resolve`] for `is_careful`.
    fn new(memory: &mut Memory, writes: &[PreparedWrite], is_careful: bool) -> Self {
        let mut resolved = Self {
            accepted: Vec::with_capacity(writes.len()),
            created: Vec::new(),
            results: Vec::with_capacity(writes.len()),
            refused: None,
        };
        let mut bytes = 0;
        for write in writes {
            let created_before = resolved.created.len();
            let expected = bytes + write.points() * memory::POINT_BYTES;
            let result = memory.check_room(expected).and_then(|()| {
                let records = (&write.records[..], &write.hints[..]);
                memory.resolve(records, expected, is_careful, &mut resolved.created)
            });
            resolved.results.push(match result {
                Ok(points) => {
                    bytes = expected;
                    resolved.accepted.push(points);
                    Ok(resolved.created.len() - created_before)
                }
                Err(error) => {
                    memory.forget(resolved.created.drain(created_before..));
                    if let EngineError::MemoryLimit(full) = &error {
                        resolved.refused = Some(*full);
                    }
                    Err(error)
                }
            });
        }
        resolved
    }

    /// Finds the series of writes if all of them exist and there is room for every write, without changing
    /// anything. So it only needs the memory for reading.
    fn existing(memory: &Memory, writes: &[PreparedWrite]) -> Option<Self> {
        let mut accepted = Vec::with_capacity(writes.len());
        let mut bytes = 0;
        for write in writes {
            bytes += write.points() * memory::POINT_BYTES;
            memory.check_room(bytes).ok()?;
            let mut hints = Hints::new(&write.hints);
            let records = write.records.iter().enumerate();
            let found = records.map(|(at, record)| {
                let id = memory.find(&record.series, hints.at(at))?;
                Some((id, record.point.clone()))
            });
            accepted.push(found.collect::<Option<Vec<_>>>()?);
        }
        Some(Self {
            results: writes.iter().map(|_| Ok(0)).collect(),
            accepted,
            created: Vec::new(),
            refused: None,
        })
    }
}

/// Writes that [`Engine::try_commit`] committed.
#[derive(Debug)]
pub struct DirectCommit {
    /// The result of each of them. Only storing them can fail, and then it fails for all, as [`Engine::commit`] does.
    pub result: Result<(), EngineError>,
    /// Whether memory or the log is full now. A call of [`Engine::commit`] without writes then starts a new log, which
    /// takes several synchronizations.
    pub is_full: bool,
}

/// A validated and encoded write, ready for [`Engine::commit`].
#[derive(Debug)]
pub struct PreparedWrite {
    records: Vec<WalRecord>,
    frame: WalFrame,
    /// Where the series of some records were found before, by the position of the record, in order.
    hints: Vec<(usize, Arc<SeriesHint>)>,
}

/// Writes that the disk had no space for.
struct Refused {
    /// Their newest timestamp. See [`Shared::newest`].
    newest: AtomicI64,
    /// How many times writes were refused.
    count: AtomicU64,
}

impl Default for Refused {
    fn default() -> Self {
        Self {
            newest: AtomicI64::new(i64::MIN),
            count: AtomicU64::new(0),
        }
    }
}

/// Where a series was found in memory the last time it was written, so that it can usually be found again without
/// working out a hash of its name. It is only a guess, which is checked each time.
#[derive(Debug)]
pub struct SeriesHint(AtomicU64);

impl Default for SeriesHint {
    fn default() -> Self {
        Self(AtomicU64::new(u64::MAX))
    }
}

/// Goes through the hints of a write, record by record.
pub(crate) struct Hints<'a>(std::iter::Peekable<std::slice::Iter<'a, (usize, Arc<SeriesHint>)>>);

impl<'a> Hints<'a> {
    pub(crate) fn new(hints: &'a [(usize, Arc<SeriesHint>)]) -> Self {
        Self(hints.iter().peekable())
    }

    /// Returns the hint of a record. Each call is for a later one than the call before.
    pub(crate) fn at(&mut self, at: usize) -> Option<&'a SeriesHint> {
        while self.0.next_if(|(other, _)| *other < at).is_some() {}
        self.0
            .next_if(|(other, _)| *other == at)
            .map(|(_, hint)| &**hint)
    }
}

impl SeriesHint {
    pub(crate) fn get(&self) -> Option<SeriesId> {
        let id = self.0.load(Relaxed);
        (id != u64::MAX).then_some(SeriesId(id))
    }

    pub(crate) fn set(&self, id: SeriesId) {
        if self.get() != Some(id) {
            self.0.store(id.0, Relaxed);
        }
    }
}

impl PreparedWrite {
    /// How many bytes the points of a batch can take. See [`PreparedWrite::point_size`].
    pub const MAX_BATCH_BYTES: usize = WalFrame::MAX_BATCH_BYTES;

    /// Returns how many of those bytes one point of a series takes at most.
    #[must_use]
    pub fn point_size(series: &SeriesKey) -> usize {
        WalFrame::record_size(series)
    }

    /// Checks that points of a series can be written, as [`Self::point`] does, without preparing one. Returns
    /// [`Self::point_size`].
    ///
    /// # Errors
    ///
    /// Returns an error if the series has a label that is reserved, or one of its points can't be encoded.
    pub fn check(series: &SeriesKey) -> Result<usize, EngineError> {
        check_writable(series)?;
        WalFrame::check_record(series)?;
        Ok(Self::point_size(series))
    }

    /// Prepares a write of one point.
    ///
    /// # Errors
    ///
    /// Returns an error if the series has a label that is reserved, or the point cannot be encoded.
    pub fn point(series: SeriesKey, point: Point) -> Result<Self, EngineError> {
        check_writable(&series)?;
        let frame = WalFrame::record(&series, &point)?;
        Ok(Self {
            records: vec![WalRecord { series, point }],
            frame,
            hints: Vec::new(),
        })
    }

    /// Prepares an atomic write of multiple points.
    ///
    /// # Errors
    ///
    /// Returns an error if a series has a label that is reserved, or the batch is too large for one WAL frame.
    pub fn batch(
        records: impl IntoIterator<Item = (SeriesKey, Point)>,
    ) -> Result<Self, EngineError> {
        let records: Vec<_> = records
            .into_iter()
            .map(|(series, point)| check_writable(&series).map(|()| WalRecord { series, point }))
            .collect::<Result<_, _>>()?;
        let frame = WalFrame::batch(&records)?;
        Ok(Self {
            records,
            frame,
            hints: Vec::new(),
        })
    }

    /// Adds where the series of some records may be, by the position of the record. Each position comes after the one
    /// before.
    #[must_use]
    pub fn hinted(mut self, hints: Vec<(usize, Arc<SeriesHint>)>) -> Self {
        debug_assert!(hints.windows(2).all(|pair| pair[0].0 < pair[1].0));
        debug_assert!(hints.last().is_none_or(|(at, _)| *at < self.records.len()));
        self.hints = hints;
        self
    }

    /// Returns the number of points.
    #[must_use]
    pub const fn points(&self) -> usize {
        self.records.len()
    }

    /// Estimates the memory that the write takes until it is stored, in bytes. With many short labels, that is
    /// far more than the request had.
    #[must_use]
    pub fn memory_bytes(&self) -> usize {
        let keys = self.series().map(key_bytes);
        let hints = self.hints.capacity() * size_of::<(usize, Arc<SeriesHint>)>();
        self.frame.size()
            + self.records.capacity() * size_of::<Point>()
            + keys.sum::<usize>()
            + hints
    }

    /// Keeps only what the log needs, for a write that has to wait.
    #[must_use]
    pub fn pack(self) -> PackedWrite {
        PackedWrite {
            prepared_bytes: self.memory_bytes(),
            frame: self.frame,
        }
    }

    /// Returns the series of each point. They can occur several times.
    pub fn series(&self) -> impl Iterator<Item = &SeriesKey> {
        self.records.iter().map(|record| &record.series)
    }
}

/// A write that waits. It takes about as much memory as its request had.
#[derive(Debug)]
pub struct PackedWrite {
    frame: WalFrame,
    prepared_bytes: usize,
}

impl PackedWrite {
    /// Estimates the memory that the write takes as it is, in bytes.
    #[must_use]
    pub const fn memory_bytes(&self) -> usize {
        self.frame.size()
    }

    /// Estimates the memory that it takes once it is unpacked, in bytes.
    #[must_use]
    pub const fn prepared_bytes(&self) -> usize {
        self.prepared_bytes
    }

    /// Returns the write as it was before.
    ///
    /// # Errors
    ///
    /// Never returns an error, unless there is a mistake in the encoding.
    pub fn unpack(self) -> Result<PreparedWrite, EngineError> {
        Ok(PreparedWrite {
            records: self.frame.records()?,
            frame: self.frame,
            hints: Vec::new(),
        })
    }
}

/// Replaying a log doesn't check this, since a database can have such series already, and rollups write longer names
/// than clients may.
fn check_writable(series: &SeriesKey) -> Result<(), EngineError> {
    series
        .labels
        .check_writable()
        .and_then(|()| series.check_written())
        .map_err(EngineError::InvalidLabels)
}

/// Engine errors.
#[derive(Debug, Error)]
pub enum EngineError {
    /// Durable storage failed.
    #[error(transparent)]
    Wal(#[from] WalError),
    /// The write would create a series beyond a limit. Nothing was written.
    #[error(transparent)]
    Index(#[from] IndexError),
    /// Reading or writing a segment failed.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// The disk has only this many bytes left, which are kept for deleting and moving data. Nothing was
    /// written. See [`DiskLimits::min_free_bytes`].
    #[error("the disk is almost full, with only {0} bytes left; nothing was written")]
    DiskFull(u64),
    /// Memory is full. Nothing was written.
    #[error("{0}")]
    MemoryLimit(MemoryFull),
    /// The write would create a series, and the existing ones leave only enough memory for their points.
    /// Nothing was written.
    #[error(
        "there is no memory for more series: those that exist need most of the limit of {limit} bytes. Raise \
         max_memory_bytes, or use fewer or shorter labels"
    )]
    SeriesMemoryLimit {
        /// The limit on all memory.
        limit: usize,
    },
    /// A rule is malformed. The message says how.
    #[error("invalid retention rule: {0}")]
    InvalidRule(String),
    /// There would be too many rules or rollups.
    #[error(
        "the limit on retention rules, on rollups, or on regular expressions in them, is reached"
    )]
    RuleLimit,
    /// A rollup makes no sense. The message says why.
    #[error("invalid rollup: {0}")]
    InvalidRollup(String),
    /// A rollup can't have this name. The message says why.
    #[error("{0}")]
    RollupName(String),
    /// There is a rollup with this name, and it isn't the same except for how long values are kept.
    #[error(
        "there is a rollup `{0}` already, and only its limit can be changed. Use another name with AS, or remove that \
         one first"
    )]
    RollupExists(String),
    /// There is no rollup with this name.
    #[error("there is no rollup `{0}`")]
    UnknownRollup(String),
    /// Clients can't change the values of this rollup. Nothing was changed.
    #[error("the series has values of the rollup `{0}`, which only Nova itself can change")]
    RollupOutput(String),
    /// The values of this rollup for the periods at the edges of a deletion can't be calculated again, because some of
    /// their points are gone already. Nothing was deleted.
    #[error(
        "the rollup `{name}` can't be corrected, because some of the points that its values come from are gone \
         already. Nothing was deleted. {}",
        .range.map_or_else(
            || "Delete all points of the series with ALL".to_owned(),
            |(start, end)| format!("Delete whole periods, for example from {start} to {end}")
        )
    )]
    RollupFrozen {
        /// The rollup.
        name: String,
        /// The smallest range that works and includes the one that was given, unless that is everything.
        range: Option<(i64, i64)>,
    },
    /// A series was described that exists already.
    #[error("the series already exists")]
    SeriesExists,
    /// Writes are closed while this server hands over to a replica. Nothing was written.
    #[error("this server is handing over to a replica and accepts no writes; nothing was written")]
    Closed,
    /// A series to write has a label that is reserved, or the labels that describe one are malformed.
    #[error("{0}")]
    InvalidLabels(InvalidLabels),
    /// There would be too many descriptions, or they would use too much memory.
    #[error("the limit on described series is reached, or the description is too long")]
    DescriptionLimit,
    /// Storing the description of a series failed, so it wasn't created. Series that were to be created
    /// together can have the same error.
    #[error(transparent)]
    NotCreated(Arc<StorageError>),
    /// Storing several changes together failed, so none of them was made. Each of them has this error.
    #[error(transparent)]
    Together(Arc<Self>),
    /// A stored description is malformed. The message says how.
    #[error("invalid description of a series: {0}")]
    StoredDescription(String),
    /// Too many deletions are waiting for their points to be removed. Nothing was deleted.
    #[error(
        "too many deletions are waiting for their points to be removed from the files, which Nova does in the \
         background; try again in about {} s", .wait.as_secs()
    )]
    DeletionLimit {
        /// About how long it takes until there is room for more, in whole seconds.
        wait: Duration,
    },
    /// A deletion has to wait until points in memory are on the disk, and the last attempt to move them there failed.
    /// Nothing was deleted.
    #[error(
        "points can't be moved from memory to disk, and a deletion has to wait for that; Nova keeps trying, so try \
         again later"
    )]
    CheckpointFailed,
    /// The name of a series or a label in a deletion is malformed. Nothing was deleted.
    #[error("a name in the deletion is not valid")]
    InvalidDeletion,
    /// A stored deletion is malformed. The message says how.
    #[error("invalid deletion: {0}")]
    StoredDeletion(String),
    /// The file of deletions does not exist, although there was one. Deleted points could be visible again.
    #[error("{} is missing, so deleted points could be visible again; restore it from a backup", .0.display())]
    MissingDeletions(PathBuf),
    /// The file of notes about points that can't be read does not exist, although there was one. Answers could miss
    /// points without saying so.
    #[error("{} is missing, so answers could miss points without saying so; restore it from a backup", .0.display())]
    MissingGaps(PathBuf),
    /// The file of rules does not exist, although there was one. Points that they kept for longer could be deleted.
    #[error(
        "{} is missing, so points could be deleted too early; restore it from a backup, or give up the limits in it \
         with `nova-server repair --without RULES --apply`",
        .0.display()
    )]
    MissingRules(PathBuf),
    /// The file of descriptions does not exist, although there was one. It can have limits, like
    /// [`EngineError::MissingRules`].
    #[error(
        "{} is missing, so points could be deleted too early; restore it from a backup, or give up the limits and \
         labels in it with `nova-server repair --without DESCRIPTIONS --apply`",
        .0.display()
    )]
    MissingDescriptions(PathBuf),
    /// There is too little space for a backup, or the database needs the space that it takes up. The message says
    /// which. There is no backup, and the database isn't affected.
    #[error("{0}")]
    BackupDiskFull(String),
    /// A backup can't have everything that was confirmed. The message says why.
    #[error("{0}")]
    BackupFailed(String),
    /// A backup was given up because of [`Engine::stop_backups`].
    #[error("the backup was given up and removed, because the server is stopping")]
    BackupStopped,
    /// Files of a backup are not as they were, or this build doesn't know them. Nothing was written.
    #[error("{0}")]
    DamagedBackup(Box<DamagedBackup>),
    /// A backup can't be restored to the directory that was given, for which the message says why. Nothing was written.
    #[error("{0}")]
    RestoreRefused(String),
    /// A backup was not restored completely, so the directory lacks points.
    #[error(
        "{} doesn't have everything from the backup, because the restore didn't finish. Delete the directory, and \
         restore the backup again",
        .0.display()
    )]
    UnfinishedRestore(PathBuf),
    /// A backup was given as data directory. Using it would change it.
    #[error(
        "{} is a backup and not a data directory. Create a database from it with `nova-server restore`",
        .0.display()
    )]
    IsBackup(PathBuf),
    /// A supplied range was inverted.
    #[error("range start must be less than or equal to range end")]
    InvalidRange,
    /// Memory is short on the machine, so no series are created for now. Writes to existing series still work.
    #[error(
        "memory is short on this machine, so no series are created for now; writes to existing series still work. Try \
         again later"
    )]
    MemoryShort,
    /// Another engine already has the data directory open.
    #[error("data directory {} is already in use by another Nova instance", .0.display())]
    DataDirectoryLocked(PathBuf),
    /// The note `NEEDS` says that a later version of Nova wrote files that this one can't read. Nothing was changed.
    #[error("{0}")]
    NeedsNewerVersion(nova_storage::needs::NeedsNewer),
    /// `migrate` stopped before a step, because a file is damaged or there isn't enough space. The message says what to
    /// do.
    #[error("{0}")]
    NotMigrated(String),
}

impl EngineError {
    /// A stable, machine-readable identifier for this error, suitable for wire responses and
    /// client-side matching. Unlike the [`std::fmt::Display`] message, this string does not
    /// change across releases.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Wal(error) => error.code(),
            Self::Index(error) => error.code(),
            Self::Storage(error) => error.code(),
            Self::DiskFull(_) => "DISK_FULL",
            Self::MemoryLimit(_) => "MEMORY_LIMIT",
            Self::SeriesMemoryLimit { .. } => "SERIES_MEMORY_LIMIT",
            Self::MemoryShort => "MEMORY_SHORT",
            Self::InvalidRule(_) => "INVALID_RULE",
            Self::RuleLimit => "RULE_LIMIT",
            Self::InvalidRollup(_) => "INVALID_ROLLUP",
            Self::RollupName(_) => "ROLLUP_NAME",
            Self::RollupExists(_) => "ROLLUP_EXISTS",
            Self::UnknownRollup(_) => "UNKNOWN_ROLLUP",
            Self::RollupOutput(_) => "ROLLUP_OUTPUT",
            Self::RollupFrozen { .. } => "ROLLUP_FROZEN",
            Self::SeriesExists => "SERIES_EXISTS",
            Self::Closed => "READ_ONLY",
            Self::InvalidLabels(_) => "INVALID_LABELS",
            Self::DescriptionLimit => "SERIES_LIMIT",
            Self::NotCreated(error) => error.code(),
            Self::Together(error) => error.code(),
            Self::StoredDescription(_) | Self::StoredDeletion(_) => "CORRUPT",
            Self::DeletionLimit { .. } => "DELETION_LIMIT",
            Self::CheckpointFailed => "CHECKPOINT_FAILED",
            Self::InvalidDeletion => "INVALID_DELETION",
            Self::MissingDeletions(_) => "MISSING_DELETIONS",
            Self::NeedsNewerVersion(_) => "NEEDS_NEWER_VERSION",
            Self::NotMigrated(_) => "NOT_MIGRATED",
            Self::MissingGaps(_) => "MISSING_GAPS",
            Self::MissingRules(_) => "MISSING_RULES",
            Self::MissingDescriptions(_) => "MISSING_DESCRIPTIONS",
            Self::BackupDiskFull(_) => "BACKUP_DISK_FULL",
            Self::BackupFailed(_) => "BACKUP_FAILED",
            Self::BackupStopped => "BACKUP_STOPPED",
            Self::DamagedBackup(_) => "DAMAGED_BACKUP",
            Self::RestoreRefused(_) => "RESTORE_REFUSED",
            Self::UnfinishedRestore(_) => "UNFINISHED_RESTORE",
            Self::IsBackup(_) => "IS_BACKUP",
            Self::InvalidRange => "INVALID_RANGE",
            Self::DataDirectoryLocked(_) => "DATA_DIRECTORY_LOCKED",
        }
    }

    /// Returns whether a replica refused a change of its primary, so that it can't follow any further with what it has,
    /// but a new copy, which has the change, helps.
    ///
    /// These depend on the version, or on what this server has and has removed, and trying again doesn't change them:
    /// a rule, rollup, or deletion that isn't valid; the limits on rules and rollups, which are the same for every
    /// server of a version; a rollup that exists already or doesn't exist; the name of a rollup that series here use
    /// already; and a change to the values of a rollup. A deletion that cuts a period of a rollup whose points are gone
    /// here is carried out if a primary sent it.
    ///
    /// Everything else stays as it is, and the replica tries again: a disk or memory that is short or fails, the limits
    /// that this server's settings set, deletions that wait for their points to be removed, and a change that this
    /// version can't read, which a copy from the same primary can't help with either.
    #[must_use]
    pub fn needs_copy(&self) -> bool {
        if let Self::Together(error) = self {
            return error.needs_copy();
        }
        matches!(
            self,
            Self::RuleLimit
                | Self::InvalidRule(_)
                | Self::InvalidRollup(_)
                | Self::RollupExists(_)
                | Self::UnknownRollup(_)
                | Self::RollupName(_)
                | Self::RollupOutput(_)
                | Self::RollupFrozen { .. }
                | Self::InvalidRange
                | Self::InvalidDeletion
                | Self::Index(IndexError::InvalidRegex { .. })
        )
    }

    /// Returns whether storing something failed, so that it can work if it is tried again.
    fn is_storage_failure(&self) -> bool {
        matches!(self.code(), "IO" | "DISK_FULL")
    }

    /// Returns whether a step failed because there is no space left.
    fn is_disk_full(&self) -> bool {
        self.code() == "DISK_FULL"
    }

    /// Returns whether the log is damaged, so that [`repair_logs`] can recover its intact writes.
    #[must_use]
    pub const fn is_log_damage(&self) -> bool {
        matches!(self, Self::Wal(error) if error.is_damage())
    }
}

impl Engine {
    /// Opens an engine with the default limits. See [`Engine::open_with_limits`].
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Engine::open_with_limits`].
    pub fn open(data_directory: impl AsRef<Path>) -> Result<Self, EngineError> {
        Self::open_with_limits(data_directory, EngineLimits::default())
    }

    /// Opens an engine with the default durability. See [`Engine::open_with_options`].
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Engine::open_with_options`].
    pub fn open_with_limits(
        data_directory: impl AsRef<Path>,
        limits: EngineLimits,
    ) -> Result<Self, EngineError> {
        Self::open_with_options(data_directory, limits.into())
    }

    /// Opens an engine and rebuilds its in-memory state from the segments and the logs.
    ///
    /// Everything that is recovered is durable when this returns, whatever mode it was written in.
    ///
    /// The limits apply to writes from now on. Everything that is stored is recovered even if it
    /// exceeds them, so lowering a limit never prevents a restart.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::DataDirectoryLocked`] when another engine has the directory open, or
    /// another error if durable storage cannot be opened or recovered.
    pub fn open_with_options(
        data_directory: impl AsRef<Path>,
        options: EngineOptions,
    ) -> Result<Self, EngineError> {
        Self::open_with_hook(data_directory.as_ref(), options, Hook::default())
    }

    /// Opens a directory that a restore has written, before it is complete, to carry out the changes after its backup.
    fn open_restoring(directory: &Path, options: EngineOptions) -> Result<Self, EngineError> {
        #[cfg_attr(
            not(test),
            expect(clippy::needless_update, reason = "tests have more fields")
        )]
        let hook = Hook {
            is_restoring: true,
            ..Hook::default()
        };
        Self::open_with_hook(directory, options, hook)
    }

    fn open_with_hook(
        directory: &Path,
        options: impl Into<EngineOptions>,
        mut hook: Hook,
    ) -> Result<Self, EngineError> {
        let EngineOptions {
            limits,
            durability,
            max_unsynced,
            retention,
            expiry_delay,
            disk: disk_limits,
            replication,
            is_following,
            give_up_hours,
        } = options.into();
        // Recovery removes files, so the lock must be held before it starts.
        let directory_lock = lock_to_open(directory, hook.is_restoring)?;
        // Before the first file that this build writes.
        needs::note(directory, needs::needed(directory)).map_err(WalError::from)?;
        let healed = heal_small_files(directory)?;
        let existing = required::check(directory)?;
        let gaps = GapBook::load(directory)?;
        let descriptions = Arc::new(Descriptions::load(
            directory,
            limits.series.series,
            limits.memory.total_bytes / 8,
        )?);
        let rules = SharedRules::load(directory, retention, Arc::clone(&descriptions))?;
        // The names of the descriptions and the rules, which have just been read, may not be durable yet, because
        // the last process can have ended before that. Opening the store takes care of it. So does everything that
        // the engine does to the logs below, before anyone can rely on them.
        let mut memory = Memory::new(limits.memory);
        let segments = directory.join(SEGMENTS_DIRECTORY_NAME);
        let mut store = SegmentStore::open_sharing(segments, &mut memory.index)?;
        store.require_next(existing);
        rules.get().rollups().check_progress(directory, &store)?;
        let deletions = Deletions::load(directory)?;
        store.skip_segments_before(deletions.next_segment());
        warn_of_foreign_files(&store);
        store.remove_orphans()?;
        let keep_logs = replication.map(|options| options.keep_log_bytes);
        logs::remove_before(directory, store.first_log(), keep_logs)?;
        logs::remove_unfinished(directory)?;

        let last_deletion = deletions.last_log();
        memory.description_bytes = descriptions.bytes();
        memory.set_deletions(Arc::new(deletions));
        gaps.settle_stored(directory, &store);
        memory.learn_store(&mut store, gaps.wide());
        let ((logs, number, wal, missing), previous) =
            open_logs(directory, store.first_log(), last_deletion, &hook)?;
        let bytes = wal.file_bytes()?;

        let signals = Arc::new(Signals::default());
        let closed_logs = Arc::new(ClosedLogs::default());
        let disk = watch_disk(directory, disk_limits, &signals, &closed_logs, &mut hook)?;

        let active = ActiveLog::new(number, wal, bytes, None, (0, [0; 16]));
        let replicating = Replication::lock_for(replication, &active, previous.as_ref());
        let shared = Arc::new(Shared {
            memory: RwLock::new(memory),
            limits,
            durability,
            max_unsynced,
            rules,
            descriptions,
            has_described: OnceLock::new(),
            expiry_delay,
            opened: Instant::now(),
            log: Mutex::new(active),
            previous: Mutex::new(previous),
            releasing: Mutex::default(),
            move_wanted: AtomicU64::new(0),
            files: Mutex::new(Files::new(store)),
            unsynced: Mutex::default(),
            busy: Busy::default(),
            directory: directory.to_owned(),
            signals,
            rollup_signals: RollupSignals::default(),
            round_records: RwLock::default(),
            disk,
            disk_limits,
            backups: Backups::default(),
            reserve: Reserve::new(directory),
            refused: Refused::default(),
            metrics: EngineMetrics::default(),
            gaps,
            waits: Mutex::new(checkpoint::give_up::Waits::new(give_up_hours)),
            failures: Mutex::default(),
            hook,
            replication: replicating,
            closed_logs,
            following: Following::new(is_following),
            _directory_lock: directory_lock,
        });
        shared.metrics.copies_healed.add(healed);
        let checkpointer = Checkpointer::start(Arc::clone(&shared)).map_err(WalError::from)?;
        let mut engine = Self {
            shared,
            checkpointer: Some(checkpointer),
            syncer: None,
            roller: None,
        };
        engine.shared.note_missing(&missing)?;
        let logged = engine.shared.replay(&logs)?;
        engine.shared.start_positions(replication, &logged)?;
        engine.shared.write_memory().limit_series(limits.series);
        engine.shared.sync_after_start();
        engine.roller = Some(Roller::start(Arc::clone(&engine.shared))?);
        let syncer = durability::start_syncer(Arc::clone(&engine.shared));
        engine.syncer = Some(syncer.map_err(WalError::from)?);
        Ok(engine)
    }

    /// Writes a point. It is durable when this returns, unless the mode is [`Durability::Fast`].
    ///
    /// A write is an upsert keyed on `(series, timestamp)`: writing the same timestamp again
    /// replaces the previously visible value, and the point count does not grow. Points may be
    /// written in any timestamp order — Nova does not require monotonically increasing
    /// timestamps per series, and [`Engine::range`] always returns results in ascending
    /// timestamp order regardless of the order they were written in or replayed from the WAL.
    ///
    /// # Errors
    ///
    /// Returns an error if the point would exceed a limit, or cannot be stored in the WAL.
    pub fn write(&self, series: SeriesKey, point: &Point) -> Result<(), EngineError> {
        self.commit_one(PreparedWrite::point(series, point.clone())?)
    }

    /// Writes a batch of points as a single atomic WAL frame. It is durable when this returns, unless
    /// the mode is [`Durability::Fast`].
    ///
    /// The batch becomes visible only after the full frame has been stored.
    /// Within the batch, duplicate `(series, timestamp)` pairs use the last value in command
    /// order, matching repeated [`Engine::write`] calls.
    ///
    /// # Errors
    ///
    /// Returns an error if the batch would exceed a limit, or cannot be stored in the WAL.
    pub fn write_batch(
        &self,
        records: impl IntoIterator<Item = (SeriesKey, Point)>,
    ) -> Result<(), EngineError> {
        self.commit_one(PreparedWrite::batch(records)?)
    }

    fn commit_one(&self, write: PreparedWrite) -> Result<(), EngineError> {
        let results = self.commit(vec![write])?;
        results.into_iter().try_for_each(|result| result.map(drop))
    }

    /// Stores several independent writes, and makes them durable as [`Durability`] says. Only
    /// [`Durability::Always`] synchronizes each on its own.
    ///
    /// Returns one result for each write, in order, with the number of series that it created. A write that would
    /// exceed a limit on series or memory is refused on its own, and the others go ahead. The accepted writes
    /// become visible in order, and only after all of them are stored.
    ///
    /// A crash during the call can leave some of the writes stored, but each one is stored
    /// completely or not at all.
    ///
    /// # Errors
    ///
    /// Returns an error if the writes cannot be stored in the WAL, or [`EngineError::DiskFull`] if the disk has
    /// too little space left. None of them is then visible or kept.
    pub fn commit(
        &self,
        writes: Vec<PreparedWrite>,
    ) -> Result<Vec<Result<usize, EngineError>>, EngineError> {
        if self.shared.durability == Durability::Always {
            let commit_one = |write| self.commit_group(vec![write])?.into_iter().sum();
            return Ok(writes.into_iter().map(commit_one).collect());
        }
        #[cfg(test)]
        let writes = match <[PreparedWrite; 1]>::try_from(writes) {
            Ok([write]) if tests::commits_directly() => match self.try_commit(vec![write]) {
                Ok(commit) => {
                    // As the server does: the writer starts a new log.
                    if commit.is_full {
                        self.commit_group(Vec::new())?;
                    }
                    return Ok(vec![commit.result.map(|()| 0)]);
                }
                Err(writes) => writes,
            },
            Ok(writes) => writes.into(),
            Err(writes) => writes,
        };
        self.commit_group(writes)
    }

    /// Commits writes right away if that needs no waiting, no synchronization and no new log, or gives them back
    /// unchanged. Only in [`Durability::Fast`]. It creates their series if there is room for them already, and gives
    /// back writes of which any would be refused, so that refusals are left to [`Engine::commit`].
    ///
    /// It changes nothing before it decides, so writes that come back can go to [`Engine::commit`] as they are. The
    /// order of writes is the order in which they took the log, as with [`Engine::commit`].
    ///
    /// # Errors
    ///
    /// Gives the writes back if they have to wait for [`Engine::commit`].
    pub fn try_commit(
        &self,
        writes: Vec<PreparedWrite>,
    ) -> Result<DirectCommit, Vec<PreparedWrite>> {
        let shared = &self.shared;
        if shared.durability != Durability::Fast || writes.is_empty() {
            return Err(writes);
        }
        // `commit_group` refuses writes to the values of rollups.
        let is_output = {
            let rules = shared.rules.get();
            let mut series = writes.iter().flat_map(PreparedWrite::series);
            series.any(|series| rules.rollups().output_of(series).is_some())
        };
        if is_output {
            return Err(writes);
        }
        // Every check of `commit_group` that can wait, synchronize or start a new log comes first.
        let Some(mut log) = shared.try_lock_log() else {
            return Err(writes);
        };
        // A command that the log has, but not its file, is carried out before anything else is written: a deletion
        // starts a new log, so a write after it in this one would count as being before it.
        let is_ready = !log.is_closed
            && !log.is_waiting()
            && !shared.is_move_wanted(&log)
            && !shared.is_sync_due(&log)
            && shared.disk_shortage().is_none()
            && log.wal.takes_writes()
            && log.bytes < MAX_LOG_BYTES;
        if !is_ready {
            return Err(writes);
        }
        let Some(memory) = shared.try_read_memory() else {
            return Err(writes);
        };
        if memory.is_full() {
            return Err(writes);
        }
        // Most writes are for series that exist. Those are found while queries go on.
        let existing = Resolved::existing(&memory, &writes);
        if let Some(resolved) = &existing {
            memory.start_storing(resolved.accepted.iter().flatten().map(|(id, _)| *id));
        }
        drop(memory);
        // Otherwise only commits create series, and this one holds the log.
        let Some(resolved) = existing.or_else(|| Self::try_create(shared, &writes)) else {
            return Err(writes);
        };
        let mut frames: Vec<_> = writes.into_iter().map(|write| write.frame).collect();
        let rounds = shared.add_waiting_rounds(&mut log, &mut frames);
        let result = shared.store(&mut log, &frames, resolved.accepted, resolved.created);
        if result.is_ok() {
            rounds.note_logged();
        }
        Ok(DirectCommit {
            is_full: result.as_ref().is_ok_and(|is_full| *is_full),
            result: result.map(drop),
        })
    }

    /// Creates the series of writes that [`Engine::try_commit`] takes, and starts storing them, if there is room for
    /// them already and none would be refused. Otherwise changes nothing.
    fn try_create(shared: &Shared, writes: &[PreparedWrite]) -> Option<Resolved> {
        let mut memory = shared.try_write_memory()?;
        // Making room takes waiting, which is the writer's.
        let points: usize = writes.iter().map(PreparedWrite::points).sum();
        let series = writes.iter().flat_map(PreparedWrite::series);
        let needed = points * memory::POINT_BYTES + memory.index.growth_bytes_of_all(series);
        if memory.is_full() || !memory.has_room(needed) {
            return None;
        }
        let mut resolved = Resolved::new(&mut memory, writes, false);
        // What it created for a write that is refused is forgotten already, but not what the others created. The
        // writer refuses that one again, and says so.
        if resolved.results.iter().any(Result::is_err) {
            memory.forget(resolved.created.drain(..));
            return None;
        }
        memory.start_storing(resolved.accepted.iter().flatten().map(|(id, _)| *id));
        Some(resolved)
    }

    fn commit_group(
        &self,
        writes: Vec<PreparedWrite>,
    ) -> Result<Vec<Result<usize, EngineError>>, EngineError> {
        let shared = &self.shared;
        // Clients can't change the values of rollups.
        let rules = shared.rules.get();
        let refused = writes.iter().map(|write| {
            let mut series = write.series();
            let output = series.find_map(|series| rules.rollups().output_of(series));
            output.map(|rule| EngineError::RollupOutput(rule.rollup.name.clone()))
        });
        let refused: Vec<_> = refused.collect();
        let writes = writes.into_iter().zip(&refused);
        let writes = writes.filter_map(|(write, refused)| refused.is_none().then_some(write));
        let writes: Vec<_> = writes.collect();
        let mut log = shared.lock_log();
        let stored = shared.store_writes(&mut log, writes, Origin::Client)?;
        drop(log);
        let mut stored = stored.into_iter();
        let results = refused.into_iter().map(|refused| match refused {
            Some(error) => Err(error),
            None => stored
                .next()
                .expect("one result for each write that was stored"),
        });
        Ok(results.collect())
    }
}

/// How many series each write created, or why it was refused.
type Stored = Vec<Result<usize, EngineError>>;

/// Who writes points.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Origin {
    Client,
    /// Nova itself, to the values of a rollup. Points wait for them before they can expire, so they can use some of the
    /// space that clients can't.
    Rollup,
    /// A primary, through replication. Its writes were checked there.
    Replica,
}

impl Shared {
    /// Stores several writes, as [`Engine::commit`] describes.
    fn store_writes(
        &self,
        log: &mut ActiveLog,
        writes: Vec<PreparedWrite>,
        origin: Origin,
    ) -> Result<Stored, EngineError> {
        let shared = self;
        if log.is_closed && origin != Origin::Replica {
            return Err(EngineError::Closed);
        }
        let points: usize = writes.iter().map(|write| write.records.len()).sum();
        shared.finish_command(log)?;
        shared.sync_if_due(log)?;
        if origin == Origin::Rollup {
            if let Some(free) = shared.disk_shortage_for_values() {
                return Err(EngineError::DiskFull(free));
            }
            shared.leave_earlier_log(log)?;
        } else {
            shared.can_write(log, &writes)?;
        }
        // Reads can run while the log is synchronized, so the lock is taken again afterwards. Until
        // then, new series have no points and stay invisible.
        let mut needed = points * memory::POINT_BYTES;
        let mut includes_series = false;
        // Most writes are for series that exist. Those are found while queries go on, and only creating series
        // keeps queries out. Only a commit adds points or series, and it holds the log, so what is found stays
        // true. Merges remove series that have no points, but not those that are being stored.
        let (memory, resolved) = loop {
            let had_room = shared.make_room(log, needed)?;
            #[cfg(test)]
            if let Some(call) = &shared.hook.made_room {
                call();
            }
            if had_room && !includes_series {
                let memory = shared.read_memory();
                if !memory.has_room(needed) {
                    continue;
                }
                if let Some(resolved) = Resolved::existing(&memory, &writes) {
                    memory.start_storing(resolved.accepted.iter().flatten().map(|(id, _)| *id));
                    break (None, resolved);
                }
            }
            let mut memory = shared.write_memory();
            // If the index of a segment has just taken up the room, merging can make some again. This ends, because no
            // other write can add points meanwhile.
            if had_room && !memory.has_room(needed) {
                continue;
            }
            // New series need room as well. They are only counted if there may be too little, since that takes time.
            let can_make_more = had_room && !includes_series;
            let mut resolved = Resolved::new(&mut memory, &writes, can_make_more);
            if !can_make_more || resolved.refused.is_none() {
                break (Some(memory), resolved);
            }
            memory.forget(resolved.created.drain(..));
            let series = writes.iter().flat_map(PreparedWrite::series);
            needed += memory.index.growth_bytes_of_all(series);
            includes_series = true;
        };
        let Resolved {
            accepted,
            created,
            results,
            refused,
        } = resolved;
        let is_accepted = writes.into_iter().zip(&results);
        let mut frames: Vec<_> = is_accepted
            .filter_map(|(write, result)| result.is_ok().then_some(write.frame))
            .collect();
        let is_own = origin != Origin::Replica;
        let rounds = is_own.then(|| shared.add_waiting_rounds(log, &mut frames));
        if let Some(mut memory) = memory {
            if let Some(full) = refused {
                memory.warn_of_refusal(full);
            }
            memory.start_storing(accepted.iter().flatten().map(|(id, _)| *id));
        }

        let is_full = shared.store(log, &frames, accepted, created)?;
        if let Some(rounds) = rounds {
            rounds.note_logged();
        }
        // Taken away first, so that only this write tries if a new log can't be started. The next look notes it again.
        let is_wanted = shared.take_move_wanted(log);
        if is_full || is_wanted {
            shared.replace_log(log);
        }
        Ok(results)
    }
}

impl Engine {
    /// Makes all acknowledged writes durable, whatever the mode is.
    ///
    /// After a synchronization of a log failed, that log counts only once its points are in segments. This waits for
    /// that first, for at most five seconds, so that a disk that has room again makes it durable instead of the failure
    /// of the past being reported. Writes go on meanwhile.
    ///
    /// # Errors
    ///
    /// Returns an error if the WAL cannot be synchronized, or if the points of a log whose synchronization failed
    /// didn't reach segments in that time.
    pub fn flush(&self) -> Result<(), EngineError> {
        // Without the lock of the log, which the checkpoint needs too.
        self.shared
            .wait_for_failed_previous(durability::FAILED_PREVIOUS_WAIT);
        let mut log = self.shared.lock_log();
        self.shared.sync_log(&mut log)?;
        let _waiting = self.shared.busy.on_disk();
        log.wal.flush()?;
        Ok(())
    }

    /// Returns the points of one series inclusively between `start` and `end`, ordered by timestamp.
    /// Those that only say that the series ended are left out ([`nova_types::STALE_MARKER`]).
    ///
    /// A series without labels is distinct from those of the same metric that have labels.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::InvalidRange`] when `start` is greater than `end`, or another error if
    /// a segment cannot be read.
    pub fn range(
        &self,
        series: &SeriesKey,
        start: i64,
        end: i64,
    ) -> Result<Vec<Point>, EngineError> {
        self.start_range(series, start, end)?.finish()
    }

    /// Returns the times in which a series may have points that can't be read, because whole segments can't be. This also
    /// says so of a series that the engine doesn't know, since it may have been in one of them.
    #[must_use]
    pub fn missing_points(&self, series: &SeriesKey) -> Vec<Incomplete> {
        let visible = self.shared.visible();
        let (start, end) = (visible.of(series), visible.last_visible(series));
        if start > end {
            return Vec::new();
        }
        let lost = self.shared.read_memory().lost().clone();
        lost.of_series(series, start, end).collect()
    }

    /// Returns whether there may be series with points in a range that the engine doesn't know, because segments that had
    /// them can't be read, and nothing says which series those were.
    #[must_use]
    pub fn lacks_series(&self, range: TimeRange) -> bool {
        let memory = self.shared.read_memory();
        let lost = memory.lost();
        !lost
            .of_unknown_series(range.start(), range.end())
            .is_empty()
    }

    /// Does the part of [`Engine::range`] that needs no disk access, so that the caller can decide
    /// where to run the rest. The result does not include later writes.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::InvalidRange`] when `start` is greater than `end`.
    pub fn start_range(
        &self,
        series: &SeriesKey,
        start: i64,
        end: i64,
    ) -> Result<RangeRead, EngineError> {
        // Comparing the series with selectors can take long, so only new ones are left for later.
        self.start_range_after(&self.shared.deletions(), series, start, end)
    }

    /// Moves the points that arrived last to disk now, if they take at least [`LEAST_MEMORY_TARGET`], and if writing
    /// them fits in the memory now. Writes go on in the meantime.
    pub fn seal_now(&self) {
        let mut log = self.shared.lock_log();
        let memory = self.shared.read_memory();
        let is_worth_it = memory.active_bytes() >= LEAST_MEMORY_TARGET && memory.can_write_active();
        drop(memory);
        if is_worth_it {
            self.shared.replace_log(&mut log);
        }
    }

    /// Refuses writes that would create a series, with [`EngineError::MemoryShort`], or allows them again. Writes to
    /// existing series are never refused for this.
    pub fn refuse_new_series(&self, refuses: bool) {
        self.shared.write_memory().refuse_series(refuses);
    }

    /// Starts to read a range. This also finds deletions that are later than the `earlier` ones.
    fn start_range_after(
        &self,
        earlier: &Deletions,
        series: &SeriesKey,
        start: i64,
        end: i64,
    ) -> Result<RangeRead, EngineError> {
        if start > end {
            return Err(EngineError::InvalidRange);
        }
        // If everything in the range has expired, it is as if the series did not exist.
        let visible = self.shared.visible();
        let start = start.max(visible.of(series));
        let end = end.min(visible.last_visible(series));
        let mut deletions = earlier.of(series);
        let memory = self.shared.read_memory();
        memory
            .deletions()
            .add_since(earlier, series, &mut deletions);
        let id = memory.index.id(series).filter(|_| start <= end);
        let mut recent = Vec::new();
        let missing = if start <= end && !memory.lost().is_empty() {
            memory.lost().of_series(series, start, end).collect()
        } else {
            Vec::new()
        };
        let (disk, sealed) = if let Some(id) = id {
            memory.active().read(id, start, end, &mut recent);
            (memory.disk(), memory.sealed())
        } else {
            Default::default()
        };
        // Nothing but the active segment changes, so writes can continue while the rest is read.
        drop(memory);

        let with_points = |segment: &Arc<DiskSegment>| {
            let blocks = segment.get(series)?.blocks(start, end);
            if blocks.len() == 0 {
                return None;
            }
            let hidden = Hidden::on_disk(&deletions, segment);
            let count = if hidden.is_empty() {
                blocks.len()
            } else {
                let is_visible = |block: &SegmentBlock| !is_hidden(&hidden, block);
                blocks.filter(is_visible).count()
            };
            self.shared.metrics.blocks_read.add(count as u64);
            (count > 0).then(|| (Arc::clone(segment), hidden))
        };
        let disk = disk.iter().filter_map(with_points).collect();
        // Nothing is ever deleted from the active segment.
        let hidden = |segment: Arc<Segment>| {
            let hidden = Hidden::in_memory(&deletions, segment.log());
            (segment, hidden)
        };
        let sealed: Vec<_> = sealed.into_iter().map(hidden).collect();
        Ok(RangeRead {
            shared: Arc::clone(&self.shared),
            series: series.clone(),
            start,
            end,
            disk,
            id,
            sealed,
            recent,
            missing,
        })
    }

    /// Runs a query over every series it selects, in memory and on disk.
    ///
    /// The query reads all data as it was at one moment. It sees each batch either completely or
    /// not at all, and writes continue while it runs. This can take as long as the limits allow.
    ///
    /// # Errors
    ///
    /// Returns an error if a regular expression is invalid, a limit is exceeded, the query is
    /// cancelled, or a segment cannot be read. There is no partial result.
    pub fn query(
        &self,
        query: &Query,
        limits: &Limits,
        cancellation: &Cancellation,
    ) -> Result<QueryResult, QueryError> {
        if let Selection::Matching(selector) = query.selection() {
            let rules = self.shared.rules.get();
            if let Some(rule) = rules.rollups().named(&selector.metric) {
                return self.query_rollup(rule, selector, query, limits, cancellation);
            }
        }
        let mut execution = Execution::new(limits, &SystemClock, cancellation);
        let cutoffs = self.shared.visible();
        let deletions = self.shared.deletions();
        let mut view = View::open(query, &mut execution, &cutoffs, &deletions, || {
            self.shared.read_memory()
        })?;
        view.note_lost(query, &cutoffs);
        self.run_view(&view, query, execution)
    }

    /// Runs a query over a view. Blocks that can't be read are left out and noted.
    fn run_view(
        &self,
        view: &View,
        query: &Query,
        execution: Execution,
    ) -> Result<QueryResult, QueryError> {
        self.read_view(view, |reader| execution.run(query, reader))
    }

    /// Reads a view. Blocks that can't be read are left out and noted.
    fn read_view<T>(
        &self,
        view: &View,
        read: impl FnOnce(&view::Reader) -> Result<T, QueryError>,
    ) -> Result<T, QueryError> {
        let metrics = &self.shared.metrics;
        let reader = view.reader(&metrics.blocks_read);
        let reader = reader.with_gaps(
            &self.shared.gaps,
            &metrics.reads_repeated,
            self.shared.now().wall,
        );
        let result = read(&reader);
        self.shared.report_new_gaps();
        result
    }

    /// Returns a number that rises with each change of the rules, also of rollups. What [`Self::derived_metrics`]
    /// returns after it is at least as new.
    #[must_use]
    pub fn rules_changes(&self) -> u64 {
        self.shared.rules.changes()
    }

    /// Returns each metric whose values are calculated from points of another metric, with that one, for every
    /// rollup: its name and its values, or the metric of the series into which it calculates.
    #[must_use]
    pub fn derived_metrics(&self) -> Vec<(String, MetricName)> {
        let rules = self.shared.rules.get();
        let derived = rules.rollups().derived();
        derived
            .map(|(metric, source)| (metric.to_owned(), source.clone()))
            .collect()
    }

    /// Returns how long points are kept in series that no rule matches.
    #[must_use]
    pub fn default_retention(&self) -> Retention {
        self.shared.rules.get().default_retention()
    }

    /// Returns the rules for series with other limits, in a fixed order.
    #[must_use]
    pub fn retention_rules(&self) -> Vec<RetentionRule> {
        self.shared.rules.get().list()
    }

    /// Adds a rule, or changes it if there is one with the same conditions already. It is durable and in
    /// effect when this returns, also for points that were written before.
    ///
    /// If several rules match a series, the one with the most conditions applies. Of those with as many,
    /// the one that keeps points for longer applies.
    ///
    /// Reads stop returning points that are expired under the new rules at once. They stay on disk for
    /// at least [`EngineOptions::expiry_delay`], during which another change can bring them back.
    ///
    /// # Errors
    ///
    /// Returns an error if the selector is invalid, there are too many rules, or they can't be stored.
    pub fn set_retention(
        &self,
        selector: Selector,
        retention: Retention,
    ) -> Result<(), EngineError> {
        let command = Command::SetRetention {
            selector: selector.normalized(),
            retention,
        };
        self.shared.run(&command, Record::New)?;
        Ok(())
    }

    /// Removes a rule. Returns whether there was one with exactly these conditions.
    ///
    /// # Errors
    ///
    /// Returns an error if the change can't be stored.
    pub fn remove_retention(&self, selector: Selector) -> Result<bool, EngineError> {
        let command = Command::RemoveRetention {
            selector: selector.normalized(),
        };
        self.shared.run(&command, Record::New)
    }

    /// Creates a series without any points, with labels to find it by and a limit for its points. This is
    /// durable when it returns, and stays when all points have expired.
    ///
    /// Series don't have to be created before points are written to them.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::SeriesExists`] if the series was created before, or has points. Other errors
    /// mean that the labels are invalid, there are too many series, or the description can't be stored.
    pub fn create_series(
        &self,
        series: SeriesKey,
        description: Description,
    ) -> Result<(), EngineError> {
        let results = self.create_many_series(vec![(series, description)]);
        results.into_iter().collect()
    }

    /// Creates several series, as [`create_series`](Self::create_series) does for one, and returns what
    /// became of each. This takes hardly longer than for one.
    #[must_use]
    pub fn create_many_series(
        &self,
        series: Vec<(SeriesKey, Description)>,
    ) -> Vec<Result<(), EngineError>> {
        let shared = &self.shared;
        if shared.replication.get().is_none() {
            return shared.describe_now(series);
        }
        // With replication, the log gets the request first, and nothing else may come in between.
        let mut log = shared.lock_log();
        let ready = match shared.disk_shortage() {
            Some(free) => Err(EngineError::DiskFull(free)),
            None => shared.leave_suspect_log(&mut log),
        };
        if let Err(error) = ready {
            let failure = || {
                Err(EngineError::Wal(WalError::Io(io::Error::other(
                    text_for_clients(&error),
                ))))
            };
            let mut results: Vec<_> = series.iter().skip(1).map(|_| failure()).collect();
            results.insert(0, Err(error));
            results.truncate(series.len());
            return results;
        }
        let command = Command::CreateSeries {
            series: series.clone(),
        };
        let mut in_log = false;
        let results = shared.describe(&mut log, series, (&command, Record::New), &mut in_log);
        if in_log
            && results
                .iter()
                .any(|result| result.as_ref().is_err_and(EngineError::is_storage_failure))
        {
            log.unfinished = Some(vec![command]);
        }
        results
    }
}

impl Shared {
    /// Describes series after their record is in the log. If the log can't take it, nothing is described.
    fn describe(
        &self,
        log: &mut ActiveLog,
        series: Vec<(SeriesKey, Description)>,
        (command, record): (&Command, Record<'_>),
        in_log: &mut bool,
    ) -> Vec<Result<(), EngineError>> {
        match self.log_command(log, command, record) {
            Ok(logged) => *in_log = logged,
            Err(error) => {
                let failure = || {
                    Err(EngineError::Wal(WalError::Io(io::Error::other(
                        text_for_clients(&error),
                    ))))
                };
                return series.iter().map(|_| failure()).collect();
            }
        }
        self.describe_now(series)
    }

    /// Describes series without the log, as [`Engine::create_many_series`] says.
    fn describe_now(&self, series: Vec<(SeriesKey, Description)>) -> Vec<Result<(), EngineError>> {
        if let Some(free) = self.disk_shortage() {
            let refuse = |_| Err(EngineError::DiskFull(free));
            return series.into_iter().map(refuse).collect();
        }
        let is_output = |series: &SeriesKey| self.check_no_output(series).is_err();
        if series.iter().any(|(series, _)| is_output(series)) {
            // This is rare, so the others can take the long way.
            let create = |(series, description): (SeriesKey, Description)| {
                self.check_no_output(&series)?;
                let results = self.describe_now(vec![(series, description)]);
                results.into_iter().collect()
            };
            return series.into_iter().map(create).collect();
        }
        let could_expire = self.rules.get().can_expire();
        let has_points = |series: &SeriesKey| {
            let is_known = self.read_memory().index.id(series).is_some();
            #[cfg(test)]
            let _ = self.reach(Stage::Describe);
            is_known
        };
        // Compacting needs the index to itself, so only a refusal waits for that.
        let has_room = |bytes| {
            let checked = self.read_memory().check_room_with(bytes);
            match checked {
                Err(EngineError::SeriesMemoryLimit { .. }) => {
                    self.write_memory().make_room_with(bytes)
                }
                checked => checked,
            }
        };
        let limited = series.iter().map(|(series, description)| {
            let limit = description.retention;
            limit.map(|_| series.clone())
        });
        let limited: Vec<_> = limited.collect();
        let results = self
            .descriptions
            .add(series, &has_points, &has_room, &self.busy);
        let mut memory = self.write_memory();
        memory.description_bytes = self.descriptions.bytes();
        memory.warn_of_series();
        drop(memory);
        let mut created = limited.iter().zip(&results).filter_map(|(series, result)| {
            let series = series.as_ref();
            series.filter(|_| result.is_ok())
        });
        // Somebody else can have written to one of them after the check for points. A removal that has
        // started doesn't know the limit, so it must not go on if it can affect these points.
        if created.any(|series| self.is_on_disk(series)) {
            self.rules.renew();
        }
        if could_expire != self.rules.get().can_expire() {
            self.signals.request();
        }
        if results.iter().any(Result::is_ok) {
            let require = || self.require(RequiredFiles::DESCRIPTIONS);
            self.has_described.get_or_init(require);
        }
        results
    }
}

impl Engine {
    /// Returns whether a series was created or has points.
    #[must_use]
    pub fn has_series(&self, series: &SeriesKey) -> bool {
        self.shared.descriptions.get(series).is_some()
            || self.shared.read_memory().index.id(series).is_some()
    }

    /// Returns how a series was described when it was created, if it was.
    #[must_use]
    pub fn description(&self, series: &SeriesKey) -> Option<Arc<Description>> {
        self.shared.descriptions.get(series)
    }

    /// Finds the series of any metric that satisfy all filters, with the labels of their keys or of their
    /// descriptions, in ascending order. Some of them may not have any points.
    ///
    /// The search ends once it has found `max` of them, which are then any of those there are.
    ///
    /// At least one filter should require a value. Otherwise, nothing is found, because every series would
    /// have to be looked at.
    #[must_use]
    pub fn find_series(&self, filters: &[LabelFilter], max: usize) -> Vec<SeriesKey> {
        self.find_series_of(filters, max, &|_| true)
    }

    /// Does what [`Engine::find_series`] does, but only finds series of the metrics that `metrics` accepts. Others
    /// don't count for `max`.
    pub fn find_series_of(
        &self,
        filters: &[LabelFilter],
        max: usize,
        metrics: Metrics<'_>,
    ) -> Vec<SeriesKey> {
        let found = self.find_shared(filters, max, metrics);
        found.iter().map(|key| SeriesKey::clone(key)).collect()
    }

    /// Does what [`Engine::find_series_of`] does, and returns the series in the form that is cheap to keep.
    fn find_shared(
        &self,
        filters: &[LabelFilter],
        max: usize,
        metrics: Metrics<'_>,
    ) -> Vec<Arc<SeriesKey>> {
        let descriptions = &self.shared.descriptions;
        let count = |filter: &&LabelFilter| {
            let memory = self.shared.read_memory();
            let values = filter.values.iter().map(|value| {
                memory.index.count_with_label(&filter.name, value)
                    + descriptions.count_with_label(&filter.name, value)
            });
            values.sum::<usize>()
        };
        let required = filters.iter().filter(|filter| filter.requires_value());
        let Some(LabelFilter { name, values, .. }) = required.min_by_key(count) else {
            return Vec::new();
        };

        let mut found = Vec::new();
        // Neither the descriptions nor the index lists a series twice, but a described series with points is in
        // both. So there are at least as many different series as either of them gave.
        let (mut described_count, mut with_points_count) = (0, 0);
        // Takes series in parts, so that writes don't have to wait for long. Returns whether there are enough.
        let mut add_all =
            |counted: &mut usize, next_part: &mut dyn FnMut() -> Vec<Arc<SeriesKey>>| loop {
                let part = next_part();
                let is_last = part.len() < SERIES_PER_LOCK;
                let part = part.into_iter();
                let part = part.filter(|series| metrics(series.metric.as_str()));
                for series in part.filter(|series| descriptions.matches(series, filters)) {
                    found.push(series);
                    *counted += 1;
                    if *counted >= max {
                        return true;
                    }
                }
                if is_last {
                    return false;
                }
            };
        for value in values {
            let mut skipped = 0;
            let mut described = || {
                let part = descriptions.with_label(name, value, skipped, SERIES_PER_LOCK);
                skipped += part.len();
                part
            };
            let mut last = None;
            let mut with_points = || {
                let memory = self.shared.read_memory();
                let part = memory.index.with_label(name, value, last);
                let part = part.take(SERIES_PER_LOCK).map(|(id, series)| {
                    last = Some(id);
                    Arc::clone(series)
                });
                part.collect()
            };
            if add_all(&mut described_count, &mut described)
                || add_all(&mut with_points_count, &mut with_points)
            {
                break;
            }
        }
        found.sort_unstable();
        found.dedup();
        found.truncate(max);
        found
    }

    /// Returns what the engine counted and timed since it was opened.
    #[must_use]
    pub fn metrics(&self) -> &EngineMetrics {
        &self.shared.metrics
    }

    /// Returns the limits that the engine was opened with.
    #[must_use]
    pub fn limits(&self) -> EngineLimits {
        self.shared.limits
    }

    /// Returns when writes are acknowledged.
    #[must_use]
    pub fn durability(&self) -> Durability {
        self.shared.durability
    }

    /// Returns how far back unsynchronized writes can go if the mode is [`Durability::Fast`].
    #[must_use]
    pub fn max_unsynced(&self) -> Duration {
        self.shared.max_unsynced
    }

    /// Returns for how long the log's disk has kept a write or a synchronization waiting, or zero if nothing waits.
    /// A disk that is full refuses writes at once, so it doesn't count. This never waits for the disk.
    #[must_use]
    pub fn disk_waited(&self) -> Duration {
        self.shared.busy.waited()
    }

    /// Returns whether all background threads run. This takes no lock, so it never waits for a write, a merge or the
    /// disk.
    #[must_use]
    pub fn is_background_running(&self) -> bool {
        let is_running = |thread: &JoinHandle<()>| !thread.is_finished();
        self.checkpointer.as_ref().is_some_and(is_running)
            && self.syncer.as_ref().is_none_or(is_running)
            && self.roller.as_ref().is_none_or(is_running)
            && self.shared.disk.as_ref().is_none_or(DiskWatch::is_running)
    }

    /// Holds the memory for writing until the result is dropped, as a write or a merge can.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    #[must_use]
    pub fn hold_memory_for_writing(&self) -> impl Drop + '_ {
        self.shared.write_memory()
    }

    /// Says what merging would do now if no new segments came, as it was last counted where segments are merged. A merge
    /// that is running still counts. This never waits for the disk.
    #[must_use]
    pub fn preview_merge(&self) -> MergePreview {
        self.shared.metrics.waiting_merges.get()
    }

    /// Describes the engine's current state. This never waits for the disk.
    #[must_use]
    pub fn status(&self) -> EngineStatus {
        let failures = self.shared.lock_failures().clone();
        let (disk_status, disk_failure) = match &self.shared.disk {
            Some(disk) => disk.status(),
            None => (None, None),
        };
        let is_exhausted = self.shared.signals.is_exhausted();
        let gap_totals = self.shared.gaps.totals();
        let waits = self.shared.waits();
        let memory = self.shared.read_memory();
        let disk = memory.disk();
        let deletions = memory.deletions();
        let waiting_merges = self.shared.metrics.waiting_merges.get();
        let (missing_segments, unlisted_segments) = memory.missing_segments();
        let numbers: Vec<_> = disk
            .iter()
            .filter_map(|segment| nova_storage::segment_number(segment))
            .collect();
        let damaged_blocks = self.shared.gaps.damaged_blocks(&numbers);
        EngineStatus {
            metrics: memory.index.metric_count(),
            series: memory.index.len(),
            points: memory.points(),
            memory_bytes: memory.counted_bytes(),
            memory_shortage: (is_exhausted && memory.is_short()).then(|| memory.usage()),
            series_warning: memory.series_warning(),
            sealed_segments: memory.sealed_count(),
            disk_segments: disk.len(),
            merges_waiting: waiting_merges.merges,
            merge_waiting_bytes: waiting_merges.bytes,
            unusable_segments: memory.unusable_count(),
            missing_segments,
            unlisted_segments,
            gaps: gap_totals.0,
            missing_points: gap_totals.1,
            damaged_blocks,
            disk_bytes: disk.iter().map(|segment| segment.file_bytes()).sum(),
            waiting_deletions: deletions.len(),
            oldest_deletion: deletions.oldest_time(),
            unsynced_for: self.shared.unsynced_for(),
            is_background_running: self.is_background_running(),
            log_failure: failures.log,
            sync_failure: failures.sync,
            checkpoint_failure: failures.checkpoint,
            merge_failure: failures.merge,
            rollup_failure: failures.rollup,
            disk: disk_status,
            disk_failure,
            is_waiting_for_room: failures.is_waiting_for_room,
            damaged_logs: failures.damaged_logs,
            // A merge may have removed some since, all of whose points expired.
            waiting_segments: waits
                .segments
                .iter()
                .filter(|wait| memory.is_unusable(wait.number))
                .cloned()
                .collect(),
            given_up_segments: waits.given_up.clone(),
        }
    }

    /// Keeps segments that can't be read from being given up while `is_held`, as on a server that follows a primary:
    /// a new copy from there brings the points back. Tries still count.
    pub fn hold_give_up(&self, is_held: bool) {
        self.shared.waits().is_held = is_held;
    }

    /// Returns when the first try that counted was, in Unix milliseconds, for the live segment that has failed for the
    /// longest of those whose tries count: whose points can't be intact, by what the tries found. `None` if there is no
    /// such segment. A replica asks its primary for a new copy once one has failed for long enough.
    #[must_use]
    pub fn lost_since_ms(&self) -> Option<i64> {
        let waits = self.shared.waits();
        let memory = self.shared.read_memory();
        waits
            .segments
            .iter()
            .filter(|wait| wait.not_counted.is_none() && memory.is_unusable(wait.number))
            .filter_map(|wait| wait.since_ms)
            .min()
    }

    /// Returns the segments that were given up since the last call, so that each can be recorded once.
    #[must_use]
    pub fn take_given_up(&self) -> Vec<GivenUpSegment> {
        std::mem::take(&mut self.shared.waits().untold)
    }

    /// Returns the number of stored points.
    ///
    /// A point that replaces one from an earlier segment is counted again, until the segments are
    /// merged. Deleted points are counted until they are removed from the disk.
    #[must_use]
    pub fn point_count(&self) -> usize {
        self.shared.read_memory().points()
    }

    /// Returns the number of series.
    #[must_use]
    pub fn series_count(&self) -> usize {
        self.shared.read_memory().index.len()
    }

    /// Returns the number of distinct metrics.
    #[must_use]
    pub fn metric_count(&self) -> usize {
        self.shared.read_memory().index.metric_count()
    }

    /// Estimates the memory used by all series, their descriptions, and points, in bytes.
    #[must_use]
    pub fn memory_bytes(&self) -> usize {
        self.shared.read_memory().bytes()
    }

    /// Returns the number of segments on disk.
    #[must_use]
    pub fn disk_segment_count(&self) -> usize {
        self.shared.read_memory().disk().len()
    }

    /// Returns the path of the log that takes new writes.
    #[must_use]
    pub fn wal_path(&self) -> PathBuf {
        logs::path(&self.shared.directory, self.shared.lock_log().number)
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shared.rollup_signals.stop();
        self.shared.signals.stop();
        for thread in [
            self.roller.take(),
            self.syncer.take(),
            self.checkpointer.take(),
        ] {
            // A panic there was already reported, and the logs still have everything.
            let _ = thread.map(JoinHandle::join);
        }
        // So that a start knows how far the log was synchronized. Without it, a start is only more careful.
        let mut log = self.shared.lock_log();
        if let Err(error) = self.shared.finish_previous(&mut log) {
            warn!(%error, "failed to synchronize the log before the last one");
        }
        self.shared.mark_log(&mut log);
    }
}

impl Shared {
    /// Returns whether a segment on disk has points of a series.
    fn is_on_disk(&self, series: &SeriesKey) -> bool {
        let memory = self.read_memory();
        if memory.index.id(series).is_none() {
            return false;
        }
        let disk = memory.disk();
        drop(memory);
        disk.iter().any(|segment| segment.get(series).is_some())
    }

    /// Reads logs into memory, in order.
    ///
    /// Memory is moved to disk along the way, so that logs of any size can be replayed. Returns what else those without
    /// damage say.
    fn replay(&self, logs: &[logs::LiveLog]) -> Result<Logged, EngineError> {
        let mut logged = Logged::new();
        // Why the last log couldn't be made durable, if the disk is full.
        let mut last_unsynced = None;
        for (position, log) in logs.iter().enumerate() {
            let is_last = position + 1 == logs.len();
            // Its last writes may not be durable if the process ended before it synchronized them. A
            // later log must never outlive them.
            if log.end == LogEnd::Open {
                self.reach(Stage::LogSync)?;
                let made_durable = Wal::make_durable(&log.path).map_err(EngineError::from);
                put_off(made_durable, &log.path, is_last, &mut last_unsynced)?;
            }
            self.write_memory().start_log(log.number);
            let mut is_split = false;
            let mut index_error = None;
            let mut replayed = 0_usize;
            let mut apply = |records: Vec<WalRecord>| {
                for WalRecord { series, point } in records {
                    let mut memory = self.write_memory();
                    match memory.index.get_or_create(&series) {
                        Ok(id) => memory.insert([(id, point)], None),
                        Err(error) => index_error = Some(error),
                    }
                    // Within the limit, as writes are, but nothing is refused. Counting takes a little time, so
                    // only now and then.
                    replayed += 1;
                    let is_over = replayed.is_multiple_of(REPLAY_CHECK_POINTS)
                        && !memory.has_room(memory::POINT_BYTES)
                        && memory.is_worth_sealing();
                    if memory.is_full() || is_over {
                        memory.seal(None, None, None);
                        drop(memory);
                        is_split = true;
                        self.signals.request();
                        self.wait_for_room(memory::POINT_BYTES, false);
                    }
                }
            };
            // Usually, nothing is damaged, and the log is read once.
            let unclear = UnclearStart::Either;
            let mut notes = LogNotes::default();
            let report = read_for_start(&log.path, log.end, unclear, |intact| {
                notes.add(&intact);
                if let Intact::Write(write) = intact
                    && !write.is_after_damage
                {
                    apply(write.records);
                }
            })?;
            if !report.unknown.is_empty() {
                return Err(WalError::UnsupportedRecord.into());
            }
            let decision = recovery::decide(&report, log.end);
            match decision {
                recovery::Decision::Intact => notes.keep(log, &report, &mut logged),
                recovery::Decision::Cut { at } => {
                    let cut = self.cut_log(&log.path, &report, at);
                    put_off(cut, &log.path, is_last, &mut last_unsynced)?;
                }
                recovery::Decision::Keep { reason } => {
                    read_for_start(&log.path, log.end, unclear, |intact| {
                        if let Intact::Write(write) = intact
                            && write.is_after_damage
                        {
                            apply(write.records);
                        }
                    })?;
                    self.keep_log(&log.path, &report, reason);
                }
            }
            if let Some(error) = index_error {
                return Err(error.into());
            }
            if position + 1 < logs.len() {
                self.write_memory().seal(Some(log.number + 1), None, None);
                self.signals.request();
                self.wait_for_room(memory::POINT_BYTES, false);
                continue;
            }
            let mut active = self.lock_log();
            if active.number == log.number && matches!(decision, recovery::Decision::Keep { .. }) {
                active.wal.refuse_writes();
            }
            if let Some(error) = last_unsynced.take() {
                // Another log that takes writes after it could outlive it.
                if active.number != log.number {
                    return Err(error);
                }
                active.is_suspect = true;
            }
            if active.number != log.number {
                // The log couldn't be opened, and a new one took its place.
                self.write_memory().seal(Some(active.number), None, None);
                self.signals.request();
            } else if let Err(error) = self.leave_earlier_log(&mut active) {
                // Queries work without it, and so does what can free space on a full disk.
                warn!(%error, "failed to start a new log; writes are refused until it works");
            } else if is_split && active.number == log.number {
                // Otherwise every restart would replay this log in full until the next checkpoint.
                self.replace_log(&mut active);
            }
        }
        // Also the notes about missing logs, which were written before. Notes are only ever written at the start.
        if self.read_damaged_logs() {
            // So that the background thread reads them again when someone deletes them.
            self.signals.request();
        }
        Ok(logged)
    }

    /// Reads the notes about damaged logs again, for the status, and returns whether there are any. If the directory
    /// can't be read, the status keeps what it had.
    fn read_damaged_logs(&self) -> bool {
        match recovery::damaged_logs(&self.directory) {
            Ok(logs) => {
                let is_any = !logs.is_empty();
                self.lock_failures().damaged_logs = logs;
                is_any
            }
            Err(error) => {
                warn!(%error, "failed to read the notes about damaged logs");
                self.has_damaged_logs()
            }
        }
    }

    /// Returns whether the status shows notes about damaged logs.
    fn has_damaged_logs(&self) -> bool {
        !self.lock_failures().damaged_logs.is_empty()
    }

    /// Notes the logs that are missing, although later ones are there. Writes in them are lost.
    fn note_missing(&self, missing: &[u64]) -> Result<(), EngineError> {
        for &number in missing {
            let path = logs::path(&self.directory, number);
            error!(log = %path.display(), "a log is missing, and writes in it are lost; Nova goes on without it; see docs/guides/problems/damaged-log.md");
            let note = recovery::Note::missing(&path, self.now().wall);
            self.with_reserve(|| Ok(note.store(&self.directory).map_err(WalError::from)?))?;
        }
        Ok(())
    }

    /// Cuts a log where it is damaged after its last synchronization, as a loss of power leaves it.
    fn cut_log(&self, path: &Path, report: &LogReport, at: u64) -> Result<(), EngineError> {
        nova_storage::cut(path, at)?;
        let bytes = report.len - at;
        let since = report.marks.last().map(|(_, mark)| mark.time_ms);
        warn!(
            log = %path.display(),
            bytes,
            synchronized_until_ms = since,
            "cut the end of the log, which was never synchronized; the writes from then on are missing"
        );
        self.metrics.log_bytes_cut.add(bytes);
        Ok(())
    }

    /// Keeps a damaged log as it is, after its intact writes were read. A note says what is missing, so that it is
    /// renamed instead of deleted.
    fn keep_log(&self, path: &Path, report: &LogReport, reason: &str) {
        let mut note = recovery::Note::of(path, report, reason, self.now().wall);
        // A later start finds it again, before its points are in segments, and maybe for another reason: the start made a
        // new log without an end to this one. What the first start found is what happened.
        if let Some(earlier) = recovery::note_of(path) {
            note.found_ms = earlier.found_ms;
            note.reason = earlier.reason;
        }
        error!(
            log = %path.display(),
            reason = note.reason,
            damaged_bytes = note.damaged_bytes,
            writes = note.writes,
            points = note.points,
            "a log is damaged, and writes in it can be missing; Nova keeps it as it is, with all intact writes, and goes on; see docs/guides/problems/damaged-log.md"
        );
        let stored =
            self.with_reserve(|| Ok(note.store(&self.directory).map_err(WalError::from)?));
        if let Err(error) = stored {
            error!(
                %error,
                log = %path.display(),
                "failed to store the note about a damaged log; it is deleted like any other once its points are in segments"
            );
        }
    }

    /// Fails if writes can't go into the log now: if the disk is full, or the log takes no writes and no new one can be
    /// started. Refused points are counted if the disk is full.
    fn can_write(&self, log: &mut ActiveLog, writes: &[PreparedWrite]) -> Result<(), EngineError> {
        let note_refused = || {
            let records = writes.iter().flat_map(|write| &write.records);
            self.note_refused(records.map(|record| record.point.timestamp));
        };
        if let Some(free) = self.disk_shortage_for_writes() {
            note_refused();
            return Err(EngineError::DiskFull(free));
        }
        self.leave_earlier_log(log).inspect_err(|error| {
            if error.is_disk_full() {
                note_refused();
            }
        })
    }

    /// Appends the frames of writes whose series are found and that take part in [`Memory::start_storing`], and then
    /// adds their points to memory. Returns whether memory or the log is full now, so that a new log should start.
    fn store(
        &self,
        log: &mut ActiveLog,
        frames: &[WalFrame],
        accepted: Vec<Vec<(SeriesId, Point)>>,
        created: Vec<SeriesId>,
    ) -> Result<bool, EngineError> {
        let appended = self.append(log, frames);
        let arrived = self.arrival_time();
        let mut memory = self.write_memory();
        memory.finish_storing();
        if let Err(error) = appended {
            memory.forget(created);
            // Those that existed were kept for this write, even if all of their points expired meanwhile.
            let series: HashSet<_> = accepted.iter().flatten().map(|(id, _)| *id).collect();
            memory.forget_unused(series);
            let error = EngineError::from(error);
            if error.is_disk_full() {
                let points = accepted.iter().flatten();
                self.note_refused(points.map(|(_, point)| point.timestamp));
            }
            return Err(error);
        }
        let points: usize = accepted.iter().map(Vec::len).sum();
        self.metrics.points_written.add(points as u64);
        memory.insert(accepted.into_iter().flatten(), arrived);
        if !created.is_empty() {
            memory.warn_of_series();
        }
        Ok(memory.is_full() || log.bytes >= MAX_LOG_BYTES)
    }

    /// Stores frames, and makes them durable unless the mode is fast.
    fn append(&self, log: &mut ActiveLog, frames: &[WalFrame]) -> Result<(), WalError> {
        if frames.is_empty() {
            return Ok(());
        }
        // Callers start a new log first, but making room can fail to do that later on.
        if log.is_suspect {
            let error = "the log may lack something that wasn't synchronized, so nothing can be added to it";
            return Err(io::Error::other(error).into());
        }
        let started = Instant::now();
        let is_fast = self.durability == Durability::Fast;
        // A write that is synchronized now is confirmed, so the log before has to be durable through its end first.
        if !is_fast {
            self.finish_previous(log)?;
        }
        let before = log.wal.bytes();
        let mut append = || {
            #[cfg(test)]
            self.reach(Stage::Append)?;
            if is_fast {
                log.wal.write_frames(frames)
            } else {
                log.wal.append_frames(frames)
            }
        };
        let waiting = self.busy.wait(Waiter::Log);
        let result = append();
        drop(waiting);
        let metrics = &self.metrics;
        if let Err(error) = &result {
            self.suspect_unsynced(log);
            metrics.log_failures.increment();
            self.lock_failures().log = Some(error.to_string());
        } else {
            if is_fast {
                self.add_unsynced(started);
            } else if let Some(replication) = self.replication.get() {
                replication.notify();
            }
            let changes = frames.len() as u64;
            log.changes += changes;
            log.last_change = Some(Place {
                offset: before,
                changes,
            });
            self.note_end(log);
            metrics.log_append_seconds.record(started.elapsed());
            metrics.log_append_writes.record(frames.len());
            // A mark in front of the frames counts too.
            let bytes = log.wal.bytes() - before;
            metrics.log_bytes.add(bytes);
            log.bytes += bytes;
            if let Some(disk) = &self.disk {
                disk.add_written(bytes);
            }
            self.lock_failures().log = None;
        }
        result
    }

    /// Starts a new log if nothing can be added to the current one: an earlier version of Nova wrote it, or the start
    /// keeps it as damaged.
    fn leave_earlier_log(&self, log: &mut ActiveLog) -> Result<(), EngineError> {
        if log.wal.takes_writes() {
            return Ok(());
        }
        let result = self.try_replace_log(log);
        if result.is_err() {
            self.metrics.log_failures.increment();
        }
        self.lock_failures().log = result.as_ref().err().map(ToString::to_string);
        result
    }

    /// Moves the points that arrived last to disk once the first of them has been in memory for longer than
    /// [`MemoryLimits::segment_age`], if writing them fits in the memory now. Writes go on in the meantime.
    pub fn seal_if_old(&self) {
        let mut log = self.lock_log();
        let memory = self.read_memory();
        let is_due = memory.is_old() && memory.can_write_active();
        drop(memory);
        if is_due {
            self.replace_log(&mut log);
        }
    }

    /// Starts a new log and seals the points of the old one, so that they can move to disk.
    ///
    /// The new log takes writes while the old one is made durable in the background. After a failure, that comes first.
    /// If no new log can be started, the old one stays in use, and the next commit tries again.
    ///
    /// A command that the log has, but not its file, is carried out first. A start only looks for one at the end of
    /// the last log, so it would be forgotten in an older one. If that fails, the log stays in use as well. Not for the
    /// background thread, since carrying out a deletion can wait for it.
    fn replace_log(&self, log: &mut ActiveLog) {
        let number = log.number;
        if let Err(error) = self.finish_command(log) {
            if !log.is_stuck {
                warn!(%error, "failed to carry out a change again; the current log stays in use");
            }
            log.is_stuck = true;
            return;
        }
        // A deletion starts a new log of its own.
        if log.number != number {
            return;
        }
        if let Err(error) = self.try_replace_log(log) {
            if !log.is_stuck {
                warn!(%error, "failed to start a new log; the current one stays in use");
            }
            log.is_stuck = true;
        }
    }

    /// Does the same as [`Shared::replace_log`], and returns why it failed.
    fn try_replace_log(&self, log: &mut ActiveLog) -> Result<(), EngineError> {
        let number = log.number + 1;
        // At most one log is ahead of those that are durable through their end.
        self.finish_previous(log)?;
        // The thread that synchronizes makes it durable, while writes go to the new log. A mark in the new log says
        // when that is done. After a failure it is synchronized now, and nothing names it: a failure can have cost it
        // a part, and a start cuts it there, while a mark would say that it is whole through its end. The new log then
        // doesn't say that it follows this one either, so a start keeps it. Without salt there are no marks.
        let is_synced = log.is_suspect || log.wal.salt().is_none();
        // The mark says that nothing follows. It is no write, and the synchronization of the log before covers it,
        // unless that happens now.
        if !log.is_suspect {
            let waiting = self.busy.on_disk();
            let ended = log.wal.end();
            drop(waiting);
            ended.inspect_err(|_| self.suspect_unsynced(log))?;
            if is_synced {
                self.add_unsynced(Instant::now());
            }
        }
        if is_synced {
            self.sync_contents(log)?;
            #[cfg(test)]
            self.hook
                .synced_switches
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        let previous = log
            .wal
            .salt()
            .filter(|_| !is_synced)
            .map(|salt| PendingLog {
                number: log.number,
                syncer: log.wal.syncer(),
                salt,
                len: log.wal.bytes(),
                failed: false,
                failed_full: false,
            });
        // The new log says from its start that it takes writes before this one is durable. Only such a log can a start
        // remove after a torn one: earlier versions, and a switch that synchronized at once, confirm writes in a new
        // log without a mark.
        let follows = previous.as_ref().map(|previous| nova_storage::Previous {
            number: previous.number,
            salt: previous.salt,
            len: previous.len,
        });
        let position = self
            .replication
            .get()
            .and_then(|replication| replication.new_position(log));
        let path = logs::path(&self.directory, number);
        let wal = self.with_reserve(|| {
            let _waiting = self.busy.on_disk();
            #[cfg(test)]
            self.reach(Stage::LogCreating)?;
            Ok(Wal::create_at(&path, position.as_ref(), follows)?)
        })?;
        self.reach(Stage::LogCreated)?;
        let waiting = self.busy.on_disk();
        let bytes = wal.file_bytes()?;
        drop(waiting);
        // Nothing can be written while the log is locked.
        let closed = self.now().wall;
        let position = position.map(|position| position.position);
        let (unfinished, after, is_closed) =
            (log.unfinished.take(), log.after_unfinished, log.is_closed);
        // Some systems drop what they failed to write, and then report success. Only the segment stores it again.
        let doubted_before = if log.is_suspect {
            number
        } else {
            log.doubted_before
        };
        let (closed_number, last_change) = (log.number, log.last_change);
        *log = ActiveLog::new(number, wal, bytes, position, log.term);
        (log.unfinished, log.after_unfinished, log.is_closed) = (unfinished, after, is_closed);
        log.doubted_before = doubted_before;
        let pending = PendingLog::of(previous.as_ref());
        *self.lock_previous() = previous;
        if let Some(replication) = self.replication.get() {
            if let (Some(place), Some(position)) = (last_change, position) {
                self.closed_logs.add(closed_number, place, position);
            }
            replication.note_new_log(log, pending);
        }
        self.write_memory()
            .seal(Some(number), Some(closed), position);
        self.signals.request();
        Ok(())
    }

    /// Gives back the memory that sealed segments reserved for more points. It takes time for each series, so writes and
    /// queries go on after every few of them. A segment that a query reads is left for the next time.
    fn release_unused(&self) {
        /// How many series give back memory before writes and queries can go on.
        const SERIES_PER_LOCK: usize = 1024;

        // Two at once would keep each other from it. The second one waits, because it needs the memory now.
        let releasing = self.releasing.lock();
        let _releasing = releasing.unwrap_or_else(PoisonError::into_inner);
        let unused = self.read_memory().with_unused();
        for (number, segment) in unused {
            let series: Vec<_> = segment.series().collect();
            // It can only change while nothing else uses it.
            drop(segment);
            let is_done = series
                .chunks(SERIES_PER_LOCK)
                .all(|series| self.write_memory().release_unused(number, series));
            if is_done {
                self.write_memory().note_no_unused(number);
            }
        }
    }

    /// Tries to free a number of bytes for points and new series by waiting for points to move to disk. If that can't help,
    /// because the indexes of segments take up the memory, waits for segments to be merged.
    ///
    /// Returns whether that worked. The room can be gone again right afterwards, because the index of a segment can
    /// take up more than its points did. Fails if the log can't be synchronized before waiting.
    fn make_room(&self, log: &mut ActiveLog, bytes: usize) -> Result<bool, WalError> {
        if self.read_memory().has_room(bytes) {
            return Ok(true);
        }
        // What sealed segments have left over needs no disk.
        self.release_unused();
        if self.read_memory().has_room(bytes) {
            return Ok(true);
        }
        // This can take long and keeps the log locked, so nothing else could synchronize it.
        self.sync_log(log)?;
        if self.wait_for_room(bytes, false) {
            return Ok(true);
        }
        let memory = self.read_memory();
        let is_worth_sealing = !memory.has_room(bytes) && memory.is_worth_sealing();
        drop(memory);
        if is_worth_sealing {
            self.replace_log(log);
            if self.wait_for_room(bytes, false) {
                return Ok(true);
            }
        }
        let memory = self.read_memory();
        if memory.has_room(bytes) || !memory.is_short() {
            return Ok(memory.has_room(bytes));
        }
        drop(memory);
        self.signals.request_relief();
        Ok(self.wait_for_room(bytes, true))
    }

    /// Waits until a number of bytes are free, or no sealed segment is left to release. With
    /// `includes_merges`, also waits for everything else that the background thread has to do. Returns whether there
    /// was room in the end.
    fn wait_for_room(&self, bytes: usize, includes_merges: bool) -> bool {
        let mut has_room = false;
        let mut is_done = |is_busy: bool| {
            let memory = self.read_memory();
            has_room = memory.has_room(bytes);
            let can_wait = memory.oldest_sealed().is_some() || (includes_merges && is_busy);
            has_room || !can_wait
        };
        if !is_done(true) {
            let started = Instant::now();
            let blocked = self.busy.on_others();
            self.signals.wait_for_progress(is_done);
            drop(blocked);
            self.metrics.memory_wait.add(started.elapsed());
        }
        has_room
    }

    /// Returns the newest timestamp that a client wrote, or tried to while the disk was full.
    ///
    /// Points only leave the disk if they have expired by then, in case the clock is wrong. Without the writes
    /// that were refused, nothing would expire anymore on a full disk, and it would stay full.
    fn newest(&self) -> Option<i64> {
        let stored = self.read_memory().newest()?;
        Some(stored.max(self.refused.newest.load(Relaxed)))
    }

    /// Remembers the timestamps of writes that the disk had no space for. See [`Shared::newest`].
    fn note_refused(&self, timestamps: impl Iterator<Item = i64>) {
        self.refused.count.fetch_add(1, Relaxed);
        if let Some(newest) = timestamps.max() {
            self.refused.newest.fetch_max(newest, Relaxed);
        }
    }

    /// Returns how many times writes were refused so far because the disk had no space for them.
    fn refusals(&self) -> u64 {
        self.refused.count.load(Relaxed)
    }

    /// Returns how many bytes the disk has left if they are too few for writes.
    fn disk_shortage(&self) -> Option<u64> {
        self.disk.as_ref()?.shortage()
    }

    /// Returns how many bytes the disk has left if they are too few for writes, after deleting the oldest kept logs to
    /// make room, at most once for each look at the disk. The thread that looks at the disk does that early, so this is
    /// only the last step before a write is refused.
    fn disk_shortage_for_writes(&self) -> Option<u64> {
        let disk = self.disk.as_ref()?;
        let free = disk.shortage()?;
        if disk.take_room_attempt() {
            #[cfg(test)]
            if let Some(call) = &self.hook.room_from_write {
                call();
            }
            let freed = make_room(
                &self.directory,
                &self.closed_logs,
                disk.room_needed().unwrap_or(1),
            );
            disk.add_freed(freed);
            return disk.shortage();
        }
        Some(free)
    }

    /// Does the same for the values of rollups.
    fn disk_shortage_for_values(&self) -> Option<u64> {
        self.disk.as_ref()?.shortage_for_values()
    }

    /// Returns whether the disk has room for a file of some size that isn't urgent. `frees_space` says whether it
    /// replaces a larger one.
    fn has_room_for_file(&self, bytes: u64, frees_space: bool) -> bool {
        let disk = self.disk.as_ref();
        disk.is_none_or(|disk| disk.has_room_for(bytes, frees_space))
    }

    /// Asks the disk watch to wake the background thread once there is room for what a merge waits for. See
    /// [`DiskWatch::wait_for_room`].
    fn wait_for_disk_room(&self, room: Room) {
        if let Some(disk) = &self.disk {
            disk.wait_for_room(room);
        }
    }

    /// Returns whether the room that a merge waited for has returned since the last call.
    fn take_room_returned(&self) -> bool {
        self.disk
            .as_ref()
            .is_some_and(DiskWatch::take_room_returned)
    }

    /// Wakes the background thread if reads found blocks that may be lost, so that it reads them again in time.
    fn report_new_gaps(&self) {
        if self.gaps.take_new() {
            self.signals.request();
        }
    }

    /// Runs a step that writes to the disk, but that Nova needs to free memory or space. If the disk is full,
    /// this gives up the space that was kept for such steps, and tries once more.
    fn with_reserve<T>(
        &self,
        mut step: impl FnMut() -> Result<T, EngineError>,
    ) -> Result<T, EngineError> {
        let mut attempt = || {
            #[cfg(test)]
            self.reach(Stage::SpaceNeeded)?;
            step()
        };
        let was_kept = {
            let _waiting = self.busy.on_disk();
            self.reserve.exists()
        };
        let release = || {
            let _waiting = self.busy.on_disk();
            self.reserve.release()
        };
        match attempt() {
            // Another step can have given it up in the meantime, which made room for this one too.
            Err(error) if error.is_disk_full() && (release() || was_kept) => attempt(),
            result => result,
        }
    }

    /// Changes the rules as [`SharedRules::change`] does, with `log` writing the change to the log.
    fn change_rules(
        &self,
        change: impl FnOnce(&mut Vec<RetentionRule>, &mut Rollups) -> Result<bool, EngineError>,
        log: impl FnOnce() -> Result<(), EngineError>,
    ) -> Result<bool, EngineError> {
        let store = |rules: &StoredRules| {
            let store = || {
                let _waiting = self.busy.on_disk();
                Ok(store_rules(&self.directory, rules)?)
            };
            self.with_reserve(store)
        };
        let is_changed = self.rules.change(store, change, log)?;
        if is_changed {
            self.require(RequiredFiles::RULES);
        }
        // There can be something to remove for the first time.
        self.signals.request();
        Ok(is_changed)
    }

    /// Records that the database can't be opened anymore without a file, which is durable already. Something that has
    /// just been stored counts even if this fails, so it doesn't report an error.
    fn require(&self, files: RequiredFiles) {
        let require = || {
            let mut locked = self.lock_files();
            let _waiting = self.busy.on_disk();
            Ok(locked.store.require(files)?)
        };
        if let Err(error) = self.with_reserve(require) {
            warn!(%error, "losing the file of limits would not be noticed until the manifest can be written");
        }
    }

    fn now(&self) -> Moment {
        #[cfg(test)]
        if let Some(clock) = &self.hook.clock {
            return clock();
        }
        Moment {
            wall: system_time(),
            steady: self.opened.elapsed(),
        }
    }

    /// Returns which points reads can see.
    fn visible(&self) -> Cutoffs {
        Cutoffs::new(self.rules.get(), self.now().wall)
    }

    fn waits(&self) -> MutexGuard<'_, checkpoint::give_up::Waits> {
        self.waits.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg_attr(
        not(test),
        allow(
            clippy::unused_self,
            clippy::unnecessary_wraps,
            reason = "only tests set a hook"
        )
    )]
    fn reach(&self, stage: Stage) -> Result<(), WalError> {
        #[cfg(test)]
        if let Some(call) = &self.hook.call {
            return Ok(call(stage)?);
        }
        let _ = (stage, &self.hook);
        Ok(())
    }

    // A poisoned lock is safe to reuse. The log rolls back an unfinished append before the next
    // one, and points reach memory only once they are stored.

    fn lock_previous(&self) -> MutexGuard<'_, Option<PendingLog>> {
        self.previous.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_log(&self) -> LockedLog<'_> {
        LockedLog::new(self.log.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Asks the next write that holds the log numbered `number` to move its points to disk.
    fn want_move(&self, number: u64) {
        self.move_wanted.store(number + 1, Relaxed);
    }

    /// Returns whether the points of `log` are to move to disk after the next write. A new log ends that.
    fn is_move_wanted(&self, log: &ActiveLog) -> bool {
        self.move_wanted.load(Relaxed) == log.number + 1
    }

    /// Does the same as [`Shared::is_move_wanted`], and takes the wish away if so.
    fn take_move_wanted(&self, log: &ActiveLog) -> bool {
        self.move_wanted
            .compare_exchange(log.number + 1, 0, Relaxed, Relaxed)
            .is_ok()
    }

    /// Returns `None` if another thread holds the log.
    fn try_lock_log(&self) -> Option<LockedLog<'_>> {
        match self.log.try_lock() {
            Ok(log) => Some(LockedLog::new(log)),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                Some(LockedLog::new(poisoned.into_inner()))
            }
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    // Files are only changed as a whole, and what is in memory only afterwards.
    fn lock_files(&self) -> MutexGuard<'_, Files> {
        match self.files.try_lock() {
            Ok(files) => files,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                // Another thread can be working on the disk with them.
                let _blocked = self.busy.on_others();
                self.files.lock().unwrap_or_else(PoisonError::into_inner)
            }
        }
    }

    fn lock_unsynced(&self) -> MutexGuard<'_, Unsynced> {
        self.unsynced.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_failures(&self) -> MutexGuard<'_, Failures> {
        let failures = self.failures.lock();
        failures.unwrap_or_else(PoisonError::into_inner)
    }

    fn read_memory(&self) -> RwLockReadGuard<'_, Memory> {
        self.memory.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns `None` if another thread changes the memory.
    fn try_read_memory(&self) -> Option<RwLockReadGuard<'_, Memory>> {
        match self.memory.try_read() {
            Ok(memory) => Some(memory),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    fn write_memory(&self) -> RwLockWriteGuard<'_, Memory> {
        self.memory.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns `None` if another thread reads or changes the memory.
    fn try_write_memory(&self) -> Option<RwLockWriteGuard<'_, Memory>> {
        match self.memory.try_write() {
            Ok(memory) => Some(memory),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }
}

/// A read that was started by [`Engine::start_range`].
pub struct RangeRead {
    shared: Arc<Shared>,
    series: SeriesKey,
    start: i64,
    end: i64,
    /// Segments on disk with points in the range, oldest first, with what is deleted from each.
    disk: Vec<(Arc<DiskSegment>, Hidden)>,
    /// Not set if the series doesn't exist.
    id: Option<SeriesId>,
    /// Sealed segments in memory, in the same way.
    sealed: Vec<(Arc<Segment>, Hidden)>,
    recent: Vec<Point>,
    /// Points that can't be read.
    missing: Vec<Incomplete>,
}

/// The points of a series in a range, from [`RangeRead::finish_at_most`].
#[derive(Clone, Debug, PartialEq)]
pub struct RangePoints {
    /// Ordered by timestamp.
    pub points: Vec<Point>,
    /// The times in which points may be missing that can't be read.
    pub incomplete: Vec<Incomplete>,
}

impl RangeRead {
    /// Returns whether [`RangeRead::finish`] has to read files, which can take long.
    #[must_use]
    pub const fn needs_disk(&self) -> bool {
        !self.disk.is_empty()
    }

    /// Returns the points ordered by timestamp, without those that can't be read. [`RangeRead::finish_at_most`] says
    /// which ones those are.
    ///
    /// # Errors
    ///
    /// Returns an error if a segment cannot be read for another reason than damage.
    pub fn finish(self) -> Result<Vec<Point>, EngineError> {
        let points = self.finish_at_most(usize::MAX)?;
        Ok(points.map(|read| read.points).unwrap_or_default())
    }

    /// Returns the points ordered by timestamp, and where points are missing that can't be read. Returns `None` if there
    /// are more than `max_points`. This stops reading soon after there are, so that the memory it takes is bounded.
    ///
    /// # Errors
    ///
    /// Returns an error if a segment cannot be read for another reason than damage.
    pub fn finish_at_most(mut self, max_points: usize) -> Result<Option<RangePoints>, EngineError> {
        let (start, end) = (self.start, self.end);
        // Points that were written twice count twice until they are merged, so this can stop a little early.
        let too_many =
            |points: &Vec<Point>, more: usize| points.len().saturating_add(more) > max_points;
        if too_many(&self.recent, 0) {
            return Ok(None);
        }
        let mut points = Vec::new();
        let shared = &self.shared;
        let lost = gaps::Lost::new(
            &shared.gaps,
            &shared.metrics.reads_repeated,
            shared.now().wall,
        );
        for (segment, hidden) in &self.disk {
            let Some(series) = segment.get(&self.series) else {
                continue;
            };
            if hidden.is_empty() && !shared.gaps.has_any() {
                match series.read_range(start, end) {
                    Ok(mut read) => {
                        points.append(&mut read);
                        if too_many(&points, self.recent.len()) {
                            return Ok(None);
                        }
                        continue;
                    }
                    // Block by block, without those that are lost.
                    Err(error) if damaged::is_damage(&error) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            let mut files = OpenFiles::default();
            let mut spare = (Vec::new(), Vec::new());
            for block in series.blocks(start, end) {
                if is_hidden(hidden, &block) {
                    continue;
                }
                let read = gaps::read_block(&lost, &mut files, &block, std::mem::take(&mut spare));
                let Some(columns) = read? else {
                    let stats = block.stats();
                    let range = TimeRange::new(stats.start.max(start), stats.end.min(end));
                    self.missing.extend(range.ok().map(|range| Incomplete {
                        series: self.series.clone(),
                        range,
                        points: Some(u64::from(stats.count)),
                    }));
                    continue;
                };
                let (timestamps, values) = &columns;
                let block = timestamps.iter().zip(values);
                let visible = block.filter(|(timestamp, _)| {
                    (start..=end).contains(*timestamp) && !hidden.contains(**timestamp)
                });
                points.extend(visible.map(|(timestamp, value)| Point::new(*timestamp, *value)));
                spare = columns;
                if too_many(&points, self.recent.len()) {
                    return Ok(None);
                }
            }
        }
        if let Some(id) = self.id {
            for (segment, hidden) in &self.sealed {
                for (start, end) in hidden.around(start, end) {
                    segment.read(id, start, end, &mut points);
                }
                if too_many(&points, self.recent.len()) {
                    return Ok(None);
                }
            }
        }
        shared.report_new_gaps();
        points.append(&mut self.recent);
        memory::merge(&mut points);
        // These only say that the series ended. Earlier, they can still replace another value.
        points.retain(|point| !is_stale_marker(point.value));
        Ok(Some(RangePoints {
            points,
            incomplete: self.missing,
        }))
    }
}

/// Returns the time of the system's clock in milliseconds since 1970.
fn system_time() -> i64 {
    let since_1970 = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    // With a clock before 1970, nothing expires.
    let millis = since_1970.map_or(0, |time| time.as_millis());
    i64::try_from(millis).unwrap_or(i64::MAX)
}

/// Returns whether every point of a block is deleted, so that it doesn't have to be read.
fn is_hidden(hidden: &Hidden, block: &SegmentBlock) -> bool {
    let stats = block.stats();
    hidden.covers(stats.start, stats.end)
}

/// Deletes the space that a server keeps in a data directory for a full disk, so that a start can use it for a file
/// that it needs before the engine opens. Returns whether there was such space.
///
/// # Errors
///
/// Returns [`EngineError::DataDirectoryLocked`] while another engine has the directory open, whose reserve stays, or
/// another error if the directory can't be locked.
pub fn release_reserve(directory: &Path) -> Result<bool, EngineError> {
    // A second server started by mistake on a directory in use must never take the space of the one that uses it.
    let _lock = lock_directory(directory)?;
    Ok(reserve::Reserve::new(directory).release())
}

/// Returns how many bytes are free on the disk of a directory, or `None` if that can't be found out.
#[must_use]
pub fn free_disk_bytes(directory: &Path) -> Option<u64> {
    nova_storage::disk_space(directory)
        .ok()
        .map(|space| space.free_bytes)
}

/// Reports which parts of a closed database's logs are intact, without changing them. Logs that
/// were replaced by segments are not included. `unclear` says how to read a log whose format can't be told.
///
/// # Errors
///
/// Returns [`EngineError::DataDirectoryLocked`] while an engine has the directory open, or another
/// error if a log does not exist or cannot be read.
pub fn inspect_logs(
    data_directory: impl AsRef<Path>,
    unclear: UnclearStart,
) -> Result<Vec<(PathBuf, LogReport)>, EngineError> {
    let (logs, _lock) = lock_existing_logs(data_directory.as_ref())?;
    logs.into_iter()
        .map(|log| {
            let report = nova_storage::inspect(&log.path, log.end, unclear)?;
            Ok((log.path, report))
        })
        .collect()
}

/// Removes the damaged parts of a closed database's logs, keeping every intact write and a copy of
/// each original log. Logs without damage are left alone.
///
/// # Errors
///
/// Returns [`EngineError::DataDirectoryLocked`] while an engine has the directory open, or another
/// error if a log does not exist or cannot be repaired. That original log is then still in place.
pub fn repair_logs(
    data_directory: impl AsRef<Path>,
    options: RepairOptions,
) -> Result<Vec<(PathBuf, LogRepair)>, EngineError> {
    let (logs, _lock) = lock_existing_logs(data_directory.as_ref())?;
    logs.into_iter()
        .map(|log| {
            let repair = nova_storage::repair(&log.path, log.end, options)?;
            Ok((log.path, repair))
        })
        .collect()
}

/// Locks a data directory only if it holds a log, so a mistyped path never creates a directory.
fn lock_existing_logs(data_directory: &Path) -> Result<(Vec<logs::LiveLog>, File), EngineError> {
    fs::metadata(logs::path(data_directory, 0)).map_err(WalError::from)?;
    let lock = lock_data_directory(data_directory)?;
    let first_log = SegmentStore::read_first_log(&data_directory.join(SEGMENTS_DIRECTORY_NAME))?;
    let (mut live, _) = logs::live(data_directory, first_log)?;
    // After a loss of power during a switch, the log before can end torn while the newer one has writes. That isn't
    // damage: a start settles it by itself (RFC 0012). So that log's end is read as open, as the start reads it.
    let numbers: Vec<_> = live.iter().map(|log| log.number).collect();
    if let Some((before, _)) = logs::unsettled(data_directory, &numbers, first_log)? {
        for log in live.iter_mut().filter(|log| log.number == before) {
            log.end = LogEnd::Open;
        }
    }
    Ok((live, lock))
}

/// Writes copies of small files again that are missing, damaged, or older than the other copy, and says so. Returns how
/// many.
fn heal_small_files(directory: &Path) -> Result<u64, EngineError> {
    // A copy that only looks damaged for a moment isn't replaced. Waiting for that happens only with real damage, which
    // tests make often.
    let pauses = if cfg!(test) {
        damaged::AT_START
    } else {
        damaged::IN_BACKGROUND
    };
    let segments = directory.join(SEGMENTS_DIRECTORY_NAME);
    let healed = heal_copies(directory, &segments, pauses)?;
    for healed in &healed {
        let file = healed.path.display();
        match &healed.failure {
            None => {
                warn!(%file, problem = %healed.fault, "wrote a copy of a file again from the other one");
            }
            Some(failure) => warn!(
                %file,
                problem = %healed.fault,
                %failure,
                "could not write a copy of a file again; the other one is used"
            ),
        }
    }
    Ok(healed.len() as u64)
}

/// The logs to read at the start, the number of the one that new writes go to and that log, and the numbers of logs
/// that are missing.
type ActiveLogs = (Vec<logs::LiveLog>, u64, Wal, Vec<u64>);

/// Settles what a switch to a new log left (RFC 0012), then opens the logs as [`open_active_log`] does. Also returns
/// the log before the active one if it is whole, but the active one lacks the mark that says so.
fn open_logs(
    directory: &Path,
    first_log: u64,
    last_deletion: Option<u64>,
    #[cfg_attr(not(test), expect(unused_variables, reason = "only tests count"))] hook: &Hook,
) -> Result<(ActiveLogs, Option<PendingLog>), EngineError> {
    let settled = logs::settle_switch(directory, first_log)?;
    #[cfg(test)]
    hook.removed_newer_logs.fetch_add(
        usize::from(settled.removed_newer),
        std::sync::atomic::Ordering::SeqCst,
    );
    let opened = open_active_log(directory, first_log, last_deletion)?;
    let previous = PendingLog::unmarked(directory, settled.unmarked, opened.1)?;
    Ok((opened, previous))
}

/// Opens the log that new writes go to, or creates it. Also returns the logs to read at the start, and those that are
/// missing among them.
fn open_active_log(
    directory: &Path,
    first_log: u64,
    last_deletion: Option<u64>,
) -> Result<ActiveLogs, EngineError> {
    let (logs, mut missing) = logs::live(directory, first_log)?;
    // New writes have to go to a log that counts as newer than the last deletion. A log that a checkpoint left as
    // the first one must exist too.
    let needed = last_deletion.max((first_log > 0).then_some(first_log));
    let (number, wal) = match logs.last() {
        Some(last) if needed.is_none_or(|needed| last.number >= needed) => {
            match Wal::open(&last.path) {
                Ok(wal) => (last.number, wal),
                // Its start is damaged. The start reads what is left of it, and keeps it as it is.
                Err(WalError::Corrupt(_) | WalError::UnclearStart | WalError::LostStart) => {
                    let number = last.number + 1;
                    (number, Wal::create(logs::path(directory, number))?)
                }
                // A newer version wrote it, and nothing may change. Any other error, such as a file that can't be read
                // at the moment, isn't damage: a new log would leave this one without its end.
                Err(error) => return Err(error.into()),
            }
        }
        last => {
            let number = match needed {
                None => 0,
                Some(needed) => {
                    // These logs are gone, although writes or deletions counted on them.
                    let after = last.map_or(first_log, |last| last.number + 1);
                    missing.extend(after..=needed);
                    needed + 1
                }
            };
            (number, Wal::create(logs::path(directory, number))?)
        }
    };
    Ok((logs, number, wal, missing))
}

/// Takes an exclusive lock on a data directory, creating the directory if needed.
///
/// The operating system releases the lock when the returned file closes, including after a crash,
/// so a leftover lock file never blocks a restart. Fails if the directory can't be a database.
fn lock_data_directory(directory: &Path) -> Result<File, EngineError> {
    restore::refuse_unusable(directory)?;
    lock_known_directory(directory)
}

/// Does the same for an engine that opens, also in a directory that a restore is still writing.
fn lock_to_open(directory: &Path, is_restoring: bool) -> Result<File, EngineError> {
    if is_restoring {
        lock_known_directory(directory)
    } else {
        lock_data_directory(directory)
    }
}

/// Does the same for a directory that can be opened, also one that a restore is still writing.
fn lock_known_directory(directory: &Path) -> Result<File, EngineError> {
    // Before anything can be changed, and again with the lock, which a later version can have held until now.
    let this = needs::Version::this();
    needs::check(directory, this).map_err(EngineError::NeedsNewerVersion)?;
    let lock = lock_directory(directory)?;
    needs::check(directory, this).map_err(EngineError::NeedsNewerVersion)?;
    Ok(lock)
}

/// Says which files among the segments Nova didn't make, which it leaves as they are.
fn warn_of_foreign_files(store: &SegmentStore) {
    for path in store.foreign_files() {
        warn!(
            path = %path.display(),
            "this file is named like a segment, but with a number that Nova never gives, or far above the segments it \
             gives now, so it is left as it is"
        );
    }
}

/// Does the same for a directory that a backup is being restored to.
fn lock_directory(directory: &Path) -> Result<File, EngineError> {
    let on = |path: &Path| {
        let path = path.to_path_buf();
        move |source| StorageError::Io { path, source }
    };
    sync::create_directory(directory, LOCK_FILE_NAME).map_err(on(directory))?;
    let path = directory.join(LOCK_FILE_NAME);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(on(&path))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => {
            Err(EngineError::DataDirectoryLocked(directory.to_path_buf()))
        }
        Err(TryLockError::Error(error)) => Err(WalError::from(error).into()),
    }
}

/// Lets a start go on with the last log on a disk that is full for a moment, if `result` is that the log couldn't be made
/// durable then, and notes why in `unsynced`. The log counts as one whose synchronization failed: before anything is
/// added, it is synchronized, and a new log begins after it, see `Shared::leave_suspect_log`. Until then, writes are
/// refused. An earlier log can't wait like that.
fn put_off(
    result: Result<(), EngineError>,
    path: &Path,
    is_last: bool,
    unsynced: &mut Option<EngineError>,
) -> Result<(), EngineError> {
    match result {
        Err(error) if error.is_disk_full() && is_last => {
            warn!(
                %error,
                log = %path.display(),
                "failed to make the last log durable; writes are refused until it succeeds"
            );
            *unsynced = Some(error);
            Ok(())
        }
        result => result,
    }
}

/// Starts the thread that looks at the disk, and makes room on it.
fn watch_disk(
    directory: &Path,
    limits: DiskLimits,
    signals: &Arc<Signals>,
    closed_logs: &Arc<ClosedLogs>,
    hook: &mut Hook,
) -> Result<Option<DiskWatch>, EngineError> {
    let look: Box<dyn Fn() -> io::Result<DiskUse> + Send + Sync> = {
        let directory = directory.to_owned();
        Box::new(move || DiskUse::of(&directory))
    };
    // Only tests replace the disk.
    #[cfg(not(test))]
    let _ = hook;
    #[cfg(test)]
    let look = hook.disk.take().unwrap_or(look);
    let (kept, closed) = (directory.to_owned(), Arc::clone(closed_logs));
    let room: Box<dyn Fn(u64) -> u64 + Send + Sync> =
        Box::new(move |needed| make_room(&kept, &closed, needed));
    #[cfg(test)]
    let room = hook.room_from_thread.take().unwrap_or(room);
    let woken = Arc::clone(signals);
    Ok(DiskWatch::start(limits, look, move || woken.request(), room).map_err(WalError::from)?)
}

/// Deletes the oldest kept logs, for restores to a moment and for replicas, until `needed` bytes are free. The oldest
/// go first: replicas that are behind need the newest. A replica that is reading one of them gets a copy instead.
fn make_room(directory: &Path, closed: &ClosedLogs, needed: u64) -> u64 {
    match logs::delete_oldest_kept(directory, closed, needed) {
        Ok((0, _)) => 0,
        Ok((freed, logs)) => {
            warn!(
                bytes = freed,
                logs,
                "deleted the oldest kept logs to make room on the disk: restores to a moment can't reach back as far, \
                 and replicas that are that far behind need a copy"
            );
            freed
        }
        Err(error) => {
            warn!(%error, "failed to delete kept logs to make room on the disk");
            0
        }
    }
}

#[cfg(test)]
mod tests {
    /// Whether [`super::Engine::commit`] tries [`super::Engine::try_commit`] first in tests, so that they also run on the
    /// path that a connection takes when nothing else is written. Set with `NOVA_TEST_DIRECT_COMMITS`.
    pub fn commits_directly() -> bool {
        static IS_SET: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *IS_SET.get_or_init(|| std::env::var_os("NOVA_TEST_DIRECT_COMMITS").is_some())
    }

    use std::{
        fs::{self, OpenOptions},
        io::{self, Write},
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        thread,
        time::{Duration, Instant},
    };

    use nova_storage::{WalError, WalFrame, WalRecord};
    use nova_types::{Point, SeriesKey};
    use tempfile::tempdir;

    use super::{
        Engine, EngineError, EngineLimits, IndexLimits, MemoryLimits, PreparedWrite, RepairOptions,
        UnclearStart,
        checkpoint::{Stage, tests::hook},
        inspect_logs, repair_logs,
    };

    fn series(text: &str) -> SeriesKey {
        text.parse().unwrap()
    }

    fn series_limit(series: usize) -> EngineLimits {
        EngineLimits {
            series: IndexLimits {
                series,
                ..IndexLimits::default()
            },
            ..EngineLimits::default()
        }
    }

    #[test]
    fn error_codes_are_stable() {
        assert_eq!(EngineError::InvalidRange.code(), "INVALID_RANGE");
        assert_eq!(
            EngineError::from(WalError::InvalidMetric).code(),
            "INVALID_METRIC"
        );
        assert_eq!(
            EngineError::DataDirectoryLocked("data".into()).code(),
            "DATA_DIRECTORY_LOCKED"
        );
    }

    #[test]
    fn writes_committed_together_apply_in_order_and_survive_restart() {
        let directory = tempdir().unwrap();
        let metric = series("temperature");
        let point = |timestamp, value| (metric.clone(), Point::new(timestamp, value));
        let expected = vec![Point::new(100, 3.0), Point::new(200, 2.0)];

        let engine = Engine::open(directory.path()).unwrap();
        engine
            .commit(vec![
                PreparedWrite::point(metric.clone(), Point::new(100, 1.0)).unwrap(),
                PreparedWrite::batch([point(200, 2.0), point(100, 2.5)]).unwrap(),
                PreparedWrite::point(metric.clone(), Point::new(100, 3.0)).unwrap(),
            ])
            .unwrap();
        assert_eq!(engine.range(&metric, 0, 300).unwrap(), expected);

        drop(engine);
        let engine = Engine::open(directory.path()).unwrap();
        assert_eq!(engine.range(&metric, 0, 300).unwrap(), expected);
    }

    #[test]
    fn a_replay_stays_within_the_memory_limit() {
        let directory = tempdir().unwrap();
        let cpu = series("cpu");
        let limits = |total_bytes| EngineLimits {
            memory: MemoryLimits {
                total_bytes,
                segment_points: usize::MAX,
                segment_bytes: usize::MAX,
                segment_age: std::time::Duration::ZERO,
            },
            ..EngineLimits::default()
        };
        let engine = Engine::open_with_limits(directory.path(), limits(1 << 30)).unwrap();
        let batches = (0..200).map(|batch| {
            let times = batch * 500..(batch + 1) * 500;
            PreparedWrite::batch(times.map(|time| (cpu.clone(), Point::new(time, 1.0)))).unwrap()
        });
        engine.commit(batches.collect()).unwrap();
        let written = engine.status().memory_bytes;
        drop(engine);

        let limit = 256 << 10;
        let engine = Engine::open_with_limits(directory.path(), limits(limit)).unwrap();
        let replayed = engine.status().memory_bytes;
        assert!(written > 6 * limit, "{written}");
        assert!(replayed <= 2 * limit, "{replayed}");
        assert_eq!(engine.range(&cpu, 0, i64::MAX).unwrap().len(), 100_000);
    }

    /// Points that arrive slowly don't stay in the log for long. Nothing is sealed before then, or while nothing
    /// arrived.
    #[test]
    fn points_move_to_disk_once_they_are_old_enough() {
        let directory = tempdir().unwrap();
        let limits = EngineLimits {
            memory: MemoryLimits {
                segment_age: Duration::from_millis(300),
                ..MemoryLimits::default()
            },
            ..EngineLimits::default()
        };
        let engine = Engine::open_with_limits(directory.path(), limits).unwrap();
        thread::sleep(Duration::from_millis(500));
        assert_eq!(engine.disk_segment_count(), 0);
        let started = Instant::now();
        engine.write(series("cpu"), &Point::new(1, 1.0)).unwrap();
        let active = || engine.shared.read_memory().active_bytes();
        while engine.disk_segment_count() == 0 {
            assert!(started.elapsed() < Duration::from_secs(20));
            thread::sleep(Duration::from_millis(10));
        }
        assert!(started.elapsed() >= Duration::from_millis(300));
        assert_eq!(active(), 0);
        assert_eq!(engine.range(&series("cpu"), 0, 9).unwrap().len(), 1);
        thread::sleep(Duration::from_millis(500));
        assert_eq!(engine.disk_segment_count(), 1);
    }

    #[test]
    fn points_move_to_disk_at_once_while_memory_is_short() {
        let directory = tempdir().unwrap();
        let engine = Engine::open(directory.path()).unwrap();
        let write = |name: &str, count: i64| {
            let key = series(name);
            let batches = (0..count / 500).map(|batch| {
                let times = batch * 500..(batch + 1) * 500;
                PreparedWrite::batch(times.map(|time| (key.clone(), Point::new(time, 1.0))))
                    .unwrap()
            });
            let results = engine.commit(batches.collect())?;
            results
                .into_iter()
                .try_for_each(|result| result.map(|_| ()))
        };
        let active = || engine.shared.read_memory().active_bytes();
        write("cpu", 100_000).unwrap();
        let before = active();
        assert!(before > super::LEAST_MEMORY_TARGET, "{before}");

        engine.seal_now();
        assert_eq!(active(), 0);
        // Not while there is too little to be worth a segment.
        write("cpu", 500).unwrap();
        engine.seal_now();
        assert!(active() > 0);

        // Writes to existing series go on, but none create a series.
        engine.refuse_new_series(true);
        assert_eq!(write("mem", 500).unwrap_err().code(), "MEMORY_SHORT");
        write("cpu", 500).unwrap();
        engine.refuse_new_series(false);
        write("mem", 500).unwrap();
        assert_eq!(engine.range(&series("cpu"), 0, 99).unwrap().len(), 100);
    }

    #[test]
    fn a_range_read_stops_once_it_has_too_many_points() {
        let directory = tempdir().unwrap();
        let metric = series("cpu");
        let engine = Engine::open(directory.path()).unwrap();
        let write = |times: std::ops::Range<i64>| {
            let points = times.map(|time| (metric.clone(), Point::new(time, 1.0)));
            engine.write_batch(points.collect::<Vec<_>>()).unwrap();
        };
        write(0..10);
        write(10..15);

        let read = |max| {
            engine
                .start_range(&metric, 0, 99)
                .unwrap()
                .finish_at_most(max)
                .unwrap()
                .map(|read| {
                    assert_eq!(read.incomplete, []);
                    read.points
                })
        };
        assert_eq!(read(15).unwrap().len(), 15);
        assert_eq!(read(14), None);
        assert_eq!(read(4), None);
        let end = engine
            .start_range(&metric, 12, 99)
            .unwrap()
            .finish_at_most(3)
            .unwrap();
        assert_eq!(end.unwrap().points.len(), 3);
    }

    #[test]
    fn a_reserved_label_is_refused_but_still_read_and_replayed() {
        let directory = tempdir().unwrap();
        let reserved: SeriesKey = r#"cpu{__name__="a",host="b"}"#.parse().unwrap();
        let (one, two) = (Point::new(1, 1.0), Point::new(2, 2.0));
        let engine = Engine::open(directory.path()).unwrap();
        let batch = [(series("cpu"), one.clone()), (reserved.clone(), two)];
        for result in [
            engine.write(reserved.clone(), &one),
            engine.write_batch(batch),
        ] {
            assert_eq!(result.unwrap_err().code(), "INVALID_LABELS");
        }
        assert_eq!(engine.range(&series("cpu"), 0, 9).unwrap(), []);

        // As a version without this rule wrote it.
        let records = vec![WalRecord {
            series: reserved.clone(),
            point: one.clone(),
        }];
        let frame = WalFrame::batch(&records).unwrap();
        let written = engine.commit(vec![PreparedWrite {
            records,
            frame,
            hints: Vec::new(),
        }]);
        assert!(written.unwrap().iter().all(Result::is_ok));
        drop(engine);
        // Once from the log, and once from a segment.
        for _ in 0..2 {
            let engine = Engine::open(directory.path()).unwrap();
            assert_eq!(
                engine.range(&reserved, 0, 9).unwrap(),
                std::slice::from_ref(&one)
            );
            engine.flush().unwrap();
        }
    }

    #[test]
    fn reads_do_not_wait_for_a_write_being_synchronized() {
        let directory = tempdir().unwrap();
        let metric = series("temperature");
        let engine = Engine::open(directory.path()).unwrap();
        engine.write(metric.clone(), &Point::new(100, 1.0)).unwrap();

        // A commit holds this lock while it writes and synchronizes the log.
        let _log = engine.shared.lock_log();
        let (sender, receiver) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| sender.send(engine.range(&metric, 0, 200).unwrap().len()));
            assert_eq!(receiver.recv_timeout(Duration::from_secs(5)), Ok(1));
        });
    }

    #[test]
    fn repair_requires_an_existing_database_that_is_not_open() {
        let directory = tempdir().unwrap();
        let missing = directory.path().join("missing");
        assert!(repair_logs(&missing, RepairOptions::default()).is_err());
        assert!(inspect_logs(&missing, UnclearStart::Refuse).is_err());
        assert!(!missing.exists());

        let engine = Engine::open(directory.path()).unwrap();
        assert!(matches!(
            repair_logs(directory.path(), RepairOptions::default()),
            Err(EngineError::DataDirectoryLocked(_))
        ));
        drop(engine);
        assert!(
            repair_logs(directory.path(), RepairOptions::default()).unwrap()[0]
                .1
                .backup
                .is_none()
        );
    }

    #[test]
    fn the_reserve_is_released_only_with_the_lock() {
        let directory = tempdir().unwrap();
        let reserve = directory.path().join("RESERVE");
        let engine = Engine::open(directory.path()).unwrap();
        fs::write(&reserve, [0; 4096]).unwrap();
        assert!(matches!(
            crate::release_reserve(directory.path()),
            Err(EngineError::DataDirectoryLocked(_))
        ));
        assert!(reserve.exists());

        drop(engine);
        assert!(crate::release_reserve(directory.path()).unwrap());
        assert!(!reserve.exists());
        assert!(!crate::release_reserve(directory.path()).unwrap());
        // The lock went with the call.
        drop(Engine::open(directory.path()).unwrap());
    }

    #[test]
    fn second_engine_is_refused_until_the_first_closes() {
        let directory = tempdir().unwrap();
        let metric = series("temperature");
        let first = Engine::open(directory.path()).unwrap();
        first.write(metric.clone(), &Point::new(100, 1.0)).unwrap();

        // An unfinished frame, as another engine would see it partway through a write. Opening
        // must be refused before recovery can truncate it.
        OpenOptions::new()
            .append(true)
            .open(first.wal_path())
            .unwrap()
            .write_all(b"NV")
            .unwrap();
        let wal_len = fs::metadata(first.wal_path()).unwrap().len();

        let error = Engine::open(directory.path()).err().unwrap();
        assert!(matches!(error, EngineError::DataDirectoryLocked(_)));
        assert_eq!(fs::metadata(first.wal_path()).unwrap().len(), wal_len);

        drop(first);
        let reopened = Engine::open(directory.path()).unwrap();
        assert_eq!(
            reopened.range(&metric, 0, 200).unwrap(),
            vec![Point::new(100, 1.0)]
        );
    }

    #[test]
    fn survives_restart_and_reads_ranges() {
        let directory = tempdir().unwrap();
        let metric = series("temperature");
        {
            let engine = Engine::open(directory.path()).unwrap();
            engine
                .write(metric.clone(), &Point::new(100, 20.0))
                .unwrap();
            engine
                .write(metric.clone(), &Point::new(200, 21.5))
                .unwrap();
            engine
                .write(metric.clone(), &Point::new(300, 23.0))
                .unwrap();
        }

        let engine = Engine::open(directory.path()).unwrap();
        assert_eq!(
            engine.range(&metric, 150, 300).unwrap(),
            vec![Point::new(200, 21.5), Point::new(300, 23.0)]
        );
        assert_eq!(engine.point_count(), 3);
    }

    #[test]
    fn duplicate_timestamp_upserts_the_value() {
        let directory = tempdir().unwrap();
        let metric = series("temperature");
        let engine = Engine::open(directory.path()).unwrap();

        engine
            .write(metric.clone(), &Point::new(100, 20.0))
            .unwrap();
        engine
            .write(metric.clone(), &Point::new(100, 99.0))
            .unwrap();

        assert_eq!(
            engine.range(&metric, 0, 200).unwrap(),
            vec![Point::new(100, 99.0)]
        );
        assert_eq!(engine.point_count(), 1);
    }

    #[test]
    fn out_of_order_writes_are_returned_in_timestamp_order() {
        let directory = tempdir().unwrap();
        let metric = series("temperature");
        let engine = Engine::open(directory.path()).unwrap();

        engine.write(metric.clone(), &Point::new(300, 3.0)).unwrap();
        engine.write(metric.clone(), &Point::new(100, 1.0)).unwrap();
        engine.write(metric.clone(), &Point::new(200, 2.0)).unwrap();

        assert_eq!(
            engine.range(&metric, 0, 400).unwrap(),
            vec![
                Point::new(100, 1.0),
                Point::new(200, 2.0),
                Point::new(300, 3.0)
            ]
        );
    }

    #[test]
    fn duplicate_and_out_of_order_writes_survive_restart() {
        let directory = tempdir().unwrap();
        let metric = series("temperature");
        {
            let engine = Engine::open(directory.path()).unwrap();
            engine.write(metric.clone(), &Point::new(300, 3.0)).unwrap();
            engine.write(metric.clone(), &Point::new(100, 1.0)).unwrap();
            engine
                .write(metric.clone(), &Point::new(100, 99.0))
                .unwrap();
            engine.write(metric.clone(), &Point::new(200, 2.0)).unwrap();
        }

        let engine = Engine::open(directory.path()).unwrap();
        assert_eq!(
            engine.range(&metric, 0, 400).unwrap(),
            vec![
                Point::new(100, 99.0),
                Point::new(200, 2.0),
                Point::new(300, 3.0)
            ]
        );
        assert_eq!(engine.point_count(), 3);
    }

    #[test]
    fn batch_writes_are_visible_and_survive_restart() {
        let directory = tempdir().unwrap();
        let cpu = series("cpu.usage");
        let mem = series("mem.used");
        {
            let engine = Engine::open(directory.path()).unwrap();
            engine
                .write_batch([
                    (cpu.clone(), Point::new(100, 1.0)),
                    (mem.clone(), Point::new(100, 2.0)),
                    (cpu.clone(), Point::new(100, 3.0)),
                ])
                .unwrap();

            assert_eq!(
                engine.range(&cpu, 0, 200).unwrap(),
                vec![Point::new(100, 3.0)]
            );
            assert_eq!(
                engine.range(&mem, 0, 200).unwrap(),
                vec![Point::new(100, 2.0)]
            );
        }

        let engine = Engine::open(directory.path()).unwrap();
        assert_eq!(
            engine.range(&cpu, 0, 200).unwrap(),
            vec![Point::new(100, 3.0)]
        );
        assert_eq!(
            engine.range(&mem, 0, 200).unwrap(),
            vec![Point::new(100, 2.0)]
        );
    }

    #[test]
    fn repairs_truncated_wal_tail_on_startup() {
        let directory = tempdir().unwrap();
        let metric = series("temperature");
        {
            let engine = Engine::open(directory.path()).unwrap();
            engine.write(metric.clone(), &Point::new(100, 1.0)).unwrap();
            engine.write(metric.clone(), &Point::new(200, 2.0)).unwrap();
        }

        let wal_path = directory.path().join("nova.wal");
        let valid = fs::read(&wal_path).unwrap();
        OpenOptions::new()
            .append(true)
            .open(&wal_path)
            .unwrap()
            .write_all(b"NV")
            .unwrap();

        {
            let engine = Engine::open(directory.path()).unwrap();
            assert_eq!(
                engine.range(&metric, 0, 300).unwrap(),
                vec![Point::new(100, 1.0), Point::new(200, 2.0)]
            );
            // The damage is cut off, and a mark follows that says how far the log is synchronized.
            let log = fs::read(&wal_path).unwrap();
            assert_eq!(log[..valid.len()], valid[..]);
            assert_eq!(
                log.len(),
                valid.len() + crate::checkpoint::tests::END_MARK_BYTES
            );
            engine.write(metric.clone(), &Point::new(300, 3.0)).unwrap();
        }

        let engine = Engine::open(directory.path()).unwrap();
        assert_eq!(
            engine.range(&metric, 0, 400).unwrap(),
            vec![
                Point::new(100, 1.0),
                Point::new(200, 2.0),
                Point::new(300, 3.0)
            ]
        );
    }

    #[test]
    fn labels_distinguish_series_and_survive_restart() {
        let directory = tempdir().unwrap();
        let keys = [
            series("cpu"),
            series(r#"cpu{host="a"}"#),
            series(r#"cpu{host="b",az="1 2"}"#),
        ];
        let check = |engine: &Engine| {
            for (value, key) in (0_i32..).zip(&keys) {
                let expected = [Point::new(100, f64::from(value))];
                assert_eq!(engine.range(key, 0, 200).unwrap(), expected, "{key}");
            }
            assert!(
                engine
                    .range(&series(r#"cpu{host="c"}"#), 0, 200)
                    .unwrap()
                    .is_empty()
            );
            assert_eq!((engine.metric_count(), engine.series_count()), (1, 3));
        };

        let engine = Engine::open(directory.path()).unwrap();
        engine
            .write(keys[0].clone(), &Point::new(100, 0.0))
            .unwrap();
        engine
            .write_batch([
                (keys[1].clone(), Point::new(100, 1.0)),
                (keys[2].clone(), Point::new(100, 2.0)),
            ])
            .unwrap();
        check(&engine);
        drop(engine);
        check(&Engine::open(directory.path()).unwrap());
    }

    #[test]
    fn a_write_over_a_limit_is_refused_alone_and_leaves_nothing() {
        let directory = tempdir().unwrap();
        let engine = Engine::open_with_limits(directory.path(), series_limit(2)).unwrap();
        let point = |name| PreparedWrite::point(series(name), Point::new(100, 1.0)).unwrap();
        let too_many = ["b", "c"].map(|name| (series(name), Point::new(100, 1.0)));

        let results = engine
            .commit(vec![
                point("a"),
                PreparedWrite::batch(too_many).unwrap(),
                point("b"),
                point("a"),
                point("c"),
            ])
            .unwrap();
        let codes: Vec<_> = results
            .iter()
            .map(|result| result.as_ref().err().map(EngineError::code))
            .collect();
        let refused = Some("SERIES_LIMIT");
        assert_eq!(codes, [None, refused, None, None, refused]);
        assert_eq!((engine.series_count(), engine.point_count()), (2, 2));

        // The refused writes must not come back, and a lower limit must not prevent a restart.
        drop(engine);
        let engine = Engine::open_with_limits(directory.path(), series_limit(1)).unwrap();
        assert_eq!((engine.series_count(), engine.point_count()), (2, 2));
        engine.write(series("b"), &Point::new(200, 1.0)).unwrap();
        assert!(engine.write(series("c"), &Point::new(200, 1.0)).is_err());
    }

    #[test]
    fn a_failed_commit_does_not_use_up_series_limits() {
        let directory = tempdir().unwrap();
        let is_failing = Arc::new(AtomicBool::new(true));
        let failing = Arc::clone(&is_failing);
        let hook = hook(move |stage| {
            if stage == Stage::Append && failing.load(Ordering::Relaxed) {
                return Err(io::Error::other("injected failure"));
            }
            Ok(())
        });
        let engine = Engine::open_with_hook(directory.path(), series_limit(1), hook).unwrap();
        assert!(engine.write(series("a"), &Point::new(100, 1.0)).is_err());
        assert_eq!((engine.metric_count(), engine.series_count()), (0, 0));

        is_failing.store(false, Ordering::Relaxed);
        engine.write(series("b"), &Point::new(100, 1.0)).unwrap();
        assert_eq!(engine.series_count(), 1);
    }

    #[test]
    fn reads_never_miss_points_while_segments_are_sealed() {
        const POINTS: i64 = 3_000;
        let directory = tempdir().unwrap();
        let limits = EngineLimits {
            memory: MemoryLimits {
                segment_points: 70,
                ..MemoryLimits::default()
            },
            ..EngineLimits::default()
        };
        let engine = Engine::open_with_limits(directory.path(), limits).unwrap();
        let cpu = series("cpu");
        thread::scope(|scope| {
            scope.spawn(|| {
                for start in (0..POINTS).step_by(50) {
                    let points = start..start + 50;
                    engine
                        .write_batch(points.map(|time| (cpu.clone(), Point::new(time, 1.0))))
                        .unwrap();
                }
            });
            let mut seen = 0;
            while seen < POINTS {
                let points = engine.range(&cpu, 0, POINTS).unwrap();
                let now = i64::try_from(points.len()).unwrap();
                assert!(points.iter().map(|point| point.timestamp).eq(0..now));
                assert!(now >= seen && now % 50 == 0, "{now} points after {seen}");
                seen = now;
            }
        });
        assert_eq!(engine.point_count(), 3_000);
    }
}
