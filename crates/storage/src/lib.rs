//! Storage coordination for Nova.
//!
//! Recent writes live in the write-ahead log, re-exported here from `nova_wal`. Older data lives in
//! immutable [`Segment`] files, and a [`SegmentStore`] tracks which of them are live and which part
//! of the log they replace. `docs/rfcs/0001-segment-storage.md` specifies the file formats and the
//! order of steps that keeps data safe between the two.

mod backup;
mod backup_check;
mod backup_writer;
mod copies;
pub mod damaged;
mod deletions;
mod descriptions;
mod error;
mod files;
mod format;
mod gaps;
mod index;
mod index_copy;
mod index_v2;
mod lost;
mod manifest;
mod merge;
pub mod needs;
pub mod position;
#[cfg(all(unix, any(test, feature = "test-hooks")))]
#[doc(hidden)]
pub mod read_faults;
mod repair;
mod restore;
mod rollups;
mod rules;
mod segment;
mod segment_copy;
mod segment_writer;
#[cfg(all(test, unix))]
mod slow_disk_model;
mod store;
mod times;
mod waiting;
mod watch;

/// Every file that this build writes into a data directory or a backup, with the newest version of its format.
///
/// A change of a format has to change this list, and a test compares it with a copy. Whoever does so decides whether
/// [`needs::WRITTEN`] rises, which is the first release that reads everything that this build writes, and says so in
/// `docs/COMPATIBILITY.md`. Before the first release, nothing has to rise, since that release reads its own formats.
/// The formats of logs are in `nova_wal::WRITTEN_FORMATS`, the kinds of commands in logs in the engine, and the files of
/// replication in its crate.
pub const WRITTEN_FORMATS: [(&str, u32); 11] = [
    ("segment", segment::NEWEST_VERSION),
    ("copy of the index of a segment", index_copy::VERSION),
    ("MANIFEST", manifest::NEWEST_VERSION),
    ("RULES", rules::NEWEST_VERSION),
    ("DELETIONS", deletions::NEWEST_VERSION),
    ("DESCRIPTIONS", descriptions::VERSION),
    ("GAPS", gaps::VERSION),
    ("BACKUP", backup::NEWEST_VERSION),
    ("POSITION", position::VERSION),
    ("TIMES", times::VERSION),
    ("WAITING", waiting::VERSION),
];

pub use backup::{Backup, BackupEntry, BackupFile};
pub use backup_check::{BackupFault, CheckedBackup, FaultReason, check_backup};
pub use backup_writer::{BackupState, BackupWriter, bytes_in, is_backup_name};
pub use copies::{Fault, Healed, SECOND_SUFFIX, heal_copies};
pub use deletions::{
    StoredDeletion, StoredTarget, deletions_path, load_deletions, store_deletions,
};
pub use descriptions::{
    DescriptionFile, StoredDescription, descriptions_path, read_descriptions, store_no_descriptions,
};
pub use error::{BlockFault, DamagedBlock, StorageError};
pub use files::{DiskSpace, LINK_TEST_NAME, can_link_in, disk_space, read_whole};
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub use files::{pretend_disk_space, pretend_no_links};
pub use gaps::{
    Covered, FILE_NAME as GAPS_FILE_NAME, GAPS_FILE_BYTES, Gap, GapFault, GapSummary, MAX_GAPS,
    MAX_GAPS_BYTES, gaps_path, load_gaps, repeats_blocks, store_gaps, uncovered,
};
pub use index::{BlockStats, MAX_BLOCK_POINTS};
pub use index_copy::{CopyCheck, CopyFault, CopyState};
pub use lost::{
    FoundUnusable, find_unusable_segments, is_lost, keep_lost_files, remove_lost_segments,
};
pub use manifest::RequiredFiles;
pub use merge::{Keep, SegmentMerge};
pub use nova_wal::{
    Change, DamagedRange, Intact, IntactWrite, LogEnd, LogPosition, LogRepair, LogReport, LogStart,
    LogSync, Mark, Moment, MomentsEnd, Previous, RepairOptions, UNFINISHED_LOG_SUFFIX,
    UnclearStart, UnknownRecords, Wal, WalError, WalFrame, WalRecord, cut, inspect, read_changes,
    read_for_start, read_moments, repair, sync,
};
pub use repair::{
    CheckedSegment, DeletedPoints, EarlierValues, LiveSegment, LossNotes, LostBlock,
    MigratedSegment, MisdescribedBlock, RepairedSegment, SegmentCheck, check_segments,
    check_segments_with, live_segments, migrate_segment, repair_segments,
};
pub use restore::RestoreWriter;
pub use rollups::{DeletedValues, RollupFunctions, RollupOutput, RollupProgress, StoredRollup};
pub use rules::{StoredRule, StoredRules, load_rules, rules_path, store_rules};
pub use segment::{
    BlockPoints, MAX_OPEN_FILES, NEWEST_VERSION as NEWEST_SEGMENT_VERSION, OpenFiles, Segment,
    SegmentBlock, SegmentFile, SegmentReport, SegmentSeries, segment_version, verify_segment,
};
pub use segment_copy::{CopiedSegment, LackingBlock, copy_segment};
pub use segment_writer::SegmentWriter;
pub use store::{
    ListedSegment, MAX_SEGMENT_NUMBER, MAX_START_NUMBER, Reopened, SegmentStore, UnusableSegment,
    UnusableTry, live_segment_numbers, segment_number,
};
pub use times::{SegmentTimes, backup_times};
pub use waiting::{Tried, Waiting};
pub use watch::{OperationWatch, on_disk, watch_thread};
