//! Moves sealed memory segments to disk in the background, then deletes the logs they came from.
//! When nothing is waiting for that, it removes expired and deleted points and merges small segments on disk into
//! larger ones. It merges earlier when their indexes take up too much memory.
//!
//! RFC 0001 and RFC 0004 describe why the order of steps loses nothing when a crash interrupts it, and
//! RFC 0008 how points expire.

use std::{
    collections::HashSet,
    io,
    ops::Range,
    path::PathBuf,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, TryLockError},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use nova_storage::{Keep as KeptPoints, Segment as DiskSegment, StorageError};
use nova_types::SeriesKey;
use tracing::{debug, warn};

use crate::{
    EngineError, Shared,
    deletions::{Deletions, Hidden},
    disk::DiskWatch,
    logs,
    memory::{self, Sealed},
    merge_policy::{Divided, FINISHED_BYTES, next_merge, next_relief},
    removal_policy::Plan,
    retention::{Cutoffs, Settling},
    rollups::{Frozen, Needs, divisions},
};

/// How long to wait before repeating a failed step. It doubles up to a maximum.
const FIRST_RETRY: Duration = if cfg!(test) {
    Duration::from_millis(10)
} else {
    Duration::from_secs(1)
};
// Tests wait for the next attempt, so it must not be far away after many failures.
pub const MAX_CHECKPOINT_RETRY: Duration = if cfg!(test) {
    Duration::from_secs(1)
} else {
    Duration::from_secs(60)
};
/// Merging can wait. On a full disk, every attempt briefly takes up space that writes need.
const MAX_MERGE_RETRY: Duration = Duration::from_secs(60 * 60);
/// After a failed merge, how long writes that find no room have to wait before one of them brings the next attempt
/// forward. It is longer if the merge took longer, so that writes don't spend most of their time on this.
const RELIEF_RETRY: Duration = if cfg!(test) {
    Duration::from_millis(5)
} else {
    Duration::from_secs(10)
};
/// How long to wait before looking again whether there is room on the disk for a merge.
const ROOM_PERIOD: Duration = if cfg!(test) {
    Duration::from_millis(5)
} else {
    Duration::from_secs(60)
};
/// Series to look up at once, so that writes don't have to wait for long.
const KEYS_PER_LOCK: usize = 4096;
/// How often to look for expired and deleted points.
const EXPIRY_PERIOD: Duration = if cfg!(test) {
    Duration::from_millis(5)
} else {
    Duration::from_secs(60)
};
/// For how long points can stay in memory if they can expire. Only points on disk are removed, and with
/// few writes, it could take forever until a segment is full.
const MAX_MEMORY_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// The same for points that a rollup has to get, because it only reads them from disk.
const MAX_ROLLUP_DELAY: Duration = Duration::from_secs(10 * 60);

/// Points between two steps at which tests interrupt an engine.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Stage {
    /// A new log exists, but the old one is still in use.
    LogCreated,
    /// A segment is written under its temporary name.
    SegmentWritten,
    /// A segment has its final name, and reads use it instead of memory.
    SegmentPublished,
    /// The manifest lists the new segments.
    ManifestCommitted,
    /// One of the logs that are no longer needed is gone.
    LogRemoved,
    /// A merged segment is partly written.
    Merging,
    /// A merged segment is written under its temporary name.
    MergeWritten,
    /// A merged segment has its final name, but is not in use.
    MergePublished,
    /// The manifest lists the merged segment instead of those it was merged from.
    MergeCommitted,
    /// Reads use the merged segment, and the files it was merged from are gone. Removing expired or deleted
    /// points goes through the same stages.
    MergedFilesRemoved,
    /// The database can't be opened anymore without its file of deletions.
    DeletionsRequired,
    /// The file of deletions has another one, but reads still show its points.
    DeletionStored,
    /// Deletions that were carried out are gone from the file.
    DeletionsRetired,
    /// Acknowledged writes are about to be synchronized.
    LogSync,
    /// Everything that a backup needs is before the active log.
    BackupCut,
    /// A backup knows which segments, rules, deletions, and descriptions it has.
    BackupCaptured,
    /// One of the segments is in the backup.
    BackupSegmentCopied,
    /// The values from some segments are in the log, but a restart would calculate them again.
    RollupWritten,
    /// The manifest says with which segments a rollup is done.
    RollupRecorded,
    /// Writes are about to be added to the log. Their series exist, but may not have any points.
    #[cfg(test)]
    Append,
    /// A series that is about to be created has no points yet.
    #[cfg(test)]
    Describe,
    /// A step starts that can use the space that is kept for it.
    #[cfg(test)]
    SpaceNeeded,
}

/// What writers and the background thread tell each other.
#[derive(Default)]
pub struct Signals {
    state: Mutex<State>,
    work: Condvar,
    progress: Condvar,
}

#[derive(Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each one is independent of the others"
)]
struct State {
    /// There are sealed segments that the thread may not have seen.
    requested: bool,
    /// The last attempt failed or the thread ended, so waiting for memory to be released could take
    /// forever.
    failing: bool,
    /// The engine is closing.
    stopping: bool,
    /// The thread has something to do, or may have. It can free memory.
    busy: bool,
    /// Merging segments can't free any more memory until something changes.
    exhausted: bool,
    /// After a failed merge, when a write that finds no room can bring the next attempt forward.
    relief_at: Option<Instant>,
    /// A write did so.
    merge_early: bool,
    /// The thread has nothing left to do, not even later.
    #[cfg(test)]
    idle: bool,
    /// Whether there is nothing to do right now.
    #[cfg(test)]
    waiting: bool,
    /// How often the thread started to look for expired points.
    #[cfg(test)]
    sweeps: u64,
}

impl Signals {
    /// Asks for sealed segments to be moved to disk.
    pub fn request(&self) {
        let mut state = self.lock();
        state.requested = true;
        state.busy = true;
        self.work.notify_all();
    }

    /// Asks for memory to be freed by merging segments, unless that was tried already. If it failed, it is tried
    /// again after a while.
    pub fn request_relief(&self) {
        let mut state = self.lock();
        if state.relief_at.is_some_and(|time| time <= Instant::now()) {
            state.relief_at = None;
            state.merge_early = true;
        } else if state.exhausted {
            return;
        }
        drop(state);
        self.request();
    }

    /// Returns whether merging can't free enough memory. This is out of date once there is more for other reasons.
    pub fn is_exhausted(&self) -> bool {
        self.lock().exhausted
    }

    /// Returns whether a write needs the next merge now, and forgets that.
    fn take_merge_early(&self) -> bool {
        std::mem::take(&mut self.lock().merge_early)
    }

    pub fn stop(&self) {
        self.lock().stopping = true;
        self.work.notify_all();
        self.progress.notify_all();
    }

    /// Waits until `is_done` returns true, which is told whether the thread has something to do. Gives up when
    /// checkpoints fail or the engine closes.
    pub fn wait_for_progress(&self, mut is_done: impl FnMut(bool) -> bool) {
        let mut state = self.lock();
        while !(state.failing || state.stopping || is_done(state.busy)) {
            state = self
                .progress
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Waits until the background thread has done something, but not longer than some time. It can also return early.
    pub fn wait_for_change(&self, time: Duration) {
        let _ = self.progress.wait_timeout(self.lock(), time);
    }

    /// Waits for some time. Returns whether the engine closes.
    pub fn wait_for_stop(&self, time: Duration) -> bool {
        let is_running = |state: &mut State| !state.stopping;
        self.work
            .wait_timeout_while(self.lock(), time, is_running)
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .stopping
    }

    fn report(&self, update: impl FnOnce(&mut State)) {
        update(&mut self.lock());
        self.progress.notify_all();
    }

    fn is_stopping(&self) -> bool {
        self.lock().stopping
    }

    /// Returns whether there were requests since the last call or wait.
    fn take_request(&self) -> bool {
        std::mem::take(&mut self.lock().requested)
    }

    /// Waits for something to do. Returns false when the engine closes.
    fn wait_for_work(&self, wait: Wait) -> bool {
        let mut state = self.lock();
        state.busy = state.requested;
        self.progress.notify_all();
        #[cfg(test)]
        {
            state.idle = matches!(wait, Wait::Request) && !state.requested;
            state.waiting = !matches!(wait, Wait::Pause(_)) && !state.requested;
        }
        let is_quiet = |state: &mut State| !state.stopping && !state.requested;
        state = match wait {
            Wait::Request => self
                .work
                .wait_while(state, is_quiet)
                .unwrap_or_else(PoisonError::into_inner),
            Wait::RequestUntil(time) => {
                let timeout = time.saturating_duration_since(Instant::now());
                self.work
                    .wait_timeout_while(state, timeout, is_quiet)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            }
            Wait::Pause(pause) => {
                self.work
                    .wait_timeout_while(state, pause, |state| !state.stopping)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            }
        };
        #[cfg(test)]
        {
            state.idle = false;
            state.waiting = false;
        }
        state.requested = false;
        state.busy = true;
        !state.stopping
    }

    /// Returns how often the background thread started to look for expired points.
    #[cfg(test)]
    pub fn sweeps(&self) -> u64 {
        self.lock().sweeps
    }

    #[cfg(test)]
    pub fn is_idle(&self) -> bool {
        let state = self.lock();
        state.idle && !state.requested
    }

    /// Returns whether there is nothing to do right now, although something may be planned for later.
    #[cfg(test)]
    pub fn is_waiting(&self) -> bool {
        let state = self.lock();
        state.waiting && !state.requested
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What the background thread waits for.
#[derive(Clone, Copy)]
enum Wait {
    /// A request.
    Request,
    /// A request, or the time to repeat something that can wait.
    RequestUntil(Instant),
    /// Some time to pass, whatever is requested.
    Pause(Duration),
}

/// How long to wait after failures in a row.
struct Retry {
    /// Not set if the last attempt succeeded.
    delay: Option<Duration>,
    max: Duration,
}

impl Retry {
    const fn up_to(max: Duration) -> Self {
        Self { delay: None, max }
    }

    fn fail(&mut self) -> Duration {
        let delay = self.delay.map_or(FIRST_RETRY, |delay| delay * 2);
        *self.delay.insert(delay.min(self.max))
    }
}

/// A merged segment that is complete, but has not replaced its inputs everywhere.
struct Merged {
    inputs: Vec<Arc<DiskSegment>>,
    /// Not set if every point of the inputs has expired or was deleted.
    segment: Option<Arc<DiskSegment>>,
    /// Points of the inputs that were left out because they expired.
    expired: u64,
    /// Points that were left out because they were deleted.
    deleted: u64,
    /// The limits that decided which ones had expired.
    cutoffs: Option<Cutoffs>,
    /// Values that can't change anymore because of that.
    frozen: Frozen,
    /// Whether the manifest lists it.
    is_live: bool,
}

/// Which points a merge can leave out.
pub struct Keep {
    /// Not set if nothing can be removed now.
    pub cutoffs: Option<Cutoffs>,
    /// The segments before the inputs.
    pub older: Vec<Arc<DiskSegment>>,
}

impl Keep {
    /// Returns which points to keep of a series. The deletions must be those from when the new segment was started.
    pub fn points(
        &self,
        key: &SeriesKey,
        inputs: &[Arc<DiskSegment>],
        deletions: &Deletions,
    ) -> KeptPoints {
        let deletions = deletions.of(key);
        let deleted = if deletions.is_empty() {
            Vec::new()
        } else {
            let ranges = |input| Hidden::on_disk(&deletions, input).into_ranges();
            inputs.iter().map(|input| ranges(input)).collect()
        };
        KeptPoints {
            from: self.from(key, inputs),
            deleted,
        }
    }

    /// Returns the first timestamp to keep of a series in some segments.
    ///
    /// An older segment may hold earlier values of its expired points, which must be removed first. See
    /// [`Plan`].
    pub fn from(&self, key: &SeriesKey, inputs: &[Arc<DiskSegment>]) -> i64 {
        let Some(cutoffs) = &self.cutoffs else {
            return i64::MIN;
        };
        let cutoffs = inputs.iter().map(|input| cutoffs.of_in(key, input));
        let cutoff = cutoffs.min().unwrap_or(i64::MIN);
        let has_expired = |segment: &Arc<DiskSegment>| {
            let series = segment.get(key);
            series.is_some_and(|series| series.blocks(i64::MIN, cutoff.saturating_sub(1)).len() > 0)
        };
        if self.older.iter().any(has_expired) {
            return i64::MIN;
        }
        cutoff
    }
}

/// A segment that was written from memory.
struct Written {
    /// Not set if every point was deleted.
    segment: Option<Arc<DiskSegment>>,
    /// The series without any points that were not deleted.
    empty: Vec<Arc<SeriesKey>>,
}

/// The background thread's state.
/// Counts what a segment that is written, or a merge, takes in memory, until it is dropped.
struct Working {
    shared: Arc<Shared>,
    bytes: usize,
}

impl Working {
    fn start(shared: &Arc<Shared>, series: usize) -> Self {
        let bytes = shared.write_memory().start_work(series);
        Self {
            shared: Arc::clone(shared),
            bytes,
        }
    }
}

impl Drop for Working {
    fn drop(&mut self) {
        self.shared.write_memory().end_work(self.bytes);
    }
}

pub struct Checkpointer {
    shared: Arc<Shared>,
    /// Segments that are complete but not yet in the manifest. Their points are still in the logs.
    uncommitted: Vec<Arc<DiskSegment>>,
    /// The first log to keep once the uncommitted segments are in the manifest.
    first_log: u64,
    /// The oldest log that was not removed yet.
    oldest_log: u64,
    merged: Option<Merged>,
    /// Segments that can't be merged because a part of them is damaged.
    damaged: HashSet<PathBuf>,
    /// Describes the damage that was found last.
    damage: Option<String>,
    checkpoint_retry: Retry,
    merge_retry: Retry,
    /// When to try merging again after a failure.
    merge_at: Option<Instant>,
    /// Whether something wasn't merged or written again, because the disk has too little space for that.
    is_waiting_for_room: bool,
    /// Whether segments were deleted since the last attempt to move points to disk.
    has_made_room: bool,
    /// Whether memory was short when the last decision about merging was made.
    was_short: bool,
    /// When to look for expired and deleted points next.
    expiry_at: Instant,
    settling: Settling,
    /// The log that takes new writes and when that was first seen, if it has points.
    memory_since: Option<(u64, Duration)>,
}

impl Checkpointer {
    /// Starts the thread. The logs before the store's first log must have been removed.
    pub fn start(shared: Arc<Shared>) -> io::Result<JoinHandle<()>> {
        let first_log = shared.lock_files().store.first_log();
        let settling = Settling::start(shared.rules.get(), shared.now());
        // There can be segments to merge already.
        shared.signals.request();
        let checkpointer = Self {
            shared,
            uncommitted: Vec::new(),
            first_log,
            oldest_log: first_log,
            merged: None,
            damaged: HashSet::new(),
            damage: None,
            checkpoint_retry: Retry::up_to(MAX_CHECKPOINT_RETRY),
            merge_retry: Retry::up_to(MAX_MERGE_RETRY),
            merge_at: None,
            is_waiting_for_room: false,
            has_made_room: false,
            was_short: false,
            expiry_at: Instant::now(),
            settling,
            memory_since: None,
        };
        thread::Builder::new()
            .name("nova-checkpoint".into())
            .spawn(move || checkpointer.run())
    }

    fn run(mut self) {
        let shared = Arc::clone(&self.shared);
        // Also when a panic ends the thread, so that no write waits for it forever.
        let _stopped = ReportStopped(&shared.signals);
        while shared.signals.wait_for_work(self.next_wait()) {
            let is_early = shared.signals.take_merge_early();
            let is_merge_due = is_early || self.merge_at.is_none_or(|time| time <= Instant::now());
            self.try_checkpoint();
            self.keep_reserve();
            self.was_short = shared.read_memory().is_short();
            // Also after a failure. Deleting expired segments can make the room that was missing.
            if is_merge_due {
                self.try_merge();
            }
            if self.is_failing() && self.has_made_room && self.try_checkpoint() {
                // Nothing could be merged before that, and writes may need it.
                shared.signals.request();
            }
            let is_exhausted = self.was_short;
            shared
                .signals
                .report(|state| state.exhausted = is_exhausted);
        }
    }

    fn next_wait(&self) -> Wait {
        if let Some(pause) = self.checkpoint_retry.delay {
            return Wait::Pause(pause);
        }
        let expiry_at = self.can_remove_points().then_some(self.expiry_at);
        // After a failure, looking for points to remove has to wait as well.
        let next = self.merge_at.or(expiry_at);
        next.map_or(Wait::Request, Wait::RequestUntil)
    }

    /// Returns whether the last attempt to move points to disk failed. Nothing but a short deletion may then
    /// delay the next one, because writes can be refused until it succeeds.
    const fn is_failing(&self) -> bool {
        self.checkpoint_retry.delay.is_some()
    }

    /// Returns whether some points can expire, or were deleted.
    fn can_remove_points(&self) -> bool {
        let rules = self.shared.rules.get();
        rules.can_expire() || !rules.rollups().is_empty() || !self.shared.deletions().is_empty()
    }

    /// Moves sealed segments to disk. Returns whether that succeeded.
    fn try_checkpoint(&mut self) -> bool {
        self.has_made_room = false;
        let result = self.checkpoint();
        if let Err(error) = &result {
            let retry = self.checkpoint_retry.fail();
            self.shared.metrics.checkpoint_failures.increment();
            warn!(
                %error,
                ?retry,
                see = "docs/guides/problems/checkpoint-failed.md",
                "failed to move points from memory to disk"
            );
        } else {
            self.checkpoint_retry.delay = None;
        }
        self.shared.lock_failures().checkpoint = result.as_ref().err().map(ToString::to_string);
        self.shared
            .signals
            .report(|state| state.failing = result.is_err());
        result.is_ok()
    }

    /// Removes expired and deleted points, and merges segments until there are few enough. A failure never affects
    /// writes. While points can't be moved to disk, this only deletes whole segments.
    fn try_merge(&mut self) {
        self.is_waiting_for_room = false;
        let started = Instant::now();
        // An earlier attempt may have stopped before this.
        let result = self.use_merged().and_then(|()| self.merge_segments());
        let mut relief_at = None;
        if let Err(error) = result {
            let retry = self.merge_retry.fail();
            relief_at = Some(Instant::now() + started.elapsed().max(RELIEF_RETRY));
            self.shared.metrics.merge_failures.increment();
            self.shared.lock_failures().merge = Some(error.to_string());
            warn!(
                %error,
                ?retry,
                see = "docs/guides/problems/merge-failed.md",
                "failed to merge segments or to remove points"
            );
            self.merge_at = Some(Instant::now() + retry);
        } else if !self.is_failing() {
            self.shared.lock_failures().merge.clone_from(&self.damage);
            self.merge_retry.delay = None;
            let is_waiting = self.is_waiting_for_room;
            self.merge_at = is_waiting.then(|| Instant::now() + ROOM_PERIOD);
        }
        self.shared.lock_failures().is_waiting_for_room = self.is_waiting_for_room;
        self.shared
            .signals
            .report(|state| state.relief_at = relief_at);
    }

    /// Keeps space for this thread while the disk still has some. If that fails, it is tried again when there
    /// is something else to do.
    fn keep_reserve(&mut self) {
        let shared = Arc::clone(&self.shared);
        let bytes = shared.disk.as_ref().and_then(DiskWatch::reserve_bytes);
        let Some(bytes) = bytes.filter(|_| !self.is_failing() && !shared.reserve.exists()) else {
            return;
        };
        if let Err(error) = shared.reserve.fill(bytes, || self.let_checkpoint_run()) {
            debug!(%error, "failed to keep space on the disk for later");
        }
    }

    /// Returns whether the disk has room for a segment made from others, of which a number of bytes isn't written yet.
    fn has_room_for(&mut self, inputs: &[Arc<DiskSegment>], bytes: u64) -> bool {
        // Only one is written again alone, and only to remove points from it.
        let frees_space = inputs.len() == 1;
        let has_room = self.shared.has_room_for_file(bytes, frees_space);
        self.is_waiting_for_room |= !has_room;
        has_room
    }

    /// Moves every sealed segment to disk, oldest first.
    fn checkpoint(&mut self) -> Result<(), EngineError> {
        // An earlier attempt may have stopped between these steps.
        self.commit()?;
        loop {
            let Some(sealed) = self.shared.read_memory().oldest_sealed() else {
                return Ok(());
            };
            let Some(Written { segment, empty }) = self.write_segment(&sealed)? else {
                return Ok(());
            };
            if let Some(segment) = &segment {
                let notes = &mut self.shared.lock_files().notes;
                notes.add(segment, sealed.closed);
            }
            self.uncommitted.extend(segment.clone());
            // The points can leave memory before the commit, because the logs still have them.
            self.shared.write_memory().release_oldest(segment);
            self.shared.signals.report(|_| ());
            let empty: Vec<_> = empty.iter().map(AsRef::as_ref).collect();
            for keys in empty.chunks(KEYS_PER_LOCK) {
                let removed = self.remove_series_without_points(keys);
                self.shared.metrics.deleted_series.add(removed);
            }
            if let Some(next_log) = sealed.next_log {
                self.first_log = next_log;
            }
            self.shared.reach(Stage::SegmentPublished)?;
            self.commit()?;
        }
    }

    /// Writes a segment without the points that were deleted from it, or returns `None` if the engine closes in the
    /// meantime.
    fn write_segment(&self, sealed: &Sealed) -> Result<Option<Written>, EngineError> {
        self.shared
            .with_reserve(|| self.try_to_write_segment(sealed))
    }

    fn try_to_write_segment(&self, sealed: &Sealed) -> Result<Option<Written>, EngineError> {
        let mut result = Written {
            segment: None,
            empty: Vec::new(),
        };
        if sealed.segment.is_empty() {
            return Ok(Some(result));
        }
        let started = Instant::now();
        let waited = started.duration_since(sealed.since);
        let segment = &sealed.segment;
        let ids: Vec<_> = segment.series().collect();
        let _working = Working::start(&self.shared, ids.len());
        let mut series = Vec::with_capacity(ids.len());
        for ids in ids.chunks(KEYS_PER_LOCK) {
            let memory = self.shared.read_memory();
            series.extend(ids.iter().map(|&id| {
                let key = memory.index.shared_key(id);
                (key.expect("a series with points is never removed"), id)
            }));
        }
        series.sort_unstable();

        let (mut writer, deletions) = {
            let mut files = self.shared.lock_files();
            let writer = files.store.create_segment()?;
            // Later deletions know that this segment needs them.
            (writer, self.shared.deletions())
        };
        let (mut kept, mut deleted) = (0, 0);
        let mut points = Vec::new();
        for (key, id) in series {
            if self.shared.signals.is_stopping() {
                return Ok(None);
            }
            points.clear();
            segment.read(id, i64::MIN, i64::MAX, &mut points);
            memory::merge(&mut points);
            let hidden = Hidden::in_memory(&deletions.of(&key), segment.log());
            if !hidden.is_empty() {
                let before = points.len();
                points.retain(|point| !hidden.contains(point.timestamp));
                deleted += before - points.len();
            }
            if points.is_empty() {
                result.empty.push(key);
                continue;
            }
            kept += points.len();
            writer.add_series(&key, points.drain(..))?;
        }
        let metrics = &self.shared.metrics;
        if kept == 0 {
            metrics.deleted_points.add(deleted as u64);
            return Ok(Some(result));
        }
        self.shared.reach(Stage::SegmentWritten)?;
        let written = writer.finish()?;
        // Not before, since the next attempt leaves the same points out again.
        metrics.deleted_points.add(deleted as u64);
        let took = started.elapsed();
        metrics.checkpoint_wait_seconds.record(waited);
        metrics.checkpoint_seconds.record(took);
        metrics.checkpoint_bytes.add(written.file_bytes());
        debug!(
            path = %written.path().display(),
            points = written.points(),
            bytes = written.file_bytes(),
            ?waited,
            ?took,
            "wrote a segment"
        );
        result.segment = Some(Arc::new(written));
        Ok(Some(result))
    }

    /// Makes complete segments live, then removes the logs they replace.
    fn commit(&mut self) -> Result<(), EngineError> {
        let mut first_log = self.shared.lock_files().store.first_log();
        if self.first_log > first_log {
            let mut files = self.shared.settled_files()?;
            let (segments, next_log) = (&self.uncommitted, self.first_log);
            let commit = || Ok(files.store.commit(segments, next_log)?);
            self.shared.with_reserve(commit)?;
            first_log = next_log;
            drop(files);
            self.uncommitted.clear();
            self.shared.rollup_signals.request();
            self.shared.reach(Stage::ManifestCommitted)?;
        }
        while self.oldest_log < first_log {
            let remove = || logs::remove(&self.shared.directory, self.oldest_log);
            self.shared.with_reserve(|| Ok(remove()?))?;
            self.oldest_log += 1;
            self.shared.reach(Stage::LogRemoved)?;
        }
        Ok(())
    }

    /// Returns which points can be removed now. Reads already leave out more than these.
    ///
    /// A clock that is wrong would expire everything. So there are none while the clock or the rules were
    /// changed recently, and time is never later than the newest point.
    fn removable(&mut self) -> Option<Cutoffs> {
        let rules = self.shared.rules.get();
        let now = self.shared.now();
        let settled = self.settling.check(&rules, now);
        if settled < self.shared.expiry_delay || !rules.can_expire() {
            return None;
        }
        let newest = self.shared.newest()?;
        Some(Cutoffs::new(rules, now.wall.min(newest)))
    }

    /// Does the same, and includes what rollups still need.
    fn removable_with_needs(&mut self) -> Option<Cutoffs> {
        let cutoffs = self.removable()?;
        if cutoffs.rollups().is_empty() {
            return Some(cutoffs);
        }
        let files = self.shared.lock_files();
        let (segments, rollups) = (files.store.numbers(), files.store.rollups());
        let needs = Needs::new(segments, rollups, &self.shared.deletions());
        Some(cutoffs.with_needs(needs))
    }

    /// Removes segments that only have points which expired or were deleted.
    fn remove_whole(
        &mut self,
        plan: &Plan,
        segments: &[Arc<DiskSegment>],
        whole: &[usize],
    ) -> Result<(), EngineError> {
        let inputs: Vec<_> = whole
            .iter()
            .map(|&position| Arc::clone(&segments[position]))
            .collect();
        let points = inputs.iter().map(|segment| plan.points(segment));
        let (expired, deleted): (Vec<_>, Vec<_>) = points.unzip();
        let mut frozen = Frozen::default();
        for (cutoffs, input) in plan
            .cutoffs()
            .into_iter()
            .flat_map(|cutoffs| inputs.iter().map(move |input| (cutoffs, input)))
        {
            frozen.add(cutoffs.rollups(), input, |key| cutoffs.of_in(key, input));
        }
        self.merged = Some(Merged {
            expired: expired.into_iter().sum(),
            deleted: deleted.into_iter().sum(),
            inputs,
            segment: None,
            cutoffs: plan.cutoffs().cloned(),
            frozen,
            is_live: false,
        });
        self.use_merged()
    }

    /// Removes expired and deleted points from the segments on disk, as long as that is worthwhile.
    fn remove_points(&mut self) -> Result<(), EngineError> {
        if Instant::now() < self.expiry_at || !self.can_remove_points() {
            return Ok(());
        }
        self.expiry_at = Instant::now() + EXPIRY_PERIOD;
        #[cfg(test)]
        {
            if let Some(period) = self.shared.hook.removal_period {
                self.expiry_at = Instant::now() + period;
            }
            self.shared.signals.report(|state| state.sweeps += 1);
        }
        self.seal_old_points();
        let (cutoffs, deletions) = (self.removable_with_needs(), self.shared.deletions());
        if cutoffs.is_none() && deletions.is_empty() {
            return Ok(());
        }
        let now = self.shared.now().wall;
        let mut plan = Plan::new(cutoffs, deletions, now);
        // One that can't be written again must not keep others from being deleted.
        let mut blocked = self.damaged.clone();
        let mut first_error = None;
        // Until the rules or the clock change. Without limits, only deleted points are removed.
        while plan.cutoffs().is_none() || self.is_current(plan.cutoffs()) {
            let segments = {
                let files = self.shared.lock_files();
                plan.set_busy(files.notes.in_round().clone());
                files.store.segments().to_vec()
            };
            for segment in &segments {
                if plan.measure(segment) && !self.let_checkpoint_run() {
                    // The next attempt goes on at once.
                    self.expiry_at = Instant::now();
                    return Ok(());
                }
            }
            let whole = plan.whole(&segments);
            if !whole.is_empty() {
                self.remove_whole(&plan, &segments, &whole)?;
                continue;
            }
            if self.is_failing() {
                break;
            }
            let (position, older) = if let Some(position) = plan.next_deletion(&segments, &blocked)
            {
                // Expired points are left out too where the older ones allow it.
                (position, segments[..position].to_vec())
            } else if let Some(position) = plan.next_rewrite(&segments, &blocked) {
                // None of them is in the way, which is how this one was chosen.
                (position, Vec::new())
            } else {
                let mut files = self.shared.lock_files();
                // Others can have become part of the database while the checkpoint ran. They belong to the first log
                // as it is now, and a deletion that applies to one of them isn't finished.
                let segments = files.store.segments().to_vec();
                let finished = plan.finished_deletions(&segments, files.store.first_log());
                if !finished.is_empty() {
                    self.shared.retire_deletions(&mut files, &finished)?;
                }
                break;
            };
            let input = Arc::clone(&segments[position]);
            let path = input.path().to_owned();
            if !self.has_room_for(std::slice::from_ref(&input), input.file_bytes()) {
                // A smaller one may fit.
                blocked.insert(path);
                continue;
            }
            let keep = Keep {
                cutoffs: plan.cutoffs().cloned(),
                older,
            };
            match self.merge_or_skip(vec![input], &keep) {
                Ok(true) => blocked.extend(self.damaged.iter().cloned()),
                Ok(false) => {
                    self.expiry_at = Instant::now();
                    return Ok(());
                }
                // What was written has to be used or given up first.
                Err(error) if self.merged.is_some() => return Err(error),
                Err(error) => {
                    blocked.insert(path);
                    first_error.get_or_insert(error);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Returns whether everything that has expired according to some limits can still be removed.
    fn is_current(&mut self, cutoffs: Option<&Cutoffs>) -> bool {
        let now = self.removable();
        now.zip(cutoffs)
            .is_some_and(|(now, earlier)| now.confirm(earlier))
    }

    /// Moves points to disk if writes may be waiting for that. Returns false if the caller has to stop,
    /// because that failed or the engine closes. After a failure, this doesn't try again.
    fn let_checkpoint_run(&mut self) -> bool {
        let signals = &self.shared.signals;
        !signals.is_stopping()
            && (self.is_failing() || !signals.take_request() || self.try_checkpoint())
    }

    /// Moves points to disk that have been in memory for long.
    fn seal_old_points(&mut self) {
        // A write that holds the lock may be waiting for this thread. The next attempt is soon enough.
        let mut log = match self.shared.log.try_lock() {
            Ok(log) => log,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => return,
        };
        if self.shared.read_memory().active().is_empty() {
            self.memory_since = None;
            return;
        }
        let now = self.shared.now().steady;
        match self.memory_since {
            Some((number, since)) if number == log.number => {
                let age = now.saturating_sub(since);
                let rules = self.shared.rules.get();
                let is_old = age >= MAX_MEMORY_AGE && rules.can_expire();
                let mut rollups = rules.rollups().active();
                if is_old
                    || (age >= MAX_ROLLUP_DELAY
                        && rollups.any(|rule| self.shared.has_points_in_memory(rule)))
                {
                    self.shared.replace_log(&mut log);
                }
            }
            _ => self.memory_since = Some((log.number, now)),
        }
    }

    fn merge_segments(&mut self) -> Result<(), EngineError> {
        let mut removed = Ok(());
        loop {
            // Here, so that it has its turn even if there is always something to merge. If it fails,
            // merging may still work.
            if let Err(error) = self.remove_points() {
                if self.merged.is_some() {
                    return Err(error);
                }
                removed = Err(error);
            }
            self.keep_reserve();
            let (segments, places, in_round) = {
                let files = self.shared.lock_files();
                let in_round = files.notes.in_round().clone();
                (
                    files.store.segments().to_vec(),
                    divisions(&files.store),
                    in_round,
                )
            };
            let sizes = segments.iter().map(|segment| {
                let path = segment.path();
                // This keeps it and the segments on either side of it apart.
                if self.damaged.contains(path) || in_round.contains(path) {
                    FINISHED_BYTES
                } else {
                    segment.file_bytes()
                }
            });
            let divided = Divided::new(&sizes.collect::<Vec<_>>(), &places);
            let next = self
                .next_relief(&segments, &divided)
                .or_else(|| next_merge(&divided.sizes));
            let next = next.and_then(|range| divided.segments(&range));
            let inputs = next.clone().map(|range| segments[range].to_vec());
            let is_possible = |inputs: &Vec<Arc<DiskSegment>>| {
                let bytes = inputs.iter().map(|segment| segment.file_bytes()).sum();
                !self.is_failing() && self.has_room_for(inputs, bytes)
            };
            let Some((range, inputs)) = next.zip(inputs.filter(is_possible)) else {
                if removed.is_err() {
                    // The next attempt after a failure includes this.
                    self.expiry_at = Instant::now();
                }
                return removed;
            };
            let keep = Keep {
                cutoffs: self.removable_with_needs(),
                older: segments[..range.start].to_vec(),
            };
            if !self.merge_or_skip(inputs, &keep)? {
                return Ok(());
            }
        }
    }

    /// Returns the positions of sizes whose segments have indexes that take up memory that writes may need soon.
    fn next_relief(
        &mut self,
        segments: &[Arc<DiskSegment>],
        divided: &Divided,
    ) -> Option<Range<usize>> {
        let memory = self.shared.read_memory();
        self.was_short = memory.is_short();
        let least = memory.least_relief();
        drop(memory);
        if !self.was_short {
            return None;
        }
        let pairs = divided.neighbors().zip(divided.sizes.windows(2));
        let freed: Vec<_> = pairs
            .map(|(pair, sizes)| {
                let can_merge = sizes.iter().all(|&size| size < FINISHED_BYTES);
                let pair = pair.filter(|_| can_merge && !self.shared.signals.is_stopping());
                pair.map_or(0, |(one, other)| {
                    bytes_saved_by_merging(&segments[one], &segments[other])
                })
            })
            .collect();
        next_relief(&divided.sizes, &freed, least)
    }

    /// Lets a merged segment replace its inputs, or remembers that one of them is damaged. Returns false
    /// if something else is more important. It ends with another call of [`Checkpointer::try_merge`].
    fn merge_or_skip(
        &mut self,
        inputs: Vec<Arc<DiskSegment>>,
        keep: &Keep,
    ) -> Result<bool, EngineError> {
        let merged = self.merge(inputs, keep);
        if !matches!(merged, Ok(Some(_))) {
            self.shared.lock_files().notes.start_merge(&[]);
        }
        match merged {
            Ok(None) => Ok(false),
            Ok(merged) => {
                self.merged = merged;
                self.shared.reach(Stage::MergePublished)?;
                self.use_merged()?;
                Ok(true)
            }
            Err(EngineError::Storage(StorageError::DamagedBlock(damage))) => {
                warn!(%damage, see = "docs/guides/problems/merge-failed.md", "a segment cannot be merged");
                self.shared.metrics.merge_failures.increment();
                self.damage = Some(damage.to_string());
                self.damaged.insert(damage.path);
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }

    /// Writes the points of several segments to a new one. Gives up and returns `None` if the engine closes, if
    /// points cannot be moved from memory to disk in the meantime, or if the disk fills up.
    fn merge(
        &mut self,
        inputs: Vec<Arc<DiskSegment>>,
        keep: &Keep,
    ) -> Result<Option<Merged>, EngineError> {
        let started = Instant::now();
        let series = inputs.iter().map(|input| input.series().len()).sum();
        let _working = Working::start(&self.shared, series);
        let (mut merge, deletions) = {
            let mut files = self.shared.lock_files();
            if !files.notes.allow_merge(&files.store, &inputs) {
                // A round of a rollup has started in the meantime. The next attempt considers that.
                self.shared.signals.request();
                return Ok(None);
            }
            files.notes.start_merge(&inputs);
            let merge = files.store.start_merge(&inputs)?;
            // Later deletions know that the new segment needs them.
            (merge, self.shared.deletions())
        };
        while merge.step(|key| keep.points(key, &inputs, &deletions))? {
            self.shared.reach(Stage::Merging)?;
            // The new segments follow all inputs, so the merge can go on afterwards.
            if !self.let_checkpoint_run() || !self.has_room_for(&inputs, 0) {
                return Ok(None);
            }
        }
        self.shared.reach(Stage::MergeWritten)?;
        let (expired, deleted) = (merge.expired(), merge.deleted());
        let segment = merge.finish()?;
        let mut frozen = Frozen::default();
        if let Some(cutoffs) = keep.cutoffs.as_ref().filter(|_| expired > 0) {
            for input in &inputs {
                frozen.add(cutoffs.rollups(), input, |key| keep.from(key, &inputs));
            }
        }
        let metrics = &self.shared.metrics;
        let took = started.elapsed();
        metrics.merge_seconds.record(took);
        if let Some(segment) = &segment {
            metrics.merge_bytes.add(segment.file_bytes());
            debug!(
                path = %segment.path().display(),
                points = segment.points(),
                bytes = segment.file_bytes(),
                expired,
                deleted,
                inputs = inputs.len(),
                ?took,
                "merged segments"
            );
        }
        Ok(Some(Merged {
            inputs,
            segment: segment.map(Arc::new),
            expired,
            deleted,
            cutoffs: keep.cutoffs.clone(),
            frozen,
            is_live: false,
        }))
    }

    /// Lets the merged segment, if there is one, replace its inputs. Then removes the series from the index
    /// that have no points left.
    ///
    /// If points were left out that may be needed now, because the rules or the clock were changed, it is
    /// given up instead.
    fn use_merged(&mut self) -> Result<(), EngineError> {
        let Some(mut merged) = self.merged.take() else {
            return Ok(());
        };
        if !merged.is_live {
            match self.make_live(&merged) {
                Ok(true) => merged.is_live = true,
                Ok(false) => {
                    self.shared.lock_files().notes.start_merge(&[]);
                    return Ok(());
                }
                Err(error) => {
                    self.merged = Some(merged);
                    return Err(error);
                }
            }
            self.shared.metrics.expired_points.add(merged.expired);
            self.shared.metrics.deleted_points.add(merged.deleted);
            if let Err(error) = self.shared.reach(Stage::MergeCommitted) {
                self.merged = Some(merged);
                return Err(error.into());
            }
        }
        self.has_made_room |= merged.segment.is_none();
        self.shared.lock_files().notes.start_merge(&[]);
        self.shared
            .write_memory()
            .replace_disk_segments(&merged.inputs, merged.segment.clone());
        // Writes may wait for the memory that this freed.
        self.shared.signals.report(|_| ());
        if merged.expired > 0 || merged.deleted > 0 {
            self.remove_unused_series(&merged);
        }
        // The inputs' files are removed here, or by the last read that still uses them.
        drop(merged);
        self.shared.reach(Stage::MergedFilesRemoved)?;
        Ok(())
    }

    /// Changes the manifest. Returns false if that isn't right anymore.
    fn make_live(&mut self, merged: &Merged) -> Result<bool, EngineError> {
        let shared = Arc::clone(&self.shared);
        if merged.expired > 0 {
            // Whoever changes a rule now waits for this. Once they know that it changed, nothing is
            // removed that it keeps.
            let _unchanged = shared.rules.hold();
            if self.is_current(merged.cutoffs.as_ref()) {
                let replaced = self.replace_inputs(merged);
                if let Ok(false) = replaced {
                    return Ok(false);
                }
                if replaced.is_err() {
                    // The new manifest can be in place although it isn't certain to stay. If the process
                    // ended before the next attempt, a longer limit would come too late. If this fails
                    // too, the next attempt repeats it.
                    let _ = shared.with_reserve(|| Ok(shared.lock_files().store.abandon(None)?));
                }
                return replaced;
            }
            debug!("gave up removing points because the rules or the clock were changed");
            let abandon = || Ok(shared.lock_files().store.abandon(merged.segment.as_ref())?);
            shared.with_reserve(abandon)?;
            return Ok(false);
        }
        self.replace_inputs(merged)
    }

    /// Returns false if a rollup needs the inputs as they are, or more of their points than before.
    fn replace_inputs(&self, merged: &Merged) -> Result<bool, EngineError> {
        let mut files = self.shared.settled_files()?;
        let files = &mut *files;
        let needs = merged.cutoffs.as_ref().and_then(Cutoffs::needs);
        let is_needed = needs.is_some_and(|needs| !needs.include(&self.shared.deletions()));
        let inputs = merged.inputs.iter();
        let is_busy = inputs
            .clone()
            .any(|input| files.notes.in_round().contains(input.path()));
        if is_busy || (is_needed && merged.expired > 0) {
            debug!("gave up replacing segments because a rollup needs them");
            let abandon = || Ok(files.store.abandon(merged.segment.as_ref())?);
            self.shared.with_reserve(abandon)?;
            return Ok(false);
        }
        // Nobody can delete anything in between, so the same change of the manifest records this.
        for (number, frozen) in merged.frozen.iter() {
            files.store.note_rollup_times(number, i64::MIN, frozen)?;
        }
        self.shared.with_reserve(|| {
            match &merged.segment {
                Some(segment) => files.store.replace(&merged.inputs, segment)?,
                None => files.store.remove(&merged.inputs)?,
            }
            Ok(())
        })?;
        files
            .notes
            .replace(&merged.inputs, merged.segment.as_deref());
        Ok(true)
    }

    /// Removes those series of replaced segments from the index that have no points anymore.
    fn remove_unused_series(&mut self, merged: &Merged) {
        let series = merged.inputs.iter().flat_map(|segment| segment.series());
        let mut keys: Vec<_> = series.map(|series| series.key()).collect();
        keys.sort_unstable();
        keys.dedup();
        for keys in keys.chunks(KEYS_PER_LOCK) {
            if !self.let_checkpoint_run() && self.shared.signals.is_stopping() {
                // They are missing anyway when the database is opened again.
                return;
            }
            let removed = self.remove_series_without_points(keys);
            let metrics = &self.shared.metrics;
            if merged.deleted > 0 {
                metrics.deleted_series.add(removed);
            } else {
                metrics.expired_series.add(removed);
            }
        }
    }

    /// Removes those of some series from the index that have no points. Returns how many there were.
    fn remove_series_without_points(&self, keys: &[&SeriesKey]) -> u64 {
        // Including segments that aren't in the manifest yet. Only this thread moves points to disk,
        // so there can't be any new ones until they are removed.
        let disk = self.shared.read_memory().disk();
        let is_on_disk = |key| disk.iter().any(|segment| segment.get(key).is_some());
        let unused: Vec<_> = keys
            .iter()
            .copied()
            .filter(|key| !is_on_disk(key))
            .collect();
        self.shared.write_memory().remove_unused(&unused)
    }
}

/// Estimates how much less memory the indexes of two segments take once they are merged.
fn bytes_saved_by_merging(one: &DiskSegment, other: &DiskSegment) -> usize {
    let mut others = other.series().peekable();
    let mut bytes = 0;
    for series in one.series() {
        while others.next_if(|other| other.key() < series.key()).is_some() {}
        if let Some(other) = others.next_if(|other| other.key() == series.key()) {
            bytes += series.bytes_saved_by_merging(&other);
        }
    }
    bytes
}

struct ReportStopped<'a>(&'a Signals);

impl Drop for ReportStopped<'_> {
    fn drop(&mut self) {
        self.0.report(|state| state.failing = true);
    }
}

#[cfg(test)]
mod relief_tests;

#[cfg(test)]
pub mod tests {
    use std::{
        collections::{BTreeMap, HashSet},
        fs,
        hash::Hash,
        io::Error,
        path::{Path, PathBuf},
        sync::{Arc, Mutex, mpsc},
        thread,
        time::{Duration, Instant, SystemTime},
    };

    use nova_types::{Point, SeriesKey};
    use proptest::prelude::*;
    use tempfile::{TempDir, tempdir};

    use super::{DiskSegment, Stage};
    use crate::{
        Engine, EngineError, EngineLimits, Hook, MemoryLimits, PreparedWrite, inspect_logs, logs,
        repair_logs, retention::tests::wait_until,
    };

    const STAGES: [Stage; 10] = [
        Stage::LogCreated,
        Stage::SegmentWritten,
        Stage::SegmentPublished,
        Stage::ManifestCommitted,
        Stage::LogRemoved,
        Stage::Merging,
        Stage::MergeWritten,
        Stage::MergePublished,
        Stage::MergeCommitted,
        Stage::MergedFilesRemoved,
    ];
    const SERIES: [&str; 3] = ["cpu", "mem.used", r#"cpu{host="web 1"}"#];

    /// What an ordered map per series would hold.
    type Model = BTreeMap<(usize, i64), f64>;
    type Operation = Vec<(usize, i64, f64)>;

    fn series(index: usize) -> SeriesKey {
        SERIES[index].parse().unwrap()
    }

    pub fn limits(segment_points: usize) -> EngineLimits {
        EngineLimits {
            memory: MemoryLimits {
                segment_points,
                ..MemoryLimits::default()
            },
            ..EngineLimits::default()
        }
    }

    /// Flips a bit in one block of the first series of a segment. The format says where the block is, so a
    /// test never damages something else by mistake.
    pub fn damage_block(path: &Path, block: usize) {
        let segment = DiskSegment::open(path).unwrap();
        let series = segment.series().next().unwrap();
        let found = series.blocks(i64::MIN, i64::MAX).nth(block).unwrap();
        let position = usize::try_from(found.file_range().start).unwrap();
        let mut bytes = fs::read(path).unwrap();
        bytes[position] ^= 1;
        fs::write(path, bytes).unwrap();
    }

    pub fn hook(call: impl Fn(Stage) -> std::io::Result<()> + Send + Sync + 'static) -> Hook {
        Hook {
            call: Some(Box::new(call)),
            ..Hook::default()
        }
    }

    fn apply(engine: &Engine, model: &mut Model, operation: &Operation) {
        for &(index, timestamp, value) in operation {
            model.insert((index, timestamp), value);
        }
        let records = operation
            .iter()
            .map(|&(index, timestamp, value)| (series(index), Point::new(timestamp, value)));
        engine.write_batch(records).unwrap();
    }

    fn check(engine: &Engine, model: &Model, context: &str) {
        for (index, name) in SERIES.iter().enumerate() {
            for (start, end) in [(i64::MIN, i64::MAX), (3, 12), (7, 7)] {
                let expected: Vec<_> = model
                    .range((index, start)..=(index, end))
                    .map(|(&(_, timestamp), &value)| Point::new(timestamp, value))
                    .collect();
                let found = engine.range(&series(index), start, end).unwrap();
                assert_eq!(found, expected, "{context}: {name} {start}..{end}");
            }
        }
    }

    /// The memory for keys is only counted in the index of all series, so no segment may have a copy.
    pub fn assert_keys_are_shared(engine: &Engine) {
        let memory = engine.shared.read_memory();
        for segment in memory.disk().iter() {
            for series in segment.series() {
                let id = memory.index.id(series.key());
                let key = id.and_then(|id| memory.index.shared_key(id)).unwrap();
                assert!(Arc::ptr_eq(&key, series.shared_key()), "{key}");
            }
        }
    }

    /// Waits until the background thread has nothing left to do. Only the active log is left then, next
    /// to the marker for log 0.
    pub fn wait_until_idle(engine: &Engine) {
        let directory = &engine.shared.directory;
        wait_until("the background thread", || engine.shared.signals.is_idle());
        let active = engine.shared.lock_log().number;
        assert!(engine.shared.read_memory().oldest_sealed().is_none());
        assert!((1..active).all(|number| !logs::path(directory, number).exists()));
        assert!(active == 0 || nova_storage::Wal::is_moved(logs::path(directory, 0)).unwrap());
        let segments = engine.shared.read_memory().disk();
        let files = list_files(&directory.join("segments")).unwrap();
        assert_eq!(files.len(), segments.len() + 1, "{files:?}");
        assert_keys_are_shared(engine);
    }

    /// Every file below a directory, with what changes when it is written.
    fn list_files(directory: &Path) -> std::io::Result<BTreeMap<PathBuf, (u64, SystemTime)>> {
        let mut files = BTreeMap::new();
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let metadata = entry.metadata()?;
            if metadata.is_dir() {
                files.append(&mut list_files(&entry.path())?);
            } else {
                files.insert(entry.path(), (metadata.len(), metadata.modified()?));
            }
        }
        Ok(files)
    }

    /// Returns whether the long versions of the tests of crashes and power loss run, as the scheduled checks do with
    /// `NOVA_LONG_TESTS` set. Otherwise they check one state of each kind, which takes seconds.
    pub fn is_long() -> bool {
        std::env::var_os("NOVA_LONG_TESTS").is_some()
    }

    /// Returns whether to check a state of some kind: always in a long run, and otherwise only the first of each kind.
    pub fn keeps<K: Eq + Hash>(seen: &mut HashSet<K>, kind: K) -> bool {
        is_long() || seen.insert(kind)
    }

    /// Copies a data directory as it is at one moment, even if another thread is changing it.
    pub fn copy_at_one_moment(from: &Path) -> TempDir {
        let copy = (0..1_000).find_map(|_| {
            let copy = tempdir().unwrap();
            fs::create_dir(copy.path().join("segments")).unwrap();
            let attempt = list_files(from).and_then(|files| {
                for path in files.keys() {
                    fs::copy(path, copy.path().join(path.strip_prefix(from).unwrap()))?;
                }
                Ok(files == list_files(from)?)
            });
            // A file that disappears during the attempt is an error, and also leads to another.
            matches!(attempt, Ok(true)).then_some(copy)
        });
        copy.expect("the directory never stopped changing")
    }

    /// Lets warnings be formatted from now on, in every thread, and prints nothing. Otherwise, no test would run the
    /// code that describes a failure.
    pub fn format_warnings() {
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_writer(std::io::sink);
        // Another test may have done this already.
        let _ = subscriber.try_init();
    }

    /// A copy of a data directory as a crash at some stage would leave it.
    struct Image {
        stage: Stage,
        operation: usize,
        directory: TempDir,
    }

    /// Operations with overwrites, late points, and several series, enough for several segments and for
    /// merging them.
    fn operations() -> Vec<Operation> {
        vec![
            vec![(0, 1, 1.0), (1, 5, 1.0)],
            vec![(0, 9, 2.0), (2, 7, 2.0), (0, 3, 2.0)],
            vec![(0, 1, 3.0), (0, 7, 3.0)],
            vec![
                (2, 7, 4.0),
                (1, 2, 4.0),
                (1, 5, 4.0),
                (2, 1, 4.0),
                (0, 12, 4.0),
            ],
            vec![(0, 2, 5.0)],
            vec![(0, 9, 6.0), (0, 13, 6.0), (2, 8, 6.0)],
            vec![(1, 7, 7.0), (0, 7, 7.0)],
            vec![(0, 1, 8.0), (2, 3, 8.0), (1, 5, 8.0)],
            vec![(0, 14, 9.0), (1, 9, 9.0), (2, 7, 9.0), (0, 3, 9.0)],
            vec![(1, 2, 10.0)],
        ]
    }

    /// Opens an image and checks it, capturing further images of crashes during that recovery.
    fn recover(image: &Image, model: &Model) -> Vec<Image> {
        let context = format!("{:?} in operation {}", image.stage, image.operation);
        let path = image.directory.path().to_owned();
        let images = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&images);
        let capture = hook(move |stage| {
            let copy = copy_at_one_moment(&path);
            captured.lock().unwrap().push((stage, copy));
            Ok(())
        });
        let engine = Engine::open_with_hook(image.directory.path(), limits(4), capture)
            .unwrap_or_else(|error| panic!("{context}: {error}"));
        check(&engine, model, &context);
        wait_until_idle(&engine);
        check(&engine, model, &context);
        drop(engine);

        // The recovered database must take writes that survive the next restart too.
        let mut model = model.clone();
        let engine = Engine::open_with_limits(image.directory.path(), limits(4)).unwrap();
        apply(&engine, &mut model, &vec![(0, 7, 99.0), (1, 99, 99.0)]);
        drop(engine);
        let engine = Engine::open_with_limits(image.directory.path(), limits(4)).unwrap();
        check(&engine, &model, &context);

        let images = std::mem::take(&mut *images.lock().unwrap());
        images
            .into_iter()
            .map(|(stage, directory)| Image {
                stage,
                operation: image.operation,
                directory,
            })
            .collect()
    }

    #[test]
    fn a_crash_at_any_stage_loses_nothing_even_if_recovery_crashes_again() {
        let directory = tempdir().unwrap();
        let images = Arc::new(Mutex::new(Vec::new()));
        let current = Arc::new(Mutex::new(0));
        let capture = {
            let (images, current) = (Arc::clone(&images), Arc::clone(&current));
            let path = directory.path().to_owned();
            hook(move |stage| {
                // Nothing has happened yet that isn't in an earlier image.
                if matches!(stage, Stage::Append | Stage::SpaceNeeded) {
                    return Ok(());
                }
                let operation = *current.lock().unwrap();
                let directory = copy_at_one_moment(&path);
                images.lock().unwrap().push(Image {
                    stage,
                    operation,
                    directory,
                });
                Ok(())
            })
        };

        let engine = Engine::open_with_hook(directory.path(), limits(4), capture).unwrap();
        let mut model = Model::new();
        let mut models = Vec::new();
        for (number, operation) in operations().iter().enumerate() {
            *current.lock().unwrap() = number;
            apply(&engine, &mut model, operation);
            models.push(model.clone());
            // Nothing may be written before the last image is taken, so that each image has one exact
            // expected state.
            wait_until_idle(&engine);
            check(&engine, &model, "before any crash");
        }
        drop(engine);

        let images = std::mem::take(&mut *images.lock().unwrap());
        let stages: HashSet<_> = images.iter().map(|image| image.stage).collect();
        assert_eq!(stages.len(), STAGES.len());
        let mut nested_stages = HashSet::new();
        let (mut kinds, mut nested_kinds) = (HashSet::new(), HashSet::new());
        for image in images {
            if !keeps(&mut kinds, image.stage) {
                continue;
            }
            let model = &models[image.operation];
            for nested in recover(&image, model) {
                nested_stages.insert(nested.stage);
                if keeps(&mut nested_kinds, nested.stage) {
                    recover(&nested, model);
                }
            }
        }
        // Recovery itself does all of these, so crashes during each were covered as well.
        assert!(nested_stages.len() >= STAGES.len() - 1, "{nested_stages:?}");
    }

    #[test]
    fn a_failure_at_any_stage_is_retried_and_loses_nothing() {
        format_warnings();
        for failing in STAGES {
            let directory = tempdir().unwrap();
            let failures = Mutex::new(3);
            let fail = hook(move |stage| {
                let mut failures = failures.lock().unwrap();
                if stage == failing && *failures > 0 {
                    *failures -= 1;
                    return Err(Error::other("injected failure"));
                }
                Ok(())
            });
            let engine = Engine::open_with_hook(directory.path(), limits(4), fail).unwrap();
            let mut model = Model::new();
            for operation in operations() {
                apply(&engine, &mut model, &operation);
                check(&engine, &model, &format!("{failing:?} fails"));
            }
            wait_until_idle(&engine);
            check(&engine, &model, &format!("{failing:?} failed"));
            assert!(engine.disk_segment_count() > 0);
            drop(engine);
            let engine = Engine::open_with_limits(directory.path(), limits(4)).unwrap();
            check(
                &engine,
                &model,
                &format!("{failing:?} failed before a restart"),
            );
        }
    }

    fn batch(start: i64, points: i64) -> PreparedWrite {
        let points = start..start + points;
        let records = points.map(|timestamp| (series(0), Point::new(timestamp, 1.0)));
        PreparedWrite::batch(records).unwrap()
    }

    const SMALL: EngineLimits = EngineLimits {
        series: crate::IndexLimits::NONE,
        memory: MemoryLimits {
            total_bytes: 256 * 1024,
            segment_points: 10_000,
            segment_bytes: 64 * 1024,
        },
    };

    fn assert_complete(engine: &Engine, written: i64) {
        let points = engine.range(&series(0), 0, i64::MAX).unwrap();
        assert!(points.iter().map(|point| point.timestamp).eq(0..written));
    }

    #[test]
    fn far_more_points_than_fit_in_memory_can_be_written_and_recovered() {
        let directory = tempdir().unwrap();
        let engine = Engine::open_with_limits(directory.path(), SMALL).unwrap();
        let bound = SMALL.memory.total_bytes + SMALL.memory.segment_bytes;
        let mut written = 0;
        while written < 200_000 {
            let writes = (0..8).map(|index| batch(written + index * 500, 500));
            for result in engine.commit(writes.collect()).unwrap() {
                result.unwrap();
            }
            written += 4_000;
            assert!(engine.memory_bytes() <= bound, "{}", engine.memory_bytes());
        }
        assert_complete(&engine, written);
        drop(engine);
        let engine = Engine::open_with_limits(directory.path(), SMALL).unwrap();
        assert!(engine.memory_bytes() <= bound);
        assert_complete(&engine, written);
    }

    #[test]
    fn a_log_larger_than_memory_is_replayed_once_and_then_moved_to_disk() {
        let directory = tempdir().unwrap();
        let engine = Engine::open(directory.path()).unwrap();
        for start in (0..60_000).step_by(500) {
            engine.commit_one(batch(start, 500)).unwrap();
        }
        assert_eq!(engine.disk_segment_count(), 0);
        drop(engine);

        // As when upgrading a database that only ever had one log.
        fs::remove_dir_all(directory.path().join("segments")).unwrap();
        let engine = Engine::open_with_limits(directory.path(), SMALL).unwrap();
        assert!(engine.memory_bytes() <= SMALL.memory.total_bytes + SMALL.memory.segment_bytes);
        assert_complete(&engine, 60_000);
        wait_until_idle(&engine);
        assert_ne!(engine.wal_path(), directory.path().join("nova.wal"));
        assert_complete(&engine, 60_000);
        drop(engine);
        assert_complete(
            &Engine::open_with_limits(directory.path(), SMALL).unwrap(),
            60_000,
        );
    }

    #[test]
    fn writes_are_refused_while_memory_is_full_and_the_disk_fails() {
        let directory = tempdir().unwrap();
        let is_failing = Arc::new(Mutex::new(true));
        let fail = {
            let is_failing = Arc::clone(&is_failing);
            hook(move |stage| {
                if stage == Stage::SegmentWritten && *is_failing.lock().unwrap() {
                    return Err(Error::other("injected failure"));
                }
                Ok(())
            })
        };
        let engine = Engine::open_with_hook(directory.path(), SMALL, fail).unwrap();
        let mut written = 0;
        let refused = loop {
            match engine.commit_one(batch(written, 500)) {
                Ok(()) => written += 500,
                Err(error) => break error,
            }
            assert!(written < 100_000);
        };
        assert_eq!(refused.code(), "MEMORY_LIMIT");
        assert_complete(&engine, written);
        let status = engine.status();
        let failure = status.checkpoint_failure.unwrap();
        assert!(failure.contains("injected failure"), "{failure}");
        assert!(status.is_background_running && status.sealed_segments > 0);
        let metrics = engine.metrics();
        assert!(metrics.checkpoint_failures.get() > 0 && metrics.checkpoint_bytes.get() == 0);

        // Refused writes leave nothing behind, however many there are.
        let bytes = engine.memory_bytes();
        for host in 0..1_500 {
            let new: SeriesKey = format!(r#"new{{host="{host}"}}"#).parse().unwrap();
            let records = (0..500).map(|timestamp| (new.clone(), Point::new(timestamp, 1.0)));
            assert!(engine.write_batch(records).is_err());
        }
        assert_eq!((engine.series_count(), engine.memory_bytes()), (1, bytes));

        *is_failing.lock().unwrap() = false;
        wait_until_idle(&engine);
        assert_eq!(engine.status().checkpoint_failure, None);
        engine.commit_one(batch(written, 500)).unwrap();
        assert_complete(&engine, written + 500);
        let points = u64::try_from(written + 500).unwrap();
        assert_eq!(engine.metrics().points_written.get(), points);
    }

    #[test]
    fn activity_is_counted_and_timed() {
        let directory = tempdir().unwrap();
        let engine = Engine::open_with_limits(directory.path(), limits(500)).unwrap();
        for start in 0..3 {
            assert!(engine.status().merge_failure.is_none());
            let writes = vec![batch(start * 500, 200), batch(start * 500 + 200, 300)];
            engine.commit(writes).unwrap();
            wait_until_idle(&engine);
        }
        let (metrics, status) = (engine.metrics(), engine.status());
        assert_eq!(metrics.points_written.get(), 1_500);
        assert_eq!(metrics.log_append_seconds.count(), 3);
        assert_eq!(metrics.log_append_writes.count(), 3);
        assert!(metrics.log_bytes.get() > 1_500 * 16);
        assert_eq!(metrics.checkpoint_seconds.count(), 3);
        assert_eq!(metrics.checkpoint_wait_seconds.count(), 3);
        assert_eq!(metrics.merge_seconds.count(), 1);
        // Everything is in the one segment that the merge wrote.
        assert_eq!((status.disk_segments, status.points), (1, 1_500));
        assert_eq!(metrics.merge_bytes.get(), status.disk_bytes);
        assert!(metrics.checkpoint_bytes.get() > status.disk_bytes);
        assert_eq!(metrics.blocks_read.get(), 0);
        assert_complete(&engine, 1_500);
        assert!(metrics.blocks_read.get() > 0);
        assert!(status.is_background_running && status.sealed_segments == 0);
        assert!(status.log_failure.is_none() && status.checkpoint_failure.is_none());
    }

    #[test]
    fn a_background_thread_that_ends_is_reported() {
        let directory = tempdir().unwrap();
        let hook = hook(|stage| {
            assert_ne!(stage, Stage::SegmentWritten, "injected panic");
            Ok(())
        });
        let engine = Engine::open_with_hook(directory.path(), limits(10), hook).unwrap();
        assert!(engine.status().is_background_running);
        engine.commit_one(batch(0, 10)).unwrap();
        wait_until("the end of the background thread", || {
            !engine.status().is_background_running
        });
        assert_complete(&engine, 10);
    }

    #[test]
    fn segments_are_merged_and_replaced_points_are_counted_once() {
        let directory = tempdir().unwrap();
        let engine = Engine::open_with_limits(directory.path(), limits(100)).unwrap();
        let mut index_bytes = 0;
        for round in 0..100_i32 {
            let records =
                (0..100).map(|timestamp| (series(0), Point::new(timestamp, f64::from(round))));
            engine.write_batch(records).unwrap();
            wait_until_idle(&engine);
            let segments = engine.shared.read_memory().disk();
            assert!(segments.len() < 10, "{}", segments.len());
            index_bytes = segments.iter().map(|segment| segment.index_bytes()).sum();
        }
        let expected: Vec<_> = (0..100).map(|time| Point::new(time, 99.0)).collect();
        assert_eq!(engine.range(&series(0), 0, 100).unwrap(), expected);
        let segments = engine.disk_segment_count();
        assert_eq!(engine.point_count(), segments * 100);
        // The totals that are kept up to date agree with those of a fresh start.
        let bytes = engine.memory_bytes();
        assert!(index_bytes > 0 && index_bytes < bytes);
        drop(engine);
        let engine = Engine::open_with_limits(directory.path(), limits(100)).unwrap();
        assert_eq!(engine.point_count(), segments * 100);
        assert_eq!(engine.disk_segment_count(), segments);
    }

    #[test]
    fn a_read_that_started_before_a_merge_can_finish_after_it() {
        let directory = tempdir().unwrap();
        let engine = Engine::open_with_limits(directory.path(), limits(4)).unwrap();
        engine.commit_one(batch(0, 4)).unwrap();
        wait_until_idle(&engine);
        let read = engine.start_range(&series(0), 0, 1_000).unwrap();
        let used = engine.shared.read_memory().disk()[0].path().to_owned();
        for start in 1..12 {
            engine.commit_one(batch(start * 4, 4)).unwrap();
        }
        wait_until("the last merge", || {
            engine.disk_segment_count() <= 4 && engine.shared.signals.is_idle()
        });
        let live = engine.shared.read_memory().disk();
        assert!(live.iter().all(|segment| segment.path() != used));

        assert!(used.exists());
        let found = read.finish().unwrap();
        assert!(found.iter().map(|point| point.timestamp).eq(0..4));
        assert!(!used.exists());
        assert_complete(&engine, 48);
    }

    #[test]
    fn points_move_to_disk_while_a_merge_is_running() {
        let directory = tempdir().unwrap();
        let (started, has_started) = mpsc::channel();
        let (resume, is_resumed) = mpsc::channel();
        let is_resumed = Mutex::new(is_resumed);
        let stages = Arc::new(Mutex::new(Vec::new()));
        let observe = {
            let stages = Arc::clone(&stages);
            hook(move |stage| {
                let is_first = !stages.lock().unwrap().contains(&stage);
                stages.lock().unwrap().push(stage);
                if stage == Stage::Merging && is_first {
                    started.send(()).unwrap();
                    is_resumed.lock().unwrap().recv().unwrap();
                }
                Ok(())
            })
        };
        let engine = Engine::open_with_hook(directory.path(), limits(4), observe).unwrap();
        for start in 0..3 {
            engine.commit_one(batch(start * 4, 4)).unwrap();
        }
        has_started.recv().unwrap();
        stages.lock().unwrap().clear();
        engine.commit_one(batch(12, 4)).unwrap();
        resume.send(()).unwrap();
        wait_until_idle(&engine);
        let stages = std::mem::take(&mut *stages.lock().unwrap());
        let reached = |stage| stages.iter().position(|&reached| reached == stage).unwrap();
        assert!(reached(Stage::LogRemoved) < reached(Stage::MergeWritten));
        assert_eq!(engine.disk_segment_count(), 2);
        assert_complete(&engine, 16);
    }

    #[test]
    fn failing_merges_do_not_affect_writes() {
        format_warnings();
        let directory = tempdir().unwrap();
        let (paused, is_paused) = mpsc::channel();
        let (resume, is_resumed) = mpsc::channel::<()>();
        let is_resumed = Mutex::new(is_resumed);
        let delay = Arc::new(Mutex::new(Duration::from_millis(50)));
        let segment_delay = Arc::clone(&delay);
        let fail = hook(move |stage| match stage {
            Stage::MergeWritten => {
                // Returns at once after the first time, when the other end is gone.
                let _ = paused.send(());
                let _ = is_resumed.lock().unwrap().recv();
                Err(Error::other("injected failure"))
            }
            Stage::SegmentWritten => {
                // Memory fills up in the meantime, so writes have to wait.
                let delay = *segment_delay.lock().unwrap();
                thread::sleep(delay);
                Ok(())
            }
            _ => Ok(()),
        });
        let engine = Engine::open_with_hook(directory.path(), SMALL, fail).unwrap();
        let mut resume = Some(resume);
        for start in (0..100_000).step_by(4_000) {
            if start == 12_000 {
                // Three segments are enough for a merge.
                is_paused.recv().unwrap();
            }
            if start == 20_000 {
                // Memory is almost full now, so writes have to wait right after the failure.
                resume = None;
            }
            let writes = (0..8).map(|index| batch(start + index * 500, 500));
            let started = Instant::now();
            for result in engine.commit(writes.collect()).unwrap() {
                result.unwrap();
            }
            if start < 12_000 {
                // Nothing waits for memory yet. Moving points to disk has to take longer than writing them, also
                // where everything is slow.
                let mut delay = delay.lock().unwrap();
                *delay = (*delay).max(started.elapsed() * 3);
            }
        }
        assert!(resume.is_none());
        assert_complete(&engine, 100_000);
        wait_until("all sealed points on disk", || {
            engine.shared.read_memory().oldest_sealed().is_none()
        });
        assert!(engine.disk_segment_count() > 10);
        let failure = engine.status().merge_failure.unwrap();
        assert!(failure.contains("injected failure"), "{failure}");
        assert!(engine.metrics().merge_failures.get() > 0);
        assert!(engine.metrics().memory_wait.total() > Duration::ZERO);
        drop(engine);

        // Merging catches up after a restart, without waiting for writes.
        let engine = Engine::open_with_limits(directory.path(), SMALL).unwrap();
        wait_until_idle(&engine);
        assert!(engine.disk_segment_count() < 10);
        assert_complete(&engine, 100_000);
    }

    #[test]
    fn closing_does_not_wait_for_a_failing_disk() {
        let directory = tempdir().unwrap();
        let fail = hook(|stage| match stage {
            Stage::Append | Stage::Describe => Ok(()),
            _ => Err(Error::other("injected failure")),
        });
        let engine = Engine::open_with_hook(directory.path(), limits(4), fail).unwrap();
        let mut model = Model::new();
        for operation in operations() {
            apply(&engine, &mut model, &operation);
        }
        drop(engine);
        let engine = Engine::open_with_limits(directory.path(), limits(4)).unwrap();
        check(&engine, &model, "after closing");
    }

    #[test]
    fn every_log_that_is_not_in_segments_is_repaired() {
        let directory = tempdir().unwrap();
        let fail = hook(|stage| match stage {
            Stage::LogCreated | Stage::SpaceNeeded | Stage::Append | Stage::Describe => Ok(()),
            _ => Err(Error::other("injected failure")),
        });
        let engine = Engine::open_with_hook(directory.path(), limits(4), fail).unwrap();
        for timestamp in 0..10 {
            let point = Point::new(timestamp, 1.0);
            engine.write(series(0), &point).unwrap();
        }
        drop(engine);

        // Four points in each of the first two logs, which end with a point that is now cut short.
        for number in 0..2 {
            let path = logs::path(directory.path(), number);
            let log = fs::read(&path).unwrap();
            fs::write(&path, &log[..log.len() - 1]).unwrap();
        }
        let error = Engine::open(directory.path()).err().unwrap();
        assert!(error.is_log_damage());
        let points = |reports: Vec<nova_storage::LogReport>| -> Vec<_> {
            let summary = |report: &nova_storage::LogReport| (report.points, report.damage.len());
            reports.iter().map(summary).collect()
        };
        let found = inspect_logs(directory.path()).unwrap();
        let found = points(found.into_iter().map(|(_, report)| report).collect());
        assert_eq!(found, [(3, 1), (3, 1), (2, 0)]);
        let repaired = repair_logs(directory.path()).unwrap();
        let backups = repaired
            .iter()
            .filter(|(_, repair)| repair.backup.is_some());
        assert_eq!(backups.count(), 2);

        let engine = Engine::open_with_limits(directory.path(), limits(4)).unwrap();
        let points = engine.range(&series(0), 0, 10).unwrap();
        let timestamps = points.iter().map(|point| point.timestamp);
        assert!(timestamps.eq([0, 1, 2, 4, 5, 6, 8, 9]));
    }

    #[test]
    fn a_damaged_block_fails_only_the_reads_that_need_it() {
        let directory = tempdir().unwrap();
        let engine = Engine::open_with_limits(directory.path(), limits(4)).unwrap();
        let mut model = Model::new();
        for operation in operations() {
            apply(&engine, &mut model, &operation);
            wait_until_idle(&engine);
            if engine.disk_segment_count() == 1 {
                break;
            }
        }
        let first = engine.shared.read_memory().disk()[0].path().to_owned();
        // Series are sorted, so the block belongs to `cpu`.
        damage_block(&first, 0);

        // Merging leaves the damaged segment alone, and the others are still merged.
        for operation in operations().iter().skip(2).cycle().take(20) {
            apply(&engine, &mut model, operation);
            wait_until_idle(&engine);
        }
        assert!(engine.disk_segment_count() < 6);
        assert_eq!(engine.shared.read_memory().disk()[0].path(), first);
        let failure = engine.status().merge_failure.unwrap();
        assert!(failure.contains(&first.display().to_string()), "{failure}");

        let error = engine.range(&series(0), i64::MIN, i64::MAX).unwrap_err();
        assert!(matches!(error, EngineError::Storage(_)));
        assert_eq!(error.code(), "CORRUPT");
        assert!(engine.range(&series(0), 13, 13).is_ok());
        assert!(engine.range(&series(1), i64::MIN, i64::MAX).is_ok());
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(40))]

        /// Reads return what an ordered map would, wherever segments end, whether points are in
        /// memory or on disk, and across restarts.
        #[test]
        fn matches_an_ordered_map_across_restarts(
            operations in prop::collection::vec(
                (
                    prop::collection::vec((0_usize..3, 0_i64..20, -9_i32..9), 1..6),
                    prop::bool::weighted(0.15),
                ),
                1..30,
            ),
            segment_points in 1_usize..12,
        ) {
            let directory = tempdir().unwrap();
            let open = || Engine::open_with_limits(directory.path(), limits(segment_points));
            let mut engine = open().unwrap();
            let mut model = Model::new();
            for (operation, restart) in operations {
                let operation = operation
                    .into_iter()
                    .map(|(index, timestamp, value)| (index, timestamp, f64::from(value)))
                    .collect();
                apply(&engine, &mut model, &operation);
                if restart {
                    drop(engine);
                    engine = open().unwrap();
                }
                check(&engine, &model, "random operations");
            }
        }
    }
}
