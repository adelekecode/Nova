//! Nova's checksummed, append-only write-ahead log.

mod changes;
mod format;
mod frames;
mod moments;
#[cfg(all(feature = "watch-sync", unix))]
pub mod no_space;
mod payload;
mod repair;
pub mod sync;

/// The formats that this build writes into logs, with their newest versions: of the log itself, the first byte of the
/// marker of the newest kind of record (a new kind gets a lower one), the newest kind of mark, and the versions of
/// commands and positions. See `nova_storage::WRITTEN_FORMATS`, which says what a change of one of them asks for.
pub const WRITTEN_FORMATS: [(&str, u32); 5] = [
    ("log", format::VERSION as u32),
    (
        "marker of the newest kind of record",
        payload::NEWEST_MARKER[0] as u32,
    ),
    ("newest kind of mark", payload::NEWEST_MARK as u32),
    ("command record", payload::COMMAND_VERSION as u32),
    ("position record", payload::POSITION_VERSION as u32),
];

use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use nova_types::{Point, SeriesKey};
use thiserror::Error;

pub use changes::{Change, read_changes};
use format::{Format, START_BYTES, Start, recognize};
use frames::{Frame, FrameReader, parse};
pub use moments::{Moment, MomentsEnd, read_moments};
pub use repair::{
    DamagedRange, Intact, IntactWrite, LogRepair, LogReport, LogStart, RepairOptions, UnclearStart,
    UnknownRecords, inspect, read_for_start, repair,
};

const MAGIC: [u8; 4] = *b"NVW1";
const HEADER_BYTES: usize = 12;
/// Added to the name of a log until its start is durable. Such a file has no writes, and can be removed.
pub const UNFINISHED_LOG_SUFFIX: &str = ".new";
const UNFINISHED_IN_CLOSED_LOG: WalError = WalError::Corrupt("unfinished frame in a closed log");
const DAMAGED_START: WalError = WalError::Corrupt("damaged start of the log");
/// Maximum length of the payload of a WAL frame, in bytes. A point of any valid series fits.
pub const MAX_PAYLOAD_BYTES: u32 = 32 * 1024;

/// An append-only write-ahead log.
pub struct Wal {
    log: FrameLog<Arc<File>>,
    format: Format,
    /// The length of the file, as far as this log wrote it.
    len: u64,
    synced: Arc<Synced>,
    /// The position in the last mark.
    marked: u64,
    /// Whether the log ends with a mark that no write followed, such as one written while no writes came. The next
    /// write then gets a mark of its own, from just before it, so that a restore to a moment can tell it from what came
    /// before that mark.
    ends_with_mark: bool,
    /// See [`Wal::refuse_writes`].
    is_kept: bool,
    /// The time in its marks, if a test gives it.
    #[cfg(feature = "watch-sync")]
    given_ms: Option<i64>,
}

/// How far a log was synchronized. It is shared with its [`LogSync`].
#[derive(Default)]
struct Synced {
    /// Everything before this position is durable.
    len: AtomicU64,
    /// Whether a write or a sync failed. Then it's unclear what is durable, so no marks follow anymore.
    has_failed: AtomicBool,
    /// Whether such a failure was for lack of space, and whether one was for another reason.
    has_failed_for_space: AtomicBool,
    has_failed_otherwise: AtomicBool,
}

/// Returns the time of the system, in Unix milliseconds.
fn system_ms() -> i64 {
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(time.as_millis()).unwrap_or(i64::MAX)
}

impl Synced {
    /// Notes what a write or a sync did, which made everything before `len` durable if it worked.
    fn update<T, E: Failure>(&self, result: Result<T, E>, len: u64) -> Result<T, E> {
        match &result {
            Ok(_) => {
                self.len.fetch_max(len, Ordering::Relaxed);
            }
            Err(error) => {
                // Before the failure itself, so that whoever sees it also sees why.
                let reason = if error.is_for_space() {
                    &self.has_failed_for_space
                } else {
                    &self.has_failed_otherwise
                };
                reason.store(true, Ordering::Relaxed);
                self.has_failed.store(true, Ordering::Release);
            }
        }
        result
    }
}

impl Synced {
    /// Whether a write or a sync failed, and every time for lack of space.
    fn has_failed_only_for_space(&self) -> bool {
        self.has_failed_for_space.load(Ordering::Relaxed)
            && !self.has_failed_otherwise.load(Ordering::Relaxed)
    }
}

/// An error that [`Synced::update`] notes.
trait Failure {
    /// Whether the disk had no space.
    fn is_for_space(&self) -> bool;
}

impl Failure for io::Error {
    fn is_for_space(&self) -> bool {
        is_disk_full(self)
    }
}

impl Failure for WalError {
    fn is_for_space(&self) -> bool {
        matches!(self, Self::Io(error) if is_disk_full(error))
    }
}

/// Says how far a log was synchronized. Nova adds one to a salted log after a sync, in front of the next writes.
///
/// It is true from the moment it is written. So it needs no sync of its own: if it can be read, it is right.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Mark {
    /// Everything before this position in the log was synchronized.
    pub synced: u64,
    /// When the mark was written, in milliseconds since 1970.
    pub time_ms: i64,
    /// Whether the log was complete, and a new one was about to replace it.
    pub is_last: bool,
    /// The log before this one, once it was durable through its end. See [`Wal::note_previous`].
    pub previous: Option<Previous>,
    /// The log before this one, in the start of a log that took writes before that one was durable through its end. Only
    /// a log with this mark can have come before the end of the log before. See [`Wal::create_at`].
    pub follows: Option<Previous>,
}

/// The log before, as a mark names it once that log is durable through its end. Writes before the mark may have come
/// before that. A start that finds no such mark can't know that the log before is whole, since the system may have
/// written this log's pages first (RFC 0012).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Previous {
    /// Its number.
    pub number: u64,
    /// Its salt, so that another log with the same number isn't taken for it.
    pub salt: u32,
    /// Its length in bytes, up to and including the mark that ends it.
    pub len: u64,
}

/// Synchronizes a log while it takes more writes. See [`Wal::write_frames`].
#[derive(Clone)]
pub struct LogSync {
    file: Arc<File>,
    synced: Arc<Synced>,
}

impl LogSync {
    /// Makes everything durable that was written before this call.
    ///
    /// # Errors
    ///
    /// Returns an error if that is uncertain. A later success doesn't make it certain, because some
    /// systems drop what they failed to write and then report success.
    pub fn sync(&self) -> Result<(), WalError> {
        // Only what was there before the sync began is durable afterwards.
        let len = self.synced.update(self.file.metadata(), 0)?.len();
        self.synced.update(sync::file(&self.file), len)?;
        Ok(())
    }
}

/// Where a log begins in the stream of replication (RFC 0021). A log with replication turned on has it as its first
/// frame, written before the log gets its name, so that every write in the log has a position.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LogPosition {
    /// The ID of the stream.
    pub stream: [u8; 16],
    /// The number of the term in which the log began.
    pub term_number: u64,
    /// The ID of that term.
    pub term_id: [u8; 16],
    /// How many changes the stream had before the first one of this log.
    pub position: u64,
}

impl LogSync {
    /// Returns how much of the log is durable, in bytes. Only whole appends are before it, unless a write is still
    /// going on when the log is synchronized.
    #[must_use]
    pub fn synced_bytes(&self) -> u64 {
        self.synced.len.load(Ordering::Relaxed)
    }

    /// Returns whether a write or a synchronization of the log failed, so that writes may be missing from it.
    #[must_use]
    pub fn has_failed(&self) -> bool {
        self.synced.has_failed.load(Ordering::Acquire)
    }

    /// Returns whether every such failure was for lack of space.
    #[must_use]
    pub fn has_failed_for_space(&self) -> bool {
        self.synced.has_failed_only_for_space()
    }
}

/// A recovered WAL entry.
#[derive(Clone, Debug, PartialEq)]
pub struct WalRecord {
    /// Series receiving the point.
    pub series: SeriesKey,
    /// Persisted point.
    pub point: Point,
}

/// Whether a log can end with an unfinished write.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LogEnd {
    /// The log was still in use, so a crash can have interrupted its last write.
    Open,
    /// A later log replaced this one after all of its writes were durable. An unfinished write means
    /// that something was lost.
    Closed,
}

/// An encoded, checksummed unit of the log that is recovered completely or not at all.
///
/// This is how a plain log has it. A salted log has another header of the same size, which is only known once the log
/// is.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WalFrame(Vec<u8>);

impl WalFrame {
    /// Encodes one point.
    ///
    /// # Errors
    ///
    /// Returns an error if the record cannot be encoded.
    pub fn record(series: &SeriesKey, point: &Point) -> Result<Self, WalError> {
        let size = payload::point_size(series);
        Self::encode(size, |payload| payload::add_point(payload, series, point))
    }

    /// Checks that [`Self::record`] can encode a point of a series, without encoding one.
    ///
    /// # Errors
    ///
    /// Returns the error that [`Self::record`] would.
    pub fn check_record(series: &SeriesKey) -> Result<(), WalError> {
        if payload::check_point(series)? > MAX_PAYLOAD_BYTES as usize {
            return Err(WalError::BatchTooLarge);
        }
        Ok(())
    }

    /// Encodes multiple points as one atomic frame.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::BatchTooLarge`] when the batch does not fit in one frame.
    pub fn batch(records: &[WalRecord]) -> Result<Self, WalError> {
        let size = 4 + records
            .iter()
            .map(|record| payload::record_size(&record.series))
            .sum::<usize>();
        Self::encode(size, |payload| payload::add_batch(payload, records))
    }

    /// How many bytes the points of a batch can take. A batch also says what it is and how many points it has.
    pub const MAX_BATCH_BYTES: usize = MAX_PAYLOAD_BYTES as usize - 4;

    /// Returns how many bytes of [`Self::MAX_BATCH_BYTES`] one point of a series takes at most.
    #[must_use]
    pub fn record_size(series: &SeriesKey) -> usize {
        payload::record_size(series)
    }

    /// Returns how many bytes of the log the frame takes.
    #[must_use]
    pub const fn size(&self) -> usize {
        self.0.len()
    }

    /// Returns what was encoded.
    ///
    /// # Errors
    ///
    /// Never returns an error for a frame with points, because its records were valid when it was made.
    pub fn records(&self) -> Result<Vec<WalRecord>, WalError> {
        payload::decode(&self.0[HEADER_BYTES..])
    }

    /// Encodes a command, such as a deletion. Only salted logs take one. What it holds is up to the engine, which
    /// reads it back with [`WalFrame::command`].
    ///
    /// # Errors
    ///
    /// Returns an error if the command is empty or too long.
    pub fn with_command(command: &[u8]) -> Result<Self, WalError> {
        if command.is_empty() {
            return Err(WalError::Corrupt("an empty command"));
        }
        let payload = payload::encode_command(command);
        if payload.len() > MAX_PAYLOAD_BYTES as usize {
            return Err(WalError::Corrupt("payload exceeds limit"));
        }
        Self::new(&payload)
    }

    /// Returns what a command holds, or `None` if the frame has points.
    #[must_use]
    pub fn command(&self) -> Option<&[u8]> {
        let payload = self.payload();
        payload::is_command(payload)
            .then(|| payload::decode_command(payload).ok())
            .flatten()
    }

    /// Returns a frame with the payload of a write or a command from another log, as replication sends it.
    ///
    /// # Errors
    ///
    /// Returns an error if the payload isn't a valid write with points or a command, or one of a newer version.
    pub fn from_payload(payload: &[u8]) -> Result<Self, WalError> {
        if payload.len() > MAX_PAYLOAD_BYTES as usize {
            return Err(WalError::Corrupt("payload exceeds limit"));
        }
        if payload::is_command(payload) {
            payload::decode_command(payload)?;
            return Self::new(payload);
        }
        if payload::decode(payload)?.is_empty() {
            return Err(WalError::Corrupt("a write without points"));
        }
        Self::new(payload)
    }

    /// Returns the payload, which is what replication sends.
    #[must_use]
    pub fn payload(&self) -> &[u8] {
        &self.0[HEADER_BYTES..]
    }

    /// Returns a frame with any payload, as a newer version could write it. Only tests need this.
    ///
    /// # Errors
    ///
    /// Returns an error if the payload is too long.
    #[cfg(feature = "earlier-format")]
    pub fn with_payload(payload: &[u8]) -> Result<Self, WalError> {
        Self::new(payload)
    }

    fn new(payload: &[u8]) -> Result<Self, WalError> {
        Self::encode(payload.len(), |frame| {
            frame.extend_from_slice(payload);
            Ok(())
        })
    }

    /// Makes a frame whose payload `add` writes after the room for the header, so that it isn't copied. `size` is how
    /// many bytes that takes at most.
    fn encode(
        size: usize,
        add: impl FnOnce(&mut Vec<u8>) -> Result<(), WalError>,
    ) -> Result<Self, WalError> {
        let mut frame = Vec::with_capacity(HEADER_BYTES + size);
        frame.resize(HEADER_BYTES, 0);
        add(&mut frame)?;
        let payload = &frame[HEADER_BYTES..];
        // A single record always fits, so only a batch can exceed the limit.
        let payload_len = u32::try_from(payload.len())
            .ok()
            .filter(|&len| len <= MAX_PAYLOAD_BYTES)
            .ok_or(WalError::BatchTooLarge)?;
        let header = Format::Plain.header(payload_len, crc32fast::hash(payload));
        frame[..HEADER_BYTES].copy_from_slice(&header);
        Ok(Self(frame))
    }
}

/// WAL errors.
#[derive(Debug, Error)]
pub enum WalError {
    /// An I/O operation failed.
    #[error("WAL I/O error: {0}")]
    Io(#[from] io::Error),
    /// A frame failed validation.
    #[error("corrupt WAL frame: {0}")]
    Corrupt(&'static str),
    /// A batch does not fit in one frame. Nothing was written.
    #[error(
        "batch exceeds the maximum of {} encoded bytes; split it into smaller batches",
        MAX_PAYLOAD_BYTES
    )]
    BatchTooLarge,
    /// An intact frame holds a kind of record that this version does not know. It is not damage, so
    /// repairing the log would lose the record.
    #[error("the log has records from a newer version of Nova; open it with that version")]
    UnsupportedRecord,
    /// The start of the log is so damaged that it's unclear in which of two formats the rest is. [`repair`] only
    /// assumes one if [`RepairOptions::unclear`] says so.
    #[error("the start of the log is damaged, so its format can't be told")]
    UnclearStart,
    /// Both copies of what is needed to read the log are damaged.
    #[error("the start of the log is damaged in both places, and nothing can be read without it")]
    LostStart,
    /// The log only marks that its contents were moved. See [`Wal::mark_moved`].
    #[error("the contents of this log were moved to segments, which are missing")]
    Moved,
    /// A recovered metric was invalid.
    #[error("corrupt WAL frame: invalid metric name")]
    InvalidMetric,
}

/// Returns whether something failed because the disk, or the part of it that this user may fill, is full.
#[must_use]
pub fn is_disk_full(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    )
}

impl WalError {
    /// A stable, machine-readable identifier for this error, suitable for wire responses and
    /// client-side matching. Unlike the [`std::fmt::Display`] message, this string does not
    /// change across releases.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Io(error) if is_disk_full(error) => "DISK_FULL",
            Self::Io(_) => "IO",
            Self::Corrupt(_) | Self::UnclearStart | Self::LostStart => "CORRUPT",
            Self::BatchTooLarge => "BATCH_TOO_LARGE",
            Self::UnsupportedRecord => "UNSUPPORTED_RECORD",
            Self::Moved => "MISSING_SEGMENT",
            Self::InvalidMetric => "INVALID_METRIC",
        }
    }

    /// Returns whether the log itself is damaged, which [`repair`] can fix.
    #[must_use]
    pub const fn is_damage(&self) -> bool {
        matches!(self, Self::Corrupt(_) | Self::InvalidMetric)
    }
}

impl Wal {
    /// Opens a WAL file, or creates it if it doesn't exist.
    ///
    /// A log from an earlier version can be opened too, but takes no more writes. This includes an empty file, because
    /// only earlier versions leave one. See [`Wal::takes_writes`].
    ///
    /// # Errors
    ///
    /// Returns [`WalError::Io`] when the directory or file cannot be opened, or isn't a regular file. Returns another
    /// error when its start is damaged, or from a newer version.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, WalError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if file_len(path)?.is_none() {
            return Self::create(path);
        }
        let file = sync::open_regular(OpenOptions::new().append(true).read(true), path)?;
        let format = FrameReader::new(&file).begin()?;
        let len = file.metadata()?.len();
        let mut wal = Self::with(file, format, len);
        // Its last mark can be from long before this start, so the first write gets one of its own.
        wal.ends_with_mark = len > START_BYTES as u64;
        #[cfg(feature = "watch-sync")]
        {
            wal.given_ms = sync::watch::given(path, false).map(|given| given.time_ms);
        }
        Ok(wal)
    }

    fn with(file: File, format: Format, len: u64) -> Self {
        // A salted log gets its name only once its start is durable. What follows may not be.
        let synced = match format {
            Format::Salted(_) => len.min(START_BYTES as u64),
            Format::Plain => 0,
        };
        Self {
            log: FrameLog::new(Arc::new(file)),
            format,
            len,
            synced: Arc::new(Synced {
                len: AtomicU64::new(synced),
                has_failed: AtomicBool::new(false),
                has_failed_for_space: AtomicBool::new(false),
                has_failed_otherwise: AtomicBool::new(false),
            }),
            marked: synced,
            ends_with_mark: false,
            is_kept: false,
            #[cfg(feature = "watch-sync")]
            given_ms: None,
        }
    }

    /// Creates a WAL file without writes. It is durable when this returns, and so is its name.
    ///
    /// The file has its name only once its start is durable, so a crash never leaves a part of one. A file that has no
    /// writes is replaced, because an earlier attempt can have failed after that.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::Io`] when the file cannot be created, can have writes, or isn't a regular file.
    pub fn create(path: impl AsRef<Path>) -> Result<Self, WalError> {
        Self::create_at(path, None, None)
    }

    /// Creates a WAL file as [`Wal::create`] does. With a position, that is its first frame, and durable with its start.
    /// With `follows`, a mark that names the log before comes next, also durable with the start: this log takes writes
    /// before that one is durable through its end.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Wal::create`].
    pub fn create_at(
        path: impl AsRef<Path>,
        position: Option<&LogPosition>,
        follows: Option<Previous>,
    ) -> Result<Self, WalError> {
        let path = path.as_ref();
        if file_len(path)?.is_some() && Self::has_writes(path)? {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists).into());
        }
        #[cfg(feature = "watch-sync")]
        let given = sync::watch::given(path, true);
        #[cfg(feature = "watch-sync")]
        let (salt, time_ms) = match given {
            Some(given) => (given.salt, given.time_ms),
            None => (format::random_salt()?, system_ms()),
        };
        #[cfg(not(feature = "watch-sync"))]
        let (salt, time_ms) = (format::random_salt()?, system_ms());
        let unfinished = repair::with_suffix(path, UNFINISHED_LOG_SUFFIX);
        // After an attempt whose synchronization failed, the system can have dropped its pages for good, even if the next
        // one succeeds. So each attempt begins with a new file.
        match std::fs::remove_file(&unfinished) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        let mut start = format::encode_start(salt);
        if let Some(position) = position {
            let payload = payload::encode_position(position);
            #[expect(clippy::cast_possible_truncation, reason = "a position has 51 bytes")]
            let header =
                Format::Salted(salt).header(payload.len() as u32, crc32fast::hash(&payload));
            start.extend_from_slice(&header);
            start.extend_from_slice(&payload);
        }
        if let Some(follows) = follows {
            let payload = payload::encode_mark(Mark {
                synced: start.len() as u64,
                time_ms,
                is_last: false,
                previous: None,
                follows: Some(follows),
            });
            #[expect(clippy::cast_possible_truncation, reason = "a mark has 39 bytes")]
            let header =
                Format::Salted(salt).header(payload.len() as u32, crc32fast::hash(&payload));
            start.extend_from_slice(&header);
            start.extend_from_slice(&payload);
        }
        let mut file = sync::create_replacing(&unfinished)?;
        file.write_all(&start)?;
        sync::file(&file)?;
        drop(file);
        repair::replace_file(path, &unfinished)?;
        let file = sync::open_regular(OpenOptions::new().append(true).read(true), path)?;
        let mut wal = Self::with(file, Format::Salted(salt), START_BYTES as u64);
        // The position was durable before the log had its name.
        wal.len = start.len() as u64;
        wal.synced.len.store(wal.len, Ordering::Relaxed);
        wal.marked = wal.len;
        wal.ends_with_mark = follows.is_some();
        #[cfg(feature = "watch-sync")]
        {
            wal.given_ms = given.map(|given| given.time_ms);
        }
        Ok(wal)
    }

    /// Returns where a log begins in the stream of replication, or `None` if it doesn't say.
    ///
    /// # Errors
    ///
    /// Returns an error if the file can't be read, or its start or first frame is damaged.
    pub fn read_position(path: impl AsRef<Path>) -> Result<Option<LogPosition>, WalError> {
        let mut reader = FrameReader::new(sync::open_regular(File::options().read(true), path)?);
        let format = reader.begin()?;
        if format == Format::Plain {
            return Ok(None);
        }
        let offset = reader.offset();
        let window = reader.window()?;
        if window.is_empty() {
            return Ok(None);
        }
        match parse(format, window, offset, false) {
            Frame::Position { position, .. } => Ok(Some(position)),
            Frame::Damaged { error, .. } => Err(error),
            _ => Ok(None),
        }
    }

    /// Returns the command that a log ends with, if its last change is one. Marks after it don't count, and neither
    /// does an unfinished frame at the end.
    ///
    /// The engine carries out a command and stores its effect elsewhere while the log is locked, so only the last
    /// change of the last log can be a command whose effect is missing after a crash, or several that it carries out
    /// together. See [`Wal::last_commands`].
    ///
    /// # Errors
    ///
    /// Returns an error if the file can't be read, or it is damaged or from a newer version.
    pub fn last_command(path: impl AsRef<Path>) -> Result<Option<Vec<u8>>, WalError> {
        Ok(Self::last_commands(path, |_, _| false)?.pop())
    }

    /// Returns the command that a log ends with, as [`Wal::last_command`] does, after those that directly precede it and
    /// belong to it. `belongs` says whether a command belongs to the one after it.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Wal::last_command`].
    pub fn last_commands(
        path: impl AsRef<Path>,
        belongs: impl Fn(&[u8], &[u8]) -> bool,
    ) -> Result<Vec<Vec<u8>>, WalError> {
        let mut reader = FrameReader::new(sync::open_regular(File::options().read(true), path)?);
        let format = reader.begin()?;
        if format == Format::Plain {
            return Ok(Vec::new());
        }
        let mut last: Vec<Vec<u8>> = Vec::new();
        loop {
            let offset = reader.offset();
            let window = reader.window()?;
            if window.is_empty() {
                return Ok(last);
            }
            let len = match parse(format, window, offset, false) {
                Frame::Command { len, command } => {
                    if last.last().is_some_and(|before| !belongs(before, &command)) {
                        last.clear();
                    }
                    last.push(command);
                    len
                }
                Frame::Complete { len, .. } => {
                    last.clear();
                    len
                }
                Frame::Mark { len, .. } | Frame::Position { len, .. } => len,
                Frame::Unfinished => return Ok(last),
                Frame::Unknown { .. } => return Err(WalError::UnsupportedRecord),
                Frame::Damaged { error, .. } => return Err(error),
            };
            reader.advance(len);
        }
    }

    /// Returns the salt, or `None` for a plain log.
    #[must_use]
    pub const fn salt(&self) -> Option<u32> {
        match self.format {
            Format::Salted(salt) => Some(salt),
            Format::Plain => None,
        }
    }

    /// Adds a mark that says that the log before is durable through its end, without synchronizing this one. Writes that
    /// follow came after that. Nova synchronizes the log before through its end first, and confirms no write in this one
    /// until this mark is durable too.
    ///
    /// # Errors
    ///
    /// Returns an error if the mark can't be written, or this log can't have marks anymore.
    pub fn note_previous(&mut self, previous: Previous) -> Result<(), WalError> {
        let Some(mark) = self.next_mark(false) else {
            return Err(io::Error::other("the log can't have marks anymore").into());
        };
        let mark = Mark {
            previous: Some(previous),
            ..mark
        };
        self.write_mark(mark)
    }

    /// Returns whether writes can be added. If not, an earlier version of Nova wrote the log, or a start keeps it as
    /// it is, and a new one has to be created for them.
    #[must_use]
    pub const fn takes_writes(&self) -> bool {
        matches!(self.format, Format::Salted(_)) && !self.is_kept
    }

    /// Makes sure that nothing is added to the log anymore, not even a mark. A start does this with a damaged log that
    /// it keeps as it is.
    pub const fn refuse_writes(&mut self) {
        self.is_kept = true;
    }

    /// Returns the length of the file in bytes. A log without writes has some already.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::Io`] when the system can't tell.
    pub fn file_bytes(&self) -> Result<u64, WalError> {
        Ok(LogFile::len(&self.log.file)?)
    }

    /// Learns the length of the file again, after something else cut it, as [`Wal::replay_each`] does with an
    /// unfinished write. Nothing may be written in the meantime.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::Io`] when the system can't tell.
    pub fn reread_length(&mut self) -> Result<(), WalError> {
        // What the log remembers of its file is outdated too.
        self.log.len = None;
        self.len = self.synced.update(self.file_bytes(), 0)?;
        self.synced.len.fetch_min(self.len, Ordering::Relaxed);
        self.marked = self.marked.min(self.len);
        Ok(())
    }

    /// Returns the length of the file as this log wrote it, marks included. Unlike [`Wal::file_bytes`], it asks no
    /// system.
    #[must_use]
    pub const fn bytes(&self) -> u64 {
        self.len
    }

    /// Returns whether the end of the log may not be durable yet. After [`Wal::append_frames`], only a mark can be there.
    #[must_use]
    pub fn has_unsynced_end(&self) -> bool {
        self.synced.len.load(Ordering::Relaxed) < self.len
    }

    /// Makes an existing WAL file and its name durable.
    ///
    /// A process can end before it synchronized what it wrote. The system still has those writes, but
    /// losing power would undo them.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::Io`] when the file does not exist or cannot be synchronized.
    pub fn make_durable(path: impl AsRef<Path>) -> Result<(), WalError> {
        let path = path.as_ref();
        sync::file(&sync::open_regular(OpenOptions::new().append(true), path)?)?;
        sync::parent(path)?;
        Ok(())
    }

    /// Returns whether a WAL file can have writes, including an unfinished or a damaged one. It has none if it is empty,
    /// or if it only has the intact start of a salted log.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::Io`] when the file cannot be read.
    pub fn has_frames(path: impl AsRef<Path>) -> Result<bool, WalError> {
        let mut reader = FrameReader::new(sync::open_regular(File::options().read(true), path)?);
        let window = reader.window()?;
        if window.is_empty() {
            return Ok(false);
        }
        let is_salted = matches!(recognize(window), Start::Salted(_));
        Ok(!is_salted || window.len() > START_BYTES)
    }

    /// Returns whether a log has frames other than marks, which say only how far it and the log before are durable. An
    /// unfinished or damaged frame counts as one.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::Io`] when the file cannot be read.
    pub fn has_frames_besides_marks(path: impl AsRef<Path>) -> Result<bool, WalError> {
        let path = path.as_ref();
        if !Self::has_frames(path)? {
            return Ok(false);
        }
        let mut reader = FrameReader::new(sync::open_regular(File::options().read(true), path)?);
        let Ok(format @ Format::Salted(_)) = reader.begin() else {
            return Ok(true);
        };
        loop {
            let offset = reader.offset();
            let window = reader.window()?;
            if window.is_empty() {
                return Ok(false);
            }
            let Frame::Mark { len, .. } = parse(format, window, offset, false) else {
                return Ok(true);
            };
            reader.advance(len);
        }
    }

    /// Returns whether creating a log again would lose anything: whether it holds more than an intact start and the
    /// intact position that it begins with. An attempt to create it can fail after it has its name, and the next one
    /// has to be able to replace it. An unfinished or damaged frame counts as a write.
    fn has_writes(path: &Path) -> Result<bool, WalError> {
        if !Self::has_frames(path)? {
            return Ok(false);
        }
        let mut reader = FrameReader::new(sync::open_regular(File::options().read(true), path)?);
        let Ok(format @ Format::Salted(_)) = reader.begin() else {
            return Ok(true);
        };
        // A position, and a mark that names the log before, are part of the start.
        for is_first in [true, false] {
            let offset = reader.offset();
            let window = reader.window()?;
            if window.is_empty() {
                return Ok(false);
            }
            let len = match parse(format, window, offset, false) {
                Frame::Position { len, .. } if is_first => len,
                Frame::Mark { mark, len, .. } if mark.follows.is_some() => len,
                _ => return Ok(true),
            };
            reader.advance(len);
        }
        Ok(!reader.window()?.is_empty())
    }

    /// Replaces a WAL file whose contents were stored elsewhere with a small marker.
    ///
    /// Versions of Nova that only know this file would take a missing one for an empty database, and
    /// accept writes that are lost later. They refuse to open the marker.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::Io`] when the file cannot be replaced. It is then unchanged.
    pub fn mark_moved(path: impl AsRef<Path>) -> Result<(), WalError> {
        let path = path.as_ref();
        let replacement = repair::with_suffix(path, ".moved");
        let mut file = sync::create_replacing(&replacement)?;
        file.write_all(&WalFrame::new(&payload::MOVED_MARKER)?.0)?;
        sync::file(&file)?;
        repair::replace_file(path, &replacement)?;
        Ok(())
    }

    /// Returns whether a WAL file is the marker that [`Wal::mark_moved`] leaves.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::Io`] when the file cannot be read.
    pub fn is_moved(path: impl AsRef<Path>) -> Result<bool, WalError> {
        let marker = WalFrame::new(&payload::MOVED_MARKER)?.0;
        let mut start = Vec::new();
        sync::open_regular(File::options().read(true), path)?
            .take(marker.len() as u64 + 1)
            .read_to_end(&mut start)?;
        Ok(start == marker)
    }

    /// Appends and flushes one point before returning. See [`Wal::append_frames`] for failures.
    ///
    /// # Errors
    ///
    /// Returns an error if the record cannot be encoded, written, or synchronized.
    pub fn append(&mut self, series: &SeriesKey, point: &Point) -> Result<(), WalError> {
        self.append_frames([&WalFrame::record(series, point)?])
    }

    /// Appends and flushes multiple points in one WAL frame. See [`Wal::append_frames`] for
    /// failures.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::BatchTooLarge`] when the batch does not fit in one frame, or another
    /// error if the records cannot be encoded, written, or synchronized.
    pub fn append_batch(&mut self, records: &[WalRecord]) -> Result<(), WalError> {
        self.append_frames([&WalFrame::batch(records)?])
    }

    /// Appends several frames and makes them durable with a single synchronization.
    ///
    /// Either every frame is durable when this returns, or none is kept: a failed append is rolled
    /// back, so it never leaves a partial frame ahead of later writes. If the rollback also fails,
    /// every later append retries it and fails until it succeeds. After a crash partway through,
    /// recovery may keep the complete frames that were written before it.
    ///
    /// # Errors
    ///
    /// Returns an error if the frames cannot be written or synchronized.
    pub fn append_frames<'a>(
        &mut self,
        frames: impl IntoIterator<Item = &'a WalFrame>,
    ) -> Result<(), WalError> {
        self.append_all(frames, true)
    }

    /// Appends several frames without synchronizing them.
    ///
    /// They survive the end of the process, but losing power can undo them until [`Wal::flush`] or
    /// [`LogSync::sync`] succeeds. It can undo them in any order, so the log can need [`repair`]
    /// afterwards.
    ///
    /// A failed append is rolled back as in [`Wal::append_frames`]. Frames from before it are then as
    /// uncertain as after a failed [`LogSync::sync`].
    ///
    /// # Errors
    ///
    /// Returns an error if the frames cannot be written. None of them is then kept.
    pub fn write_frames<'a>(
        &mut self,
        frames: impl IntoIterator<Item = &'a WalFrame>,
    ) -> Result<(), WalError> {
        self.append_all(frames, false)
    }

    fn append_all<'a>(
        &mut self,
        frames: impl IntoIterator<Item = &'a WalFrame>,
        sync: bool,
    ) -> Result<(), WalError> {
        if !self.takes_writes() {
            let error = "nothing can be added to a log of an earlier version, or to a damaged one";
            return Err(io::Error::new(io::ErrorKind::Unsupported, error).into());
        }
        let mut bytes = Vec::new();
        for frame in frames {
            let [len, checksum] = [4, 8].map(|position| format::field(&frame.0, position));
            bytes.extend_from_slice(&self.format.header(len, checksum));
            bytes.extend_from_slice(&frame.0[HEADER_BYTES..]);
        }
        if bytes.is_empty() {
            return Ok(());
        }
        // Only a sync since the last mark is news, or the time just before this write after a mark that none followed.
        let mark = self
            .next_mark(false)
            .filter(|mark| mark.synced > self.marked || self.ends_with_mark);
        let bytes = match mark {
            Some(mark) => [self.encode_mark(mark), bytes].concat(),
            None => bytes,
        };
        self.write(&bytes, mark, sync)?;
        self.ends_with_mark = false;
        Ok(())
    }

    /// Adds a mark if the log was synchronized since the last one, without synchronizing it. Nova does this when no
    /// writes follow for a while.
    ///
    /// # Errors
    ///
    /// Returns an error if the mark can't be written.
    pub fn mark(&mut self) -> Result<(), WalError> {
        if let Some(mark) = self
            .next_mark(false)
            .filter(|mark| mark.synced > self.marked)
        {
            self.write_mark(mark)?;
        }
        Ok(())
    }

    /// Adds a mark that says that the log is complete. Nova does this before a new log replaces this one, and
    /// synchronizes this one afterwards, usually while the new one takes writes. If writes follow nonetheless, because
    /// that failed, a later mark says so again.
    ///
    /// # Errors
    ///
    /// Returns an error if the mark can't be written.
    pub fn end(&mut self) -> Result<(), WalError> {
        // An empty log stays one. Nothing could be missing from it, because it is synchronized before the next.
        if self.len <= START_BYTES as u64 {
            return Ok(());
        }
        if let Some(mark) = self.next_mark(true) {
            self.write_mark(mark)?;
        }
        Ok(())
    }

    /// Returns what a mark would say now, or `None` if the log can't have marks.
    fn next_mark(&self, is_last: bool) -> Option<Mark> {
        #[cfg(feature = "watch-sync")]
        let time_ms = self.given_ms.unwrap_or_else(system_ms);
        #[cfg(not(feature = "watch-sync"))]
        let time_ms = system_ms();
        let synced = self.synced.len.load(Ordering::Relaxed);
        let can_mark = !self.synced.has_failed.load(Ordering::Relaxed) && self.takes_writes();
        can_mark.then_some(Mark {
            synced,
            time_ms,
            is_last,
            previous: None,
            follows: None,
        })
    }

    fn encode_mark(&self, mark: Mark) -> Vec<u8> {
        let payload = payload::encode_mark(mark);
        let checksum = crc32fast::hash(&payload);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "a mark has at most 39 bytes"
        )]
        let header = self.format.header(payload.len() as u32, checksum);
        [&header[..], &payload].concat()
    }

    /// Writes bytes. `mark` is the mark among them.
    fn write(&mut self, bytes: &[u8], mark: Option<Mark>, sync: bool) -> Result<(), WalError> {
        let len = self.len + bytes.len() as u64;
        self.synced
            .update(self.log.append(bytes, sync), if sync { len } else { 0 })?;
        self.len = len;
        if let Some(mark) = mark {
            self.marked = mark.synced;
        }
        Ok(())
    }

    /// Writes a mark that no write follows yet.
    fn write_mark(&mut self, mark: Mark) -> Result<(), WalError> {
        self.write(&self.encode_mark(mark), Some(mark), false)?;
        self.ends_with_mark = true;
        Ok(())
    }

    /// Returns a handle that can synchronize this log from another thread.
    #[must_use]
    pub fn syncer(&self) -> LogSync {
        LogSync {
            file: Arc::clone(&self.log.file),
            synced: Arc::clone(&self.synced),
        }
    }

    /// Flushes pending WAL writes through Nova's durability boundary.
    ///
    /// # Errors
    ///
    /// Returns an error if buffered data cannot be flushed or synchronized.
    pub fn flush(&mut self) -> Result<(), WalError> {
        self.synced.update(self.log.sync(), self.len)?;
        Ok(())
    }

    /// Returns every complete, valid record in a WAL file that can have an unfinished end. See [`Wal::replay_each`].
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Wal::replay_each`].
    pub fn replay(path: impl AsRef<Path>) -> Result<Vec<WalRecord>, WalError> {
        let mut records = Vec::new();
        Self::replay_each(path, LogEnd::Open, |record| records.push(record))?;
        Ok(records)
    }

    /// Passes every complete, valid record in a WAL file to `apply`, in order. A file that does not
    /// exist has no records.
    ///
    /// An incomplete final frame in an open log is the trace of an interrupted append, so it is
    /// truncated away.
    /// Anything else that isn't an intact frame is reported as corruption, and the file is not
    /// changed. [`repair`] recovers the intact frames of such a log.
    ///
    /// # Errors
    ///
    /// Returns an error when the WAL cannot be read, or contains a corrupt complete frame or a
    /// record from a newer version. The records before it have been applied by then.
    pub fn replay_each(
        path: impl AsRef<Path>,
        end: LogEnd,
        mut apply: impl FnMut(WalRecord),
    ) -> Result<(), WalError> {
        let path = path.as_ref();
        if !path.exists() {
            return Ok(());
        }

        let mut reader = FrameReader::new(sync::open_regular(File::options().read(true), path)?);
        let format = reader.begin()?;
        loop {
            let offset = reader.offset();
            let window = reader.window()?;
            if window.is_empty() {
                break;
            }
            match parse(format, window, offset, false) {
                Frame::Complete { len, records } => {
                    records.into_iter().for_each(&mut apply);
                    reader.advance(len);
                }
                // A command was carried out when it was written.
                Frame::Mark { len, .. }
                | Frame::Position { len, .. }
                | Frame::Command { len, .. } => {
                    reader.advance(len);
                }
                Frame::Unfinished if end == LogEnd::Closed => return Err(UNFINISHED_IN_CLOSED_LOG),
                Frame::Unfinished => {
                    repair_tail(path, offset)?;
                    break;
                }
                Frame::Unknown { .. } => return Err(WalError::UnsupportedRecord),
                Frame::Damaged { error, .. } => return Err(error),
            }
        }

        Ok(())
    }
}

/// File operations the append path depends on, separated so tests can inject failures.
trait LogFile: Write {
    fn len(&self) -> io::Result<u64>;
    fn truncate(&mut self, len: u64) -> io::Result<()>;
    fn sync(&mut self) -> io::Result<()>;
}

impl LogFile for Arc<File> {
    fn len(&self) -> io::Result<u64> {
        Ok(self.metadata()?.len())
    }

    fn truncate(&mut self, len: u64) -> io::Result<()> {
        self.set_len(len)
    }

    fn sync(&mut self) -> io::Result<()> {
        sync::file(self)
    }
}

/// Appends whole frames, guaranteeing that nothing follows frames that failed to persist.
struct FrameLog<F> {
    file: F,
    /// Length to restore before the next append, set while a failed append may still be on disk.
    rollback_to: Option<u64>,
    /// Length of the file after the last append, so that each append doesn't have to ask the system. Unknown at
    /// first and after any failure, and then asked for again.
    len: Option<u64>,
}

impl<F: LogFile> FrameLog<F> {
    fn new(file: F) -> Self {
        Self {
            file,
            rollback_to: None,
            len: None,
        }
    }

    fn append(&mut self, frames: &[u8], sync: bool) -> io::Result<()> {
        self.roll_back_failed_append()?;
        let len = match self.len {
            Some(len) => len,
            None => self.file.len()?,
        };
        self.rollback_to = Some(len);
        self.len = None;
        match self.write(frames, sync) {
            Ok(()) => {
                self.rollback_to = None;
                self.len = Some(len + frames.len() as u64);
                Ok(())
            }
            Err(error) => {
                // The original error explains the failure. If rollback fails too, `rollback_to`
                // stays set and blocks later appends until the failed append is gone.
                let _ = self.roll_back_failed_append();
                Err(error)
            }
        }
    }

    fn sync(&mut self) -> io::Result<()> {
        self.roll_back_failed_append()?;
        self.file.flush()?;
        self.file.sync()
    }

    fn write(&mut self, frames: &[u8], sync: bool) -> io::Result<()> {
        self.file.write_all(frames)?;
        self.file.flush()?;
        if sync {
            self.file.sync()?;
        }
        Ok(())
    }

    fn roll_back_failed_append(&mut self) -> io::Result<()> {
        if let Some(len) = self.rollback_to {
            self.file.truncate(len)?;
            self.file.sync()?;
            self.rollback_to = None;
        }
        Ok(())
    }
}

/// Returns an intact log as an earlier version of Nova would have written it. Nothing else creates such logs anymore.
///
/// # Panics
///
/// Panics if the log isn't intact.
#[cfg(feature = "earlier-format")]
#[must_use]
pub fn to_earlier_format(log: &[u8]) -> Vec<u8> {
    let mut rest = &log[START_BYTES..];
    let mut earlier = Vec::new();
    while !rest.is_empty() {
        let [len, checksum] = [0, 4].map(|position| format::field(rest, position));
        let (frame, after) = rest.split_at(HEADER_BYTES + len as usize);
        // Earlier versions wrote no marks.
        if !payload::is_mark(&frame[HEADER_BYTES..]) {
            earlier.extend_from_slice(&Format::Plain.header(len, checksum));
            earlier.extend_from_slice(&frame[HEADER_BYTES..]);
        }
        rest = after;
    }
    earlier
}

/// Returns the length of a log, or `None` if it doesn't exist. Anything but a regular file is an error.
fn file_len(path: &Path) -> io::Result<Option<u64>> {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(Some(metadata.len())),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a log must be a regular file",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Cuts a log at `len`, and makes that durable. A start does this when what follows was never synchronized.
///
/// # Errors
///
/// Returns an error if the log can't be cut.
pub fn cut(path: &Path, len: u64) -> Result<(), WalError> {
    repair_tail(path, len)
}

fn repair_tail(path: &Path, valid_len: u64) -> Result<(), WalError> {
    let file = OpenOptions::new().write(true).open(path)?;
    file.set_len(valid_len)?;
    sync::file(&file)?;
    Ok(())
}

#[cfg(test)]
mod marks_tests;

#[cfg(test)]
mod tests {
    use std::{
        fs::{self, File, OpenOptions},
        io::{self, Seek, SeekFrom, Write},
        path::Path,
        sync::Arc,
    };

    use nova_types::{MetricName, Point, SeriesKey};
    use tempfile::tempdir;

    use super::{
        FrameLog, HEADER_BYTES, LogFile, MAGIC, START_BYTES, Wal, WalError, WalFrame, WalRecord,
        format::MAX_PLAIN_PAYLOAD_BYTES,
    };

    /// A real file whose writes, syncs, and truncations can be made to fail.
    struct FaultyFile {
        file: Arc<File>,
        /// Bytes accepted before writes fail as if the disk were full.
        space: usize,
        fail_syncs: usize,
        fail_truncates: usize,
    }

    impl FaultyFile {
        fn open(path: &Path) -> Self {
            Self {
                file: Arc::new(
                    OpenOptions::new()
                        .create(true)
                        .append(true)
                        .read(true)
                        .open(path)
                        .unwrap(),
                ),
                space: usize::MAX,
                fail_syncs: 0,
                fail_truncates: 0,
            }
        }
    }

    fn take_failure(remaining: &mut usize) -> io::Result<()> {
        if *remaining == 0 {
            return Ok(());
        }
        *remaining -= 1;
        Err(io::Error::other("injected failure"))
    }

    impl Write for FaultyFile {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            if self.space == 0 {
                return Err(io::ErrorKind::StorageFull.into());
            }
            let written = self.file.write(&buffer[..buffer.len().min(self.space)])?;
            self.space -= written;
            Ok(written)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.file.flush()
        }
    }

    impl LogFile for FaultyFile {
        fn len(&self) -> io::Result<u64> {
            LogFile::len(&self.file)
        }

        fn truncate(&mut self, len: u64) -> io::Result<()> {
            take_failure(&mut self.fail_truncates)?;
            self.file.truncate(len)
        }

        fn sync(&mut self) -> io::Result<()> {
            take_failure(&mut self.fail_syncs)?;
            self.file.sync()
        }
    }

    fn series(metric: &str) -> SeriesKey {
        MetricName::new(metric).unwrap().into()
    }

    /// Returns a complete, valid frame of a plain log, holding one point at `timestamp`.
    fn frame(timestamp: i64) -> Vec<u8> {
        WalFrame::record(&series("cpu.usage"), &Point::new(timestamp, 1.5))
            .unwrap()
            .0
    }

    fn replayed_timestamps(path: &Path) -> Vec<i64> {
        Wal::replay(path)
            .unwrap()
            .iter()
            .map(|record| record.point.timestamp)
            .collect()
    }

    #[test]
    fn a_frame_returns_the_records_that_it_was_made_from() {
        let series = |text: &str| -> SeriesKey { text.parse().unwrap() };
        let records = [
            (series("cpu"), Point::new(i64::MIN, f64::NAN)),
            (series(r#"cpu{a="1",host="a \"b\""}"#), Point::new(5, -0.0)),
        ]
        .map(|(series, point)| WalRecord { series, point });
        let exact = |records: &[WalRecord]| -> Vec<_> {
            let records = records.iter();
            let point = |point: &Point| (point.timestamp, point.value.to_bits());
            records
                .map(|record| (record.series.clone(), point(&record.point)))
                .collect()
        };
        for records in [&records[..], &records[..1], &records[1..]] {
            let frame = WalFrame::batch(records).unwrap();
            assert_eq!(exact(&frame.records().unwrap()), exact(records));
        }
        let [first, _] = &records;
        let frame = WalFrame::record(&first.series, &first.point).unwrap();
        assert_eq!(exact(&frame.records().unwrap()), exact(&records[..1]));
    }

    #[test]
    fn partial_append_is_rolled_back_at_every_cut_point() {
        for space in 0..frame(200).len() {
            let directory = tempdir().unwrap();
            let path = directory.path().join("nova.wal");
            let mut log = FrameLog::new(FaultyFile::open(&path));
            log.append(&frame(100), true).unwrap();

            log.file.space = space;
            let error = log.append(&frame(200), true).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::StorageFull);

            log.file.space = usize::MAX;
            log.append(&frame(300), true).unwrap();
            assert_eq!(replayed_timestamps(&path), vec![100, 300], "cut at {space}");
        }
    }

    #[test]
    fn a_failed_append_after_many_rolls_back_only_itself() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        let mut log = FrameLog::new(FaultyFile::open(&path));
        for timestamp in 100..110 {
            log.append(&frame(timestamp), false).unwrap();
        }
        log.file.space = 5;
        log.append(&frame(200), false).unwrap_err();
        log.file.space = usize::MAX;
        log.append(&frame(300), false).unwrap();
        log.append(&frame(301), true).unwrap();

        let expected: Vec<_> = (100..110).chain([300, 301]).collect();
        assert_eq!(replayed_timestamps(&path), expected);
    }

    #[test]
    fn failed_group_is_rolled_back_completely() {
        let group = [frame(200), frame(201), frame(202)].concat();
        for space in 0..group.len() {
            let directory = tempdir().unwrap();
            let path = directory.path().join("nova.wal");
            let mut log = FrameLog::new(FaultyFile::open(&path));
            log.append(&frame(100), true).unwrap();

            log.file.space = space;
            log.append(&group, true).unwrap_err();
            assert_eq!(replayed_timestamps(&path), vec![100], "cut at {space}");
        }
    }

    #[test]
    fn frames_appended_together_are_replayed_in_order() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        let key = series("cpu.usage");
        let frames: Vec<_> = [300, 100, 200]
            .map(|timestamp| WalFrame::record(&key, &Point::new(timestamp, 1.5)).unwrap())
            .into();

        let mut wal = Wal::open(&path).unwrap();
        wal.append_frames(&frames).unwrap();
        wal.append_frames([]).unwrap();

        assert_eq!(replayed_timestamps(&path), vec![300, 100, 200]);
    }

    #[test]
    fn append_that_fails_to_sync_is_not_replayed() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        let mut log = FrameLog::new(FaultyFile::open(&path));
        log.append(&frame(100), true).unwrap();

        log.file.fail_syncs = 1;
        log.append(&frame(200), true).unwrap_err();

        assert_eq!(replayed_timestamps(&path), vec![100]);
    }

    #[test]
    fn unsynchronized_appends_are_kept_and_roll_back_only_themselves() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        let mut log = FrameLog::new(FaultyFile::open(&path));
        log.file.fail_syncs = 1;
        log.append(&frame(100), false).unwrap();

        log.file.fail_syncs = 0;
        log.file.space = 5;
        log.append(&frame(200), false).unwrap_err();
        log.file.space = usize::MAX;
        log.append(&frame(300), false).unwrap();
        assert_eq!(replayed_timestamps(&path), vec![100, 300]);
        log.file.fail_syncs = 1;
        log.sync().unwrap_err();
        log.sync().unwrap();
        assert_eq!(replayed_timestamps(&path), vec![100, 300]);
    }

    #[test]
    fn appends_are_refused_until_a_failed_rollback_succeeds() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        let mut log = FrameLog::new(FaultyFile::open(&path));
        log.append(&frame(100), true).unwrap();

        log.file.space = 5;
        log.file.fail_truncates = 2;
        log.append(&frame(200), true).unwrap_err();
        log.file.space = usize::MAX;
        log.append(&frame(300), true).unwrap_err();

        log.append(&frame(400), true).unwrap();
        assert_eq!(replayed_timestamps(&path), vec![100, 400]);
    }

    #[test]
    fn a_log_tells_whether_it_failed_only_for_lack_of_space() {
        let failure = |kind: io::ErrorKind| Err::<(), _>(io::Error::from(kind));
        let synced = super::Synced::default();
        assert!(!synced.has_failed_only_for_space());
        synced
            .update(failure(io::ErrorKind::StorageFull), 0)
            .unwrap_err();
        assert!(synced.has_failed_only_for_space());
        synced.update(Ok::<(), io::Error>(()), 10).unwrap();
        assert!(synced.has_failed_only_for_space());
        // Freeing space wouldn't be enough anymore.
        synced.update(failure(io::ErrorKind::Other), 0).unwrap_err();
        assert!(!synced.has_failed_only_for_space());
        assert!(synced.has_failed.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn error_codes_are_stable() {
        assert_eq!(WalError::Corrupt("bad frame").code(), "CORRUPT");
        assert_eq!(WalError::BatchTooLarge.code(), "BATCH_TOO_LARGE");
        assert_eq!(WalError::InvalidMetric.code(), "INVALID_METRIC");
        let io_error = std::io::Error::other("disk full");
        assert_eq!(WalError::Io(io_error).code(), "IO");
        for kind in [io::ErrorKind::StorageFull, io::ErrorKind::QuotaExceeded] {
            assert_eq!(WalError::Io(kind.into()).code(), "DISK_FULL");
        }
    }

    #[test]
    fn round_trips_records() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        let key = series("cpu.usage");
        let point = Point::new(1_700_000_000_000, 42.5);

        let mut wal = Wal::open(&path).unwrap();
        wal.append(&key, &point).unwrap();
        drop(wal);

        let records = Wal::replay(path).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].series, key);
        assert_eq!(records[0].point, point);
    }

    #[test]
    fn round_trips_batch_records_as_one_frame() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        let first = WalRecord {
            series: series("cpu.usage"),
            point: Point::new(100, 1.5),
        };
        let second = WalRecord {
            series: series("mem.used"),
            point: Point::new(100, 2.5),
        };

        let mut wal = Wal::open(&path).unwrap();
        wal.append_batch(&[first.clone(), second.clone()]).unwrap();
        drop(wal);

        let records = Wal::replay(path).unwrap();
        assert_eq!(records, vec![first, second]);
    }

    #[test]
    fn oversized_batch_is_rejected_without_writing() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        let record = WalRecord {
            series: series("cpu.usage"),
            point: Point::new(100, 1.5),
        };
        let mut wal = Wal::open(&path).unwrap();

        // Each record takes 27 bytes after a 4-byte batch header, so 1213 fit in 32 KiB.
        let error = wal.append_batch(&vec![record.clone(); 1214]).unwrap_err();
        assert!(matches!(error, WalError::BatchTooLarge));
        assert_eq!(wal.file_bytes().unwrap(), START_BYTES as u64);

        wal.append_batch(&vec![record; 1213]).unwrap();
        assert_eq!(Wal::replay(&path).unwrap().len(), 1213);
    }

    #[test]
    fn repairs_truncated_header_tail() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        let key = series("cpu.usage");

        let mut wal = Wal::open(&path).unwrap();
        wal.append(&key, &Point::new(100, 1.5)).unwrap();
        wal.append(&key, &Point::new(200, 2.5)).unwrap();
        drop(wal);
        let valid_len = fs::metadata(&path).unwrap().len();

        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(&MAGIC[0..2])
            .unwrap();

        let records = Wal::replay(&path).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(fs::metadata(&path).unwrap().len(), valid_len);

        let mut wal = Wal::open(&path).unwrap();
        wal.append(&key, &Point::new(300, 3.5)).unwrap();
        drop(wal);

        let records = Wal::replay(&path).unwrap();
        assert_eq!(
            records
                .iter()
                .map(|record| record.point.clone())
                .collect::<Vec<_>>(),
            vec![
                Point::new(100, 1.5),
                Point::new(200, 2.5),
                Point::new(300, 3.5)
            ]
        );
    }

    #[test]
    fn repairs_truncated_payload_tail() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        let key = series("cpu.usage");

        let mut wal = Wal::open(&path).unwrap();
        wal.append(&key, &Point::new(100, 1.5)).unwrap();
        drop(wal);
        let valid_len = fs::metadata(&path).unwrap().len();

        let mut wal = Wal::open(&path).unwrap();
        wal.append(&key, &Point::new(200, 2.5)).unwrap();
        drop(wal);
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(valid_len + HEADER_BYTES as u64 + 3)
            .unwrap();

        let records = Wal::replay(&path).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].point, Point::new(100, 1.5));
        assert_eq!(fs::metadata(&path).unwrap().len(), valid_len);
    }

    #[test]
    fn a_new_log_never_continues_an_old_one() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        let mut wal = Wal::create(&path).unwrap();
        wal.append(&series("cpu.usage"), &Point::new(100, 1.5))
            .unwrap();
        drop(wal);

        assert!(Wal::create(&path).is_err());
        assert_eq!(Wal::replay(&path).unwrap().len(), 1);
    }

    #[test]
    fn complete_corrupt_frames_fail_without_repair() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        let key = series("cpu.usage");

        let mut wal = Wal::open(&path).unwrap();
        wal.append(&key, &Point::new(100, 1.5)).unwrap();
        drop(wal);
        let valid_len = fs::metadata(&path).unwrap().len();

        let mut file = OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::Start((START_BYTES + HEADER_BYTES) as u64))
            .unwrap();
        file.write_all(&[0xFF]).unwrap();
        crate::sync::file(&file).unwrap();
        drop(file);

        let error = Wal::replay(&path).unwrap_err();
        assert!(matches!(error, WalError::Corrupt("checksum mismatch")));
        assert_eq!(fs::metadata(&path).unwrap().len(), valid_len);
    }

    #[test]
    fn complete_frames_after_a_partial_one_are_never_truncated() {
        let key = series("cpu.usage");
        let batch: Vec<_> = (0..37)
            .map(|timestamp| WalRecord {
                series: key.clone(),
                point: Point::new(timestamp, 1.5),
            })
            .collect();
        let partial = &WalFrame::batch(&batch).unwrap().0[..100];
        let log = [&frame(100), partial, &frame(200), &frame(300)].concat();
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        fs::write(&path, &log).unwrap();

        let error = Wal::replay(&path).unwrap_err();
        assert_eq!(error.code(), "CORRUPT");
        assert_eq!(fs::read(&path).unwrap(), log);
    }

    #[test]
    fn rejects_frames_over_the_payload_limit() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        let mut file = File::create(&path).unwrap();
        file.write_all(&MAGIC).unwrap();
        file.write_all(&(MAX_PLAIN_PAYLOAD_BYTES + 1).to_le_bytes())
            .unwrap();
        file.write_all(&0_u32.to_le_bytes()).unwrap();
        crate::sync::file(&file).unwrap();
        drop(file);

        let error = Wal::replay(&path).unwrap_err();
        assert!(matches!(error, WalError::Corrupt("payload exceeds limit")));
    }
}
