//! Nova's single-node time-series engine.

mod backup;
mod checkpoint;
mod counting;
mod deletions;
mod descriptions;
mod discovery;
mod disk;
mod durability;
mod files;
mod logs;
mod memory;
mod merge_policy;
mod metrics;
#[cfg(all(test, any(target_os = "linux", target_vendor = "apple")))]
mod power_loss;
mod removal_policy;
mod required;
mod reserve;
mod restore;
mod retention;
mod rollups;
mod segments;
mod utc;
mod view;

use std::{
    collections::{BTreeSet, HashSet},
    fs::{self, File, OpenOptions, TryLockError},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
        atomic::{AtomicI64, Ordering::Relaxed},
    },
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime},
};

use backup::Backups;
pub use backup::{
    BackupFailure, BackupReport, BackupStatus, BackupSummary, EndedBackup, RunningBackup,
};
use checkpoint::{Checkpointer, Signals, Stage};
pub use counting::most_counted;
pub use deletions::MAX_DELETIONS;
use deletions::{Deletions, Files, Hidden};
pub use descriptions::Description;
use descriptions::Descriptions;
pub use discovery::{MemoryUse, Names};
pub use disk::{DiskLimit, DiskLimits, DiskStatus};
use disk::{DiskUse, DiskWatch};
use durability::Unsynced;
pub use durability::{Durability, UnknownDurability};
use memory::{Memory, Segment};
pub use memory::{MemoryFull, MemoryLimits};
use metrics::Failures;
pub use metrics::{EngineMetrics, EngineStatus};
use nova_index::IndexError;
pub use nova_index::{IndexLimits, key_bytes};
use nova_query::{Cancellation, Execution, Limits, Query, QueryError, QueryResult, SystemClock};
pub use nova_storage::{
    Backup, BackupFault, CheckedBackup, CheckedSegment, DamagedRange, EarlierValues, LiveSegment,
    LogRepair, LogReport, LostBlock, MisdescribedBlock, RepairedSegment, SegmentCheck,
    StorageError, check_backup,
};
use nova_storage::{
    LogEnd, OpenFiles, RequiredFiles, Segment as DiskSegment, SegmentBlock, SegmentStore,
    StoredRules, Wal, WalError, WalFrame, WalRecord, store_rules, sync,
};
use nova_types::{
    InvalidLabels, LabelFilter, Point, Retention, Selector, SeriesId, SeriesKey, is_stale_marker,
};
pub use required::{LimitFile, MissingFile, find_missing};
use reserve::Reserve;
pub use restore::{
    AppliedLimit, DamagedBackup, RestoreOptions, RestoreReport, StillExpired, restore,
};
use retention::{Cutoffs, Moment, SharedRules};
pub use retention::{MAX_RETENTION_RULES, RetentionRule};
pub use rollups::{MAX_ROLLUPS, Rollup, RollupFunctions, RollupStatus};
use rollups::{Roller, RollupSignals, Rollups};
pub use segments::{SegmentInspection, inspect_segments, list_segments};
use thiserror::Error;
use tracing::warn;
pub use utc::UtcTime;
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
    /// Only runs if writes are acknowledged before they are synchronized.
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
    /// Locked before the memory, and after the log. Never locked while a segment is written, so that deleting doesn't
    /// wait for that.
    files: Mutex<Files>,
    unsynced: Mutex<Unsynced>,
    directory: PathBuf,
    signals: Arc<Signals>,
    rollup_signals: RollupSignals,
    /// See [`EngineOptions::max_new_series_per_second`].
    max_new_series_per_second: usize,
    /// Missing on systems that don't tell how much space is left.
    disk: Option<DiskWatch>,
    /// They also apply to the disk with the backups.
    disk_limits: DiskLimits,
    backups: Backups,
    reserve: Reserve,
    /// The newest timestamp of writes that the disk had no space for. See
    /// [`Shared::newest`].
    newest_refused: AtomicI64,
    metrics: EngineMetrics,
    failures: Mutex<Failures>,
    hook: Hook,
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
}

/// Lets tests observe or fail the steps of a checkpoint.
#[derive(Default)]
struct Hook {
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
    /// Replaces looking at the disk.
    #[cfg(test)]
    disk: Option<Box<dyn Fn() -> std::io::Result<DiskUse> + Send + Sync>>,
    /// Replaces looking at the disk with the backups.
    #[cfg(test)]
    backup_disk: Option<Box<dyn Fn() -> nova_storage::DiskSpace + Send + Sync>>,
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
    /// is [`Durability::Unsafe`]. Writes wait for the disk when it is too slow for this.
    pub max_unsynced: Duration,
    /// How long to keep the points of series that no [`RetentionRule`] matches. Without it, they are kept forever, or
    /// for as long as they were before if the database was restored from a backup.
    pub retention: Option<Retention>,
    /// Reads never return expired points, but they are only deleted once the system's clock and the
    /// limits haven't been changed for this long. Until then, a mistake can be undone.
    pub expiry_delay: Duration,
    /// When the disk counts as almost full.
    pub disk: DiskLimits,
    /// How many series the values of rollups can create in a second, so that a new rollup doesn't fill the memory before
    /// anybody notices. 0 turns this off. Writes have no such limit here.
    pub max_new_series_per_second: usize,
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
            max_new_series_per_second: 1000,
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
                memory.resolve(&write.records, expected, is_careful, &mut resolved.created)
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
            let records = write.records.iter();
            let found = records
                .map(|record| Some((memory.index.id(&record.series)?, record.point.clone())));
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

/// A validated and encoded write, ready for [`Engine::commit`].
#[derive(Debug)]
pub struct PreparedWrite {
    records: Vec<WalRecord>,
    frame: WalFrame,
}

impl PreparedWrite {
    /// How many bytes the points of a batch can take. See [`PreparedWrite::point_size`].
    pub const MAX_BATCH_BYTES: usize = WalFrame::MAX_BATCH_BYTES;

    /// Returns how many of those bytes one point of a series takes at most.
    #[must_use]
    pub fn point_size(series: &SeriesKey) -> usize {
        WalFrame::record_size(series)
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
        Ok(Self { records, frame })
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
        self.frame.size() + self.records.capacity() * size_of::<Point>() + keys.sum::<usize>()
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
        })
    }
}

/// Replaying a log doesn't check this, since a database can have such series already.
fn check_writable(series: &SeriesKey) -> Result<(), EngineError> {
    series
        .labels
        .check_writable()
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
    /// A log that holds acknowledged writes does not exist.
    #[error("log {} is missing; restore it from a backup", .0.display())]
    MissingLog(PathBuf),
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
    /// A stored description is malformed. The message says how.
    #[error("invalid description of a series: {0}")]
    StoredDescription(String),
    /// Too many deletions are waiting for their points to be removed, or too many points for the disk. Nothing was
    /// deleted.
    #[error(
        "too many deletions are waiting for their points to be removed, or points can't be moved to disk"
    )]
    DeletionLimit,
    /// The name of a series or a label in a deletion is malformed. Nothing was deleted.
    #[error("a name in the deletion is not valid")]
    InvalidDeletion,
    /// A stored deletion is malformed. The message says how.
    #[error("invalid deletion: {0}")]
    StoredDeletion(String),
    /// The file of deletions does not exist, although there was one. Deleted points could be visible again.
    #[error("{} is missing, so deleted points could be visible again; restore it from a backup", .0.display())]
    MissingDeletions(PathBuf),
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
        "memory is short on this machine, so no series are created for now; writes to existing series still work"
    )]
    MemoryShort,
    /// Another engine already has the data directory open.
    #[error("data directory {} is already in use by another Nova instance", .0.display())]
    DataDirectoryLocked(PathBuf),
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
            Self::MissingLog(_) => "MISSING_LOG",
            Self::DiskFull(_) => "DISK_FULL",
            Self::MemoryLimit(_) => "MEMORY_LIMIT",
            Self::SeriesMemoryLimit { .. } | Self::MemoryShort => "SERIES_MEMORY_LIMIT",
            Self::InvalidRule(_) => "INVALID_RULE",
            Self::RuleLimit => "RULE_LIMIT",
            Self::InvalidRollup(_) => "INVALID_ROLLUP",
            Self::RollupName(_) => "ROLLUP_NAME",
            Self::RollupExists(_) => "ROLLUP_EXISTS",
            Self::UnknownRollup(_) => "UNKNOWN_ROLLUP",
            Self::RollupOutput(_) => "ROLLUP_OUTPUT",
            Self::RollupFrozen { .. } => "ROLLUP_FROZEN",
            Self::SeriesExists => "SERIES_EXISTS",
            Self::InvalidLabels(_) => "INVALID_LABELS",
            Self::DescriptionLimit => "SERIES_LIMIT",
            Self::NotCreated(error) => error.code(),
            Self::StoredDescription(_) | Self::StoredDeletion(_) => "CORRUPT",
            Self::DeletionLimit => "DELETION_LIMIT",
            Self::InvalidDeletion => "INVALID_DELETION",
            Self::MissingDeletions(_) => "MISSING_DELETIONS",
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

    fn open_with_hook(
        directory: &Path,
        options: impl Into<EngineOptions>,
        #[cfg_attr(not(test), expect(unused_mut, reason = "only tests replace the disk"))] mut hook: Hook,
    ) -> Result<Self, EngineError> {
        let EngineOptions {
            limits,
            durability,
            max_unsynced,
            retention,
            expiry_delay,
            disk: disk_limits,
            max_new_series_per_second,
        } = options.into();
        // Recovery removes files, so the lock must be held before it starts.
        let directory_lock = lock_data_directory(directory)?;
        let existing = required::check(directory)?;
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
        let mut store = SegmentStore::open_sharing(segments, |key| memory.index.share(key))?;
        store.require_next(existing);
        rules.get().rollups().check_progress(directory, &store)?;
        let deletions = Deletions::load(directory)?;
        store.skip_segments_before(deletions.next_segment());
        store.remove_orphans()?;
        logs::remove_before(directory, store.first_log())?;

        let last_deletion = deletions.last_log();
        memory.description_bytes = descriptions.bytes();
        memory.set_deletions(Arc::new(deletions));
        for segment in store.segments() {
            memory.add_disk_segment(Arc::clone(segment));
        }
        let logs = logs::live(directory, store.first_log())?;
        let (number, wal, bytes) = open_newest_log(directory, logs.last())?;
        if let Some(missing) = last_deletion.filter(|&last| last > number) {
            // New writes would go to a log that counts as older than the deletion.
            return Err(EngineError::MissingLog(logs::path(directory, missing)));
        }

        let signals = Arc::new(Signals::default());
        let look: Box<dyn Fn() -> io::Result<DiskUse> + Send + Sync> = {
            let directory = directory.to_owned();
            Box::new(move || DiskUse::of(&directory))
        };
        #[cfg(test)]
        let look = hook.disk.take().unwrap_or(look);
        let woken = Arc::clone(&signals);
        let disk =
            DiskWatch::start(disk_limits, look, move || woken.request()).map_err(WalError::from)?;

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
            log: Mutex::new(ActiveLog {
                number,
                wal,
                bytes,
                is_stuck: false,
                is_suspect: false,
            }),
            files: Mutex::new(Files::new(store)),
            unsynced: Mutex::default(),
            directory: directory.to_owned(),
            signals,
            rollup_signals: RollupSignals::default(),
            max_new_series_per_second,
            disk,
            disk_limits,
            backups: Backups::default(),
            reserve: Reserve::new(directory),
            newest_refused: AtomicI64::new(i64::MIN),
            metrics: EngineMetrics::default(),
            failures: Mutex::default(),
            hook,
            _directory_lock: directory_lock,
        });
        let checkpointer = Checkpointer::start(Arc::clone(&shared)).map_err(WalError::from)?;
        let mut engine = Self {
            shared,
            checkpointer: Some(checkpointer),
            syncer: None,
            roller: None,
        };
        engine.shared.replay(&logs)?;
        engine.shared.write_memory().limit_series(limits.series);
        engine.shared.add_rollups_to_store()?;
        engine.roller = Some(Roller::start(Arc::clone(&engine.shared)).map_err(WalError::from)?);
        if durability == Durability::Unsafe {
            let syncer = durability::start_syncer(Arc::clone(&engine.shared));
            engine.syncer = Some(syncer.map_err(WalError::from)?);
        }
        Ok(engine)
    }

    /// Writes a point. It is durable when this returns, unless the mode is [`Durability::Unsafe`].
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
    /// the mode is [`Durability::Unsafe`].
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
    /// Returns one result for each write, in order, with the number of series that it created. Large ones count
    /// several times, see [`counted`](Self::counted), and those that
    /// [`create_series`](Self::create_series) had created before don't count. A write that would exceed a limit on series or
    /// memory is refused on its own, and the others go ahead. The accepted writes become visible in
    /// order, and only after all of them are stored.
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
        self.commit_group(writes)
    }

    fn commit_group(
        &self,
        writes: Vec<PreparedWrite>,
    ) -> Result<Vec<Result<usize, EngineError>>, EngineError> {
        let shared = &self.shared;
        // Clients can't change the values of rollups.
        let rules = shared.rules.get();
        let refused = writes.iter().map(|write| {
            let mut metrics = write.series().map(|series| &series.metric);
            let output = metrics.find_map(|metric| rules.rollups().with_output(metric));
            output.map(|rule| EngineError::RollupOutput(rule.rollup.name.clone()))
        });
        let refused: Vec<_> = refused.collect();
        let writes = writes.into_iter().zip(&refused);
        let writes = writes.filter_map(|(write, refused)| refused.is_none().then_some(write));
        let writes: Vec<_> = writes.collect();
        let mut log = shared.lock_log();
        let (stored, new_keys) = shared.store(&mut log, writes, Origin::Client)?;
        drop(log);
        let mut stored = stored.into_iter();
        let results = refused.into_iter().map(|refused| match refused {
            Some(error) => Err(error),
            None => stored
                .next()
                .expect("one result for each write that was stored"),
        });
        let mut results: Vec<_> = results.collect();
        // Those that were described have been counted already.
        let mut new_keys = new_keys.into_iter();
        for created in results.iter_mut().flatten() {
            let keys = new_keys.by_ref().take(*created).flatten();
            *created = keys
                .filter(|key| shared.descriptions.get(key).is_none())
                .map(|key| self.counted(&key))
                .sum();
        }
        Ok(results)
    }
}

/// How many series each write created, or why it was refused, and which they are.
type Stored = (Vec<Result<usize, EngineError>>, Vec<Option<Arc<SeriesKey>>>);

/// Opens the newest log, or creates the first one if there is none. Returns its number, and its size.
fn open_newest_log(
    directory: &Path,
    newest: Option<&logs::LiveLog>,
) -> Result<(u64, Wal, u64), EngineError> {
    Ok(match newest {
        Some(last) => {
            let wal = Wal::open(&last.path)?;
            let bytes = fs::metadata(&last.path).map_err(WalError::from)?.len();
            (last.number, wal, bytes)
        }
        None => (0, Wal::create(logs::path(directory, 0))?, 0),
    })
}

/// Who writes points.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Origin {
    Client,
    /// Nova itself, to the values of a rollup. Points wait for them before they can expire, so they can use some of the
    /// space that clients can't.
    Rollup,
}

impl Shared {
    /// Stores several writes, as [`Engine::commit`] describes.
    fn store(
        &self,
        log: &mut ActiveLog,
        writes: Vec<PreparedWrite>,
        origin: Origin,
    ) -> Result<Stored, EngineError> {
        let shared = self;
        let points: usize = writes.iter().map(|write| write.records.len()).sum();
        shared.sync_if_due(log)?;
        if origin == Origin::Rollup {
            if let Some(free) = shared.disk_shortage_for_values() {
                return Err(EngineError::DiskFull(free));
            }
        } else if let Some(free) = shared.disk_shortage() {
            let records = writes.iter().flat_map(|write| &write.records);
            shared.note_refused(records.map(|record| record.point.timestamp));
            return Err(EngineError::DiskFull(free));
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
        let accepted_points: usize = accepted.iter().map(Vec::len).sum();
        let is_accepted = writes.into_iter().zip(&results);
        let frames: Vec<_> = is_accepted
            .filter_map(|(write, result)| result.is_ok().then_some(write.frame))
            .collect();
        let mut new_keys = Vec::new();
        if let Some(mut memory) = memory {
            if let Some(full) = refused {
                memory.warn_of_refusal(full);
            }
            memory.start_storing(accepted.iter().flatten().map(|(id, _)| *id));
            let keys = created.iter().map(|id| memory.index.shared_key(*id));
            new_keys.extend(keys);
        }

        let appended = shared.append(log, &frames);
        let mut memory = shared.write_memory();
        memory.finish_storing();
        if let Err(error) = appended {
            memory.forget(created);
            // Those that existed were kept for this write, even if all of their points expired meanwhile.
            let series: HashSet<_> = accepted.iter().flatten().map(|(id, _)| *id).collect();
            memory.forget_unused(series);
            let error = EngineError::from(error);
            if error.is_disk_full() {
                let points = accepted.iter().flatten();
                shared.note_refused(points.map(|(_, point)| point.timestamp));
            }
            return Err(error);
        }
        shared.metrics.points_written.add(accepted_points as u64);
        memory.insert(accepted.into_iter().flatten());
        if !created.is_empty() {
            memory.warn_of_series();
        }
        let is_full = memory.is_full() || log.bytes >= MAX_LOG_BYTES;
        drop(memory);
        if is_full {
            shared.replace_log(log);
        }
        Ok((results, new_keys))
    }
}

impl Engine {
    /// Makes all acknowledged writes durable, whatever the mode is.
    ///
    /// # Errors
    ///
    /// Returns an error if the WAL cannot be synchronized.
    pub fn flush(&self) -> Result<(), EngineError> {
        let mut log = self.shared.lock_log();
        self.shared.sync_log(&mut log)?;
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
            series: series.clone(),
            start,
            end,
            disk,
            id,
            sealed,
            recent,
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
        let mut execution = Execution::new(limits, &SystemClock, cancellation);
        let cutoffs = self.shared.visible();
        let deletions = self.shared.deletions();
        let view = View::open(query, &mut execution, &cutoffs, &deletions, || {
            self.shared.read_memory()
        })?;
        execution.run(query, &view.reader(&self.shared.metrics.blocks_read))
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
        let selector = selector.normalized();
        self.shared.change_rules(|rules, rollups| {
            if let Some(rule) = rollups.with_output(&selector.metric) {
                return Err(EngineError::RollupOutput(rule.rollup.name.clone()));
            }
            rules.retain(|rule| rule.selector != selector);
            rules.push(RetentionRule {
                selector,
                retention,
            });
            Ok(true)
        })?;
        Ok(())
    }

    /// Removes a rule. Returns whether there was one with exactly these conditions.
    ///
    /// # Errors
    ///
    /// Returns an error if the change can't be stored.
    pub fn remove_retention(&self, selector: Selector) -> Result<bool, EngineError> {
        let selector = selector.normalized();
        self.shared.change_rules(|rules, _| {
            let before = rules.len();
            rules.retain(|rule| rule.selector != selector);
            Ok(rules.len() < before)
        })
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
        if let Some(free) = self.shared.disk_shortage() {
            let refuse = |_| Err(EngineError::DiskFull(free));
            return series.into_iter().map(refuse).collect();
        }
        let is_output = |series: &SeriesKey| self.shared.check_no_output(&series.metric).is_err();
        if series.iter().any(|(series, _)| is_output(series)) {
            // This is rare, so the others can take the long way.
            let create = |(series, description): (SeriesKey, Description)| {
                self.shared.check_no_output(&series.metric)?;
                let results = self.create_many_series(vec![(series, description)]);
                results.into_iter().collect()
            };
            return series.into_iter().map(create).collect();
        }
        let could_expire = self.shared.rules.get().can_expire();
        let has_points = |series: &SeriesKey| {
            let is_known = self.shared.read_memory().index.id(series).is_some();
            #[cfg(test)]
            let _ = self.shared.reach(Stage::Describe);
            is_known
        };
        let has_room = |bytes| self.shared.read_memory().check_room_with(bytes);
        let limited = series.iter().map(|(series, description)| {
            let limit = description.retention;
            limit.map(|_| series.clone())
        });
        let limited: Vec<_> = limited.collect();
        let results = self.shared.descriptions.add(series, &has_points, &has_room);
        let mut memory = self.shared.write_memory();
        memory.description_bytes = self.shared.descriptions.bytes();
        memory.warn_of_series();
        drop(memory);
        let mut created = limited.iter().zip(&results).filter_map(|(series, result)| {
            let series = series.as_ref();
            series.filter(|_| result.is_ok())
        });
        // Somebody else can have written to one of them after the check for points. A removal that has
        // started doesn't know the limit, so it must not go on if it can affect these points.
        if created.any(|series| self.shared.is_on_disk(series)) {
            self.shared.rules.renew();
        }
        if could_expire != self.shared.rules.get().can_expire() {
            self.shared.signals.request();
        }
        if results.iter().any(Result::is_ok) {
            let require = || self.shared.require(RequiredFiles::DESCRIPTIONS);
            self.shared.has_described.get_or_init(require);
        }
        results
    }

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

        let mut found = BTreeSet::new();
        // Takes series in parts, so that writes don't have to wait for long. Returns whether there are enough.
        let mut add_all = |next_part: &mut dyn FnMut() -> Vec<Arc<SeriesKey>>| {
            loop {
                let part = next_part();
                let is_last = part.len() < SERIES_PER_LOCK;
                let part = part.into_iter();
                for series in part.filter(|series| descriptions.matches(series, filters)) {
                    found.insert(series);
                    if found.len() >= max {
                        return true;
                    }
                }
                if is_last {
                    return false;
                }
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
            if add_all(&mut described) || add_all(&mut with_points) {
                break;
            }
        }
        found.iter().map(|key| SeriesKey::clone(key)).collect()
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

    /// Returns how far back unsynchronized writes can go if the mode is [`Durability::Unsafe`].
    #[must_use]
    pub fn max_unsynced(&self) -> Duration {
        self.shared.max_unsynced
    }

    /// Describes the engine's current state. This never waits for the disk.
    #[must_use]
    pub fn status(&self) -> EngineStatus {
        let failures = self.shared.lock_failures().clone();
        let is_running = |thread: &JoinHandle<()>| !thread.is_finished();
        let (disk_status, disk_failure) = match &self.shared.disk {
            Some(disk) => disk.status(),
            None => (None, None),
        };
        let is_exhausted = self.shared.signals.is_exhausted();
        let memory = self.shared.read_memory();
        let disk = memory.disk();
        let deletions = memory.deletions();
        EngineStatus {
            metrics: memory.index.metric_count(),
            series: memory.index.len(),
            points: memory.points(),
            memory_bytes: memory.counted_bytes(),
            memory_shortage: (is_exhausted && memory.is_short()).then(|| memory.usage()),
            series_warning: memory.series_warning(),
            sealed_segments: memory.sealed_count(),
            disk_segments: disk.len(),
            disk_bytes: disk.iter().map(|segment| segment.file_bytes()).sum(),
            waiting_deletions: deletions.len(),
            oldest_deletion: deletions.oldest_time(),
            unsynced_for: self.shared.unsynced_for(),
            is_background_running: self.checkpointer.as_ref().is_some_and(is_running)
                && self.syncer.as_ref().is_none_or(is_running)
                && self.roller.as_ref().is_none_or(is_running)
                && self.shared.disk.as_ref().is_none_or(DiskWatch::is_running),
            log_failure: failures.log,
            sync_failure: failures.sync,
            checkpoint_failure: failures.checkpoint,
            merge_failure: failures.merge,
            rollup_failure: failures.rollup,
            disk: disk_status,
            disk_failure,
            is_waiting_for_room: failures.is_waiting_for_room,
        }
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
    /// Memory is moved to disk along the way, so that logs of any size can be replayed.
    fn replay(&self, logs: &[logs::LiveLog]) -> Result<(), EngineError> {
        for (position, log) in logs.iter().enumerate() {
            // Its last writes may not be durable if the process ended before it synchronized them. A
            // later log must never outlive them.
            if log.end == LogEnd::Open {
                self.reach(Stage::LogSync)?;
                Wal::make_durable(&log.path)?;
            }
            self.write_memory().start_log(log.number);
            let mut is_split = false;
            let mut index_error = None;
            let mut replayed = 0_usize;
            Wal::replay_each(&log.path, log.end, |WalRecord { series, point }| {
                let mut memory = self.write_memory();
                match memory.index.get_or_create(&series) {
                    Ok(id) => memory.insert([(id, point)]),
                    Err(error) => index_error = Some(error),
                }
                // Within the limit, as writes are, but nothing is refused. Counting takes a little time, so only
                // now and then.
                replayed += 1;
                let is_over = replayed.is_multiple_of(REPLAY_CHECK_POINTS)
                    && !memory.has_room(memory::POINT_BYTES)
                    && memory.is_worth_sealing();
                if memory.is_full() || is_over {
                    memory.seal(None, None);
                    drop(memory);
                    is_split = true;
                    self.signals.request();
                    self.wait_for_room(memory::POINT_BYTES, false);
                }
            })?;
            if let Some(error) = index_error {
                return Err(error.into());
            }
            if position + 1 < logs.len() {
                self.write_memory().seal(Some(log.number + 1), None);
                self.signals.request();
                self.wait_for_room(memory::POINT_BYTES, false);
            } else if is_split {
                // Otherwise every restart would replay this log in full until the next checkpoint.
                self.replace_log(&mut self.lock_log());
            }
        }
        Ok(())
    }

    /// Stores frames, and makes them durable unless the mode is unsafe.
    fn append(&self, log: &mut ActiveLog, frames: &[WalFrame]) -> Result<(), WalError> {
        if frames.is_empty() {
            return Ok(());
        }
        let started = Instant::now();
        let is_unsafe = self.durability == Durability::Unsafe;
        let mut append = || {
            #[cfg(test)]
            self.reach(Stage::Append)?;
            if is_unsafe {
                log.wal.write_frames(frames)
            } else {
                log.wal.append_frames(frames)
            }
        };
        let result = append();
        let metrics = &self.metrics;
        if let Err(error) = &result {
            // Rolling the frames back may have failed in a way that affects earlier ones.
            log.is_suspect |= self.lock_unsynced().oldest().is_some();
            metrics.log_failures.increment();
            self.lock_failures().log = Some(error.to_string());
        } else {
            if is_unsafe {
                self.add_unsynced(started);
            }
            metrics.log_append_seconds.record(started.elapsed());
            metrics.log_append_writes.record(frames.len());
            let bytes: usize = frames.iter().map(WalFrame::size).sum();
            metrics.log_bytes.add(bytes as u64);
            log.bytes += bytes as u64;
            if let Some(disk) = &self.disk {
                disk.add_written(bytes as u64);
            }
            self.lock_failures().log = None;
        }
        result
    }

    /// Starts a new log and seals the points of the old one, so that they can move to disk.
    ///
    /// The old log is made durable first, because recovery relies on every log but the last being
    /// complete. If this fails, the old log stays in use, and the next commit tries again.
    fn replace_log(&self, log: &mut ActiveLog) {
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
        self.sync_contents(log)?;
        let wal = self.with_reserve(|| Ok(Wal::create(logs::path(&self.directory, number))?))?;
        self.reach(Stage::LogCreated)?;
        // Nothing can be written while the log is locked.
        let closed = self.now().wall;
        *log = ActiveLog {
            number,
            wal,
            bytes: 0,
            is_stuck: false,
            is_suspect: false,
        };
        self.write_memory().seal(Some(number), Some(closed));
        self.signals.request();
        Ok(())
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
            self.signals.wait_for_progress(is_done);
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
        Some(stored.max(self.newest_refused.load(Relaxed)))
    }

    /// Remembers the timestamps of writes that the disk had no space for. See [`Shared::newest`].
    fn note_refused(&self, timestamps: impl Iterator<Item = i64>) {
        if let Some(newest) = timestamps.max() {
            self.newest_refused.fetch_max(newest, Relaxed);
        }
    }

    /// Returns how many bytes the disk has left if they are too few for writes.
    fn disk_shortage(&self) -> Option<u64> {
        self.disk.as_ref()?.shortage()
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
        let was_kept = self.reserve.exists();
        match attempt() {
            // Another step can have given it up in the meantime, which made room for this one too.
            Err(error) if error.is_disk_full() && (self.reserve.release() || was_kept) => attempt(),
            result => result,
        }
    }

    fn change_rules(
        &self,
        change: impl FnOnce(&mut Vec<RetentionRule>, &mut Rollups) -> Result<bool, EngineError>,
    ) -> Result<bool, EngineError> {
        let store = |rules: &StoredRules| {
            let store = || Ok(store_rules(&self.directory, rules)?);
            self.with_reserve(store)
        };
        let is_changed = self.rules.change(store, change)?;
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
        let require = || Ok(self.lock_files().store.require(files)?);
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

    fn lock_log(&self) -> MutexGuard<'_, ActiveLog> {
        self.log.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // Files are only changed as a whole, and what is in memory only afterwards.
    fn lock_files(&self) -> MutexGuard<'_, Files> {
        self.files.lock().unwrap_or_else(PoisonError::into_inner)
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

    fn write_memory(&self) -> RwLockWriteGuard<'_, Memory> {
        self.memory.write().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A read that was started by [`Engine::start_range`].
pub struct RangeRead {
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
}

impl RangeRead {
    /// Returns whether [`RangeRead::finish`] has to read files, which can take long.
    #[must_use]
    pub const fn needs_disk(&self) -> bool {
        !self.disk.is_empty()
    }

    /// Returns the points ordered by timestamp.
    ///
    /// # Errors
    ///
    /// Returns an error if a segment cannot be read. Points are never left out silently.
    pub fn finish(self) -> Result<Vec<Point>, EngineError> {
        let points = self.finish_at_most(usize::MAX)?;
        Ok(points.unwrap_or_default())
    }

    /// Returns the points ordered by timestamp, or `None` if there are more than `max_points`. This stops reading
    /// soon after there are, so that the memory it takes is bounded.
    ///
    /// # Errors
    ///
    /// Returns an error if a segment cannot be read. Points are never left out silently.
    pub fn finish_at_most(mut self, max_points: usize) -> Result<Option<Vec<Point>>, EngineError> {
        let (start, end) = (self.start, self.end);
        // Points that were written twice count twice until they are merged, so this can stop a little early.
        let too_many =
            |points: &Vec<Point>, more: usize| points.len().saturating_add(more) > max_points;
        if too_many(&self.recent, 0) {
            return Ok(None);
        }
        let mut points = Vec::new();
        for (segment, hidden) in &self.disk {
            let Some(series) = segment.get(&self.series) else {
                continue;
            };
            if hidden.is_empty() {
                points.append(&mut series.read_range(start, end)?);
                if too_many(&points, self.recent.len()) {
                    return Ok(None);
                }
                continue;
            }
            let mut files = OpenFiles::default();
            for block in series.blocks(start, end) {
                if is_hidden(hidden, &block) {
                    continue;
                }
                let (timestamps, values) = block.read_columns(&mut files)?;
                let block = timestamps.into_iter().zip(values);
                let visible = block.filter(|(timestamp, _)| {
                    (start..=end).contains(timestamp) && !hidden.contains(*timestamp)
                });
                points.extend(visible.map(|(timestamp, value)| Point::new(timestamp, value)));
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
        points.append(&mut self.recent);
        memory::merge(&mut points);
        // These only say that the series ended. Earlier, they can still replace another value.
        points.retain(|point| !is_stale_marker(point.value));
        Ok(Some(points))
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

/// Reports which parts of a closed database's logs are intact, without changing them. Logs that
/// were replaced by segments are not included.
///
/// # Errors
///
/// Returns [`EngineError::DataDirectoryLocked`] while an engine has the directory open, or another
/// error if a log does not exist or cannot be read.
pub fn inspect_logs(
    data_directory: impl AsRef<Path>,
) -> Result<Vec<(PathBuf, LogReport)>, EngineError> {
    let (logs, _lock) = lock_existing_logs(data_directory.as_ref())?;
    logs.into_iter()
        .map(|log| {
            let report = nova_storage::inspect(&log.path, log.end)?;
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
) -> Result<Vec<(PathBuf, LogRepair)>, EngineError> {
    let (logs, _lock) = lock_existing_logs(data_directory.as_ref())?;
    logs.into_iter()
        .map(|log| {
            let repair = nova_storage::repair(&log.path, log.end)?;
            Ok((log.path, repair))
        })
        .collect()
}

/// Locks a data directory only if it holds a log, so a mistyped path never creates a directory.
fn lock_existing_logs(data_directory: &Path) -> Result<(Vec<logs::LiveLog>, File), EngineError> {
    fs::metadata(logs::path(data_directory, 0)).map_err(WalError::from)?;
    let lock = lock_data_directory(data_directory)?;
    let first_log = SegmentStore::read_first_log(&data_directory.join(SEGMENTS_DIRECTORY_NAME))?;
    Ok((logs::live(data_directory, first_log)?, lock))
}

/// Takes an exclusive lock on a data directory, creating the directory if needed.
///
/// The operating system releases the lock when the returned file closes, including after a crash,
/// so a leftover lock file never blocks a restart. Fails if the directory can't be a database.
fn lock_data_directory(directory: &Path) -> Result<File, EngineError> {
    restore::refuse_unusable(directory)?;
    lock_directory(directory)
}

/// Does the same for a directory that a backup is being restored to.
fn lock_directory(directory: &Path) -> Result<File, EngineError> {
    sync::create_directory(directory, LOCK_FILE_NAME).map_err(WalError::from)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(directory.join(LOCK_FILE_NAME))
        .map_err(WalError::from)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => {
            Err(EngineError::DataDirectoryLocked(directory.to_path_buf()))
        }
        Err(TryLockError::Error(error)) => Err(WalError::from(error).into()),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs::{self, OpenOptions},
        io::Write,
        sync::mpsc,
        thread,
        time::Duration,
    };

    use nova_storage::{Wal, WalError, WalFrame, WalRecord};
    use nova_types::{Point, SeriesKey};
    use tempfile::tempdir;

    use super::{
        Engine, EngineError, EngineLimits, IndexLimits, MemoryLimits, PreparedWrite, inspect_logs,
        repair_logs,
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
        assert_eq!(write("mem", 500).unwrap_err().code(), "SERIES_MEMORY_LIMIT");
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
        };
        assert_eq!(read(15).unwrap().len(), 15);
        assert_eq!(read(14), None);
        assert_eq!(read(4), None);
        let end = engine
            .start_range(&metric, 12, 99)
            .unwrap()
            .finish_at_most(3)
            .unwrap();
        assert_eq!(end.unwrap().len(), 3);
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
        let written = engine.commit(vec![PreparedWrite { records, frame }]);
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
        assert!(repair_logs(&missing).is_err());
        assert!(inspect_logs(&missing).is_err());
        assert!(!missing.exists());

        let engine = Engine::open(directory.path()).unwrap();
        assert!(matches!(
            repair_logs(directory.path()),
            Err(EngineError::DataDirectoryLocked(_))
        ));
        drop(engine);
        assert!(repair_logs(directory.path()).unwrap()[0].1.backup.is_none());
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
        let valid_len = fs::metadata(&wal_path).unwrap().len();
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
            assert_eq!(fs::metadata(&wal_path).unwrap().len(), valid_len);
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

    #[cfg(unix)]
    #[test]
    fn a_failed_commit_does_not_use_up_series_limits() {
        let directory = tempdir().unwrap();
        let engine = Engine::open_with_limits(directory.path(), series_limit(1)).unwrap();
        // This device accepts data but cannot be synchronized.
        let failing = Wal::open("/dev/null").unwrap();
        let working = std::mem::replace(&mut engine.shared.lock_log().wal, failing);
        assert!(engine.write(series("a"), &Point::new(100, 1.0)).is_err());
        assert_eq!((engine.metric_count(), engine.series_count()), (0, 0));

        engine.shared.lock_log().wal = working;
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
