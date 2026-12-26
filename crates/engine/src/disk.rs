//! Watches how much space is left on the disk.
//!
//! `docs/rfcs/0012-full-and-slow-disks.md` explains the limits.

use std::{
    io, mem,
    path::Path,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use nova_storage::{DiskSpace, disk_space};
use tracing::{info, warn};

use crate::{SEGMENTS_DIRECTORY_NAME, logs};

/// How often the disk is looked at.
const PERIOD: Duration = if cfg!(test) {
    Duration::from_millis(5)
} else {
    Duration::from_secs(1)
};
/// Room for the largest merge, 4 GiB, above the other limit.
const WARN_FREE_BYTES: u64 = 5 * 1024 * 1024 * 1024;
/// Room for the segments that wait in memory.
const MIN_FREE_BYTES: u64 = 512 * 1024 * 1024;
/// The largest size of the file that keeps space for Nova itself. APFS needs up to 40 MB of free space before even an
/// empty file fits, and deleting less than that doesn't help.
const MAX_RESERVE_BYTES: u64 = 64 * 1024 * 1024;

/// When the disk with the database counts as almost full.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DiskLimits {
    /// Free bytes below which there is a warning, or zero for none. The default is 5 GiB, but at most 15% of
    /// the disk.
    pub warn_free_bytes: Option<u64>,
    /// Free bytes below which writes are refused, or zero for no limit. The default is 512 MiB, but at most 5% of
    /// the disk. Unless it is zero, Nova also keeps 5% of the disk for itself, up to 64 MiB, once the disk fills up.
    pub min_free_bytes: Option<u64>,
}

impl DiskLimits {
    /// Never warns, and never refuses writes.
    pub const OFF: Self = Self {
        warn_free_bytes: Some(0),
        min_free_bytes: Some(0),
    };

    /// Returns whether the warning comes before the other limit is reached, if both were set.
    #[must_use]
    pub fn are_ordered(self) -> bool {
        match (self.warn_free_bytes, self.min_free_bytes) {
            (Some(warn), Some(min)) => warn == 0 || warn >= min,
            _ => true,
        }
    }

    /// Returns how many bytes a backup must leave free on a disk of some size.
    #[must_use]
    pub fn min_free(self, size: u64) -> u64 {
        self.resolve(size).1
    }

    /// Returns the limits for a disk of some size: the one for warnings, and the lowest. A default never
    /// contradicts a limit that was set.
    fn resolve(self, size: u64) -> (u64, u64) {
        let min = self.min_free_bytes.unwrap_or_else(|| {
            let default = MIN_FREE_BYTES.min(size / 20);
            let warn = self.warn_free_bytes.filter(|&warn| warn > 0);
            warn.map_or(default, |warn| default.min(warn))
        });
        let default = WARN_FREE_BYTES.min(size / 20 * 3);
        (self.warn_free_bytes.unwrap_or(default.max(min)), min)
    }
}

/// The disk with the database, when it was last looked at.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DiskStatus {
    /// When this was found out.
    pub checked_at: Instant,
    /// Bytes that Nova can still write.
    pub free_bytes: u64,
    /// Size of the whole disk.
    pub size_bytes: u64,
    /// Size of all logs.
    pub log_bytes: u64,
    /// Size of the logs that are kept for replicas and restores to a moment, which go first when space runs short.
    pub kept_log_bytes: u64,
    /// From [`DiskLimits::warn_free_bytes`].
    pub warning: DiskLimit,
    /// From [`DiskLimits::min_free_bytes`].
    pub minimum: DiskLimit,
}

/// A limit on free space.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DiskLimit {
    /// Zero if it is turned off.
    pub bytes: u64,
    /// Whether there was less space than this, and there isn't a quarter more again yet. Without this
    /// distance, every merge could switch it on and off.
    pub is_reached: bool,
}

impl DiskLimit {
    /// Returns how many free bytes it takes until the limit doesn't apply anymore.
    #[must_use]
    pub const fn ends_at(self) -> u64 {
        self.bytes.saturating_add(self.bytes / 4)
    }

    fn update(self, bytes: u64, free: u64) -> Self {
        let next = Self { bytes, ..self };
        let end = if self.is_reached {
            next.ends_at()
        } else {
            bytes
        };
        Self {
            bytes,
            is_reached: free < end,
        }
    }
}

impl DiskStatus {
    /// Returns how much space Nova should keep for itself now. It does so only once the disk fills up, and not
    /// anymore if that would make writes fail.
    fn reserve_bytes(&self) -> Option<u64> {
        if self.minimum.bytes == 0 {
            return None;
        }
        let bytes = (self.size_bytes / 20).min(MAX_RESERVE_BYTES);
        let possible_from = self.minimum.ends_at().saturating_add(bytes);
        let filling_up_at = self.warning.bytes.max(possible_from.saturating_add(bytes));
        let is_due = (possible_from..filling_up_at).contains(&self.free_bytes);
        (bytes > 0 && is_due).then_some(bytes)
    }
}

/// What a look at the disk shows.
#[derive(Clone, Copy, Debug)]
pub struct DiskUse {
    pub space: DiskSpace,
    pub log_bytes: u64,
    pub kept_log_bytes: u64,
}

impl DiskUse {
    pub fn of(directory: &Path) -> io::Result<Self> {
        let mut space = disk_space(directory)?;
        // Segments can be on another disk. The one that is full first matters.
        let segments = disk_space(&directory.join(SEGMENTS_DIRECTORY_NAME))?;
        if segments.free_bytes < space.free_bytes {
            space = segments;
        }
        Ok(Self {
            space,
            log_bytes: logs::total_bytes(directory)?,
            kept_log_bytes: logs::kept_bytes(directory),
        })
    }
}

/// Looks at the disk again and again, in a thread of its own.
///
/// That usually takes microseconds, but can hang if the disk is on a network. So nothing else does it, or
/// waits for this thread, not even when the engine closes.
pub struct DiskWatch {
    state: Arc<State>,
    thread: JoinHandle<()>,
}

#[derive(Default)]
struct State {
    last: Mutex<Last>,
    stop: Condvar,
    /// Bytes that Nova added to logs since the last look started.
    written: AtomicU64,
    /// How many looks there were, and the last one after which a write made room.
    looks: AtomicU64,
    room_tried_after: AtomicU64,
}

#[derive(Default)]
struct Last {
    status: Option<DiskStatus>,
    failure: Option<String>,
    is_stopping: bool,
    limits: Option<DiskLimits>,
    /// What a merge waits for room for, until a look finds it.
    waiting_for: Option<Room>,
    /// A look found it since the merge last asked.
    has_room_returned: bool,
}

/// The smallest files that a merge found no room for, by whether they replace a larger one.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Room {
    /// A segment that is written again alone, to remove points from it.
    pub rewrite: Option<u64>,
    /// Any other file.
    pub other: Option<u64>,
}

impl Room {
    /// Adds a file that didn't fit.
    pub fn add(&mut self, bytes: u64, frees_space: bool) {
        let smallest = if frees_space {
            &mut self.rewrite
        } else {
            &mut self.other
        };
        *smallest = Some(smallest.map_or(bytes, |known| known.min(bytes)));
    }

    fn fits(self, free: u64, minimum: DiskLimit) -> bool {
        let fits = |bytes: Option<u64>, frees_space| {
            bytes.is_some_and(|bytes| has_room(free, minimum, bytes, frees_space))
        };
        fits(self.rewrite, true) || fits(self.other, false)
    }
}

/// Returns whether a file of some size can be written with this much space free. See [`DiskWatch::has_room_for`].
fn has_room(free: u64, minimum: DiskLimit, bytes: u64, frees_space: bool) -> bool {
    let left = free.saturating_sub(bytes);
    if frees_space {
        left >= minimum.bytes / 2
    } else {
        !minimum.is_reached && left >= minimum.bytes
    }
}

impl DiskWatch {
    /// Looks at the disk for the first time and starts the thread. Returns `None` where the system has no way
    /// to find out about free space.
    ///
    /// The thread calls `on_change` once a limit is reached or left, when Nova should start to keep space for
    /// itself, or when it finds the room that a merge waits for.
    ///
    /// After each look, if the disk is below the limit for warnings, it calls `make_room` with the bytes that are
    /// missing for some distance above the limit for writes, so that writes normally never wait for room. It returns
    /// how many bytes it freed.
    pub fn start(
        limits: DiskLimits,
        look: impl Fn() -> io::Result<DiskUse> + Send + 'static,
        on_change: impl Fn() + Send + 'static,
        make_room: impl Fn(u64) -> u64 + Send + 'static,
    ) -> io::Result<Option<Self>> {
        let first = look();
        if matches!(&first, Err(error) if error.kind() == io::ErrorKind::Unsupported) {
            return Ok(None);
        }
        let state = Arc::new(State::default());
        state.update(limits, first);
        let shared = Arc::clone(&state);
        let thread = thread::Builder::new()
            .name("nova-disk".into())
            .spawn(move || {
                while !shared.wait_for_stop(PERIOD) {
                    let written = shared.written.load(Relaxed);
                    let found = look();
                    // What is written during the look may count twice until the next one.
                    shared.written.fetch_sub(written, Relaxed);
                    let mut has_changed = shared.update(limits, found);
                    if let Some(needed) = shared.room_needed() {
                        let freed = make_room(needed);
                        has_changed |= shared.add_free(freed, limits);
                    }
                    // After making room, so that a merge doesn't wait for the next look to use it.
                    if shared.notice_room() || has_changed {
                        on_change();
                    }
                }
            })?;
        Ok(Some(Self { state, thread }))
    }

    /// Returns what is known, and why nothing newer is.
    pub fn status(&self) -> (Option<DiskStatus>, Option<String>) {
        let last = self.state.lock();
        (last.status, last.failure.clone())
    }

    pub fn is_running(&self) -> bool {
        !self.thread.is_finished()
    }

    /// Counts bytes that were just written, so that a fast writer is noticed before the next look.
    pub fn add_written(&self, bytes: u64) {
        self.state.written.fetch_add(bytes, Relaxed);
    }

    /// Notes that files of some size were deleted since the last look at the disk, so that writes don't wait for the
    /// next look to use the space.
    pub fn add_freed(&self, bytes: u64) {
        let limits = self.state.lock().limits;
        if let Some(limits) = limits {
            self.state.add_free(bytes, limits);
        }
    }

    /// Returns how many bytes are missing for some distance above the limit for writes, once the disk is below the
    /// limit for warnings.
    pub fn room_needed(&self) -> Option<u64> {
        self.state.room_needed()
    }

    /// Returns whether a write may try to make room, which it may once after each look at the disk.
    pub fn take_room_attempt(&self) -> bool {
        let looks = self.state.looks.load(Relaxed);
        self.state.room_tried_after.swap(looks, Relaxed) != looks
    }

    /// Returns how many bytes are left if they are too few for writes.
    pub fn shortage(&self) -> Option<u64> {
        let (free, minimum) = self.free()?;
        (minimum.is_reached || free < minimum.bytes).then_some(free)
    }

    /// Returns how many bytes are left if they are too few for values that points wait for before they can expire. They
    /// may use half of the space below the limit.
    pub fn shortage_for_values(&self) -> Option<u64> {
        let (free, minimum) = self.free()?;
        (free < minimum.bytes / 2).then_some(free)
    }

    /// Returns whether a file of some size can be written without reaching the limit. If it replaces a larger one,
    /// it may use half of the space below the limit. Otherwise deleted points could never make room for writes again.
    pub fn has_room_for(&self, bytes: u64, frees_space: bool) -> bool {
        self.free()
            .is_none_or(|(free, minimum)| has_room(free, minimum, bytes, frees_space))
    }

    /// Remembers what a merge waits for room for, in place of what it waited for before. Once a look finds that
    /// room, the thread calls `on_change`, but only once: until the merge asks again, nothing more brings it
    /// forward. So a disk that goes back and forth around the limit can't make it try again and again.
    pub fn wait_for_room(&self, room: Room) {
        let mut last = self.state.lock();
        last.waiting_for = (room != Room::default()).then_some(room);
        last.has_room_returned = false;
    }

    /// Returns whether a look found the room that a merge waited for, since the last call.
    pub fn take_room_returned(&self) -> bool {
        mem::take(&mut self.state.lock().has_room_returned)
    }

    /// Returns how much space Nova should keep for itself, if it should now.
    pub fn reserve_bytes(&self) -> Option<u64> {
        let last = self.state.lock();
        last.status
            .filter(|_| last.failure.is_none())?
            .reserve_bytes()
    }

    /// Returns the free bytes and the limit for writes, unless they are unknown. Old numbers don't count, since
    /// nobody could tell when there is space again.
    fn free(&self) -> Option<(u64, DiskLimit)> {
        self.state.free(&self.state.lock())
    }
}

impl Drop for DiskWatch {
    fn drop(&mut self) {
        self.state.lock().is_stopping = true;
        self.state.stop.notify_all();
    }
}

impl State {
    fn lock(&self) -> MutexGuard<'_, Last> {
        self.last.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// See [`DiskWatch::room_needed`]. Writes since the last look count.
    fn room_needed(&self) -> Option<u64> {
        let last = self.lock();
        let status = last.status.filter(|_| last.failure.is_none())?;
        let free = status.free_bytes.saturating_sub(self.written.load(Relaxed));
        if status.minimum.bytes == 0 || free >= status.warning.bytes.max(status.minimum.ends_at()) {
            return None;
        }
        // Halfway to the limit for warnings, and at least where the limit for writes ends.
        let between = status.warning.bytes.saturating_sub(status.minimum.bytes) / 2;
        let wanted = status
            .minimum
            .ends_at()
            .max(status.minimum.bytes.saturating_add(between));
        Some(wanted.saturating_sub(free)).filter(|&needed| needed > 0)
    }

    /// Adds deleted bytes to the free ones until the next look. Returns whether a limit was left.
    fn add_free(&self, bytes: u64, limits: DiskLimits) -> bool {
        if bytes == 0 {
            return false;
        }
        let mut last = self.lock();
        let Some(status) = &mut last.status else {
            return false;
        };
        status.free_bytes = status.free_bytes.saturating_add(bytes);
        let (warn, min) = limits.resolve(status.size_bytes);
        let was_reached = status.minimum.is_reached;
        status.warning = status.warning.update(warn, status.free_bytes);
        status.minimum = status.minimum.update(min, status.free_bytes);
        was_reached && !status.minimum.is_reached
    }

    fn wait_for_stop(&self, time: Duration) -> bool {
        self.stop
            .wait_timeout_while(self.lock(), time, |last| !last.is_stopping)
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .is_stopping
    }

    fn free(&self, last: &Last) -> Option<(u64, DiskLimit)> {
        let status = last.status.filter(|_| last.failure.is_none())?;
        let written = self.written.load(Relaxed);
        Some((status.free_bytes.saturating_sub(written), status.minimum))
    }

    /// Returns whether the last look found the room that a merge waits for, which it then no longer waits for.
    fn notice_room(&self) -> bool {
        let mut last = self.lock();
        let free = self.free(&last);
        let room = last.waiting_for;
        let has_room = room
            .zip(free)
            .is_some_and(|(room, (free, minimum))| room.fits(free, minimum));
        if has_room {
            last.waiting_for = None;
            last.has_room_returned = true;
        }
        has_room
    }

    /// Returns whether something changed that others may wait for.
    fn update(&self, limits: DiskLimits, found: io::Result<DiskUse>) -> bool {
        self.looks.fetch_add(1, Relaxed);
        let mut last = self.lock();
        last.limits = Some(limits);
        let DiskUse {
            space,
            log_bytes,
            kept_log_bytes,
        } = match found {
            Ok(found) => found,
            Err(error) => {
                if last.failure.is_none() {
                    warn!(
                        %error,
                        see = "docs/guides/problems/disk-unknown.md",
                        "failed to find out how much space is left on the disk"
                    );
                }
                last.failure = Some(error.to_string());
                return false;
            }
        };
        last.failure = None;
        let reserved_before = last.status.and_then(|status| status.reserve_bytes());
        let (warn, min) = limits.resolve(space.size_bytes);
        let (warning, minimum) = last
            .status
            .map_or_else(Default::default, |status| (status.warning, status.minimum));
        let status = DiskStatus {
            checked_at: Instant::now(),
            free_bytes: space.free_bytes,
            size_bytes: space.size_bytes,
            log_bytes,
            kept_log_bytes,
            warning: warning.update(warn, space.free_bytes),
            minimum: minimum.update(min, space.free_bytes),
        };
        last.status = Some(status);
        drop(last);

        for (what, before, now, see) in [
            (
                "the limit for warnings",
                warning,
                status.warning,
                "docs/guides/problems/disk-filling-up.md",
            ),
            (
                "the limit for writes",
                minimum,
                status.minimum,
                "docs/guides/problems/disk-full.md",
            ),
        ] {
            let (free_bytes, limit_bytes) = (status.free_bytes, now.bytes);
            if now.is_reached && !before.is_reached {
                warn!(
                    free_bytes,
                    limit_bytes, see, "the disk has less space left than {what}"
                );
            } else if before.is_reached && !now.is_reached {
                info!(
                    free_bytes,
                    limit_bytes, "the disk has more space left than {what} again"
                );
            }
        }
        warning.is_reached != status.warning.is_reached
            || minimum.is_reached != status.minimum.is_reached
            || reserved_before != status.reserve_bytes()
    }
}

#[cfg(test)]
pub mod tests;
