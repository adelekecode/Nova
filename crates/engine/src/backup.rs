//! Copies a database into a directory of its own while it is in use.
//!
//! `docs/rfcs/0020-backup-and-restore.md` describes the steps, and why nothing that was confirmed is missing.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use nova_storage::{
    Backup, BackupState, BackupWriter, CopiedSegment, Gap, GapFault, LackingBlock, RequiredFiles,
    Segment as DiskSegment, SegmentFile, StorageError, StoredDeletion, StoredRules,
    UnusableSegment, Wal, bytes_in, disk_space, is_backup_name,
};
use tracing::{info, warn};

use crate::{
    Engine, EngineError, Shared, UtcTime,
    checkpoint::{MAX_CHECKPOINT_RETRY, Stage},
    copies::COPIES_DIRECTORY_NAME,
    files::{Bytes, at},
    gaps, logs,
    retention::Cutoffs,
};

/// How long moving points to disk can fail until the backup is given up. After many failures, the next attempt can be
/// this far away, so it gets two.
const MAX_FAILING: Duration = MAX_CHECKPOINT_RETRY.saturating_mul(2);
/// How many attempts to move points to disk have to fail while the backup waits, before it is given up.
const FAILED_ATTEMPTS: u64 = 3;
/// How often to look whether a step that others take is done. Usually, they tell right away.
const WAIT_PERIOD: Duration = Duration::from_millis(100);
/// How often to look at the free space while copying.
const LOOK_PERIOD: Duration = if cfg!(test) {
    Duration::ZERO
} else {
    Duration::from_secs(1)
};
/// Descriptions to copy at once, so that new ones don't have to wait for long.
const DESCRIPTIONS_PER_PART: usize = 4096;

/// A backup that is complete.
#[derive(Clone, Debug)]
pub struct BackupReport {
    /// Its directory, which has its name.
    pub path: PathBuf,
    /// What is in it.
    pub contents: Backup,
    /// Segments of the database that the disk has damaged so that they can't be opened again, not even with the copy of
    /// their index. The backup has the index, but the database will lack their points after a restart.
    pub unusable: Vec<PathBuf>,
    /// For how long it ran.
    pub took: Duration,
    /// The first log whose changes it doesn't have. All earlier ones were in segments.
    pub first_log: u64,
}

/// The backups that an engine made since it was opened.
#[derive(Clone, Debug, Default)]
pub struct BackupStatus {
    /// The one that is being written.
    pub running: Option<RunningBackup>,
    /// The one that starts once the copy for a replica that is running is made.
    pub waiting: Option<WaitingBackup>,
    /// How the last one ended.
    pub last: Option<EndedBackup>,
    /// The newest one that is complete. It can be from before the engine was opened, see
    /// [`Engine::find_newest_backup`].
    pub newest: Option<BackupSummary>,
}

/// What there is to say about a complete backup without the list of its files.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BackupSummary {
    /// Its name.
    pub name: String,
    /// It has everything that was confirmed before this time, in Unix milliseconds.
    pub timestamp: i64,
    /// Number of points.
    pub points: u64,
    /// The size of all files.
    pub bytes: u64,
    /// How many blocks were already damaged in the database.
    pub damaged_blocks: u64,
    /// How many segments it lacks, because they couldn't be read, see [`Backup::left_out_segments`].
    pub left_out_segments: u64,
}

impl BackupSummary {
    fn new(name: String, contents: &Backup) -> Self {
        Self {
            name,
            timestamp: contents.timestamp,
            points: contents.points,
            bytes: contents.bytes(),
            damaged_blocks: contents.damaged_blocks(),
            left_out_segments: contents.left_out_segments,
        }
    }
}

/// A backup that waits until a copy for a replica is made.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WaitingBackup {
    /// Its name.
    pub name: String,
    /// Since when it waits, in Unix milliseconds.
    pub since: i64,
}

/// A backup that is being written.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RunningBackup {
    /// Its name.
    pub name: String,
    /// Whether it is a copy for a replica, which nobody keeps.
    pub is_copy: bool,
    /// When it started, in Unix milliseconds.
    pub started: i64,
    /// How many bytes of segments were copied.
    pub copied_bytes: u64,
    /// The size of all segments. Zero until everything that was confirmed before is in one.
    pub total_bytes: u64,
}

/// A backup that isn't being written anymore.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EndedBackup {
    /// Its name.
    pub name: String,
    /// When it ended, in Unix milliseconds.
    pub ended: i64,
    /// For how long it ran.
    pub took: Duration,
    /// How many segments of the database are so damaged that they can't be opened again, see
    /// [`BackupReport::unusable`].
    pub unusable: usize,
    /// Why there is no backup. Nothing if it is complete.
    pub failure: Option<BackupFailure>,
}

/// Why there is no backup.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BackupFailure {
    /// See [`EngineError::code`].
    pub code: &'static str,
    /// What to tell people.
    pub message: String,
}

/// What an engine knows about its backups.
#[derive(Debug, Default)]
pub struct Backups {
    /// Where clients can make backups.
    directory: OnceLock<PathBuf>,
    status: Mutex<BackupStatus>,
    /// Tells a backup that waits that the copy is made, or that the engine stops.
    changed: Condvar,
    copied_bytes: AtomicU64,
    is_stopped: AtomicBool,
}

impl Backups {
    fn lock(&self) -> MutexGuard<'_, BackupStatus> {
        self.status.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Makes a copy for a replica the one that is running. Fails if there is another, or a backup that waits: with many
    /// replicas, that one would never start otherwise. A replica asks again by itself.
    pub(crate) fn start_copy(
        &self,
        directory: &Path,
        name: &str,
        now: i64,
    ) -> Result<Running<'_>, EngineError> {
        let mut status = self.lock();
        if status.running.is_some() || status.waiting.is_some() {
            return Err(StorageError::BackupRunning(directory.to_owned()).into());
        }
        Ok(self.run(&mut status, name, now, true))
    }

    /// Makes a backup the one that is running. While a copy for a replica is made, it waits for that, unless `check`
    /// fails, which is only called then. Fails if another backup is running or waits already, or once the engine stops.
    /// Sets `has_waited` if it waited.
    fn start(
        &self,
        directory: &Path,
        name: &str,
        now: impl Fn() -> i64,
        check: impl FnOnce() -> Result<(), EngineError>,
        has_waited: &mut bool,
    ) -> Result<Running<'_>, EngineError> {
        let mut status = self.lock();
        let is_backup = |running: &RunningBackup| !running.is_copy;
        if status.waiting.is_some() || status.running.as_ref().is_some_and(is_backup) {
            return Err(StorageError::BackupRunning(directory.to_owned()).into());
        }
        if let Some(copy) = &status.running {
            info!(name, copy = %copy.name, "the backup starts once the copy for a replica is made");
            status.waiting = Some(WaitingBackup {
                name: name.to_owned(),
                since: now(),
            });
            // It has its place now, so nothing else can begin. The check asks the disk, and nobody who only wants to
            // know the status waits for that.
            drop(status);
            let checked = check();
            status = self.lock();
            if let Err(error) = checked {
                status.waiting = None;
                return Err(error);
            }
            *has_waited = true;
            let is_early =
                |status: &mut BackupStatus| status.running.is_some() && !self.is_stopped();
            status = self
                .changed
                .wait_while(status, is_early)
                .unwrap_or_else(PoisonError::into_inner);
            status.waiting = None;
            if self.is_stopped() {
                return Err(EngineError::BackupStopped);
            }
        }
        Ok(self.run(&mut status, name, now(), false))
    }

    fn run(
        &self,
        status: &mut BackupStatus,
        name: &str,
        started: i64,
        is_copy: bool,
    ) -> Running<'_> {
        self.copied_bytes.store(0, Relaxed);
        status.running = Some(RunningBackup {
            name: name.to_owned(),
            is_copy,
            started,
            copied_bytes: 0,
            total_bytes: 0,
        });
        Running(self)
    }

    fn is_stopped(&self) -> bool {
        self.is_stopped.load(Relaxed)
    }

    fn set_total(&self, bytes: u64) {
        self.copied_bytes.store(0, Relaxed);
        if let Some(running) = &mut self.lock().running {
            running.total_bytes = bytes;
        }
    }
}

/// Ends the backup that is running, also if a panic does.
pub(crate) struct Running<'a>(&'a Backups);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.lock().running = None;
        self.0.changed.notify_all();
    }
}

/// The state of a database at one moment, from which a backup is made.
struct Captured {
    state: BackupState,
    /// In the order of the store.
    segments: Vec<CapturedSegment>,
    /// Missing if the database has none and doesn't need the file. The same goes for the two below.
    rules: Option<StoredRules>,
    deletions: Option<Vec<StoredDeletion>>,
    /// The first ones that were added.
    descriptions: Option<usize>,
    /// Notes about points that can't be read, also of segments that the backup lacks for that reason. Without any,
    /// the backup has no file for them, and keeps the version that earlier builds read.
    gaps: Vec<Gap>,
    /// How many segments the backup lacks, see [`Backup::left_out_segments`].
    left_out: u64,
    /// What has expired. Damage to it doesn't count.
    cutoffs: Cutoffs,
}

/// What a backup found while it copied segments.
struct Findings {
    /// Where the blocks start that notes are about, by segment and offset.
    noted: HashSet<(u64, u64)>,
    /// How many notes of blocks there are.
    notes_of_blocks: usize,
    /// Whether the log said that parts are read again only once.
    is_told_once: bool,
    /// See [`BackupReport::unusable`].
    unusable: Vec<PathBuf>,
}

impl Findings {
    fn of(notes: &[Gap]) -> Self {
        let places: HashSet<_> = notes
            .iter()
            .filter_map(|note| note.block.map(|offset| (note.segment, offset)))
            .collect();
        Self {
            notes_of_blocks: places.len(),
            noted: places,
            is_told_once: false,
            unusable: Vec::new(),
        }
    }
}

/// Returns a note that says what two notes without a block of one segment say, as [`gaps::fit`] joins them.
fn joined(rest: Gap, note: &Gap) -> Gap {
    Gap {
        start: rest.start.min(note.start),
        end: rest.end.max(note.end),
        points: rest.points.saturating_add(note.points),
        noticed_ms: rest.noticed_ms.min(note.noticed_ms),
        ..rest
    }
}

/// A segment without its index, which would take up memory until everything is copied.
struct CapturedSegment {
    /// Keeps the file if others replace the segment.
    file: Arc<SegmentFile>,
    index: Weak<DiskSegment>,
}

impl CapturedSegment {
    /// Returns the segment with the index that the database uses, or reads it again if it doesn't anymore.
    fn open(&self) -> Result<Arc<DiskSegment>, StorageError> {
        self.index
            .upgrade()
            .map_or_else(|| self.file.open().map(Arc::new), Ok)
    }
}

/// How an attempt to make a backup ended, if it didn't fail for good.
enum Attempt {
    Complete(BackupReport),
    /// The index of a segment is damaged, which isn't part of the database anymore.
    Unreadable(StorageError),
}

impl Engine {
    /// Writes a backup to a directory of its own in `directory`, with everything that was confirmed before this call.
    /// Other threads can go on to use the engine.
    ///
    /// Without a name, it gets one from the time in UTC, such as `2026-12-14T021500Z`. `directory` must exist, and must
    /// not be in the data directory. Nothing that is in it is changed, except that backups which were interrupted are
    /// removed.
    ///
    /// While a copy for a replica is made, this waits for it. One backup can wait. What is certain to fail is refused
    /// before the wait, and everything is checked again after it.
    ///
    /// A block that the disk has damaged is copied as it is, see [`Backup::damaged_blocks`].
    ///
    /// # Errors
    ///
    /// Returns an error if there can't be a backup with this name, another one is running or waits, there is too little space,
    /// points can't be moved to disk, or something can't be read or written. There is no backup then.
    pub fn back_up(
        &self,
        directory: &Path,
        name: Option<&str>,
    ) -> Result<BackupReport, EngineError> {
        let shared = &self.shared;
        let now = shared.now().wall;
        // While it waits, whoever asks for the status has to see the name that it will have.
        let name = name.map_or_else(|| name_at(now), str::to_owned);
        let mut has_waited = false;
        let running = shared.backups.start(
            directory,
            &name,
            || shared.now().wall,
            || shared.check_before_wait(directory, &name),
            &mut has_waited,
        );
        let started = Instant::now();
        let result = running.and_then(|_running| shared.back_up(directory, &name));
        match &result {
            Ok(report) => {
                info!(
                    path = %report.path.display(),
                    points = report.contents.points,
                    bytes = report.contents.bytes(),
                    damaged_blocks = report.contents.damaged_blocks(),
                    took = ?report.took,
                    "made a backup"
                );
                shared.metrics.backup_bytes.add(report.contents.bytes());
            }
            // This says nothing about the state of backups. Somebody chose another name, or was too early. After a
            // wait it does: nothing was wrong at first, and whoever asked may be gone.
            Err(error)
                if !has_waited
                    && matches!(
                        error.code(),
                        "BACKUP_RUNNING" | "BACKUP_EXISTS" | "INVALID_INPUT"
                    ) =>
            {
                return result;
            }
            Err(error) => {
                warn!(%error, name, "failed to make a backup");
                shared.metrics.backup_failures.increment();
            }
        }
        let ended = shared.now().wall;
        let mut status = shared.backups.lock();
        if let Ok(report) = &result {
            status.newest = Some(BackupSummary::new(name.clone(), &report.contents));
        }
        status.last = Some(EndedBackup {
            name,
            ended,
            took: started.elapsed(),
            unusable: result.as_ref().map_or(0, |report| report.unusable.len()),
            failure: result.as_ref().err().map(|error| BackupFailure {
                code: error.code(),
                message: error.to_string(),
            }),
        });
        result
    }

    /// Names the directory in which clients can make backups. Only the first call has an effect.
    pub fn set_backup_directory(&self, directory: PathBuf) {
        let _ = self.shared.backups.directory.set(directory);
    }

    /// Returns the directory in which clients can make backups, if there is one.
    #[must_use]
    pub fn backup_directory(&self) -> Option<&Path> {
        self.shared.backups.directory.get().map(PathBuf::as_path)
    }

    /// Looks in the directory for the newest complete backup, so that [`Self::backup_status`] knows it unless one was
    /// made since the engine was opened.
    ///
    /// This only reads the lists of files. What isn't a backup is ignored, and so is one whose list can't be read.
    ///
    /// # Errors
    ///
    /// Returns an error if the directory can't be read.
    pub fn find_newest_backup(&self) -> Result<(), EngineError> {
        let Some(directory) = self.backup_directory() else {
            return Ok(());
        };
        let mut newest: Option<BackupSummary> = None;
        for entry in fs::read_dir(directory).map_err(|error| at(directory, error))? {
            let path = entry.map_err(|error| at(directory, error))?.path();
            let name = path.file_name().and_then(|name| name.to_str());
            let Some(name) = name.filter(|name| is_backup_name(name) && path.is_dir()) else {
                continue;
            };
            match Backup::load(&path) {
                Ok(contents)
                    if newest
                        .as_ref()
                        .is_none_or(|newest| newest.timestamp < contents.timestamp) =>
                {
                    newest = Some(BackupSummary::new(name.to_owned(), &contents));
                }
                Ok(_) | Err(StorageError::NoBackup(_)) => {}
                Err(error) => warn!(path = %path.display(), %error, "can't read a backup"),
            }
        }
        let mut status = self.shared.backups.lock();
        if status.newest.is_none() {
            status.newest = newest;
        }
        Ok(())
    }

    /// Returns which backup is running, and how the last one ended.
    #[must_use]
    pub fn backup_status(&self) -> BackupStatus {
        let backups = &self.shared.backups;
        let mut status = backups.lock().clone();
        if let Some(running) = &mut status.running {
            running.copied_bytes = backups.copied_bytes.load(Relaxed);
        }
        status
    }

    /// Gives up a backup that is running or waits, and prevents others. Whoever wants to drop the engine needs this, because a
    /// backup can take hours.
    pub fn stop_backups(&self) {
        let backups = &self.shared.backups;
        backups.is_stopped.store(true, Relaxed);
        // One that is about to wait has the lock until it does, so it can't miss this.
        drop(backups.lock());
        backups.changed.notify_all();
    }
}

impl Shared {
    fn back_up(&self, directory: &Path, name: &str) -> Result<BackupReport, EngineError> {
        let started = Instant::now();
        self.check_place(directory)?;
        self.back_up_twice(directory, name, started)
    }

    /// Fails if a backup can't be made after a wait either, so that nobody waits hours to hear of a name that is taken.
    fn check_before_wait(&self, directory: &Path, name: &str) -> Result<(), EngineError> {
        self.check_place(directory)?;
        BackupWriter::check_free(directory, name)?;
        // Nova may remove these before the backup begins, so a lack of room that they cause isn't certain.
        let copies = bytes_in(&self.directory.join(COPIES_DIRECTORY_NAME));
        let may_go = BackupWriter::leftover_bytes(directory).saturating_add(copies);
        let bytes = self.bytes_to_back_up()?;
        if self
            .check_room_for_backup(directory, bytes.saturating_sub(may_go))
            .is_err()
        {
            // The message says all that it needs.
            self.check_room_for_backup(directory, bytes)?;
        }
        #[cfg(test)]
        self.reach(Stage::BackupWaits)?;
        Ok(())
    }

    /// Returns about how many bytes a backup would have now, without keeping the segments, which would keep their
    /// indexes in memory.
    fn bytes_to_back_up(&self) -> Result<u64, EngineError> {
        let files = self.lock_files();
        let segments = files.store.segments().iter();
        let segments: u64 = segments.map(|segment| segment.file_bytes()).sum();
        drop(files);
        let logs =
            logs::total_bytes(&self.directory).map_err(|error| at(&self.directory, error))?;
        Ok(segments.saturating_add(logs))
    }

    fn check_place(&self, directory: &Path) -> Result<(), EngineError> {
        let place = fs::canonicalize(directory).map_err(|error| at(directory, error))?;
        let data = fs::canonicalize(&self.directory).map_err(|error| at(&self.directory, error))?;
        if place.starts_with(data) {
            return Err(StorageError::InvalidInput(
                "the directory for backups can't be in the data directory",
            )
            .into());
        }
        Ok(())
    }

    /// Makes a backup, and once more if a segment was damaged that isn't needed anymore.
    pub(crate) fn back_up_twice(
        &self,
        directory: &Path,
        name: &str,
        started: Instant,
    ) -> Result<BackupReport, EngineError> {
        if let Attempt::Complete(report) = self.try_to_back_up(directory, name, started)? {
            return Ok(report);
        }
        // Others have taken the place of the damaged segment, and they were read when it was intact.
        warn!("the backup starts again, because a segment was damaged that isn't needed anymore");
        match self.try_to_back_up(directory, name, started)? {
            Attempt::Complete(report) => Ok(report),
            Attempt::Unreadable(error) => Err(error.into()),
        }
    }

    fn try_to_back_up(
        &self,
        directory: &Path,
        name: &str,
        started: Instant,
    ) -> Result<Attempt, EngineError> {
        // First, since it also removes what an interrupted backup left there.
        let mut writer = BackupWriter::start(directory, name).map_err(on_backup_disk)?;
        for path in writer.leftovers() {
            warn!(path = %path.display(), "can't remove a backup that was interrupted");
        }
        // A copy for a replica is a backup too, so a replica gets the note with it.
        writer
            .add_note(nova_storage::needs::needed(&self.directory))
            .map_err(on_backup_disk)?;
        self.check_room_for_backup(directory, self.bytes_to_back_up()?)?;

        // Values of rollups that go to the new log won't be in the backup, so it must not say that they exist.
        let no_records = NoRecords::start(self);

        // Cut.
        let (log, timestamp) = {
            let mut log = self.lock_log();
            self.start_empty_log(&mut log)?;
            (log.number, self.now().wall)
        };
        self.reach(Stage::BackupCut)?;
        self.wait_for_segments(log)?;
        let mut captured = self.capture(timestamp)?;
        drop(no_records);
        self.reach(Stage::BackupCaptured)?;

        self.add_small_files(&mut writer, &captured)?;

        let bytes = captured.segments.iter().map(|segment| segment.file.bytes());
        let bytes = bytes.sum();
        self.check_room_for_backup(directory, bytes)?;
        self.backups.set_total(bytes);
        let mut findings = Findings::of(&captured.gaps);
        let mut looked_at = Instant::now();
        while !captured.segments.is_empty() {
            // Files that the database doesn't need anymore take up space until they are copied.
            let mut segments = captured.segments.iter();
            let next = segments.position(|segment| segment.file.is_replaced());
            let next = captured.segments.remove(next.unwrap_or(0));
            let segment = match next.open() {
                Ok(segment) => segment,
                Err(error) => return Ok(Attempt::Unreadable(error)),
            };
            let mut stopped = Ok(());
            let copied = writer.add_segment(
                &segment,
                |key| captured.cutoffs.of(key),
                |bytes| {
                    self.backups.copied_bytes.fetch_add(bytes, Relaxed);
                    stopped = self.check_backup_is_wanted();
                    if stopped.is_ok() && looked_at.elapsed() >= LOOK_PERIOD {
                        looked_at = Instant::now();
                        let keeps_files = next.file.is_replaced()
                            || captured
                                .segments
                                .iter()
                                .any(|other| other.file.is_replaced());
                        stopped = self.check_room_to_go_on(directory, keeps_files);
                    }
                    stopped.is_ok()
                },
            );
            let copied = copied.map_err(on_backup_disk)?;
            stopped?;
            if let Some(copied) = &copied {
                let only_once = writer.reads_again_only_once();
                self.after_copy(
                    &segment,
                    copied,
                    only_once,
                    &mut captured.gaps,
                    &mut findings,
                );
            }
            self.reach(Stage::BackupSegmentCopied)?;
        }
        // After the segments, so that the notes also name the blocks that the copy lacks.
        self.add_notes(&mut writer, &mut captured)?;
        let first_log = captured.state.first_log;
        // Where the logs after the backup begin, if they have positions, as those of an archive have.
        let first = logs::path(&self.directory, first_log);
        if let Ok(Some(at)) = Wal::read_position(&first) {
            let start = nova_storage::position::LogStart {
                stream: at.stream,
                term: (at.term_number, at.term_id),
                position: at.position,
            };
            writer.add_position(&start).map_err(on_backup_disk)?;
        }
        let contents = writer.finish(captured.state).map_err(on_backup_disk)?;
        Ok(Attempt::Complete(BackupReport {
            first_log,
            path: directory.join(name),
            contents,
            unusable: findings.unusable,
            took: started.elapsed(),
        }))
    }

    /// Adds the files other than segments that the backup has.
    fn add_small_files(
        &self,
        writer: &mut BackupWriter,
        captured: &Captured,
    ) -> Result<(), EngineError> {
        if let Some(rules) = &captured.rules {
            writer.add_rules(rules).map_err(on_backup_disk)?;
        }
        if let Some(deletions) = &captured.deletions {
            writer.add_deletions(deletions).map_err(on_backup_disk)?;
        }
        if let Some(count) = captured.descriptions {
            // Also if there are none.
            writer.add_descriptions(&[]).map_err(on_backup_disk)?;
            for first in (0..count).step_by(DESCRIPTIONS_PER_PART) {
                let part = first..count.min(first + DESCRIPTIONS_PER_PART);
                let part = self.descriptions.stored(part);
                writer.add_descriptions(&part).map_err(on_backup_disk)?;
                self.check_backup_is_wanted()?;
            }
        }
        Ok(())
    }

    /// Adds the notes of what the backup lacks, if there are any.
    fn add_notes(
        &self,
        writer: &mut BackupWriter,
        captured: &mut Captured,
    ) -> Result<(), EngineError> {
        if captured.gaps.is_empty() {
            return Ok(());
        }
        let generation = self.gaps.next_generation();
        let notes = gaps::fit(std::mem::take(&mut captured.gaps));
        writer
            .add_gaps(generation, &notes, captured.left_out)
            .map_err(on_backup_disk)?;
        captured.state.required = captured.state.required.with(RequiredFiles::GAPS);
        Ok(())
    }

    /// Notes what the copy of a segment lacks, and says what else it found.
    fn after_copy(
        &self,
        segment: &DiskSegment,
        copied: &CopiedSegment,
        only_once: bool,
        notes: &mut Vec<Gap>,
        findings: &mut Findings,
    ) {
        self.note_lacking(segment, &copied.lacking, notes, findings);
        if copied.has_unread_part && only_once && !findings.is_told_once {
            findings.is_told_once = true;
            warn!(
                "the disk couldn't read parts of several segments, so the backup reads parts of the others again only \
                 once, without a pause, and leaves out those that it can't read then"
            );
        }
        if !copied.is_original_usable {
            let path = segment.path();
            warn!(
                path = %path.display(),
                "a segment and the copy of its index are damaged, so its points can't be read anymore after this \
                 server stops. Don't stop it before the backup is complete"
            );
            findings.unusable.push(path.to_owned());
        }
    }

    /// Adds notes of the blocks of a segment that its copy lacks to those of the backup, unless they have them. The
    /// database notes them too, as a query does, and reads them again later. Once the backup has as many notes of
    /// blocks as it keeps, the others of the segment become one note without a block, as [`gaps::fit`] would make
    /// them, and the database doesn't note them. The blocks come in the order of the index, so that one walk through
    /// the segment finds them all.
    fn note_lacking(
        &self,
        segment: &DiskSegment,
        lacking: &[LackingBlock],
        notes: &mut Vec<Gap>,
        findings: &mut Findings,
    ) {
        let Some(&first) = lacking.first() else {
            return;
        };
        debug_assert!(lacking.is_sorted_by_key(|lacking| (lacking.series, lacking.block)));
        let noticed_ms = self.now().wall;
        let mut first_offset = None;
        let mut rest: Option<Gap> = None;
        let mut wanted = lacking.iter().peekable();
        for (position, series) in segment.series().enumerate() {
            let mut blocks = series.blocks(i64::MIN, i64::MAX).enumerate();
            while let Some(lacking) = wanted.next_if(|next| next.series == position) {
                let Some((_, block)) = blocks.find(|(at, _)| *at == lacking.block) else {
                    continue;
                };
                let offset = block.file_range().start;
                first_offset.get_or_insert(offset);
                let Some(note) = gaps::gap_of(&block, lacking.fault, noticed_ms) else {
                    continue;
                };
                if findings.notes_of_blocks >= gaps::MAX_NARROW {
                    rest = Some(match rest {
                        Some(rest) => joined(rest, &note),
                        None => Gap {
                            block: None,
                            series: None,
                            summary: None,
                            ..note
                        },
                    });
                    continue;
                }
                self.gaps.suspect(&block, lacking.fault, noticed_ms);
                if findings.noted.insert((note.segment, offset)) {
                    findings.notes_of_blocks += 1;
                    notes.push(note);
                }
            }
            if wanted.peek().is_none() {
                break;
            }
        }
        notes.extend(rest);
        warn!(
            path = %segment.path().display(),
            blocks = lacking.len(),
            first_offset,
            fault = ?first.fault,
            "blocks of a segment can't be copied, so the copy lacks them, and its notes say so"
        );
        self.report_new_gaps();
    }

    /// Waits until all logs before one have moved to segments.
    fn wait_for_segments(&self, log: u64) -> Result<(), EngineError> {
        self.wait_until_saved(
            log,
            || self.check_backup_is_wanted(),
            |failure| {
                EngineError::BackupFailed(format!(
                    "the backup was given up, because points can't be moved from memory to disk: {failure}. Until \
                     that works, only a copy of the whole data directory has everything, made while the server is \
                     stopped"
                ))
            },
        )
    }

    /// Waits until all logs before one have moved to segments, while `is_wanted` says so. Gives up with `given_up` if
    /// moving them keeps failing.
    pub(crate) fn wait_until_saved(
        &self,
        log: u64,
        is_wanted: impl Fn() -> Result<(), EngineError>,
        given_up: impl Fn(String) -> EngineError,
    ) -> Result<(), EngineError> {
        let mut failing_since = None;
        while self.lock_files().store.first_log() < log {
            is_wanted()?;
            let failure = self.lock_failures().checkpoint.clone();
            if let Some(failure) = failure {
                let attempts = self.metrics.checkpoint_failures.get();
                let (since, before) =
                    *failing_since.get_or_insert_with(|| (Instant::now(), attempts));
                if since.elapsed() >= MAX_FAILING && attempts >= before + FAILED_ATTEMPTS {
                    return Err(given_up(failure.to_string()));
                }
            } else {
                failing_since = None;
            }
            self.signals.wait_for_change(WAIT_PERIOD);
        }
        Ok(())
    }

    /// Notes everything that belongs together, while none of it can change.
    fn capture(&self, timestamp: i64) -> Result<Captured, EngineError> {
        let _same_rules = self.rules.hold();
        let files = self.settled_files()?;
        let store = &files.store;
        let rules = self.rules.get();
        let cutoffs = Cutoffs::new(
            Arc::clone(&rules),
            self.newest()
                .map_or(timestamp, |newest| newest.min(timestamp)),
        );
        // As for damaged blocks, a note of points that have all expired doesn't count, and isn't needed anymore.
        let lasts = |note: &Gap| note.block.is_some() || !cutoffs.include(note);
        let mut gaps: Vec<_> = self.gaps.notes().into_iter().filter(lasts).collect();
        // They keep their place in the database, but the backup can only have what can be read, and notes say what it
        // lacks. One whose file was deleted to make room has only points that expired.
        let mut left_out = 0_u64;
        for unusable in store
            .unusable()
            .iter()
            .filter(|segment| !segment.is_released)
        {
            let notes: Vec<_> = left_out_notes(unusable, timestamp)
                .into_iter()
                .filter(lasts)
                .collect();
            if notes.is_empty() {
                continue;
            }
            warn!(
                path = %unusable.path.display(),
                error = %unusable.error,
                "a segment can't be read, so the backup doesn't have its points, and notes say which ones they were"
            );
            left_out += 1;
            gaps.extend(notes);
        }
        let gaps = gaps::fit(gaps);
        let deletions = self.deletions();
        let descriptions = self.descriptions.len();
        let segments = store.segments().iter().map(|segment| CapturedSegment {
            file: Arc::clone(segment.file()),
            index: Arc::downgrade(segment),
        });
        let needs = |file| store.required_files().contains(file);
        let stored_rules = self.rules.to_stored(&rules.list(), rules.rollups());
        let mut captured = Captured {
            segments: segments.collect(),
            rules: (stored_rules != StoredRules::default() || needs(RequiredFiles::RULES))
                .then_some(stored_rules),
            deletions: (!deletions.is_empty() || needs(RequiredFiles::DELETIONS))
                .then(|| deletions.to_stored()),
            descriptions: (descriptions > 0 || needs(RequiredFiles::DESCRIPTIONS))
                .then_some(descriptions),
            gaps,
            left_out,
            state: BackupState {
                timestamp,
                retention_ms: rules
                    .default_retention()
                    .millis()
                    .map_or(0, std::num::NonZero::get),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                generation: store.generation(),
                first_log: store.first_log(),
                segments: store.numbers(),
                required: RequiredFiles::default(),
                rollups: store.readable_rollups(),
            },
            cutoffs,
        };
        drop(files);
        // Its manifest names all files that the backup has, even if that of the database doesn't yet.
        let files = [
            (captured.rules.is_some(), RequiredFiles::RULES, "RULES"),
            (
                captured.deletions.is_some(),
                RequiredFiles::DELETIONS,
                "DELETIONS",
            ),
            (
                captured.descriptions.is_some(),
                RequiredFiles::DESCRIPTIONS,
                "DESCRIPTIONS",
            ),
        ];
        if !captured.gaps.is_empty() {
            captured.state.required = captured.state.required.with(RequiredFiles::GAPS);
        }
        let existing = RequiredFiles::existing(&self.directory)?;
        for (_, file, name) in files.into_iter().filter(|(has_file, ..)| *has_file) {
            captured.state.required = captured.state.required.with(file);
            if !existing.contains(file) {
                warn!(
                    "{name} is missing in the data directory. The backup has it, but this server can't be started \
                     again without it"
                );
            }
        }
        Ok(captured)
    }

    fn check_backup_is_wanted(&self) -> Result<(), EngineError> {
        if self.backups.is_stopped() {
            return Err(EngineError::BackupStopped);
        }
        Ok(())
    }

    /// Returns how many bytes a backup can use, and the free space that has to be left. Not every system tells.
    fn room_for_backup(&self, directory: &Path) -> Option<(u64, u64)> {
        #[cfg(test)]
        if let Some(look) = &self.hook.backup_disk {
            let space = look();
            return Some((
                space.free_bytes,
                self.disk_limits.min_free(space.size_bytes),
            ));
        }
        let space = disk_space(directory).ok()?;
        Some((
            space.free_bytes,
            self.disk_limits.min_free(space.size_bytes),
        ))
    }

    fn check_room_for_backup(&self, directory: &Path, bytes: u64) -> Result<(), EngineError> {
        let Some((free, kept)) = self.room_for_backup(directory) else {
            return Ok(());
        };
        let usable = free.saturating_sub(kept);
        if bytes > usable {
            return Err(EngineError::BackupDiskFull(format!(
                "the backup needs {}, and {} has only {} that it can use; nothing was written. Delete old backups, or \
                 make room",
                Bytes(bytes),
                directory.display(),
                Bytes(usable)
            )));
        }
        Ok(())
    }

    /// Fails if a backup has to make way. `keeps_files` says whether the database could free space if it didn't exist.
    fn check_room_to_go_on(&self, directory: &Path, keeps_files: bool) -> Result<(), EngineError> {
        if let Some((free, kept)) = self.room_for_backup(directory)
            && free < kept
        {
            return Err(EngineError::BackupDiskFull(format!(
                "the backup was given up and removed, because {} has only {} left. Delete old backups, or make room",
                directory.display(),
                Bytes(free)
            )));
        }
        if let Some(free) = self.disk_shortage().filter(|_| keeps_files) {
            return Err(EngineError::BackupDiskFull(format!(
                "the backup was given up and removed, because the disk with the database has only {} left, and the \
                 backup kept files that can be deleted now",
                Bytes(free)
            )));
        }
        Ok(())
    }
}

/// Prevents that progress of rollups is recorded, until it is dropped.
struct NoRecords<'a>(&'a Shared);

impl<'a> NoRecords<'a> {
    fn start(shared: &'a Shared) -> Self {
        shared.lock_files().notes.is_backup_starting = true;
        Self(shared)
    }
}

impl Drop for NoRecords<'_> {
    fn drop(&mut self) {
        self.0.lock_files().notes.is_backup_starting = false;
        self.0.rollup_signals.request();
    }
}

/// Turns the error of a step that only writes to the backup into one that can't be taken for a full database.
fn on_backup_disk(error: StorageError) -> EngineError {
    let error = EngineError::from(error);
    if error.is_disk_full() {
        return EngineError::BackupDiskFull(format!(
            "the backup was given up and removed: {error}. Delete old backups, or make room"
        ));
    }
    error
}

/// Returns notes about the points of a segment that can't be read: one for each of its series if the copy of its index
/// says what they are, or else one for the whole segment. That one is for all time if nothing says when its points were,
/// as the server says while it has the segment.
pub(crate) fn left_out_notes(segment: &UnusableSegment, noticed_ms: i64) -> Vec<Gap> {
    let note = |series, start, end, points| Gap {
        segment: segment.number,
        block: None,
        fault: GapFault::Unusable,
        series,
        start,
        end,
        points,
        noticed_ms,
        summary: None,
    };
    let Some(index) = &segment.index else {
        let (start, end, points) = segment
            .times
            .map_or((i64::MIN, i64::MAX, u64::MAX), |times| {
                (times.first, times.last, times.points)
            });
        return vec![note(None, start, end, points)];
    };
    let series = index.series().filter_map(|series| {
        let (mut start, mut end, mut points) = (i64::MAX, i64::MIN, 0_u64);
        for block in series.blocks(i64::MIN, i64::MAX) {
            let stats = block.stats();
            start = start.min(stats.start);
            end = end.max(stats.end);
            points += u64::from(stats.count);
        }
        (points > 0).then(|| note(Some(series.key().clone()), start, end, points))
    });
    // So many would be joined into one anyway.
    if index.series().nth(gaps::MAX_WIDE).is_none() {
        return series.collect();
    }
    let (start, end, points) =
        series.fold((i64::MAX, i64::MIN, 0_u64), |(start, end, points), note| {
            (
                start.min(note.start),
                end.max(note.end),
                points.saturating_add(note.points),
            )
        });
    vec![note(None, start, end, points)]
}

/// Returns the name of a backup that started at some time in Unix milliseconds, such as `2026-12-14T021500Z`. The names
/// of two sort like their times.
pub(crate) fn name_at(millis: i64) -> String {
    let UtcTime {
        year,
        month,
        day,
        hour,
        minute,
        second,
    } = UtcTime::from_millis(millis);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}{minute:02}{second:02}Z")
}

#[cfg(test)]
mod tests;
