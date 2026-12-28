//! Moves sealed memory segments to disk in the background, then deletes the logs they came from.
//! When nothing is waiting for that, it removes expired and deleted points and merges small segments on disk into
//! larger ones. It merges earlier when their indexes take up too much memory.
//!
//! RFC 0001 and RFC 0004 describe why the order of steps loses nothing when a crash interrupts it, and
//! RFC 0008 how points expire.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    io, mem,
    ops::Range,
    path::PathBuf,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use nova_storage::{
    BlockFault, CopyCheck, CopyFault, CopyState, Gap, GapFault, Keep as KeptPoints, ListedSegment,
    Reopened, RequiredFiles, Segment as DiskSegment, SegmentStore, SegmentTimes, StorageError,
    UnusableTry, segment_number, store_gaps,
};
use nova_types::SeriesKey;
use tracing::{debug, info, warn};

use crate::{
    EngineError, Shared,
    deletions::{Deletions, Hidden, Size},
    disk::{DiskWatch, Room},
    durability::{BackgroundWatch, Waiter},
    gaps::{self, Suspect},
    logs,
    memory::{self, Sealed, WORK_BYTES_PER_SERIES},
    merge_policy::{Divided, FINISHED_BYTES, next_merge, next_relief},
    recovery,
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
/// How long a full disk waits before kept files are deleted, and again before more are, so that other ways to make room
/// go first, and the disk is looked at again in between.
const KEPT_PERIOD: Duration = if cfg!(test) {
    Duration::from_secs(1)
} else {
    Duration::from_secs(5)
};
/// How long copies of indexes are checked in one round, so that other work doesn't wait long. In tests, each round ends
/// after the first part of a copy.
const COPIES_TIME: Duration = Duration::from_millis(if cfg!(test) { 0 } else { 50 });
/// When to try a copy again that couldn't be checked or written, or that a full disk has no room for.
const COPIES_RETRY: Duration = if cfg!(test) {
    Duration::from_millis(5)
} else {
    Duration::from_secs(60 * 60)
};
/// How often the notes about damaged logs are read again while there are any, since people delete them by hand.
const DAMAGED_LOGS_PERIOD: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 10_000 });
/// How often notes about lost points are checked again.
const NOTES_PERIOD: Duration = Duration::from_secs(24 * 60 * 60);
/// When segments that can't be read are tried again, after the start or the last attempt. The last pause repeats.
const UNUSABLE_RETRIES: [Duration; 3] = if cfg!(test) {
    [Duration::from_millis(10); 3]
} else {
    [
        Duration::from_secs(10),
        Duration::from_secs(60),
        Duration::from_secs(60 * 60),
    ]
};
/// How soon to try again to remove whole segments that expired, while writes are refused because the disk is full.
/// Unlike merging, this doesn't wait longer after each failure: writes wait for it, and it writes no more than a
/// manifest.
const REFUSED_RETRY: Duration = if cfg!(test) {
    Duration::from_millis(5)
} else {
    Duration::from_secs(1)
};
/// How often to look for expired and deleted points.
const EXPIRY_PERIOD: Duration = if cfg!(test) {
    Duration::from_millis(5)
} else {
    Duration::from_secs(60)
};
/// A look that made room for deletions was worth its writing if it freed this part of a limit on them, a tenth. While
/// it goes on, the list is written each time that so much is finished.
const USEFUL_PART: usize = 10;
/// The least and the most that a client is told to wait for room for its deletion. The estimate can be wrong, for
/// example because a file turns out to be damaged or is removed as a whole.
const MIN_WAIT_FOR_ROOM: Duration = Duration::from_secs(1);
const MAX_WAIT_FOR_ROOM: Duration = Duration::from_secs(5 * 60);
/// For how long points can stay in memory if they can expire. Only points on disk are removed, and with
/// few writes, it could take forever until a segment is full.
const MAX_MEMORY_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// The same for points that a rollup has to get, because it only reads them from disk.
const MAX_ROLLUP_DELAY: Duration = Duration::from_secs(10 * 60);

/// Points between two steps at which tests interrupt an engine.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Stage {
    /// A new log is about to be created.
    #[cfg(test)]
    LogCreating,
    /// A new log exists, but the old one is still in use.
    LogCreated,
    /// The oldest sealed points are about to go to a segment. Nothing has changed yet.
    #[cfg(test)]
    SegmentBegins,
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
    /// The log before the one that takes writes is about to be synchronized through its end.
    PreviousLogSync,
    /// Nothing says yet that a backup would fail, so it is about to wait.
    #[cfg(test)]
    BackupWaits,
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
    /// The file of a segment whose points have all expired goes before the manifest no longer lists it. Only counted.
    #[cfg(test)]
    FileReleased,
    /// A merged segment that the manifest couldn't list for lack of space was given up. Only counted.
    #[cfg(test)]
    MergeGivenUp,
    /// A merge has chosen its inputs, and is about to claim them. Only counted.
    #[cfg(test)]
    MergeChosen,
    /// The notes about the points of a segment that is given up are stored.
    #[cfg(test)]
    GiveUpNoted,
    /// The files of a segment that is given up have second names, but the manifest still lists it.
    #[cfg(test)]
    GiveUpKept,
    /// A read of a rollup knows which values it can use, and is about to keep the points for the others.
    #[cfg(test)]
    RollupRead,
    /// A rollup is about to calculate again the periods that a deletion cut.
    #[cfg(test)]
    RollupRecalculation,
    /// Values of a rollup were calculated, and are about to be stored.
    #[cfg(test)]
    RollupCalculated,
    /// Segments that couldn't be read are about to be opened again, without any lock.
    #[cfg(test)]
    UnusableOpening,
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
    /// So many deletions wait that more need room, or some were refused already.
    room_requested: bool,
    /// For telling clients when there will be room.
    room: RoomTimes,
    /// The thread has nothing left to do, not even later.
    #[cfg(test)]
    idle: bool,
    /// Whether there is nothing to do right now.
    #[cfg(test)]
    waiting: bool,
    /// How often the thread started to look for expired points.
    #[cfg(test)]
    sweeps: u64,
    /// How often the thread looked for something to do.
    #[cfg(test)]
    looks: u64,
    /// When the thread tries to merge again after failures, as it was at the end of its last look.
    #[cfg(test)]
    merge_at: Option<Instant>,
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

    /// Asks for files to be written again without their deleted points, because deletions need room on the list.
    pub fn request_room(&self) {
        self.lock().room_requested = true;
        self.request();
    }

    /// Returns about how long it takes until there is room for more deletions, in whole seconds.
    pub fn wait_for_room(&self) -> Duration {
        self.lock().room.left(Instant::now())
    }

    /// Returns whether deletions need room, and forgets that.
    fn take_room_request(&self) -> bool {
        mem::take(&mut self.lock().room_requested)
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

    /// Returns whether the last attempt failed, the thread ended, or the engine closes: then waiting for the thread
    /// may never end.
    pub fn is_failing_or_stopping(&self) -> bool {
        let state = self.lock();
        state.failing || state.stopping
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
            state.looks += 1;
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

    /// Returns how often the background thread looked for something to do.
    #[cfg(test)]
    pub fn looks(&self) -> u64 {
        self.lock().looks
    }

    /// Returns what a test that waits for long shows of the background thread: whether it has something to do, and how
    /// long until it tries to merge again after failures.
    #[cfg(test)]
    pub fn describe(&self) -> String {
        let state = self.lock();
        let merge_in = state
            .merge_at
            .map(|time| time.saturating_duration_since(Instant::now()));
        format!(
            "busy {}, waiting {}, failing {}, sweeps {}, next merge in {merge_in:?}",
            state.busy, state.waiting, state.failing, state.sweeps
        )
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

/// When the background thread makes room for deletions.
#[derive(Clone, Copy, Default)]
struct RoomTimes {
    /// When it began, if it is doing that now.
    since: Option<Instant>,
    /// When it can begin, if it can't at once.
    next: Option<Instant>,
    /// How long it took the last time.
    took: Duration,
}

impl RoomTimes {
    /// Estimates how long it takes until there is room, in whole seconds.
    fn left(self, now: Instant) -> Duration {
        let left = if let Some(since) = self.since {
            let elapsed = now.saturating_duration_since(since);
            // Once it takes longer than the last time, nobody knows how much is left. Then clients ask less and less often.
            self.took.checked_sub(elapsed).unwrap_or(elapsed)
        } else {
            let pause = self.next.map(|next| next.saturating_duration_since(now));
            pause.unwrap_or_default() + self.took
        };
        let seconds = left.as_secs() + u64::from(left.subsec_nanos() > 0);
        Duration::from_secs(seconds).clamp(MIN_WAIT_FOR_ROOM, MAX_WAIT_FOR_ROOM)
    }
}

/// How a look for expired and deleted points ended.
enum Look {
    Over,
    /// Something else is more important, and the next look goes on at once.
    Interrupted,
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
    /// The numbers of segments of which nobody knows the series, and whose points have all expired. They only go together
    /// with whole segments, or alone.
    unlisted: Vec<u64>,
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

/// How the background thread makes room on the list of deletions.
#[derive(Default)]
struct RoomForDeletions {
    /// Since when the current look is for that, if it is.
    since: Option<Instant>,
    /// What it has freed so far, also before something more important interrupted it.
    freed: Size,
    /// Whether the last one was over without freeing much, for example because a file is damaged. The next one then has
    /// to wait. Otherwise a client that goes on deleting would keep the disk busy with writing the same files.
    was_useless: bool,
}

/// How an attempt to merge segments, or to write one again, ended.
enum Attempt {
    /// It is over. This has the segment that took the place of the inputs, if there is one.
    Over(Option<Arc<DiskSegment>>),
    /// Something else is more important.
    Stopped,
}

/// Which points a merge can leave out.
pub struct Keep {
    /// Not set if nothing can be removed now.
    pub cutoffs: Option<Cutoffs>,
    /// The segments before the inputs, with the copies of the indexes of those that can't be read.
    pub older: Vec<Arc<DiskSegment>>,
    /// The times of those before the inputs of which nobody knows the series, if at least these are known.
    pub unlisted: Vec<Option<SegmentTimes>>,
}

impl Keep {
    /// `older` are all live segments before the inputs that may be in the way.
    fn new(cutoffs: Option<Cutoffs>, older: &[ListedSegment]) -> Self {
        let unlisted = older.iter().filter_map(|segment| match segment {
            ListedSegment::Unlisted { times, .. } => Some(*times),
            ListedSegment::Readable(_) | ListedSegment::Indexed(_) => None,
        });
        Self {
            cutoffs,
            older: older
                .iter()
                .filter_map(ListedSegment::index)
                .cloned()
                .collect(),
            unlisted: unlisted.collect(),
        }
    }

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
        if self.older.is_empty() && self.unlisted.is_empty() {
            return cutoff;
        }
        let last = cutoff.saturating_sub(1);
        let expired = inputs.iter().filter_map(|input| input.get(key));
        let expired = expired.filter_map(|series| {
            let (first, last) = (
                series.blocks(i64::MIN, last).next(),
                series.blocks(i64::MIN, last).last(),
            );
            first
                .zip(last)
                .map(|(first, last)| (first.stats().start, last.stats().end))
        });
        // The time of those that would be left out.
        let expired =
            expired.reduce(|(first, last), other| (first.min(other.0), last.max(other.1)));
        let Some((first, last)) = expired.map(|(first, end)| (first, end.min(last))) else {
            return cutoff;
        };
        let has_some = |segment: &Arc<DiskSegment>| {
            let series = segment.get(key);
            series.is_some_and(|series| series.blocks(first, last).len() > 0)
        };
        let may_have_some = |times: &Option<SegmentTimes>| {
            times.is_none_or(|times| times.first <= last && first <= times.last)
        };
        if self.older.iter().any(has_some) || self.unlisted.iter().any(may_have_some) {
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

/// How many series a merge counts at least when it finds that it has more than it counted.
const MERGE_SERIES_COUNTED: usize = 4096;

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

    /// Counts more series, which the work found it needs.
    fn add(&mut self, series: usize) {
        self.bytes += self.shared.write_memory().start_work(series);
    }
}

impl Drop for Working {
    fn drop(&mut self) {
        self.shared.write_memory().end_work(self.bytes);
    }
}

/// The background thread's state.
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
    /// Those of them whose block the disk couldn't read, when each may be merged again, and how long it waited. A disk
    /// that can read it again later is let back without a restart.
    unreadable: HashMap<PathBuf, (Instant, Retry)>,
    /// Notes of blocks that the disk couldn't read, by segment and offset, with when each is read again and how long it
    /// waited. Other notes are read again once a day.
    unreadable_notes: HashMap<(u64, u64), (Instant, Retry)>,
    /// Describes the damage that was found last.
    damage: Option<String>,
    checkpoint_retry: Retry,
    /// When to try moving points to disk again after a failure.
    checkpoint_at: Option<Instant>,
    merge_retry: Retry,
    /// When to try merging again after a failure.
    merge_at: Option<Instant>,
    /// Whether something wasn't merged or written again, because the disk has too little space for that.
    is_waiting_for_room: bool,
    /// What didn't fit in this attempt to merge, before it started to write.
    room: Room,
    /// Whether segments were deleted since the last attempt to move points to disk.
    has_made_room: bool,
    /// Whether memory was short when the last decision about merging was made.
    was_short: bool,
    /// When to look for expired and deleted points next.
    expiry_at: Instant,
    room_for_deletions: RoomForDeletions,
    /// How many merged segments were given up because what their plan relied on changed. A plan for removing points
    /// ends then, and the next one starts from what is true now.
    given_up: u64,
    /// When a merged segment was given up since the last attempt to merge, because the disk had no room to list it.
    /// Merging then waits as after any failure, so that the same segment isn't written again at once.
    gave_up_for_room: Option<Instant>,
    /// Segments whose copies of the index weren't checked since the start, and how far the check of each has come. They
    /// don't keep files that nothing else uses.
    index_copies: VecDeque<(Weak<DiskSegment>, CopyCheck)>,
    /// Those whose copy couldn't be checked or written, and when to try them again, the earliest first.
    later_index_copies: VecDeque<(Instant, Weak<DiskSegment>)>,
    /// When a warning last said that this failed.
    index_copies_warned_at: Option<Instant>,
    /// When to try again to read segments that couldn't be read, if there are any.
    unusable_at: Option<Instant>,
    /// How often that was tried.
    unusable_tries: usize,
    /// How long tries of segments that can't be read counted, also before restarts.
    waiting: nova_storage::Waiting,
    /// When the last try that counted was, by the clock that never jumps.
    counted_at: Duration,
    /// When to check the notes about lost points again.
    notes_at: Instant,
    /// When the notes about damaged logs are read again, if there are any.
    damaged_logs_at: Instant,
    settling: Settling,
    /// The log that takes new writes and when that was first seen, if it has points.
    memory_since: Option<(u64, Duration)>,
    /// When this last tried to delete kept files because the disk was full.
    kept_tried_at: Option<Instant>,
    /// Since when the disk is too full for writes, as far as this thread has seen.
    shortage_since: Option<Instant>,
    /// When to try removing whole segments again after that failed because the disk is full, if writes are refused.
    removal_at: Option<Instant>,
    /// How many writes had been refused for lack of space at the last of those attempts.
    refusals_seen: u64,
}

/// What became of the check of the copy of an index.
enum Checked {
    /// It is right, or was written again.
    Done,
    /// The time for it was over before.
    Unfinished,
    /// It has to be written again, but the disk has no room for it.
    NoRoom,
}

/// Returns every live segment once, to check the copies of their indexes. Those that have none come first.
fn copies_to_check(store: &mut SegmentStore) -> VecDeque<(Weak<DiskSegment>, CopyCheck)> {
    let without = store.take_without_index_copy();
    let is_without: HashSet<_> = without.iter().map(Arc::as_ptr).collect();
    let others = store.segments().iter();
    let others = others.filter(|segment| !is_without.contains(&Arc::as_ptr(segment)));
    let all = without.iter().chain(others);
    all.map(|segment| (Arc::downgrade(segment), CopyCheck::default()))
        .collect()
}

impl Checkpointer {
    /// Starts the thread. The logs before the store's first log must have been removed.
    pub fn start(shared: Arc<Shared>) -> io::Result<JoinHandle<()>> {
        let mut files = shared.lock_files();
        let first_log = files.store.first_log();
        let index_copies = copies_to_check(&mut files.store);
        for segment in files.store.segments() {
            if segment.uses_index_copy() {
                warn!(path = %segment.path().display(), "the index of a segment is damaged, so its copy is used");
            }
        }
        for segment in files.store.unusable() {
            let is_known = segment.index.is_some();
            warn!(
                path = %segment.path.display(),
                error = %segment.error,
                is_known,
                "a segment can't be read, so reads go on without its points until it can"
            );
        }
        let unusable_at =
            (!files.store.unusable().is_empty()).then(|| Instant::now() + UNUSABLE_RETRIES[0]);
        drop(files);
        let settling = Settling::start(shared.rules.get(), shared.now());
        let counted_at = shared.now().steady;
        // There can be segments to merge already.
        shared.signals.request();
        let mut checkpointer = Self {
            shared,
            uncommitted: Vec::new(),
            first_log,
            oldest_log: first_log,
            merged: None,
            damaged: HashSet::new(),
            unreadable: HashMap::new(),
            unreadable_notes: HashMap::new(),
            damage: None,
            checkpoint_retry: Retry::up_to(MAX_CHECKPOINT_RETRY),
            checkpoint_at: None,
            merge_retry: Retry::up_to(MAX_MERGE_RETRY),
            merge_at: None,
            is_waiting_for_room: false,
            room: Room::default(),
            has_made_room: false,
            was_short: false,
            expiry_at: Instant::now(),
            room_for_deletions: RoomForDeletions::default(),
            given_up: 0,
            gave_up_for_room: None,
            index_copies,
            later_index_copies: VecDeque::new(),
            index_copies_warned_at: None,
            unusable_at,
            unusable_tries: 0,
            waiting: nova_storage::Waiting::default(),
            counted_at,
            notes_at: Instant::now(),
            damaged_logs_at: Instant::now(),
            settling,
            memory_since: None,
            kept_tried_at: None,
            shortage_since: None,
            removal_at: None,
            refusals_seen: 0,
        };
        // So that the status is right before the first round. Damage that no one has read yet isn't known.
        let (segments, divided) = checkpointer.sizes_to_merge();
        checkpointer.count_waiting(&segments, &divided);
        checkpointer.load_waiting();
        thread::Builder::new()
            .name("nova-checkpoint".into())
            .spawn(move || checkpointer.run())
    }

    fn run(mut self) {
        let shared = Arc::clone(&self.shared);
        let waiter = Waiter::Checkpoint;
        nova_storage::watch_thread(Arc::new(BackgroundWatch {
            shared: Arc::clone(&shared),
            waiter,
        }));
        // Also when a panic ends the thread, so that no write waits for it forever.
        let _stopped = ReportStopped(&shared.signals);
        while shared.signals.wait_for_work(self.next_wait()) {
            let is_early = shared.signals.take_merge_early();
            // Only after an attempt that found no room, and once for each time that room returns.
            let is_room_back = shared.take_room_returned();
            let is_merge_due =
                is_early || is_room_back || self.merge_at.is_none_or(|time| time <= Instant::now());
            // A removal can be due before it, and has to find room first.
            if self.checkpoint_at.is_none_or(|time| time <= Instant::now()) {
                self.try_checkpoint();
            }
            self.retry_unusable();
            self.check_gaps();
            self.keep_reserve();
            self.was_short = shared.read_memory().is_short();
            // Also after a failure. Deleting expired segments can make the room that was missing.
            if is_merge_due {
                self.try_merge();
            }
            // While points can't be moved to disk, merging does nothing and leaves this due. Then it has its turn too, or
            // this thread wouldn't rest until that works again.
            if self.removal_at.is_some_and(|time| time <= Instant::now()) {
                self.try_removal();
            }
            self.check_index_copies();
            // Only what nothing else could make room for.
            self.remove_kept_logs();
            self.read_damaged_logs();
            if self.is_failing() && self.has_made_room && self.try_checkpoint() {
                // Nothing could be merged before that, and writes may need it.
                shared.signals.request();
            }
            let is_exhausted = self.was_short;
            let room_at = self.next_room_at();
            #[cfg(test)]
            let merge_at = self.merge_at;
            shared.signals.report(|state| {
                state.exhausted = is_exhausted;
                state.room.next = room_at;
                #[cfg(test)]
                {
                    state.merge_at = merge_at;
                }
            });
        }
    }

    /// Compares the copies of some indexes with their segments, writes those again that are missing or damaged, and
    /// asks for another round if there are more. Each segment has its turn once after a start, those without a copy
    /// first. The start doesn't wait for it.
    fn check_index_copies(&mut self) {
        if self.is_failing() {
            return;
        }
        let started = Instant::now();
        let later = &mut self.later_index_copies;
        let due = later.partition_point(|(time, _)| *time <= started);
        let due = later.drain(..due);
        self.index_copies
            .extend(due.map(|(_, segment)| (segment, CopyCheck::default())));
        let is_over = || started.elapsed() >= COPIES_TIME;
        while let Some((waiting, mut check)) = self.index_copies.pop_front() {
            // It is gone if a merge replaced it. If that happens now, the copy goes with it.
            let Some(segment) = waiting.upgrade() else {
                continue;
            };
            match self.repair_index_copy(&segment, &mut check, is_over) {
                Ok(Checked::Done) => {}
                Ok(Checked::Unfinished) => self.index_copies.push_front((waiting, check)),
                Ok(Checked::NoRoom) => {
                    debug!(
                        path = %segment.path().display(),
                        "the disk has no room for the copy of a segment's index now"
                    );
                    self.check_index_copy_later(waiting);
                }
                // Damaged since the start. Then the copy is all there is, and nothing has touched it.
                Err(error @ StorageError::Damaged { .. }) => {
                    warn!(%error, "a segment is damaged, so the copy of its index stays as it is");
                }
                Err(error) => {
                    // Often all fail for the same reason, and one warning is enough for that.
                    let warned_at = self.index_copies_warned_at;
                    if warned_at.is_none_or(|time| time.elapsed() >= COPIES_RETRY) {
                        self.index_copies_warned_at = Some(Instant::now());
                        warn!(
                            %error,
                            retry = ?COPIES_RETRY,
                            "failed to check the copy of an index or to write it again"
                        );
                    } else {
                        debug!(%error, "failed to check the copy of an index or to write it again");
                    }
                    self.check_index_copy_later(waiting);
                }
            }
            if is_over() {
                break;
            }
        }
        if !self.index_copies.is_empty() {
            self.shared.signals.request();
        }
    }

    /// Tries the copy of a segment's index again after a while. The others don't wait for it.
    fn check_index_copy_later(&mut self, segment: Weak<DiskSegment>) {
        #[cfg(not(test))]
        let retry = COPIES_RETRY;
        #[cfg(test)]
        let retry = self.shared.hook.copies_retry.unwrap_or(COPIES_RETRY);
        self.later_index_copies
            .push_back((Instant::now() + retry, segment));
    }

    /// Goes on with the check of the copy of a segment's index until the time is over, and writes the copy again if it is
    /// missing or damaged. The segment is checked first.
    fn repair_index_copy(
        &self,
        segment: &DiskSegment,
        check: &mut CopyCheck,
        is_over: impl FnMut() -> bool,
    ) -> Result<Checked, StorageError> {
        let fault = match segment.check_index_copy(check, is_over)? {
            CopyState::Unfinished => return Ok(Checked::Unfinished),
            CopyState::Intact => return Ok(Checked::Done),
            CopyState::Faulty(fault) => fault,
        };
        // Writes, and what makes room for them, need the last space more.
        let bytes = segment.index_copy_bytes();
        if !self.shared.has_room_for_file(bytes, false) {
            return Ok(Checked::NoRoom);
        }
        segment.write_index_copy()?;
        // Older versions wrote none, which is no damage.
        if fault != CopyFault::Missing {
            self.shared.metrics.index_copies_repaired.increment();
            warn!(
                path = %segment.path().display(),
                %fault,
                "the copy of a segment's index was of no use, so it was written again from the segment"
            );
        }
        Ok(Checked::Done)
    }

    /// Reads blocks that may be lost again when that is due, and writes notes about those that stay damaged. Once a
    /// day, and after the start, notes are checked as well, and those of blocks that can be read again are removed.
    fn check_gaps(&mut self) {
        let now = Instant::now();
        let shared = Arc::clone(&self.shared);
        let gaps = &shared.gaps;
        let mut due = gaps.due(now);
        let is_notes_due = self.notes_at <= now;
        if is_notes_due {
            #[cfg(not(test))]
            let period = NOTES_PERIOD;
            #[cfg(test)]
            let period = self.shared.hook.notes_period.unwrap_or(NOTES_PERIOD);
            self.notes_at = now + period;
            let notes = gaps.notes();
            self.plan_unreadable_notes(&notes, now);
            let of_blocks = notes.into_iter().filter(|gap| gap.block.is_some());
            due.extend(of_blocks.map(|gap| Suspect {
                gap,
                checks: 0,
                due: now,
            }));
        } else if self.unreadable_notes.values().any(|(at, _)| *at <= now) {
            for gap in gaps.notes() {
                let Some(place) = gap.block.map(|offset| (gap.segment, offset)) else {
                    continue;
                };
                let Some((at, retry)) = self.unreadable_notes.get_mut(&place) else {
                    continue;
                };
                if *at <= now {
                    *at = now + retry.fail();
                    due.push(Suspect {
                        gap,
                        checks: 0,
                        due: now,
                    });
                }
            }
        }
        if due.is_empty() {
            return;
        }
        let memory = self.shared.read_memory();
        let disk = memory.disk();
        let unusable: Vec<_> = due
            .iter()
            .map(|suspect| memory.is_unusable(suspect.place().0))
            .collect();
        drop(memory);
        let mut changed = None;
        for (suspect, is_unusable) in due.into_iter().zip(unusable) {
            let (number, offset) = suspect.place();
            let segment = disk
                .iter()
                .find(|segment| segment_number(segment) == Some(number));
            let result = match segment {
                Some(segment) => gaps::read_again(segment, &suspect).map(Some),
                // Nothing of it can be read.
                None if is_unusable => Ok(Some(true)),
                None => Ok(None),
            };
            match result {
                // It was merged or removed since.
                Ok(None) => {
                    if gaps.clear(number, offset) {
                        changed = Some(gaps.notes());
                    }
                }
                Ok(Some(false)) => {
                    info!(
                        segment = number,
                        offset, "a block that couldn't be read can be read again"
                    );
                    if gaps.clear(number, offset) {
                        changed = Some(gaps.notes());
                    }
                }
                Ok(Some(true)) | Err(_) => {
                    if let Err(error) = &result {
                        warn!(%error, "failed to read again a block that can't be read");
                    }
                    let gap = &suspect.gap;
                    if let Some(notes) = gaps.still_damaged(number, offset) {
                        warn!(
                            series = gap.series.as_ref().map(ToString::to_string),
                            start = gap.start,
                            end = gap.end,
                            points = gap.points,
                            segment = number,
                            offset,
                            fault = gap.fault.as_str(),
                            "points can't be read, so answers that need them say so"
                        );
                        changed = Some(notes);
                    }
                }
            }
        }
        if let Some(notes) = changed {
            self.plan_unreadable_notes(&notes, now);
            self.store_gaps(&notes);
        }
    }

    /// Plans when notes of blocks that the disk couldn't read are read again: after a pause that starts at a second and
    /// doubles up to an hour, so that points that the disk reads again are back in answers by themselves. Forgets the
    /// plans of other notes.
    fn plan_unreadable_notes(&mut self, notes: &[Gap], now: Instant) {
        let places: HashSet<_> = notes
            .iter()
            .filter(|gap| gap.fault == GapFault::Unreadable)
            .filter_map(|gap| gap.block.map(|offset| (gap.segment, offset)))
            .collect();
        self.unreadable_notes
            .retain(|place, _| places.contains(place));
        for place in places {
            self.unreadable_notes.entry(place).or_insert_with(|| {
                let mut retry = Retry::up_to(MAX_MERGE_RETRY);
                (now + retry.fail(), retry)
            });
        }
    }

    /// Ends notes about segments that this database never got once nobody could see their points anymore, because they
    /// would have expired or were deleted. Returns false if that couldn't be stored, and is tried again then. Deletions
    /// must not be forgotten before it was.
    fn end_notes(&mut self, cutoffs: Option<&Cutoffs>, deletions: &Deletions) -> bool {
        let shared = Arc::clone(&self.shared);
        if !shared.gaps.has_wide() || (cutoffs.is_none() && deletions.is_empty()) {
            return true;
        }
        // Whoever makes a limit longer now waits for this, and no note ends after that whose points it keeps.
        let _unchanged = shared.rules.hold();
        let cutoffs = cutoffs.filter(|cutoffs| self.is_current(Some(cutoffs)));
        let ended = match shared.end_notes(cutoffs, deletions) {
            Ok(ended) => ended,
            Err(error) => {
                warn!(%error, "failed to store that points which couldn't be read aren't missed anymore");
                return false;
            }
        };
        for (note, reason) in &ended {
            info!(
                series = note.series.as_ref().map(ToString::to_string),
                start = note.start,
                end = note.end,
                segment = note.segment,
                reason,
                "points that couldn't be read aren't missed anymore, so answers no longer mention them"
            );
        }
        let mut series: Vec<_> = ended
            .iter()
            .filter_map(|(note, _)| note.series.as_ref())
            .collect();
        series.sort_unstable();
        series.dedup();
        for series in series.chunks(KEYS_PER_LOCK) {
            self.remove_series_without_points(series);
        }
        true
    }

    /// Writes the notes about lost points, and makes the manifest require them.
    fn store_gaps(&self, notes: &[Gap]) {
        let shared = &self.shared;
        let generation = shared.gaps.next_generation();
        let stored = shared.with_reserve(|| Ok(store_gaps(&shared.directory, generation, notes)?));
        match stored {
            Ok(()) if !notes.is_empty() => shared.require(RequiredFiles::GAPS),
            Ok(()) => {}
            // Queries still go on without the blocks, and it is tried again with the next change.
            Err(error) => {
                warn!(%error, "failed to store the notes about points that can't be read");
            }
        }
    }

    /// Tries again to read the segments that couldn't be read, if it is time for that.
    fn retry_unusable(&mut self) {
        if self.unusable_at.is_none_or(|time| time > Instant::now()) {
            return;
        }
        // The disk can take long for these, so writes and queries don't wait for it: only what was found goes in place,
        // for those that are still the same. One at a time, and counted, as each has a key of its own for every series
        // until it is in place, and segments often come back together.
        let tries = self.shared.lock_files().store.unusable_to_try();
        #[cfg(test)]
        let _ = self.shared.reach(Stage::UnusableOpening);
        let mut opened = 0_usize;
        for tried in tries {
            if self.shared.signals.is_stopping() {
                break;
            }
            // Counted until the keys that it shares are in the index, which counts them from then on.
            let (reopened, _working) = self.open_counted(tried);
            let mut files = self.shared.lock_files();
            let mut memory = self.shared.write_memory();
            for segment in files.store.put_reopened(vec![reopened], &mut memory.index) {
                info!(path = %segment.path().display(), "a segment that couldn't be read can be read again");
                memory.insert_disk_segment(Arc::clone(&segment), files.store.segments());
                self.index_copies
                    .push_back((Arc::downgrade(&segment), CopyCheck::default()));
                opened += 1;
            }
            // Before anyone reads the segment, or the error that a failed try noted.
            memory.set_unusable(&files.store);
            let places = Shared::rollup_places(&files, memory.disk_segments());
            memory.set_rollups(places);
        }
        let files = self.shared.lock_files();
        let memory = self.shared.read_memory();
        #[cfg(test)]
        {
            // Memory also has segments that aren't in the manifest yet, but the others are in the same order.
            let order = files.store.segments();
            let disk = memory.disk();
            let live = disk
                .iter()
                .filter(|segment| order.iter().any(|live| Arc::ptr_eq(live, segment)));
            let live: Vec<_> = live.collect();
            assert!(
                live.len() == order.len() && live.iter().zip(order).all(|(a, b)| Arc::ptr_eq(a, b))
            );
        }
        let is_left = !files.store.unusable().is_empty();
        drop(memory);
        drop(files);
        self.unusable_tries += 1;
        let pause = UNUSABLE_RETRIES[self.unusable_tries.min(UNUSABLE_RETRIES.len() - 1)];
        self.unusable_at = is_left.then(|| Instant::now() + pause);
        self.count_tries();
        if opened > 0 {
            // They may have to be merged, and rollups can go on past them.
            self.shared.signals.request();
            self.shared.rollup_signals.request();
        }
    }

    /// Opens a segment that couldn't be read again, and counts what its index takes until the result is dropped. If the
    /// start of its file says how many series it has, that is counted before, and without room for it the segment isn't
    /// opened now: it waits for memory, and the next try. A file that doesn't say is counted once it is open.
    fn open_counted(&self, tried: UnusableTry) -> (Reopened, Option<Working>) {
        let Some(series) = tried.series() else {
            let reopened = tried.open();
            let working = reopened
                .series()
                .map(|series| Working::start(&self.shared, series));
            return (reopened, working);
        };
        let needed = series.saturating_mul(WORK_BYTES_PER_SERIES);
        let mut memory = self.shared.write_memory();
        let free = memory.free_for_work();
        if needed > free {
            drop(memory);
            warn!(
                path = %tried.path.display(),
                needed,
                free,
                "a segment that couldn't be read isn't tried again yet, since there isn't room in memory for its index"
            );
            let (needed, free) = (needed as u64, free as u64);
            return (tried.wait_for_memory(needed, free), None);
        }
        let bytes = memory.start_work(series);
        drop(memory);
        let working = Working {
            shared: Arc::clone(&self.shared),
            bytes,
        };
        (tried.open(), Some(working))
    }

    fn next_wait(&self) -> Wait {
        if let Some(checkpoint_at) = self.checkpoint_at {
            let next = self
                .removal_at
                .map_or(checkpoint_at, |time| time.min(checkpoint_at));
            return Wait::Pause(next.saturating_duration_since(Instant::now()));
        }
        let expiry_at = self.can_remove_points().then_some(self.expiry_at);
        // After a failure, looking for points to remove has to wait as well.
        let next = self.merge_at.or(expiry_at);
        let notes_at = self.shared.gaps.has_any().then_some(self.notes_at);
        let damaged_logs_at = self
            .shared
            .has_damaged_logs()
            .then_some(self.damaged_logs_at);
        let unreadable_at = self.unreadable_notes.values().map(|(at, _)| *at).min();
        let gaps_at = self
            .shared
            .gaps
            .next_due()
            .into_iter()
            .chain(notes_at)
            .chain(unreadable_at);
        let next = next
            .into_iter()
            .chain(self.removal_at)
            .chain(self.unusable_at)
            .chain(self.later_index_copies.front().map(|(time, _)| *time))
            .chain(self.kept_due())
            .chain(self.next_let_back())
            .chain(damaged_logs_at)
            .chain(gaps_at)
            .min();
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
            self.checkpoint_at = Some(Instant::now() + retry);
            self.shared.metrics.checkpoint_failures.increment();
            warn!(
                %error,
                ?retry,
                see = "docs/guides/problems/checkpoint-failed.md",
                "failed to move points from memory to disk"
            );
        } else {
            self.checkpoint_retry.delay = None;
            self.checkpoint_at = None;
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
        self.room = Room::default();
        // Only an attempt that ends waiting for room asks again.
        self.shared.wait_for_disk_room(Room::default());
        self.gave_up_for_room = None;
        self.let_back_readable();
        let started = Instant::now();
        let given_up = self.given_up;
        // An earlier attempt may have stopped before this.
        let result = self.use_merged().and_then(|_| self.merge_segments());
        if result.is_err() && self.given_up != given_up {
            // The merged segment that was given up left room, which removing points uses first. This still counts as a
            // failure, so the next attempt to merge waits.
            if let Err(error) = self.remove_points() {
                debug!(%error, "failed to remove points after giving up a merged segment");
            }
        }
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
            self.removal_at = error.is_disk_full().then(|| Instant::now() + REFUSED_RETRY);
        } else if !self.is_failing() {
            self.removal_at = None;
            self.shared.lock_failures().merge.clone_from(&self.damage);
            self.merge_retry.delay = None;
            let is_waiting = self.is_waiting_for_room;
            #[cfg(not(test))]
            let room_period = ROOM_PERIOD;
            #[cfg(test)]
            let room_period = self.shared.hook.room_period.unwrap_or(ROOM_PERIOD);
            self.merge_at = is_waiting.then(|| Instant::now() + room_period);
            if is_waiting {
                // Then it doesn't wait for long once there is room again.
                self.shared.wait_for_disk_room(mem::take(&mut self.room));
            }
        }
        self.shared.lock_failures().is_waiting_for_room = self.is_waiting_for_room;
        self.shared
            .signals
            .report(|state| state.relief_at = relief_at);
    }

    /// Lets segments that were set apart because the disk couldn't read a block be merged again once their pause is over,
    /// and forgets those that are gone. Their pause doubles each time the block still can't be read.
    fn let_back_readable(&mut self) {
        let now = Instant::now();
        let live: HashSet<_> = {
            let files = self.shared.lock_files();
            let segments = files.store.segments().iter();
            segments.map(|segment| segment.path().to_owned()).collect()
        };
        self.unreadable.retain(|path, _| live.contains(path));
        for (path, (at, _)) in &self.unreadable {
            if *at <= now {
                self.damaged.remove(path);
            }
        }
        // A segment that still can't be read is set apart again by the merge that tries it, before the status changes.
        if self.damaged.is_empty() {
            self.damage = None;
        }
    }

    /// When a segment that the disk couldn't read may be merged again next.
    fn next_let_back(&self) -> Option<Instant> {
        let waiting = self.unreadable.iter();
        let waiting = waiting.filter(|(path, _)| self.damaged.contains(*path));
        waiting.map(|(_, (at, _))| *at).min()
    }

    /// Tries again to remove whole segments that expired, after that failed because the disk is full, if writes have
    /// been refused since the last attempt. Merging still waits as after any failure.
    fn try_removal(&mut self) {
        self.removal_at = Some(Instant::now() + REFUSED_RETRY);
        let refusals = self.shared.refusals();
        let is_refusing = refusals != self.refusals_seen || self.shared.disk_shortage().is_some();
        self.refusals_seen = refusals;
        if !is_refusing {
            return;
        }
        self.expiry_at = Instant::now();
        // Whether this round makes room. The checkpoint can still have to see that an earlier one did.
        let earlier = mem::replace(&mut self.has_made_room, false);
        let given_up = self.given_up;
        let result = match self.use_merged() {
            // Its space is free now, and removing points goes on.
            Err(_) if self.given_up != given_up => Ok(None),
            result => result,
        };
        let result = result.and_then(|_| self.remove_points());
        let is_room_made = self.has_made_room;
        self.has_made_room |= earlier;
        match result {
            Ok(()) => {
                self.removal_at = None;
                // The merge that failed may work now, and its failure is no longer true otherwise. Without room, it
                // waits as after any failure, and so does one that was given up for room, or it would fill the disk
                // again.
                if is_room_made && self.gave_up_for_room.is_none() {
                    self.merge_at = Some(Instant::now());
                }
            }
            Err(error) => {
                if !error.is_disk_full() {
                    self.removal_at = None;
                }
                self.shared.metrics.merge_failures.increment();
                debug!(%error, "failed to remove expired segments while writes are refused");
            }
        }
    }

    /// Deletes the oldest files that a start kept for a damaged log, while the disk is so full that writes are refused.
    /// The oldest copies of damaged data go first, and only once the disk was looked at again after the last ones.
    fn remove_kept_logs(&mut self) {
        if self.shared.disk_shortage().is_none() {
            self.shortage_since = None;
            return;
        }
        self.shortage_since.get_or_insert_with(Instant::now);
        if self.kept_due().is_some_and(|due| due > Instant::now()) {
            return;
        }
        // Also if there are none or it fails, so that this thread doesn't try all the time while the disk stays full.
        self.kept_tried_at = Some(Instant::now());
        // A few deletions and a synchronization of the directory, as one.
        match nova_storage::on_disk(|| recovery::remove_oldest_kept(&self.shared.directory)) {
            Ok(Some(note)) => {
                // At once and before it counts, so that the status never shows files that count as deleted.
                self.damaged_logs_at = Instant::now();
                self.read_damaged_logs();
                self.shared.metrics.damaged_logs_removed.increment();
                warn!(
                    log = note.log,
                    reason = note.reason,
                    found_ms = note.found_ms,
                    "deleted the files kept for a damaged log, the oldest ones, because the disk is full"
                );
            }
            Ok(None) => {}
            Err(error) => {
                warn!(%error, "failed to delete the files kept for a damaged log on a full disk");
            }
        }
    }

    /// Reads the notes about damaged logs again when that is due, while the status shows any, so that it no longer
    /// shows those that someone deleted. Off the memory lock, so that the status never waits for the disk.
    fn read_damaged_logs(&mut self) {
        let now = Instant::now();
        if self.damaged_logs_at > now || !self.shared.has_damaged_logs() {
            return;
        }
        self.damaged_logs_at = now + DAMAGED_LOGS_PERIOD;
        self.shared.read_damaged_logs();
    }

    /// When kept files can be deleted next, while the disk is too full for writes.
    fn kept_due(&self) -> Option<Instant> {
        let since = self.shortage_since?;
        let last = self.kept_tried_at.map_or(since, |tried| tried.max(since));
        Some(last + KEPT_PERIOD)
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
        // The new segment gets a copy of its index as well, which is at most as large as those of the inputs.
        let copies: u64 = inputs.iter().map(|input| input.index_copy_bytes()).sum();
        let bytes = bytes + copies;
        let has_room = self.shared.has_room_for_file(bytes, frees_space);
        self.is_waiting_for_room |= !has_room;
        if !has_room {
            self.room.add(bytes, frees_space);
        }
        has_room
    }

    /// Does the same while a merge writes, but without remembering what didn't fit. A merge that stops then gives
    /// back the space it took, and would otherwise start again at once, only to stop again.
    fn has_room_left(&mut self, inputs: &[Arc<DiskSegment>]) -> bool {
        let room = self.room;
        let has_room = self.has_room_for(inputs, 0);
        self.room = room;
        has_room
    }

    /// Moves every sealed segment to disk, oldest first.
    fn checkpoint(&mut self) -> Result<(), EngineError> {
        // First, because the disk can fail or be slow, and then memory is needed most.
        self.shared.release_unused();
        // An earlier attempt may have stopped between these steps.
        self.commit()?;
        loop {
            // Others can have been sealed while the last one was written.
            self.shared.release_unused();
            let Some(sealed) = self.shared.read_memory().oldest_sealed() else {
                return Ok(());
            };
            #[cfg(test)]
            self.shared.reach(Stage::SegmentBegins)?;
            // Sealed points go to a segment only once their log is durable through its end, so that a start never finds
            // them in a segment while it removes a later log after a torn one (RFC 0012). A switch during the loop
            // leaves another log before. If a synchronization of it failed, nothing else makes its points durable, so
            // they go to a segment at once, and no later log is confirmed until the manifest no longer needs it.
            match self.shared.sync_previous(None) {
                Ok(Some(number)) => self.shared.mark_previous_unless_busy(number),
                Ok(None) => {}
                Err(_) if self.shared.has_failed_previous() => {}
                Err(error) => return Err(error.into()),
            }
            let Some(Written { segment, empty }) = self.write_segment(&sealed)? else {
                return Ok(());
            };
            if let Some(segment) = &segment {
                let notes = &mut self.shared.lock_files().notes;
                notes.add(segment, &sealed);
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
        self.shared.release_failed_previous(first_log);
        while self.oldest_log < first_log {
            let keep = self.shared.keep_logs();
            let remove = || logs::retire(&self.shared.directory, self.oldest_log, keep);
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
        let settled = self.settling.check(&rules, self.shared.terms_begun(), now);
        if settled < self.shared.expiry_delay || !rules.can_expire() {
            return None;
        }
        let newest = self.shared.newest()?;
        Some(Cutoffs::new(
            rules,
            now.wall.min(newest).min(self.shared.removal_time()?),
        ))
    }

    /// Does the same, and includes what rollups still need.
    fn removable_with_needs(&mut self) -> Option<Cutoffs> {
        let cutoffs = self.removable()?;
        if cutoffs.rollups().is_empty() {
            return Some(cutoffs);
        }
        let told = self.shared.rollups_waited_for();
        let lacking = self.shared.points_lacking(cutoffs.rollups());
        let files = self.shared.lock_files();
        // A rollup can also be done with segments that can't be read anymore.
        let needs = Needs::new(
            files.store.live_numbers(),
            files.store.rollups(),
            &lacking,
            &self.shared.deletions(),
            told,
        );
        Some(cutoffs.with_needs(needs))
    }

    /// Removes segments that only have points which expired or were deleted.
    fn remove_whole(
        &mut self,
        plan: &Plan,
        segments: &[ListedSegment],
        whole: &[usize],
    ) -> Result<(), EngineError> {
        let whole = whole.iter().map(|&position| &segments[position]);
        let inputs: Vec<_> = whole
            .clone()
            .filter_map(ListedSegment::index)
            .cloned()
            .collect();
        let unlisted = whole.filter_map(|segment| match segment {
            ListedSegment::Unlisted { number, times } => {
                Some((*number, times.map_or(0, |times| times.points)))
            }
            ListedSegment::Readable(_) | ListedSegment::Indexed(_) => None,
        });
        let (unlisted, unlisted_points): (Vec<_>, Vec<_>) = unlisted.unzip();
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
            expired: expired.into_iter().chain(unlisted_points).sum(),
            deleted: deleted.into_iter().sum(),
            inputs,
            unlisted,
            segment: None,
            cutoffs: plan.cutoffs().cloned(),
            frozen,
            is_live: false,
        });
        self.use_merged().map(drop)
    }

    /// Removes expired and deleted points from the segments on disk, as long as that is worthwhile, if it is time for
    /// that or deletions need room.
    fn remove_points(&mut self) -> Result<(), EngineError> {
        if self.shared.signals.take_room_request() && !self.room_for_deletions.was_useless {
            self.expiry_at = Instant::now();
        }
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
        let result = self.look_for_points();
        if !matches!(result, Ok(Look::Interrupted)) {
            self.finish_look();
        }
        result.map(drop)
    }

    /// Decides when to look again after a look that made room for deletions.
    fn finish_look(&mut self) {
        let room = mem::take(&mut self.room_for_deletions);
        let Some(since) = room.since else {
            return;
        };
        let took = since.elapsed();
        self.room_for_deletions.was_useless = !room.freed.is_part(USEFUL_PART);
        if self.room_for_deletions.was_useless {
            // At least half of the time is for everything else.
            self.expiry_at = self.expiry_at.max(Instant::now() + took);
        }
        // Not only at the end of the round, because a long merge can follow.
        let next = self.next_room_at();
        self.shared.signals.report(|state| {
            state.room = RoomTimes {
                since: None,
                next,
                took,
            };
        });
        if self.room_for_deletions.was_useless {
            return;
        }
        // Those that were refused meanwhile have room now, unless as many others came.
        self.shared.signals.take_room_request();
        if self.shared.deletions().are_many() {
            self.expiry_at = Instant::now();
        }
    }

    /// Returns when the next look can make room for deletions, if it can't at once.
    fn next_room_at(&self) -> Option<Instant> {
        let looks_at = self
            .room_for_deletions
            .was_useless
            .then_some(self.expiry_at);
        looks_at.max(self.merge_at)
    }

    /// Looks once for points to remove, and removes them.
    fn look_for_points(&mut self) -> Result<Look, EngineError> {
        let deletions = self.shared.deletions();
        if deletions.are_many() {
            let since = *self
                .room_for_deletions
                .since
                .get_or_insert_with(Instant::now);
            self.shared
                .signals
                .report(|state| state.room.since = Some(since));
        }
        let expired = self.removable();
        // Notes have to know of deletions before those are forgotten.
        let is_noted = self.end_notes(expired.as_ref(), &deletions);
        self.seal_old_points();
        let cutoffs = self.removable_with_needs();
        if cutoffs.is_none() && deletions.is_empty() {
            return Ok(Look::Over);
        }
        let now = self.shared.now().wall;
        let mut plan = Plan::new(cutoffs, deletions, now);
        // One that can't be written again must not keep others from being deleted.
        let mut blocked = self.damaged.clone();
        let mut first_error = None;
        let given_up = self.given_up;
        let mut has_removed = false;
        // Until the rules or the clock change, or the plan is out of date. Without limits, only deleted points are
        // removed.
        while self.given_up == given_up
            && (plan.cutoffs().is_none() || self.is_current(plan.cutoffs()))
        {
            let segments = self.listed(&mut plan);
            for segment in segments.iter().filter_map(ListedSegment::index) {
                if plan.measure(segment) && !self.let_checkpoint_run() {
                    // The next attempt goes on at once.
                    self.expiry_at = Instant::now();
                    return Ok(Look::Interrupted);
                }
            }
            let whole = plan.whole(&segments);
            if !whole.is_empty() {
                self.remove_or_release(&plan, &segments, &whole)?;
                has_removed = true;
                continue;
            }
            if self.is_failing() {
                break;
            }
            let (position, older) = if let Some(position) = plan.next_deletion(&segments, &blocked)
            {
                // Expired points are left out too where the older ones allow it.
                (position, &segments[..position])
            } else if let Some(position) = plan.next_rewrite(&segments, &blocked) {
                // None of them is in the way, which is how this one was chosen.
                (position, &[][..])
            } else {
                if is_noted {
                    self.retire_finished(&plan, false)?;
                }
                break;
            };
            let Some(input) = segments[position].readable().cloned() else {
                break;
            };
            let path = input.path().to_owned();
            if !self.has_room_for(std::slice::from_ref(&input), input.file_bytes()) {
                // A smaller one may fit.
                blocked.insert(path);
                continue;
            }
            let keep = Keep::new(plan.cutoffs().cloned(), older);
            match self.merge_or_skip(vec![Arc::clone(&input)], &keep) {
                Ok(Attempt::Over(replacement)) => {
                    blocked.extend(self.damaged.iter().cloned());
                    has_removed = true;
                    // The plan and this share what rollups need.
                    drop(keep);
                    if let Some(replacement) = replacement {
                        plan.note_rewritten(&input, &replacement);
                    }
                    // Those that need room don't have to wait until all others are written.
                    if is_noted && self.room_for_deletions.since.is_some() {
                        self.retire_finished(&plan, true)?;
                    }
                }
                Ok(Attempt::Stopped) => {
                    self.expiry_at = Instant::now();
                    return Ok(Look::Interrupted);
                }
                // What was written has to be used or given up first.
                Err(error) if self.merged.is_some() => return Err(error),
                Err(error) => {
                    blocked.insert(path);
                    first_error.get_or_insert(error);
                }
            }
        }
        // Only once nothing else makes room. After something did, the next look knows whether that was enough.
        if !has_removed
            && let Some(expired) = &expired
            && self.shared.give_up_waiting_values(expired)?
        {
            self.expiry_at = Instant::now();
        }
        first_error.map_or(Ok(Look::Over), Err)
    }

    /// Takes the deletions off the list whose points are gone from all files. Each time writes the whole list, so
    /// `is_early` leaves that for later unless it makes much room.
    fn retire_finished(&mut self, plan: &Plan, is_early: bool) -> Result<(), EngineError> {
        let mut files = self.shared.lock_files();
        // Others can have become part of the database while the checkpoint ran. They belong to the first log as it is
        // now, and a deletion that applies to one of them isn't finished.
        let segments = files.store.listed();
        let finished = plan.finished_deletions(&segments, files.store.first_log());
        let size = self.shared.deletions().size_of(&finished);
        if size == Size::default() || (is_early && !size.is_part(USEFUL_PART)) {
            return Ok(());
        }
        let freed = self.shared.retire_deletions(&mut files, &finished)?;
        self.room_for_deletions.freed = self.room_for_deletions.freed + freed;
        Ok(())
    }

    /// Returns all live segments, after telling the plan which ones have to stay as they are now.
    fn listed(&self, plan: &mut Plan) -> Vec<ListedSegment> {
        let files = self.shared.lock_files();
        plan.set_busy(files.notes.in_round().clone());
        files.store.listed()
    }

    /// Removes segments as a whole. If the disk is too full even for that, deletes the file of one of them first.
    fn remove_or_release(
        &mut self,
        plan: &Plan,
        segments: &[ListedSegment],
        whole: &[usize],
    ) -> Result<(), EngineError> {
        match self.remove_whole(plan, segments, whole) {
            Err(error) if self.can_release(&error) => {
                // Nothing was written for it.
                self.merged = None;
                if self.release(plan, segments, whole)? {
                    Ok(())
                } else {
                    Err(error)
                }
            }
            result => result,
        }
    }

    /// Returns whether a failure to remove whole segments can be overcome by deleting the file of one of them first: the
    /// disk is too full for the manifest, the space that was kept for this is gone, and nothing was written for it.
    fn can_release(&self, error: &EngineError) -> bool {
        let merged = self.merged.as_ref();
        let is_unwritten = merged.is_some_and(|merged| merged.segment.is_none() && !merged.is_live);
        error.is_disk_full() && is_unwritten && !self.shared.reserve.exists()
    }

    /// Deletes the file of one segment whose points have all expired, before the manifest stops listing it, so that
    /// there is room for the manifest. Returns false if there is none whose copy of the index can be read, or the plan
    /// isn't right anymore.
    ///
    /// The copy of its index stays until the manifest no longer lists the segment. After a restart, it says that the
    /// points have expired, and the segment is removed then. Nothing uses the file anymore when it goes: reads, backups,
    /// and copies for replicas keep it until they are done.
    fn release(
        &mut self,
        plan: &Plan,
        segments: &[ListedSegment],
        whole: &[usize],
    ) -> Result<bool, EngineError> {
        let shared = Arc::clone(&self.shared);
        // As for removing them: whoever changes a rule waits for this, and the plan has to hold with the clock and the
        // rules as they are now.
        let _unchanged = shared.rules.hold();
        if plan.cutoffs().is_none() || !self.is_current(plan.cutoffs()) {
            return Ok(false);
        }
        let mut files = shared.lock_files();
        for &position in whole {
            let Some(segment) = segments[position].readable() else {
                continue;
            };
            let is_busy = files.notes.in_round().contains(segment.path());
            if is_busy || !has_expired(plan, segment) || !files.store.release(segment)? {
                continue;
            }
            #[cfg(test)]
            let _ = shared.reach(Stage::FileReleased);
            // The attempt to remove it has noted which values are final now.
            shared.show_frozen_values(files.store.rollups());
            let mut memory = shared.write_memory();
            memory.replace_disk_segments(std::slice::from_ref(segment), None);
            memory.set_unusable(&files.store);
            let places = Shared::rollup_places(&files, memory.disk_segments());
            memory.set_rollups(places);
            drop(memory);
            drop(files);
            self.unusable_at
                .get_or_insert_with(|| Instant::now() + UNUSABLE_RETRIES[0]);
            warn!(
                path = %segment.path().display(),
                see = "docs/guides/problems/disk-full.md",
                "the disk is full and the space that was kept for this is used up, so the file of a segment whose \
                 points have all expired is deleted before the manifest no longer lists it"
            );
            return Ok(true);
        }
        Ok(false)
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

    /// Moves points to disk that have been in memory for long. Their age counts from when this thread first saw them,
    /// also if a write held the log's lock then.
    fn seal_old_points(&mut self) {
        let now = self.shared.now().steady;
        let number = {
            let memory = self.shared.read_memory();
            if memory.active().is_empty() {
                self.memory_since = None;
                return;
            }
            memory.active().log()
        };
        let since = match self.memory_since {
            Some((seen, since)) if seen == number => since,
            _ => {
                self.memory_since = Some((number, now));
                return;
            }
        };
        let age = now.saturating_sub(since);
        let rules = self.shared.rules.get();
        let is_old = age >= MAX_MEMORY_AGE && rules.can_expire();
        let mut rollups = rules.rollups().active();
        let is_wanted =
            age >= MAX_ROLLUP_DELAY && rollups.any(|rule| self.shared.has_points_in_memory(rule));
        if !is_old && !is_wanted {
            return;
        }
        // A write that holds the lock may be waiting for this thread, so the next write moves the points then. A busy
        // log could otherwise keep them in memory for many looks.
        let Some(mut log) = self.shared.try_lock_log() else {
            self.shared.want_move(number);
            return;
        };
        // Carrying out a command can wait for this thread. The next write does it, and then moves the points.
        if log.unfinished.is_some() {
            self.shared.want_move(number);
        } else if log.number == number {
            self.shared.replace_log(&mut log);
        }
    }

    fn merge_segments(&mut self) -> Result<(), EngineError> {
        let mut removed = Ok(());
        loop {
            // Here, so that it has its turn even if there is always something to merge. If it fails,
            // merging may still work.
            if let Err(error) = self.remove_points() {
                // Merging can't go on while that waits, nor write more after one was given up for room.
                if self.merged.is_some() || self.gave_up_for_room.is_some() {
                    return Err(error);
                }
                removed = Err(error);
            }
            self.keep_reserve();
            let (segments, divided) = self.sizes_to_merge();
            // Also when this merge fails or has no room: then it still waits.
            self.count_waiting(&segments, &divided);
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
            let cutoffs = self.removable_with_needs();
            let listed = self.shared.lock_files().store.listed();
            let mut positions = listed.iter();
            let first = &segments[range.start];
            let start = positions.position(|segment| {
                let segment = segment.readable();
                segment.is_some_and(|segment| Arc::ptr_eq(segment, first))
            });
            let keep = Keep::new(cutoffs, &listed[..start.unwrap_or(listed.len())]);
            if matches!(self.merge_or_skip(inputs, &keep)?, Attempt::Stopped) {
                return Ok(());
            }
        }
    }

    /// Counts the merges that wait, for the status and [`Engine::preview_merge`](crate::Engine::preview_merge).
    fn count_waiting(&self, segments: &[Arc<DiskSegment>], divided: &Divided) {
        let waiting = &self.shared.metrics.waiting_merges;
        waiting.count(divided, |position| segments[position].points());
    }

    /// Returns the segments on disk, and their sizes as the merge policy sees them: with [`FINISHED_BYTES`] for those
    /// that can't be merged now, and between those that no merge may join.
    fn sizes_to_merge(&self) -> (Vec<Arc<DiskSegment>>, Divided) {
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
        (segments, divided)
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

    /// Lets a merged segment replace its inputs, or remembers that one of them is damaged. If something else is more
    /// important, it ends with another call of [`Checkpointer::try_merge`].
    fn merge_or_skip(
        &mut self,
        inputs: Vec<Arc<DiskSegment>>,
        keep: &Keep,
    ) -> Result<Attempt, EngineError> {
        let merged = self.merge(inputs, keep);
        if !matches!(merged, Ok(Some(_))) {
            self.shared.lock_files().notes.start_merge(&[]);
        }
        match merged {
            Ok(None) => Ok(Attempt::Stopped),
            Ok(merged) => {
                self.merged = merged;
                self.shared.reach(Stage::MergePublished)?;
                self.use_merged().map(Attempt::Over)
            }
            Err(EngineError::Storage(StorageError::DamagedBlock(damage))) => {
                warn!(%damage, see = "docs/guides/problems/merge-failed.md", "a segment cannot be merged");
                self.shared.metrics.merge_failures.increment();
                self.damage = Some(damage.to_string());
                if damage.fault == BlockFault::Unreadable {
                    let waiting = self.unreadable.entry(damage.path.clone());
                    let (at, retry) =
                        waiting.or_insert_with(|| (Instant::now(), Retry::up_to(MAX_MERGE_RETRY)));
                    *at = Instant::now() + retry.fail();
                }
                self.damaged.insert(damage.path);
                Ok(Attempt::Over(None))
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
        // What a merge holds is the index of the segment it writes, an entry for each series however many inputs have
        // it, and it reads one series of its inputs at a time. It has at least as many as its largest input, and more
        // are counted as they come, an eighth more at a time.
        let mut counted = inputs
            .iter()
            .map(|input| input.series().len())
            .max()
            .unwrap_or(0);
        let mut working = Working::start(&self.shared, counted);
        #[cfg(test)]
        let _ = self.shared.reach(Stage::MergeChosen);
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
            if merge.series() > counted {
                let more = (counted / 8).max(MERGE_SERIES_COUNTED);
                working.add(more);
                counted += more;
            }
            self.shared.reach(Stage::Merging)?;
            // The new segments follow all inputs, so the merge can go on afterwards.
            if !self.let_checkpoint_run() || !self.has_room_left(&inputs) {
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
            unlisted: Vec::new(),
            segment: segment.map(Arc::new),
            expired,
            deleted,
            cutoffs: keep.cutoffs.clone(),
            frozen,
            is_live: false,
        }))
    }

    /// Lets the merged segment, if there is one, replace its inputs, and returns it. Then removes the series from the
    /// index that have no points left.
    ///
    /// If points were left out that may be needed now, because the rules or the clock were changed, or because a
    /// rollup needs them, it is given up instead. Whoever planned it has to plan again.
    fn use_merged(&mut self) -> Result<Option<Arc<DiskSegment>>, EngineError> {
        let Some(mut merged) = self.merged.take() else {
            return Ok(None);
        };
        if !merged.is_live {
            match self.make_live(&merged) {
                Ok(true) => merged.is_live = true,
                Ok(false) => {
                    self.shared.lock_files().notes.start_merge(&[]);
                    self.given_up += 1;
                    self.expiry_at = Instant::now();
                    return Ok(None);
                }
                Err(error) => {
                    if !self.give_up_for_room(&merged, &error) {
                        self.merged = Some(merged);
                    }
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
        let mut files = self.shared.lock_files();
        files.notes.start_merge(&[]);
        let mut memory = self.shared.write_memory();
        memory.replace_disk_segments(&merged.inputs, merged.segment.clone());
        // Some of them may have been segments that couldn't be read.
        memory.set_unusable(&files.store);
        let places = Shared::rollup_places(&files, memory.disk_segments());
        memory.set_rollups(places);
        let has_unusable = !files.store.unusable().is_empty();
        drop(memory);
        drop(files);
        if !has_unusable {
            self.unusable_at = None;
        }
        for segment in &merged.unlisted {
            info!(
                segment,
                "a segment that can't be read isn't looked for anymore, since all of its points would have expired"
            );
        }
        // Writes may wait for the memory that this freed.
        self.shared.signals.report(|_| ());
        if merged.expired > 0 || merged.deleted > 0 {
            self.remove_unused_series(&merged);
        }
        let replacement = merged.segment.clone();
        // The inputs' files are removed here, or by the last read that still uses them.
        drop(merged);
        self.shared.reach(Stage::MergedFilesRemoved)?;
        Ok(replacement)
    }

    /// Gives up a merged segment that the manifest doesn't list, after the manifest couldn't be written because the disk is
    /// full and the space that was kept for this is gone. Its file goes once nothing uses it, and its inputs stay. Returns
    /// false if that can't be done now, because the manifest on disk may already list it.
    ///
    /// Otherwise, every attempt to list it fails, and nothing else is tried before it, so the disk would stay full.
    fn give_up_for_room(&mut self, merged: &Merged, error: &EngineError) -> bool {
        let Some(segment) = &merged.segment else {
            return false;
        };
        if !error.is_disk_full() || self.shared.reserve.exists() {
            return false;
        }
        let mut files = self.shared.lock_files();
        // This writes the manifest again first if a copy of the new one may be in place, which fails as well then.
        if files.store.abandon(Some(segment)).is_err() {
            return false;
        }
        files.notes.start_merge(&[]);
        drop(files);
        #[cfg(test)]
        let _ = self.shared.reach(Stage::MergeGivenUp);
        self.given_up += 1;
        self.gave_up_for_room = Some(Instant::now());
        self.expiry_at = Instant::now();
        warn!(
            path = %segment.path().display(),
            see = "docs/guides/problems/disk-full.md",
            "the disk is full and the space that was kept for this is used up, so a merged segment that isn't listed yet \
             is deleted and its inputs stay"
        );
        true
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
        let told = self.shared.rollups_waited_for();
        let is_needed =
            needs.is_some_and(|needs| !needs.include(&self.shared.deletions(), told.as_ref()));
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
                None => files
                    .store
                    .remove_with_unlisted(&merged.inputs, &merged.unlisted)?,
            }
            Ok(())
        })?;
        files
            .notes
            .replace(&merged.inputs, merged.segment.as_deref());
        // Before reads miss the points that are gone.
        self.shared.show_frozen_values(files.store.rollups());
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

/// Returns whether all points of a segment that the plan measured have expired, and none of them was deleted instead.
fn has_expired(plan: &Plan, segment: &DiskSegment) -> bool {
    let (expired, deleted) = plan.points(segment);
    deleted == 0 && expired == segment.points()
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

pub mod give_up;
#[cfg(test)]
mod index_copy_tests;
#[cfg(test)]
mod relief_tests;

#[cfg(test)]
mod around_lost_tests;
#[cfg(test)]
mod meanwhile_tests;
#[cfg(test)]
mod room_tests;

#[cfg(test)]
pub mod tests {
    use std::{
        collections::{BTreeMap, HashSet},
        fs,
        hash::Hash,
        io::Error,
        panic::{self, AssertUnwindSafe},
        path::{Path, PathBuf},
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        thread,
        time::{Duration, Instant, SystemTime},
    };

    use nova_query::{Cancellation, Limits, Query, Selection, TimeRange};
    use nova_storage::SegmentStore;
    use nova_types::{Point, SeriesKey};
    use proptest::prelude::*;
    use tempfile::{TempDir, tempdir};

    use super::{DiskSegment, RoomTimes, Stage};
    use crate::{
        Engine, EngineLimits, Hook, MemoryLimits, PreparedWrite, RepairOptions,
        SEGMENTS_DIRECTORY_NAME, UnclearStart, inspect_logs, logs,
        merge_policy::{FAN_OUT, MergePreview},
        repair_logs,
        retention::tests::{DAY, START, Setup, let_it_run, read, wait_until, write},
    };

    /// The mark at the end of a complete log, with its header.
    pub const END_MARK_BYTES: usize = 12 + 19;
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

    #[test]
    fn clients_are_told_how_long_room_takes() {
        let now = Instant::now() + Duration::from_secs(1_000);
        let seconds = Duration::from_secs;
        let left = |since: Option<u64>, next: Option<u64>, took| {
            let since = since.map(|ago| now.checked_sub(seconds(ago)).unwrap());
            let next = next.map(|later| now + seconds(later));
            RoomTimes { since, next, took }.left(now).as_secs()
        };
        // Nothing is known yet.
        assert_eq!(left(None, None, Duration::ZERO), 1);
        // It begins at once, or later.
        assert_eq!(left(None, None, Duration::from_millis(7_100)), 8);
        assert_eq!(left(None, Some(40), seconds(8)), 48);
        // It has begun, and takes longer than the last time in the end.
        assert_eq!(left(Some(3), None, seconds(8)), 5);
        assert_eq!(left(Some(20), None, seconds(8)), 20);
        assert_eq!(left(None, Some(3_600), seconds(8)), 300);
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
    /// to the marker for log 0, and every segment has the copy of its index, next to both copies of the manifest.
    pub fn wait_until_idle(engine: &Engine) {
        let directory = &engine.shared.directory;
        wait_until("the background thread", || engine.shared.signals.is_idle());
        let active = engine.shared.lock_log().number;
        assert!(engine.shared.read_memory().oldest_sealed().is_none());
        assert!((1..active).all(|number| !logs::path(directory, number).exists()));
        assert!(active == 0 || nova_storage::Wal::is_moved(logs::path(directory, 0)).unwrap());
        let segments = engine.shared.read_memory().disk();
        let files = list_files(&directory.join("segments")).unwrap();
        // Each segment with the copy of its index, both copies of the manifest, and the times of the segments.
        assert_eq!(files.len(), 2 * segments.len() + 3, "{files:?}");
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

    /// A test that copies a directory after a crash must not take an error of the system for lost points, nor wait for
    /// ever.
    #[test]
    #[should_panic(expected = "the system failed to copy")]
    fn a_copy_that_the_system_refuses_ends_the_test_with_its_error() {
        let directory = tempdir().unwrap();
        let file = directory.path().join("file");
        fs::write(&file, "not a directory").unwrap();
        copy_at_one_moment(&file);
    }

    /// Every attempt finds that something is gone, as if the directory changed all the time.
    #[test]
    #[should_panic(expected = "never stopped changing while it was copied")]
    fn a_copy_that_never_agrees_with_its_source_ends_the_test() {
        copy_at_one_moment(&tempdir().unwrap().path().join("gone"));
    }

    /// Returns the second copy of a small file, such as `RULES`.
    pub fn second_copy(path: &Path) -> PathBuf {
        let mut name = path.as_os_str().to_owned();
        name.push(nova_storage::SECOND_SUFFIX);
        PathBuf::from(name)
    }

    /// Writes both copies of a small file, as if both were damaged in the same way.
    pub fn write_both(path: &Path, bytes: &[u8]) {
        fs::write(path, bytes).unwrap();
        fs::write(second_copy(path), bytes).unwrap();
    }

    /// Removes both copies of a small file.
    pub fn remove_both(path: &Path) {
        fs::remove_file(path).unwrap();
        fs::remove_file(second_copy(path)).unwrap();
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

    /// Copies a data directory as it is at one moment, even if another thread is changing it. An error of the system,
    /// such as a full disk, ends the test with its message, so that it isn't taken for a fault of what the test checks.
    pub fn copy_at_one_moment(from: &Path) -> TempDir {
        let system_error = |error: std::io::Error| -> ! {
            panic!(
                "the system failed to copy {} for an image of a crash, so the test can't go on: {error}",
                from.display()
            )
        };
        for _ in 0..1_000 {
            let copy = tempdir().unwrap_or_else(|error| system_error(error));
            let attempt = fs::create_dir(copy.path().join("segments"))
                .and_then(|()| list_files(from))
                .and_then(|files| {
                    for path in files.keys() {
                        let to = copy.path().join(path.strip_prefix(from).unwrap());
                        fs::create_dir_all(to.parent().unwrap())?;
                        fs::copy(path, to)?;
                    }
                    Ok(files == list_files(from)?)
                });
            match attempt {
                Ok(true) => return copy,
                // A file that disappears during the attempt is an error, and also leads to another.
                Ok(false) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => system_error(error),
            }
        }
        panic!(
            "{} never stopped changing while it was copied",
            from.display()
        )
    }

    /// Lets warnings and information be formatted from now on, in every thread, and prints nothing. Otherwise, no test
    /// would run the code that describes a failure or a recovery. [`Logged`] keeps what some threads log.
    pub fn format_warnings() {
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(|| LogWriter);
        // Another test may have done this already.
        let _ = subscriber.try_init();
    }

    /// The threads whose lines are kept, and where. Each thread has an id of its own, which isn't used again.
    type Watched = Vec<(thread::ThreadId, std::sync::Weak<Mutex<Vec<String>>>)>;

    static WATCHED: Mutex<Watched> = Mutex::new(Vec::new());

    fn watched() -> std::sync::MutexGuard<'static, Watched> {
        let mut watched = WATCHED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        watched.retain(|(_, lines)| lines.strong_count() > 0);
        watched
    }

    /// Gets each line that is logged, in the thread that logs it, and keeps it if that thread is watched.
    struct LogWriter;

    impl std::io::Write for LogWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let id = thread::current().id();
            let watched = watched();
            let lines = watched.iter().find(|(watched, _)| *watched == id);
            if let Some(lines) = lines.and_then(|(_, lines)| lines.upgrade()) {
                let line = String::from_utf8_lossy(bytes).into_owned();
                lines.lock().unwrap().push(line);
            }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// What some threads logged since they were watched. The logger is the same for every test, so each test watches the
    /// threads of its own engine. Clones share the lines, which are forgotten with the last one.
    #[derive(Clone)]
    pub struct Logged(Arc<Mutex<Vec<String>>>);

    impl Logged {
        pub fn new() -> Self {
            format_warnings();
            Self(Arc::default())
        }

        /// Keeps what the calling thread logs from now on. A hook calls this in the thread that it is called in.
        pub fn watch_this_thread(&self) {
            let id = thread::current().id();
            let mut watched = watched();
            if !watched.iter().any(|(watched, _)| *watched == id) {
                watched.push((id, Arc::downgrade(&self.0)));
            }
        }

        /// Returns the lines that have `message`.
        pub fn lines(&self, message: &str) -> Vec<String> {
            let lines = self.0.lock().unwrap();
            lines
                .iter()
                .filter(|line| line.contains(message))
                .cloned()
                .collect()
        }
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
                if matches!(
                    stage,
                    Stage::Append
                        | Stage::SpaceNeeded
                        | Stage::LogCreating
                        | Stage::SegmentBegins
                        | Stage::MergeChosen
                ) {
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
        // The old log is synchronized through its end after a new log starts. Each write synchronizes the new one by
        // itself.
        let expected = STAGES.into_iter().chain([Stage::PreviousLogSync]).collect();
        assert_eq!(stages, expected);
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
            segment_age: std::time::Duration::ZERO,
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
    fn a_preview_says_what_merging_then_does() {
        let directory = tempdir().unwrap();
        let fail = |stage| match stage {
            Stage::Merging => Err(Error::other("injected failure")),
            _ => Ok(()),
        };
        let engine = Engine::open_with_hook(directory.path(), limits(500), hook(fail)).unwrap();
        for start in 0..FAN_OUT {
            assert_eq!(engine.preview_merge(), MergePreview::default());
            let first = i64::try_from(start * 500).unwrap();
            engine.commit_one(batch(first, 500)).unwrap();
            wait_until("a segment", || engine.disk_segment_count() == start + 1);
        }
        wait_until("a merge", || engine.status().merge_failure.is_some());
        let (preview, status) = (engine.preview_merge(), engine.status());
        let expected = MergePreview {
            merges: 1,
            segments: FAN_OUT,
            points: u64::try_from(FAN_OUT * 500).unwrap(),
            bytes: status.disk_bytes,
        };
        assert_eq!(preview, expected);
        assert_eq!(preview.merges, status.merges_waiting);
        assert_eq!(preview.bytes, status.merge_waiting_bytes);
        drop(engine);

        let engine = Engine::open_with_limits(directory.path(), limits(500)).unwrap();
        wait_until("the merge", || engine.disk_segment_count() == 1);
        wait_until_idle(&engine);
        assert_eq!(engine.preview_merge(), MergePreview::default());
        let merged = engine.shared.read_memory().disk()[0].points();
        assert_eq!(merged, preview.points);
        assert_complete(&engine, i64::try_from(FAN_OUT * 500).unwrap());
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

    /// A merge counts each series once, also if every input has it: it holds an entry for each in the index of the
    /// segment it writes, and reads one series of its inputs at a time.
    #[test]
    fn a_merge_counts_each_series_once() {
        let directory = tempdir().unwrap();
        let (started, has_started) = mpsc::channel();
        let (resume, is_resumed) = mpsc::channel();
        let is_resumed = Mutex::new(is_resumed);
        let paused = AtomicBool::new(false);
        let observe = hook(move |stage| {
            if stage == Stage::Merging && !paused.swap(true, Ordering::Relaxed) {
                started.send(()).unwrap();
                is_resumed.lock().unwrap().recv().unwrap();
            }
            Ok(())
        });
        let engine = Engine::open_with_hook(directory.path(), limits(4), observe).unwrap();
        // Each segment has the same two series.
        for start in 0..3 {
            let records = (start * 2..start * 2 + 2).flat_map(|timestamp| {
                (0..2).map(move |index| (series(index), Point::new(timestamp, 1.0)))
            });
            engine
                .commit_one(PreparedWrite::batch(records).unwrap())
                .unwrap();
        }
        has_started.recv().unwrap();
        let counted = {
            let memory = engine.shared.read_memory();
            memory.counted_bytes() - memory.bytes()
        };
        assert_eq!(counted, 2 * crate::memory::WORK_BYTES_PER_SERIES);
        resume.send(()).unwrap();
        wait_until_idle(&engine);
        assert_complete(&engine, 6);
    }

    /// A merge of segments with different series writes more than its largest input has, and counts those as they
    /// come: after each series, at least as many as it has written.
    #[test]
    fn a_merge_counts_series_that_its_largest_input_lacks() {
        let directory = tempdir().unwrap();
        let (paused, is_paused) = mpsc::channel();
        let (resume, is_resumed) = mpsc::channel();
        let is_resumed = Mutex::new(is_resumed);
        let done = Arc::new(AtomicBool::new(false));
        let is_done = Arc::clone(&done);
        let observe = hook(move |stage| {
            if stage == Stage::Merging && !is_done.load(Ordering::Relaxed) {
                paused.send(()).unwrap();
                is_resumed.lock().unwrap().recv().unwrap();
            }
            Ok(())
        });
        let engine = Engine::open_with_hook(directory.path(), limits(4), observe).unwrap();
        // Each segment has another series.
        for index in 0..3 {
            let records = (0..4).map(|timestamp| (series(index), Point::new(timestamp, 1.0)));
            engine
                .commit_one(PreparedWrite::batch(records).unwrap())
                .unwrap();
        }
        // The merge writes one series in each step, and pauses after each.
        let mut written = 0;
        while is_paused.recv_timeout(Duration::from_secs(2)).is_ok() {
            written += 1;
            let counted = {
                let memory = engine.shared.read_memory();
                memory.counted_bytes() - memory.bytes()
            };
            assert!(
                counted >= written * crate::memory::WORK_BYTES_PER_SERIES,
                "{counted} after {written} series"
            );
            resume.send(()).unwrap();
        }
        // Later merges, if any, don't pause, and one that paused just before goes on.
        done.store(true, Ordering::Relaxed);
        let _ = resume.send(());
        assert!(written >= 2, "{written}");
        wait_until_idle(&engine);
        let points = engine.range(&series(2), 0, i64::MAX).unwrap();
        assert_eq!(points.len(), 4);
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
        // A new log needs the old one synchronized with its end, as any disk that can take writes does.
        let fail = hook(|stage| match stage {
            Stage::Append | Stage::Describe | Stage::LogSync | Stage::PreviousLogSync => Ok(()),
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
            Stage::LogCreating
            | Stage::LogCreated
            | Stage::SpaceNeeded
            | Stage::Append
            | Stage::Describe
            | Stage::LogSync
            | Stage::PreviousLogSync => Ok(()),
            _ => Err(Error::other("injected failure")),
        });
        let engine = Engine::open_with_hook(directory.path(), limits(4), fail).unwrap();
        for timestamp in 0..10 {
            let point = Point::new(timestamp, 1.0);
            engine.write(series(0), &point).unwrap();
        }
        drop(engine);

        // Four points in each of the first two logs, which end with a point that is now cut short, before the mark that
        // says the log is complete. A start would keep them as they are, and go on. `repair` repairs them.
        for number in 0..2 {
            let path = logs::path(directory.path(), number);
            let log = fs::read(&path).unwrap();
            fs::write(&path, &log[..log.len() - END_MARK_BYTES - 1]).unwrap();
        }
        let points = |reports: Vec<nova_storage::LogReport>| -> Vec<_> {
            let summary = |report: &nova_storage::LogReport| (report.points, report.damage.len());
            reports.iter().map(summary).collect()
        };
        let found = inspect_logs(directory.path(), UnclearStart::Refuse).unwrap();
        let found = points(found.into_iter().map(|(_, report)| report).collect());
        assert_eq!(found, [(3, 1), (3, 1), (2, 0)]);
        let repaired = repair_logs(directory.path(), RepairOptions::default()).unwrap();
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
    fn a_damaged_block_is_left_out_noted_and_back_once_it_can_be_read() {
        format_warnings();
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

        // Reads go on without the block, and the background thread notes it.
        assert!(engine.range(&series(0), i64::MIN, i64::MAX).is_ok());
        wait_until("a note about the block", || {
            engine.shared.gaps.notes().len() == 1
        });
        assert!(engine.range(&series(0), 13, 13).is_ok());
        assert!(engine.range(&series(1), i64::MIN, i64::MAX).is_ok());
        assert_eq!(engine.status().gaps, 1);
        drop(engine);

        // The note lasts, and the manifest requires it.
        let gaps = directory.path().join("GAPS");
        let note = fs::read(&gaps).unwrap();
        fs::remove_file(&gaps).unwrap();
        let error = Engine::open_with_limits(directory.path(), limits(4))
            .err()
            .unwrap();
        assert_eq!(error.code(), "MISSING_GAPS");
        fs::write(&gaps, &note).unwrap();

        // Once the block can be read, the note goes after the next start, and everything is there.
        damage_block(&first, 0);
        let engine = Engine::open_with_limits(directory.path(), limits(4)).unwrap();
        // A note was stored, and then none.
        let stored = || nova_storage::load_gaps(directory.path()).unwrap();
        wait_until("the note to go", || stored() == (2, Vec::new()));
        assert_eq!(engine.status().gaps, 0);
        check(&engine, &model, "with the block back");
    }

    /// Tests that wait for the background thread for too long show this.
    #[test]
    fn an_idle_background_thread_says_so() {
        let directory = tempdir().unwrap();
        let engine = Engine::open_with_limits(directory.path(), limits(4)).unwrap();
        wait_until_idle(&engine);
        let state = engine.shared.signals.describe();
        assert!(state.starts_with("busy false, "), "{state}");
        assert!(state.ends_with(", next merge in None"), "{state}");
    }

    /// A read can find a block damaged in a segment that a merge replaces before the block is read again. Then nothing
    /// is left to note.
    #[test]
    fn a_block_of_a_segment_that_was_merged_since_gets_no_note() {
        let directory = tempdir().unwrap();
        let engine = Engine::open_with_limits(directory.path(), limits(4)).unwrap();
        let mut model = Model::new();
        let mut operations = operations().into_iter().cycle();
        let mut write_until = |is_done: &dyn Fn() -> bool| {
            let is_reached = operations.by_ref().take(1000).any(|operation| {
                apply(&engine, &mut model, &operation);
                wait_until_idle(&engine);
                is_done()
            });
            assert!(is_reached, "too few segments");
        };
        write_until(&|| engine.disk_segment_count() == 1);
        // Opened apart from the engine, which would keep the file for as long as a view has its own.
        let path = engine.shared.read_memory().disk()[0].path().to_owned();
        let first = DiskSegment::open(&path).unwrap();
        write_until(&|| {
            let disk = engine.shared.read_memory().disk();
            disk.iter().all(|segment| segment.path() != path)
        });

        let series = first.series().next().unwrap();
        let block = series.blocks(i64::MIN, i64::MAX).next().unwrap();
        let gaps = &engine.shared.gaps;
        assert!(gaps.suspect(&block, nova_storage::GapFault::Damaged, 0));
        engine.shared.signals.request();
        wait_until("the block to be forgotten", || !gaps.has_any());
        assert!(gaps.notes().is_empty());
        assert!(!directory.path().join("GAPS").exists());
        check(&engine, &model, "without a note");
    }

    /// Writes operations until there is one segment on disk, and returns it.
    fn one_segment(engine: &Engine, model: &mut Model) -> PathBuf {
        for operation in operations() {
            apply(engine, model, &operation);
            wait_until_idle(engine);
            if engine.disk_segment_count() == 1 {
                break;
            }
        }
        engine.shared.read_memory().disk()[0].path().to_owned()
    }

    /// Notes are checked after each start. One stays while its segment can't be read, and goes once the segment was
    /// merged into another.
    #[test]
    fn a_note_stays_while_its_segment_cant_be_read_and_goes_with_it() {
        format_warnings();
        let directory = tempdir().unwrap();
        let open = || Engine::open_with_limits(directory.path(), limits(4)).unwrap();
        let stored = || nova_storage::load_gaps(directory.path()).unwrap().1.len();
        let engine = open();
        let mut model = Model::new();
        let first = one_segment(&engine, &mut model);
        damage_block(&first, 0);
        assert!(engine.range(&series(0), i64::MIN, i64::MAX).is_ok());
        wait_until("a note about the block", || stored() == 1);
        drop(engine);

        // Without the segment and the copy of its index, nothing of it can be read, and the note stays.
        let elsewhere = |path: &Path| directory.path().join(path.file_name().unwrap());
        let copy = first.with_extension("index");
        fs::rename(&first, elsewhere(&first)).unwrap();
        fs::rename(&copy, elsewhere(&copy)).unwrap();
        let engine = open();
        wait_until("the notes to be checked", || {
            engine.shared.signals.is_waiting()
        });
        let status = engine.status();
        assert_eq!((status.unusable_segments, status.gaps), (1, 1));
        assert_eq!(stored(), 1);

        // Once the segment is back, it gets the copy of its index again.
        fs::rename(elsewhere(&first), &first).unwrap();
        wait_until("the segment to be read again", || {
            engine.status().unusable_segments == 0
        });
        wait_until("the copy of its index", || copy.exists());

        // The block can be read again, but the note is only checked after the next start. Until then, the segment is
        // merged with newer ones.
        damage_block(&first, 0);
        let is_live = |engine: &Engine| {
            let disk = engine.shared.read_memory().disk();
            disk.iter().any(|segment| segment.path() == first)
        };
        for operation in operations().iter().cycle().take(40) {
            apply(&engine, &mut model, operation);
            // With a note, the background thread is never idle, since it checks notes again a day later.
            wait_until("points on disk, and merged", || {
                let is_on_disk = engine.shared.read_memory().oldest_sealed().is_none();
                is_on_disk && engine.shared.signals.is_waiting()
            });
            if !is_live(&engine) {
                break;
            }
        }
        assert!(!is_live(&engine));
        assert_eq!((engine.status().gaps, stored()), (1, 1));
        drop(engine);

        let engine = open();
        wait_until("the note to go", || stored() == 0);
        assert_eq!(engine.status().gaps, 0);
        check(&engine, &model, "without the note");
    }

    /// A note that can't be stored stops nothing. Reads still say that points are missing, and the note is stored
    /// after the next start, when the block is found again.
    #[test]
    fn a_note_that_cant_be_stored_is_stored_after_the_next_start() {
        format_warnings();
        let directory = tempdir().unwrap();
        let open = || Engine::open_with_limits(directory.path(), limits(4)).unwrap();
        let stored = || nova_storage::load_gaps(directory.path()).unwrap().1.len();
        let engine = open();
        let mut model = Model::new();
        let first = one_segment(&engine, &mut model);
        // A file can't replace a directory that has something in it.
        let gaps = directory.path().join("GAPS");
        fs::create_dir_all(gaps.join("in the way")).unwrap();
        damage_block(&first, 0);
        assert!(engine.range(&series(0), i64::MIN, i64::MAX).is_ok());
        wait_until("a note about the block", || {
            engine.shared.gaps.notes().len() == 1
        });
        wait_until("the attempt to store it", || {
            engine.shared.signals.is_waiting()
        });
        assert!(gaps.is_dir());
        assert!(engine.range(&series(1), i64::MIN, i64::MAX).is_ok());
        drop(engine);

        fs::remove_dir_all(&gaps).unwrap();
        let engine = open();
        assert!(engine.range(&series(0), i64::MIN, i64::MAX).is_ok());
        wait_until("the note", || stored() == 1);
        assert_eq!(engine.status().gaps, 1);
    }

    /// A write that panicked while it held the log leaves the lock poisoned. Old points still move to disk.
    #[test]
    fn old_points_move_to_disk_after_a_write_panicked() {
        let directory = tempdir().unwrap();
        let setup = Setup::default();
        let engine = setup.open(directory.path());
        write(&engine, "cpu", [START]);
        let panicked = panic::catch_unwind(AssertUnwindSafe(|| {
            let _log = engine.shared.lock_log();
            panic!("a write failed");
        }));
        assert!(panicked.is_err() && engine.shared.log.is_poisoned());
        let_it_run(&engine);
        assert_eq!(engine.disk_segment_count(), 0);

        setup.clock.advance(DAY);
        wait_until("the points on disk", || engine.disk_segment_count() == 1);
        assert_eq!(read(&engine, "cpu"), [START]);
    }

    /// A block whose segment can't be opened when it is read again is noted as one that is still damaged.
    #[test]
    fn a_block_is_noted_when_reading_it_again_fails() {
        format_warnings();
        let directory = tempdir().unwrap();
        let (paused, is_paused) = mpsc::channel();
        let (resume, is_resumed) = mpsc::channel::<()>();
        let is_resumed = Mutex::new(is_resumed);
        let is_armed = Arc::new(AtomicBool::new(false));
        let pause = {
            let is_armed = Arc::clone(&is_armed);
            hook(move |stage| {
                if stage == Stage::SegmentWritten && is_armed.swap(false, Ordering::Relaxed) {
                    paused.send(()).unwrap();
                    is_resumed.lock().unwrap().recv().unwrap();
                }
                Ok(())
            })
        };
        let engine = Engine::open_with_hook(directory.path(), limits(4), pause).unwrap();
        let first = one_segment(&engine, &mut Model::new());
        damage_block(&first, 0);

        // The background thread waits while it writes the next segment, so it can't read the block again before the
        // segment's file is gone.
        is_armed.store(true, Ordering::Relaxed);
        let points = (100..108).map(|timestamp| (series(1), Point::new(timestamp, 1.0)));
        engine.write_batch(points).unwrap();
        is_paused.recv_timeout(Duration::from_secs(20)).unwrap();
        assert!(engine.range(&series(0), i64::MIN, i64::MAX).is_ok());
        assert_eq!(engine.status().gaps, 1);
        let elsewhere = directory.path().join(first.file_name().unwrap());
        fs::rename(&first, &elsewhere).unwrap();
        resume.send(()).unwrap();

        wait_until("a note about the block", || {
            engine.shared.gaps.notes().len() == 1
        });
        fs::rename(&elsewhere, &first).unwrap();
        drop(engine);
        let (_, notes) = nova_storage::load_gaps(directory.path()).unwrap();
        assert_eq!(notes.len(), 1);
    }

    #[test]
    fn indexes_get_their_copy_and_a_damaged_one_is_read_from_it() {
        let directory = tempdir().unwrap();
        let engine = Engine::open_with_limits(directory.path(), limits(4)).unwrap();
        let mut model = Model::new();
        for operation in operations() {
            apply(&engine, &mut model, &operation);
            wait_until_idle(&engine);
            if engine.disk_segment_count() == 2 {
                break;
            }
        }
        let paths = |engine: &Engine| -> Vec<PathBuf> {
            let memory = engine.shared.read_memory();
            memory
                .disk()
                .iter()
                .map(|segment| segment.path().to_owned())
                .collect()
        };
        let written = paths(&engine);
        assert_eq!(written.len(), 2);
        drop(engine);
        let copy = |path: &Path| path.with_extension("index");
        // Older versions wrote no copies.
        for path in &written[1..] {
            fs::remove_file(copy(path)).unwrap();
        }
        let mut bytes = fs::read(&written[0]).unwrap();
        bytes[20] ^= 0x01;
        fs::write(&written[0], &bytes).unwrap();

        let engine = Engine::open_with_limits(directory.path(), limits(4)).unwrap();
        wait_until_idle(&engine);
        check(&engine, &model, "with the copy of an index");
        let live = paths(&engine);
        assert!(live.contains(&written[0]));
        assert!(live.iter().all(|path| copy(path).exists()), "{live:?}");
    }

    /// A segment that is missing doesn't stop the start. Reads that may need it fail, the others work, and so do
    /// writes and merges of newer segments. Once it is back, everything is as if it had never been missing.
    #[test]
    fn a_segment_that_cant_be_read_is_left_out_until_it_can() {
        let directory = tempdir().unwrap();
        let engine = Engine::open_with_limits(directory.path(), limits(4)).unwrap();
        let mut model = Model::new();
        let mut operations = operations().into_iter();
        for operation in operations.by_ref() {
            apply(&engine, &mut model, &operation);
            wait_until_idle(&engine);
            if engine.disk_segment_count() == 2 {
                break;
            }
        }
        let first = engine.shared.read_memory().disk()[0].path().to_owned();
        drop(engine);
        let held = DiskSegment::open(&first).unwrap();
        let copy = first.with_extension("index");
        let elsewhere = |path: &Path| directory.path().join(path.file_name().unwrap());
        // What a query of all points of a series says it lacks.
        let incomplete = |engine: &Engine, index: usize, start: i64, end: i64| {
            let range = TimeRange::new(start, end).unwrap();
            let query = Query::new(
                Selection::Series(vec![series(index)]),
                range,
                nova_query::Operation::Points,
            );
            let result = engine.query(&query.unwrap(), &Limits::default(), &Cancellation::new());
            result.unwrap().incomplete
        };

        // Without the copy of its index, it could have points of any series, and without the times of all segments, at
        // any time.
        fs::rename(&first, elsewhere(&first)).unwrap();
        fs::rename(&copy, elsewhere(&copy)).unwrap();
        let span = held.span().unwrap();
        for ((start, end), points) in [(span, Some(held.points())), ((i64::MIN, i64::MAX), None)] {
            if start == i64::MIN {
                fs::remove_file(directory.path().join("segments/TIMES")).unwrap();
            }
            let engine = Engine::open_with_limits(directory.path(), limits(4)).unwrap();
            assert_eq!(
                (
                    engine.status().unusable_segments,
                    engine.disk_segment_count()
                ),
                (1, 1)
            );
            for index in 0..SERIES.len() {
                let missing: Vec<_> = incomplete(&engine, index, i64::MIN, i64::MAX)
                    .iter()
                    .map(|missing| (missing.range.start(), missing.range.end(), missing.points))
                    .collect();
                assert_eq!(missing, [(start, end, points)], "{index}");
            }
            let after = incomplete(&engine, 0, span.1 + 1, i64::MAX);
            assert_eq!(after.is_empty(), start == span.0);
        }

        // With it, only answers that need what it has say that they lack it.
        fs::rename(elsewhere(&copy), &copy).unwrap();
        let engine = Engine::open_with_limits(directory.path(), limits(4)).unwrap();
        for operation in operations {
            apply(&engine, &mut model, &operation);
        }
        // Newer segments are written and merged as usual.
        wait_until("points to move to disk", || {
            engine.shared.read_memory().oldest_sealed().is_none()
        });
        for (index, name) in SERIES.iter().enumerate() {
            for (start, end) in [(i64::MIN, i64::MAX), (3, 12), (7, 7), (20, 30)] {
                let found = engine.range(&series(index), start, end);
                let has = held.get(&series(index));
                let lacks = incomplete(&engine, index, start, end);
                if has.is_some_and(|series| series.blocks(start, end).len() > 0) {
                    assert_eq!(lacks.len(), 1, "{name} {start}..{end}");
                    // Redis's commands have no place to say so, and get what there is.
                    assert!(found.is_ok(), "{name} {start}..{end}");
                } else {
                    assert_eq!(lacks, [], "{name} {start}..{end}");
                    let expected: Vec<_> = model
                        .range((index, start)..=(index, end))
                        .map(|(&(_, timestamp), &value)| Point::new(timestamp, value))
                        .collect();
                    assert_eq!(found.unwrap(), expected, "{name} {start}..{end}");
                }
            }
        }

        fs::rename(elsewhere(&first), &first).unwrap();
        wait_until("the segment to be read again", || {
            engine.status().unusable_segments == 0
        });
        wait_until_idle(&engine);
        check(&engine, &model, "once it is back");
        drop(engine);
        let engine = Engine::open_with_limits(directory.path(), limits(4)).unwrap();
        check(&engine, &model, "after a restart");
    }

    /// Segments on both sides of one that can't be read are merged, but never across it. Every segment has other values
    /// for the same points, so any change of their order would show, at the latest once all of them can be read.
    #[test]
    fn segments_around_one_that_cant_be_read_are_merged_among_themselves() {
        const SEGMENTS: usize = 2 * FAN_OUT + 1;
        let name = |path: &Path| path.file_name().unwrap().to_owned();
        for lost in (0..SEGMENTS)
            .map(|position| vec![position])
            .chain([vec![1, FAN_OUT + 1], vec![FAN_OUT, FAN_OUT + 1]])
        {
            for has_index_copy in [true, false] {
                let context = format!("without {lost:?}, copies {has_index_copy}");
                let directory = tempdir().unwrap();
                drop(Engine::open_with_limits(directory.path(), limits(1_000)).unwrap());
                let (mut all, mut without) = (Model::new(), Model::new());
                let mut paths = Vec::new();
                let segments = directory.path().join(SEGMENTS_DIRECTORY_NAME);
                let mut store = SegmentStore::open(&segments).unwrap();
                for position in 0..SEGMENTS {
                    let mut writer = store.create_segment().unwrap();
                    let value = f64::from(u32::try_from(position).unwrap());
                    // Each also has a point that no other has.
                    let own = 20 + i64::try_from(position).unwrap();
                    let mut order: Vec<_> = (0..SERIES.len()).collect();
                    order.sort_by_key(|&index| series(index));
                    for index in order {
                        let timestamps = [3, 7, 11, own];
                        for timestamp in timestamps {
                            all.insert((index, timestamp), value);
                            if !lost.contains(&position) {
                                without.insert((index, timestamp), value);
                            }
                        }
                        let points = timestamps.map(|timestamp| Point::new(timestamp, value));
                        writer.add_series(&Arc::new(series(index)), points).unwrap();
                    }
                    let segment = Arc::new(writer.finish().unwrap());
                    paths.push(segment.path().to_owned());
                    let first_log = store.first_log();
                    store.commit(&[segment], first_log).unwrap();
                }
                drop(store);
                let elsewhere = directory.path().join("elsewhere");
                fs::create_dir(&elsewhere).unwrap();
                let mut moved = Vec::new();
                for &position in &lost {
                    let path = &paths[position];
                    fs::rename(path, elsewhere.join(name(path))).unwrap();
                    moved.push(path.clone());
                    if !has_index_copy {
                        // It is only read at a start, so it stays away.
                        fs::remove_file(path.with_extension("index")).ok();
                    }
                }

                let engine = Engine::open_with_limits(directory.path(), limits(1_000)).unwrap();
                // Each stretch between those that are lost is merged by itself.
                let (mut stretches, mut can_merge, mut start) = (0, false, 0);
                for end in lost.iter().copied().chain([SEGMENTS]) {
                    stretches += usize::from(end > start);
                    can_merge |= end - start >= FAN_OUT;
                    start = end + 1;
                }
                let before = SEGMENTS - lost.len();
                wait_until(&format!("merges {context}"), || {
                    engine.preview_merge().merges == 0
                        && (!can_merge || engine.disk_segment_count() < before)
                        && engine.shared.signals.is_waiting()
                });
                let left = engine.disk_segment_count();
                assert!(left >= stretches, "{context}: {left}");
                assert_eq!(engine.status().unusable_segments, lost.len(), "{context}");
                check(&engine, &without, &context);

                for path in &moved {
                    fs::rename(elsewhere.join(name(path)), path).unwrap();
                }
                wait_until("the segments to be read again", || {
                    engine.status().unusable_segments == 0
                });
                check(&engine, &all, &format!("{context}, once they are back"));
                let_it_run(&engine);
                check(&engine, &all, &format!("{context}, merged"));
                drop(engine);
                let engine = Engine::open_with_limits(directory.path(), limits(1_000)).unwrap();
                check(&engine, &all, &format!("{context}, after a restart"));
            }
        }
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
