//! Creates a database from a backup.
//!
//! `docs/rfcs/0020-backup-and-restore.md` describes the steps, and what is left out.

use std::{
    fmt,
    fs::{self, OpenOptions},
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    sync::Arc,
};

use nova_storage::{
    Backup, BackupEntry, BackupFault, BackupFile, CheckedBackup, RestoreWriter,
    Segment as DiskSegment, StorageError, StoredRules, Wal, WalError, check_backup, disk_space,
    load_gaps, load_rules, store_rules, sync,
};
use nova_types::{Retention, Selector, SeriesKey};

use crate::{
    DiskLimits, EngineError,
    checkpoint::Keep,
    deletions::{Deletions, Hidden},
    descriptions::Descriptions,
    files::{Bytes, at},
    is_hidden, lock_directory, logs,
    retention::{Cutoffs, SharedRules},
    rollups::{Frozen, Needs},
    system_time,
};

/// Exists while a directory doesn't have everything from the backup yet.
pub const MARKER_FILE_NAME: &str = "RESTORING";

/// How to restore a backup.
#[derive(Clone, Copy, Debug, Default)]
pub struct RestoreOptions {
    /// Whether to copy points that have expired as well. They stay hidden until their limits are changed, and an engine
    /// deletes them some time after it was opened, see [`EngineOptions::expiry_delay`](crate::EngineOptions::expiry_delay).
    pub keep_expired: bool,
    /// How much space has to be left on the disk.
    pub disk: DiskLimits,
}

/// What became of a backup.
#[derive(Debug)]
pub struct RestoreReport {
    /// What the backup says about itself.
    pub backup: Backup,
    /// How many points the segments of the new database have, with those that are deleted or have expired.
    pub points: u64,
    /// How many points were left out because they had expired.
    pub expired: u64,
    /// How many points were left out because they had been deleted.
    pub deleted: u64,
    /// The points that have expired and are in the new database nevertheless, by the limits that hide them.
    pub still_expired: Vec<StillExpired>,
    /// The limit of series that no other one applies to, if the setting
    /// [`EngineOptions::retention`](crate::EngineOptions::retention) isn't given.
    pub default_retention: Retention,
    /// How many limits it has for some series, without those in descriptions.
    pub rules: usize,
    /// How many descriptions of series it has.
    pub descriptions: usize,
    /// How many notes it has about points that can't be read, also of segments that it lacks for that reason. Queries
    /// of the new database say that they miss those points.
    pub gaps: usize,
    /// How many of those say that the backup lacks a whole segment, or all points of a series in one.
    pub segment_gaps: usize,
}

/// Points of a new database that have expired.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StillExpired {
    /// The limit that hides them.
    pub limit: AppliedLimit,
    /// How many there are. Those in a damaged block all count, also if only some have expired.
    pub points: u64,
    /// The time of the first one.
    pub first: i64,
}

/// Why the points of a series expire.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AppliedLimit {
    /// No other limit applies.
    Default,
    /// The rule with this selector.
    Rule(Selector),
    /// The limit that the series itself was given. All of these series count together.
    Series,
    /// The limit of the rollup with this name, whose values these are.
    Rollup(String),
}

/// Why a backup can't be restored.
#[derive(Debug)]
pub struct DamagedBackup {
    /// Where the backup is.
    pub path: PathBuf,
    /// The version of Nova that made it.
    pub version: String,
    /// The files that aren't as they were, or that this build doesn't know. There is at least one.
    pub faults: Vec<BackupFault>,
}

impl fmt::Display for DamagedBackup {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "the backup {} from Nova {} can't be restored, so nothing was written. Try another one. This is wrong:",
            self.path.display(),
            self.version
        )?;
        self.faults
            .iter()
            .try_for_each(|fault| write!(formatter, "\n  {fault}"))
    }
}

/// What a restore has just done. Tests interrupt it there.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Step {
    /// The marker is there, but nothing else.
    Marked,
    /// A segment was copied, written again, or left out.
    Segment,
    /// Everything but the manifest is there.
    Files,
    /// Only the marker has to go.
    Manifest,
}

/// Creates a database from a backup, in a directory that is empty or doesn't exist. The backup stays as it is.
///
/// Points that have expired are left out, unless [`RestoreOptions::keep_expired`] is set. This uses the limits from the
/// backup and the current time, but never a later one than that of the newest point. Some stay if they can't be told
/// from older values in a damaged block.
///
/// # Errors
///
/// Returns an error without writing anything if a file of the backup isn't as it was, the directory has anything in it,
/// or there is too little space. If something can't be written later, the directory can't be used, and no engine opens
/// it.
pub fn restore(
    backup: &Path,
    directory: &Path,
    options: RestoreOptions,
) -> Result<RestoreReport, EngineError> {
    restore_at(system_time(), backup, directory, options, |_| Ok(()))
}

fn restore_at(
    now: i64,
    backup: &Path,
    directory: &Path,
    options: RestoreOptions,
    reach: impl Fn(Step) -> io::Result<()>,
) -> Result<RestoreReport, EngineError> {
    let reach = |step| reach(step).map_err(|error| at(directory, error));
    let this = nova_storage::needs::Version::this();
    nova_storage::needs::check_backup(backup, this).map_err(EngineError::NeedsNewerVersion)?;
    let checked = check_backup(backup)?;
    if !checked.is_intact() {
        return Err(EngineError::DamagedBackup(Box::new(DamagedBackup {
            path: backup.to_owned(),
            version: checked.backup.version,
            faults: checked.faults,
        })));
    }
    check_directory(backup, directory)?;
    check_room(checked.backup.bytes(), directory, options.disk)?;

    sync::create_directory(directory, MARKER_FILE_NAME).map_err(|error| at(directory, error))?;
    // First of all, so that the directory is never taken for a database without points.
    let marker = directory.join(MARKER_FILE_NAME);
    let created = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&marker);
    created
        .and_then(|_| sync::parent(&marker))
        .map_err(|error| at(&marker, error))?;
    let _lock = lock_directory(directory)?;
    // Before the files that need it.
    nova_storage::needs::note(directory, nova_storage::needs::needed(backup))
        .map_err(|error| at(directory, error))?;
    reach(Step::Marked)?;

    let mut restore = Restore::start(now, backup, directory, &checked, options.keep_expired)?;
    for number in restore.writer.numbers().to_vec() {
        restore.add_segment(number)?;
        reach(Step::Segment)?;
    }
    let report = restore.report;
    let (writer, first_log) = (restore.writer, restore.first_log);
    add_logs(directory, first_log)?;
    reach(Step::Files)?;
    writer.finish(first_log)?;
    reach(Step::Manifest)?;
    fs::remove_file(&marker)
        .and_then(|()| sync::parent(&marker))
        .map_err(|error| at(&marker, error))?;
    Ok(report)
}

/// Fails unless the directory is empty or missing, and not a part of the backup.
fn check_directory(backup: &Path, directory: &Path) -> Result<(), EngineError> {
    refuse_unusable(directory)?;
    let refuse = |reason| {
        Err(EngineError::RestoreRefused(format!(
            "{} {reason}, so nothing was written. Restore the backup to a new directory",
            directory.display()
        )))
    };
    match fs::read_dir(directory) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                return refuse("isn't empty");
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(at(directory, error)),
    }
    let absolute = |path: &Path| path.canonicalize().map_err(|error| at(path, error));
    if absolute(existing(directory))?.starts_with(absolute(backup)?) {
        return refuse("is in the backup");
    }
    Ok(())
}

/// Returns the part of a path that exists already.
fn existing(path: &Path) -> &Path {
    let mut ancestors = path.ancestors();
    let found = ancestors.find(|path| path.exists() && !path.as_os_str().is_empty());
    found.unwrap_or_else(|| Path::new("."))
}

/// Fails if the disk of a directory can't hold some more bytes.
fn check_room(bytes: u64, directory: &Path, limits: DiskLimits) -> Result<(), EngineError> {
    // If the system doesn't tell, it is still noticed later.
    let Ok(space) = disk_space(existing(directory)) else {
        return Ok(());
    };
    let usable = space
        .free_bytes
        .saturating_sub(limits.min_free(space.size_bytes));
    if bytes > usable {
        return Err(EngineError::RestoreRefused(format!(
            "the backup has {}, and the disk for {} has only {} that can be used, so nothing was written. Make room, \
             or choose a directory on another disk",
            Bytes(bytes),
            directory.display(),
            Bytes(usable)
        )));
    }
    Ok(())
}

/// Fails if a directory can't be opened as a database because it is a backup, or wasn't restored completely.
pub fn refuse_unusable(directory: &Path) -> Result<(), EngineError> {
    if directory.join(MARKER_FILE_NAME).exists() {
        return Err(EngineError::UnfinishedRestore(directory.to_owned()));
    }
    if directory.join(Backup::FILE_NAME).exists() {
        return Err(EngineError::IsBackup(directory.to_owned()));
    }
    Ok(())
}

/// Creates the log for new points, and the marker that stands for the first one if that isn't the same.
fn add_logs(directory: &Path, first_log: u64) -> Result<(), WalError> {
    if first_log > 0 {
        logs::remove(directory, 0)?;
    }
    Wal::create(logs::path(directory, first_log))?;
    Ok(())
}

struct Restore<'a> {
    backup: &'a Path,
    checked: &'a CheckedBackup,
    writer: RestoreWriter,
    deletions: Deletions,
    rules: SharedRules,
    /// Decides what has expired.
    cutoffs: Cutoffs,
    /// Which points to keep. The older segments are only those that still have expired points.
    keep: Keep,
    /// New points must not go to a log that a deletion applies to.
    first_log: u64,
    report: RestoreReport,
}

impl<'a> Restore<'a> {
    /// Reads the limits and deletions of a backup, and writes them to the new database.
    fn start(
        now: i64,
        backup: &'a Path,
        directory: &Path,
        checked: &'a CheckedBackup,
        keep_expired: bool,
    ) -> Result<Self, EngineError> {
        let contents = &checked.backup;
        let deletions = Deletions::load(backup)?;
        let descriptions = Arc::new(Descriptions::load_unchangeable(backup)?);
        let default = Retention::from_millis(contents.retention_ms);
        let rules = SharedRules::load(backup, Some(default), descriptions)?;

        // Notes can be of segments that the backup lacks. New segments get other numbers, so that they don't apply to
        // those.
        let noted = load_gaps(backup)?.1.iter().map(|note| note.segment).max();
        let next_segment = noted.map_or(0, |number| number.saturating_add(1));
        let next_segment = next_segment.max(deletions.next_segment());
        let mut writer = RestoreWriter::start(backup, directory, next_segment)?;
        for entry in &contents.files {
            if matches!(
                entry.file,
                BackupFile::Deletions | BackupFile::Descriptions | BackupFile::Gaps
            ) {
                writer.copy(entry)?;
            }
        }
        // The limit that was in effect, even if the file has one that a setting replaced.
        let stored = StoredRules {
            default_ms: default.millis().map(std::num::NonZero::get),
            ..load_rules(backup)?
        };
        let has_rules = contents
            .files
            .iter()
            .any(|entry| entry.file == BackupFile::Rules);
        if has_rules || stored != StoredRules::default() {
            store_rules(directory, &stored)?;
        }

        let mut newest = i64::MIN;
        for &number in writer.numbers() {
            let segment = DiskSegment::open(BackupFile::Segment(number).path(backup))?;
            newest = newest.max(segment.span().map_or(i64::MIN, |(_, last)| last));
        }
        let cutoffs = Cutoffs::new(rules.get(), now.min(newest));
        let needs = Needs::new(writer.numbers(), writer.rollups(), &deletions);
        Ok(Self {
            backup,
            checked,
            first_log: writer.first_log().max(deletions.last_log().unwrap_or(0)),
            writer,
            deletions,
            rules,
            keep: Keep {
                cutoffs: (!keep_expired).then(|| cutoffs.clone().with_needs(needs)),
                older: Vec::new(),
            },
            cutoffs,
            report: RestoreReport {
                backup: contents.clone(),
                points: 0,
                expired: 0,
                deleted: 0,
                still_expired: Vec::new(),
                default_retention: default,
                rules: checked.rules,
                descriptions: checked.descriptions,
                gaps: checked.gaps,
                segment_gaps: checked.segment_gaps,
            },
        })
    }

    /// Copies a segment, writes it again without the points that have expired, or leaves it out.
    fn add_segment(&mut self, number: u64) -> Result<(), EngineError> {
        let entry = self.entry(number)?;
        let path = entry.file.path(self.backup);
        let segment = Arc::new(DiskSegment::open(path)?);
        let kept = if self.has_points_to_leave_out(&segment) {
            match self.rewrite(&segment) {
                // Nothing tells which points a damaged block has, so it has to stay with all others of the segment.
                Err(EngineError::Storage(StorageError::DamagedBlock(_))) => None,
                result => Some(result?),
            }
        } else {
            None
        };
        let kept = if let Some(rewritten) = kept {
            rewritten
        } else {
            self.writer.copy(entry)?;
            Some(segment)
        };
        if let Some(segment) = kept {
            self.report.points += segment.points();
            if self.count_expired(&segment)? {
                self.keep.older.push(segment);
            }
        }
        Ok(())
    }

    fn entry(&self, number: u64) -> Result<&'a BackupEntry, EngineError> {
        let mut entries = self.checked.backup.files.iter();
        let entry = entries.find(|entry| entry.file == BackupFile::Segment(number));
        Ok(entry.ok_or(StorageError::InvalidInput("the backup has no such segment"))?)
    }

    /// Returns whether a segment has expired points that can go.
    fn has_points_to_leave_out(&self, segment: &Arc<DiskSegment>) -> bool {
        // Most segments are too new.
        let latest = self.cutoffs.latest();
        self.keep.cutoffs.is_some()
            && segment.span().is_some_and(|(first, _)| first < latest)
            && segment.series().any(|series| {
                let first = series.blocks(i64::MIN, i64::MAX).next();
                let from = self.keep.from(series.key(), std::slice::from_ref(segment));
                first.is_some_and(|block| block.stats().start < from)
            })
    }

    /// Writes a segment without its expired and deleted points. Returns nothing if there are no others.
    ///
    /// The deleted ones have to go as well, because the new one gets a number that deletions don't apply to.
    fn rewrite(
        &mut self,
        segment: &Arc<DiskSegment>,
    ) -> Result<Option<Arc<DiskSegment>>, EngineError> {
        let inputs = std::slice::from_ref(segment);
        let mut merge = self.writer.rewrite(segment)?;
        while merge.step(|key| self.keep.points(key, inputs, &self.deletions))? {}
        let (expired, deleted) = (merge.expired(), merge.deleted());
        let rewritten = merge.finish()?;
        if expired > 0 {
            let mut frozen = Frozen::default();
            let from = |key: &SeriesKey| self.keep.from(key, inputs);
            frozen.add(self.cutoffs.rollups(), segment, from);
            for (number, frozen) in frozen.iter() {
                self.writer.freeze_rollup(number, frozen);
            }
        }
        if let Some(segment) = &rewritten {
            self.writer.add(segment)?;
        }
        self.report.expired += expired;
        self.report.deleted += deleted;
        Ok(rewritten.map(Arc::new))
    }

    /// Adds the expired points of a segment of the new database to the report, and returns whether there are any.
    fn count_expired(&mut self, segment: &DiskSegment) -> Result<bool, EngineError> {
        let latest = self.cutoffs.latest();
        if segment.span().is_none_or(|(first, _)| first >= latest) {
            return Ok(false);
        }
        let mut has_expired = false;
        for series in segment.series() {
            let cutoff = self.cutoffs.of(series.key());
            let Some(last) = cutoff.checked_sub(1) else {
                continue;
            };
            let blocks = series.blocks(i64::MIN, last);
            if blocks.len() == 0 {
                continue;
            }
            has_expired = true;
            let hidden = Hidden::on_disk(&self.deletions.of(series.key()), segment);
            for block in blocks {
                let stats = block.stats();
                if is_hidden(&hidden, &block) {
                    continue;
                }
                let (points, first) = if hidden.is_empty() && stats.end <= last {
                    (u64::from(stats.count), stats.start)
                } else {
                    let points = match block.read() {
                        Err(StorageError::DamagedBlock(_)) => None,
                        points => Some(points?),
                    };
                    points.map_or((u64::from(stats.count), stats.start), |points| {
                        let times = points.iter().map(|point| point.timestamp);
                        let mut times =
                            times.filter(|&time| time <= last && !hidden.contains(time));
                        let first = times.next();
                        let count = times.count() as u64 + u64::from(first.is_some());
                        (count, first.unwrap_or(stats.start))
                    })
                };
                self.add_still_expired(series.key(), points, first);
            }
        }
        Ok(has_expired)
    }

    fn add_still_expired(&mut self, series: &SeriesKey, points: u64, first: i64) {
        if points == 0 {
            return;
        }
        let limit = self.rules.get().applied_to(series);
        let still_expired = &mut self.report.still_expired;
        match still_expired.iter_mut().find(|found| found.limit == limit) {
            Some(found) => {
                found.points += points;
                found.first = found.first.min(first);
            }
            None => still_expired.push(StillExpired {
                limit,
                points,
                first,
            }),
        }
    }
}

#[cfg(test)]
mod tests;
