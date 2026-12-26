//! `nova-server migrate`: brings the files of a closed database to the formats that this build writes, all at once.
//!
//! Nobody has to do this: a new version reads the files of earlier ones, and writes its own formats as segments are
//! merged. It is for the last version before support for an old format ends, and for those who want a new format at
//! once. It uses the code of merges and repairs to write segments, and changes one file at a time, so that it can be
//! interrupted at any moment and run again.

use std::path::{Path, PathBuf};

use nova_storage::{
    NEWEST_SEGMENT_VERSION, SegmentStore, StorageError, Wal, disk_space, needs, segment_version,
};
use nova_types::Retention;

use crate::{
    Engine, EngineError, EngineOptions, SEGMENTS_DIRECTORY_NAME,
    deletions::Deletions,
    files::{Bytes, at},
    logs, required,
    segments::{inspect_segments, lock_existing, with_deleted_points},
};

/// What [`plan_migration`] found, and what [`migrate`] would do.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MigrationPlan {
    /// The live segments, oldest first, with the version of their format.
    pub segments: Vec<SegmentFormat>,
    /// The logs whose points aren't in segments yet, and their size.
    pub logs: (usize, u64),
    /// Whether the database replicates, as a primary or a replica, or did. Its logs then stay as they are, with their
    /// positions in the stream and the logs that it keeps for replicas, and only segments are written again.
    pub replicates: bool,
    /// The version of Nova that is needed afterwards, at least.
    pub needs: needs::Version,
    /// Bytes that are free on the disk, as far as the limit lets them be used, if the system says.
    pub usable_bytes: Option<u64>,
}

/// A live segment and the version of its format.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SegmentFormat {
    /// Where it is.
    pub path: PathBuf,
    /// The version of its format.
    pub version: u32,
    /// Its size.
    pub bytes: u64,
}

impl SegmentFormat {
    /// Whether it is written again.
    #[must_use]
    pub const fn is_old(&self) -> bool {
        self.version < NEWEST_SEGMENT_VERSION
    }
}

impl MigrationPlan {
    /// The segments that are written again.
    pub fn old_segments(&self) -> impl Iterator<Item = &SegmentFormat> {
        self.segments.iter().filter(|segment| segment.is_old())
    }

    /// Whether there is anything to do.
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.old_segments().next().is_none() && !self.moves_logs()
    }

    /// Whether the points of logs move to segments.
    #[must_use]
    pub const fn moves_logs(&self) -> bool {
        self.logs.0 > 0 && !self.replicates
    }

    /// The most free space that it needs at one time: one segment is written again at a time, and the old one is
    /// deleted before the next. Logs move to segments of about their size.
    #[must_use]
    pub fn most_bytes(&self) -> u64 {
        let largest = self.old_segments().map(|segment| segment.bytes).max();
        let logs = if self.moves_logs() { self.logs.1 } else { 0 };
        largest.unwrap_or(0).max(logs)
    }
}

/// A step of [`migrate`], as it begins.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MigrationStep {
    /// The note `NEEDS` was written, if a later version than the first release is needed.
    Noted(needs::Version),
    /// The points of the logs are in segments now.
    LogsMoved,
    /// A segment was written again, with this many points, and so many deleted ones were left out.
    Segment {
        /// The old segment.
        path: PathBuf,
        /// Points in the new one.
        points: u64,
        /// Deleted points that were left out.
        deleted: u64,
    },
}

/// Looks at every file of a closed database and says what [`migrate`] would do, without changing anything.
///
/// If one of `replication_files` exists, or a log has a position in a stream of replication, or logs are kept for
/// replicas, the database replicates, and its logs stay as they are. Moving their points would start a log without a
/// position, and give up the logs that replicas need to catch up, so that they would need a new copy.
///
/// # Errors
///
/// Returns [`EngineError::NotMigrated`] if a file is damaged, which a repair has to deal with first, and another error
/// if the database is open, needs a later version, or can't be read.
pub fn plan_migration(
    directory: &Path,
    retention: Option<Retention>,
    min_free_bytes: impl Fn(u64) -> u64,
    replication_files: &[&str],
) -> Result<MigrationPlan, EngineError> {
    let inspection = inspect_segments(directory, retention).map_err(refuse_damage)?;
    let mut segments = Vec::new();
    for checked in inspection.segments() {
        let check = checked
            .result
            .as_ref()
            .map_err(|error| damaged(&checked.path, error))?;
        if check.is_damaged() {
            return Err(EngineError::NotMigrated(format!(
                "{} is damaged, so nothing was changed. Run `nova-server repair` first",
                checked.path.display()
            )));
        }
        let version =
            segment_version(&checked.path).map_err(|error| damaged(&checked.path, &error))?;
        let bytes = std::fs::metadata(&checked.path)
            .map_err(|error| at(&checked.path, error))?
            .len();
        segments.push(SegmentFormat {
            path: checked.path.clone(),
            version,
            bytes,
        });
    }
    drop(inspection);
    let first_log = SegmentStore::read_first_log(&directory.join(SEGMENTS_DIRECTORY_NAME))?;
    let (live, _) = logs::live(directory, first_log)?;
    let mut logs = (0, 0);
    let mut replicates = replication_files
        .iter()
        .any(|name| directory.join(name).exists())
        || directory.join(logs::KEPT_DIRECTORY_NAME).exists();
    for log in live {
        replicates = replicates || Wal::read_position(&log.path)?.is_some();
        // A new log begins with a mark, which is no reason to move anything.
        if Wal::has_frames_besides_marks(&log.path)? {
            logs.0 += 1;
            logs.1 += std::fs::metadata(&log.path)
                .map_err(|error| at(&log.path, error))?
                .len();
        }
    }
    let usable_bytes = disk_space(directory).ok().map(|space| {
        space
            .free_bytes
            .saturating_sub(min_free_bytes(space.size_bytes))
    });
    Ok(MigrationPlan {
        segments,
        logs,
        replicates,
        needs: needs::needed(directory),
        usable_bytes,
    })
}

/// Brings every file of a closed database to the formats that this build writes: it notes the version that is needed
/// afterwards, moves the points of the logs to segments, and writes each old segment again, one at a time. Each step
/// is reported as it ends. The logs of a database that replicates stay as they are, see [`plan_migration`].
///
/// The points don't change. Deleted ones are left out, as always when a segment is written again, and the number of
/// the others is compared for each segment. Before each segment, it stops if the disk would have less free space than
/// the limit.
///
/// # Errors
///
/// Returns [`EngineError::NotMigrated`] without changing anything if a file is damaged, or if there isn't enough free
/// space for the next step, and another error if a file can't be read or written. Every step that ended stays done,
/// and running it again goes on with the rest.
pub fn migrate(
    directory: &Path,
    options: EngineOptions,
    replication_files: &[&str],
    mut on_step: impl FnMut(MigrationStep),
) -> Result<MigrationPlan, EngineError> {
    let min_free = |size| options.disk.min_free(size);
    let plan = plan_migration(directory, options.retention, min_free, replication_files)?;
    if needs::note(directory, plan.needs).map_err(|error| at(directory, error))? {
        on_step(MigrationStep::Noted(plan.needs));
    }
    if plan.moves_logs() {
        check_room(directory, plan.logs.1, &min_free)?;
        let engine = Engine::open_with_options(directory, options)?;
        engine.move_logs_to_segments()?;
        drop(engine);
        on_step(MigrationStep::LogsMoved);
    }
    // The logs can have gone to segments of the newest format, so they are looked at again.
    let now = plan_migration(directory, options.retention, min_free, replication_files)?;
    for segment in now.old_segments() {
        check_room(directory, segment.bytes, &min_free)?;
        let (_, _lock) = lock_existing(directory)?;
        required::check(directory)?;
        let deletions = Deletions::load(directory)?;
        let migrated = with_deleted_points(&deletions, |deleted| {
            nova_storage::migrate_segment(
                &directory.join(SEGMENTS_DIRECTORY_NAME),
                &segment.path,
                deleted,
            )
        })
        .map_err(|error| refuse_damage(error.into()))?;
        on_step(MigrationStep::Segment {
            path: migrated.path,
            points: migrated.points,
            deleted: migrated.deleted,
        });
    }
    Ok(plan)
}

/// Fails if writing so many bytes would leave less free space than the limit.
fn check_room(
    directory: &Path,
    bytes: u64,
    min_free: &impl Fn(u64) -> u64,
) -> Result<(), EngineError> {
    // If the system doesn't tell, a full disk is noticed when it happens.
    let Ok(space) = disk_space(directory) else {
        return Ok(());
    };
    let usable = space.free_bytes.saturating_sub(min_free(space.size_bytes));
    if bytes > usable {
        return Err(EngineError::NotMigrated(format!(
            "the next step needs {}, and only {} can be used before the limit of free space, so it stopped. What was \
             done stays done. Make room, and run it again",
            Bytes(bytes),
            Bytes(usable)
        )));
    }
    Ok(())
}

fn damaged(path: &Path, error: &StorageError) -> EngineError {
    EngineError::NotMigrated(format!(
        "{} can't be read ({error}), so nothing was changed. Run `nova-server repair` first",
        path.display()
    ))
}

/// Says that a repair comes first, for errors about damaged files.
fn refuse_damage(error: EngineError) -> EngineError {
    match error {
        EngineError::Storage(StorageError::Damaged { .. }) | EngineError::StoredDeletion(_) => {
            EngineError::NotMigrated(format!(
                "{error}, so nothing was changed. Run `nova-server repair` first"
            ))
        }
        other => other,
    }
}

impl Engine {
    /// Moves every point that is only in logs to segments, and waits until that is done.
    ///
    /// # Errors
    ///
    /// Returns an error if a log can't be started, or if moving the points keeps failing.
    pub fn move_logs_to_segments(&self) -> Result<(), EngineError> {
        let log = {
            let mut log = self.shared.lock_log();
            self.shared.start_empty_log(&mut log)?;
            log.number
        };
        self.shared.signals.request();
        self.shared.wait_until_saved(
            log,
            || Ok(()),
            |failure| {
                EngineError::NotMigrated(format!(
                    "points can't be moved from the logs to segments: {failure}"
                ))
            },
        )
    }
}
