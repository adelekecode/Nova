//! What the engine reports about itself.

use std::time::Duration;

use nova_metrics::{Counter, Durations, Sizes, Stopwatch};

use crate::{DiskStatus, MemoryFull};

/// What an engine counted and timed since it was opened. Replaying logs is not included.
#[derive(Debug, Default)]
pub struct EngineMetrics {
    /// Points that were stored in the log and acknowledged.
    pub points_written: Counter,
    /// Time to write each group of writes to the log, and to synchronize it unless writes don't wait for
    /// that.
    pub log_append_seconds: Durations,
    /// Writes in each group.
    pub log_append_writes: Sizes,
    /// Bytes added to logs.
    pub log_bytes: Counter,
    /// Groups of writes that could not be stored.
    pub log_failures: Counter,
    /// Time of each synchronization of writes that were acknowledged before it.
    pub log_sync_seconds: Durations,
    /// Failed attempts to synchronize writes that were acknowledged before.
    pub log_sync_failures: Counter,
    /// Copies of small files, such as the manifest, that were missing, damaged, or older at a start.
    pub copies_healed: Counter,
    /// Segments that couldn't be read for so long that they were given up while the server ran.
    pub segments_given_up: Counter,
    /// Bytes that a start cut from the end of a log, because they were never synchronized and are damaged.
    pub log_bytes_cut: Counter,
    /// Damaged logs whose kept files were deleted, the oldest first, because the disk was full.
    pub damaged_logs_removed: Counter,
    /// Copies of the indexes of segments that were damaged, or of other segments, and were written again.
    pub index_copies_repaired: Counter,
    /// Time that writes waited for points to move from memory to disk.
    pub memory_wait: Stopwatch,
    /// Time that each segment in memory waited until writing it to disk started. If that failed, the time
    /// until it was tried again is included.
    pub checkpoint_wait_seconds: Durations,
    /// Time to write each segment from memory to disk.
    pub checkpoint_seconds: Durations,
    /// Bytes of the segments written from memory.
    pub checkpoint_bytes: Counter,
    /// Failed attempts to move points from memory to disk.
    pub checkpoint_failures: Counter,
    /// Time to merge segments on disk into each new one.
    pub merge_seconds: Durations,
    /// Bytes of the segments written by merges.
    pub merge_bytes: Counter,
    /// Failed attempts to merge segments, or to remove expired or deleted points from one.
    pub merge_failures: Counter,
    /// The merges that wait, counted where segments are merged, so that reading it never waits.
    pub(crate) waiting_merges: crate::merge_policy::WaitingMerges,
    /// Points that were removed because they had expired, counting each copy on disk.
    pub expired_points: Counter,
    /// Series that were removed because all of their points had expired.
    pub expired_series: Counter,
    /// Deletions that were accepted.
    pub deletions: Counter,
    /// Points that were removed because they had been deleted, counting each copy in memory and on disk.
    pub deleted_points: Counter,
    /// Series that were removed because all of their points were deleted, or some were and the others had expired.
    pub deleted_series: Counter,
    /// Bytes of all files in complete backups.
    pub backup_bytes: Counter,
    /// Backups that failed.
    pub backup_failures: Counter,
    /// Values of rollups that were stored, also if they were the same as before.
    pub rollup_points: Counter,
    /// Points that arrived after the values of their period could still change.
    pub rollup_late_points: Counter,
    /// Periods that a rollup left as they are because a block of their points is damaged.
    pub rollup_skipped_periods: Counter,
    /// Blocks that reads needed from segments on disk.
    pub blocks_read: Counter,
    /// Blocks that were read again because they looked damaged.
    pub reads_repeated: Counter,
}

/// The state of an engine at one moment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EngineStatus {
    /// Distinct metric names.
    pub metrics: usize,
    /// Series in memory or on disk.
    pub series: usize,
    /// See [`crate::Engine::point_count`]. Expired and deleted points count until they are removed from the
    /// disk.
    pub points: usize,
    /// Estimated memory for series, points, the indexes of segments on disk, segments that are written or merged, and
    /// those that queries still read.
    pub memory_bytes: usize,
    /// What takes up the memory, if series and the indexes of segments leave so little for points that writes are
    /// refused or may be soon, and merging segments doesn't help.
    pub memory_shortage: Option<MemoryFull>,
    /// What is wrong if there are nearly too many series.
    pub series_warning: Option<String>,
    /// Segments in memory that wait to be moved to disk.
    pub sealed_segments: usize,
    /// Segments on disk that can be read.
    pub disk_segments: usize,
    /// Merges that the policy would run one after the other if no new segments came, and the bytes of the segments
    /// that they would read. Numbers that keep rising mean that merging doesn't keep up with what comes in.
    pub merges_waiting: usize,
    pub merge_waiting_bytes: u64,
    /// Segments on disk that can't be read. They are tried again after 10 seconds, after a minute, and then every
    /// hour.
    pub unusable_segments: usize,
    /// How many of them have points that are still needed. The others were deleted on purpose, since all of their points
    /// have expired.
    pub missing_segments: usize,
    /// How many of the missing ones have no copy of their index either, so nobody knows which series they had.
    pub unlisted_segments: usize,
    /// Notes about points that can't be read, and blocks that may be lost but have no note yet.
    pub gaps: usize,
    /// How many points those can have at most.
    pub missing_points: u64,
    /// Blocks of segments in use that can't be read, with or without a note, and how many points they can have at most.
    /// `nova-server repair` takes them out of the segment, which ends this, while their notes stay.
    pub damaged_blocks: (usize, u64),
    /// Size of the segments on disk.
    pub disk_bytes: u64,
    /// Deletions whose points may still be in some file. Reads don't show those points.
    pub waiting_deletions: usize,
    /// When the oldest of these was accepted, in Unix milliseconds.
    pub oldest_deletion: Option<i64>,
    /// For how long the oldest acknowledged write has not been durable. Only [`crate::Durability::Fast`]
    /// has such writes.
    pub unsynced_for: Duration,
    /// Whether the background threads are running. If the one that moves points to disk has ended,
    /// memory fills up and writes are refused until the engine is opened again.
    pub is_background_running: bool,
    /// Why the last group of writes could not be stored, unless a later one was.
    pub log_failure: Option<String>,
    /// Why acknowledged writes could not be synchronized, until that succeeds.
    pub sync_failure: Option<String>,
    /// Why points could not be moved from memory to disk, until that succeeds.
    pub checkpoint_failure: Option<String>,
    /// Why segments could not be merged, or cleaned of expired or deleted points, until that succeeds. Damage to a
    /// segment stays here until the engine is opened again.
    pub merge_failure: Option<String>,
    /// Why the values of rollups could not be calculated or stored, until that succeeds. Points can't expire until then.
    pub rollup_failure: Option<String>,
    /// The space on the disk, unless the system doesn't tell.
    pub disk: Option<DiskStatus>,
    /// Why the disk could not be looked at again since then.
    pub disk_failure: Option<String>,
    /// Whether merging segments, or removing expired or deleted points from them,
    /// waits until the disk has more space.
    pub is_waiting_for_room: bool,
    /// Logs in which writes can be missing, as a start found them. They stay here until someone deletes their files.
    pub damaged_logs: Vec<DamagedLog>,
    /// The live segments that can't be read although their points are still needed, how long that was tried, and when
    /// they are given up.
    pub waiting_segments: Vec<crate::SegmentWait>,
    /// The segments that were given up since the engine was opened.
    pub given_up_segments: Vec<crate::GivenUpSegment>,
}

/// A log in which writes can be missing. A start keeps it as it is, with all of its intact writes, and goes on.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DamagedLog {
    /// The name of the log.
    pub log: String,
    /// What is wrong.
    pub reason: String,
    /// When a start found it, in Unix milliseconds.
    pub found_ms: i64,
    /// How much of the log is damaged.
    pub damaged_bytes: u64,
    /// The intact writes and their points, which are all in the database.
    pub writes: u64,
    pub points: u64,
    /// The size of the files that are kept for it.
    pub kept_bytes: u64,
}

/// The errors in [`EngineStatus`].
#[derive(Clone, Debug, Default)]
pub struct Failures {
    pub log: Option<String>,
    pub sync: Option<String>,
    pub checkpoint: Option<String>,
    pub merge: Option<String>,
    pub rollup: Option<String>,
    /// Not a failure, but also a reason why the number of segments grows.
    pub is_waiting_for_room: bool,
    /// The damaged logs that a start kept, as their notes said when they were last read. Kept here so that the status
    /// never reads the disk.
    pub damaged_logs: Vec<DamagedLog>,
}
