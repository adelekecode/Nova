//! Watches how much space is left on the disk.
//!
//! `docs/rfcs/0012-full-and-slow-disks.md` explains the limits.

use std::{
    io,
    path::Path,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use nova_storage::{DiskSpace, disk_space};
use tracing::{info, warn};

use crate::{SEGMENTS_DIRECTORY_NAME, logs};

/// How often the disk is looked at.
pub const PERIOD: Duration = Duration::from_secs(1);
/// Room for the largest merge, 4 GiB, above the other limit.
const WARN_FREE_BYTES: u64 = 5 * 1024 * 1024 * 1024;
/// Room for the segments that wait in memory.
const MIN_FREE_BYTES: u64 = 512 * 1024 * 1024;

/// When the disk with the database counts as almost full.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DiskLimits {
    /// Free bytes below which there is a warning, or zero for none. The default is 5 GiB, but at most 15% of
    /// the disk.
    pub warn_free_bytes: Option<u64>,
    /// Free bytes that should always remain, or zero for no limit. The default is 512 MiB, but at most 5% of the
    /// disk. So far, going below it only causes another warning.
    pub min_free_bytes: Option<u64>,
}

impl DiskLimits {
    /// Never warns.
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
    fn update(self, bytes: u64, free: u64) -> Self {
        let end = if self.is_reached {
            bytes.saturating_add(bytes / 4)
        } else {
            bytes
        };
        Self {
            bytes,
            is_reached: free < end,
        }
    }
}

/// What a look at the disk shows.
#[derive(Clone, Copy, Debug)]
pub struct DiskUse {
    pub space: DiskSpace,
    pub log_bytes: u64,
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
}

#[derive(Default)]
struct Last {
    status: Option<DiskStatus>,
    failure: Option<String>,
    is_stopping: bool,
}

impl DiskWatch {
    /// Looks at the disk for the first time and starts the thread. Returns `None` where the system has no way
    /// to find out about free space.
    pub fn start(
        limits: DiskLimits,
        period: Duration,
        look: impl Fn() -> io::Result<DiskUse> + Send + 'static,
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
                while !shared.wait_for_stop(period) {
                    shared.update(limits, look());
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

    fn wait_for_stop(&self, time: Duration) -> bool {
        self.stop
            .wait_timeout_while(self.lock(), time, |last| !last.is_stopping)
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .is_stopping
    }

    fn update(&self, limits: DiskLimits, found: io::Result<DiskUse>) {
        let mut last = self.lock();
        let DiskUse { space, log_bytes } = match found {
            Ok(found) => found,
            Err(error) => {
                if last.failure.is_none() {
                    warn!(%error, "failed to find out how much space is left on the disk");
                }
                last.failure = Some(error.to_string());
                return;
            }
        };
        last.failure = None;
        let (warn, min) = limits.resolve(space.size_bytes);
        let (warning, minimum) = last
            .status
            .map_or_else(Default::default, |status| (status.warning, status.minimum));
        let status = DiskStatus {
            checked_at: Instant::now(),
            free_bytes: space.free_bytes,
            size_bytes: space.size_bytes,
            log_bytes,
            warning: warning.update(warn, space.free_bytes),
            minimum: minimum.update(min, space.free_bytes),
        };
        last.status = Some(status);
        drop(last);

        for (what, before, now) in [
            ("the limit for warnings", warning, status.warning),
            ("the minimum", minimum, status.minimum),
        ] {
            let (free_bytes, limit_bytes) = (status.free_bytes, now.bytes);
            if now.is_reached && !before.is_reached {
                warn!(
                    free_bytes,
                    limit_bytes, "the disk has less space left than {what}"
                );
            } else if before.is_reached && !now.is_reached {
                info!(
                    free_bytes,
                    limit_bytes, "the disk has more space left than {what} again"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests;
