//! Creates a database from a backup.
//!
//! `docs/rfcs/0020-backup-and-restore.md` describes the steps, and what is left out.

use std::{
    collections::HashMap,
    fmt,
    fs::{self, OpenOptions},
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    sync::Arc,
};

use nova_storage::{
    Backup, BackupEntry, BackupFault, BackupFile, CheckedBackup, FaultReason, Gap, GapFault,
    RestoreWriter, RollupProgress, Segment as DiskSegment, SegmentTimes, StorageError, StoredRules,
    Wal, WalError, backup_times, check_backup, disk_space, load_gaps, load_rules, store_gaps,
    store_no_descriptions, store_rules, sync,
};
use nova_types::{Retention, Selector, SeriesKey};

use crate::{
    DiskLimits, EngineError,
    checkpoint::Keep,
    deletions::{Deletions, Hidden},
    descriptions::Descriptions,
    files::{Bytes, at},
    is_hidden, lock_directory, logs,
    required::LimitFile,
    retention::{Cutoffs, Rules, SharedRules},
    rollups::{Frozen, Lacking, Needs},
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
    /// Whether to restore what is left of a backup that was damaged since it was made, and how. Without this, such a
    /// backup is refused.
    pub allow_damage: Option<AllowDamage>,
}

/// What a restore does with a backup that was damaged since it was made. It copies damaged segments as they are, so that
/// `nova-server repair` can deal with them, and leaves out those that can't be opened, with notes that say their points
/// are missing. It still refuses a backup whose `DELETIONS`, `GAPS`, or manifest is damaged, since deleted points would
/// be visible again, or missing ones not noticed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AllowDamage {
    /// Whether to restore without `RULES` if it is missing or damaged. The limits and rollups in it are lost, and no
    /// point is left out because it has expired.
    pub without_rules: bool,
    /// Whether to restore without `DESCRIPTIONS` if it is missing or damaged. The limits and labels that series were
    /// created with are lost, and no point is left out because it has expired.
    pub without_descriptions: bool,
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
    /// Segments of the new database that were damaged since the backup was made, and were copied as they are.
    pub damaged_segments: Vec<PathBuf>,
    /// Segments of the backup that couldn't be opened and were left out, with the reason. Notes say that the new
    /// database lacks their points, for every series and all time, since nothing else says what they had.
    pub left_out: Vec<(PathBuf, String)>,
    /// The files with limits that were missing or damaged in the backup, and that the new database has empty instead.
    pub without: Vec<LimitFile>,
    /// Where a restore with the logs of the old data directory stopped. Its first start replays them.
    pub logs: Option<Stopped>,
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
            "the backup {} from Nova {} can't be restored, so nothing was written. Try another one, or if it is the only \
             one, restore what is left of it with --allow-damage. This is wrong:",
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
    /// Some changes from the logs after the backup were carried out, or all. The manifest is there.
    Changes,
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
    restore_at(system_time(), backup, directory, options, None, |_| Ok(()))
}

/// Restores a backup as [`restore`] does, and then the changes after it, up to a chosen moment, from the logs of the
/// data directory that it was made of. Those logs are only read, and that directory is locked meanwhile, so its server
/// mustn't run. The changes are carried out in order, as a replica carries out those of its primary.
///
/// # Errors
///
/// Returns an error as [`restore`] does, and refuses without writing anything if the backup doesn't say where its logs
/// begin, or the logs don't reach the moment: a log is missing, belongs to another history, or is damaged before it.
pub fn restore_with_logs(
    backup: &Path,
    directory: &Path,
    options: RestoreOptions,
    logs: &RestoreLogs,
) -> Result<RestoreReport, EngineError> {
    restore_at(
        system_time(),
        backup,
        directory,
        options,
        Some(logs),
        |_| Ok(()),
    )
}

fn restore_at(
    now: i64,
    backup: &Path,
    directory: &Path,
    options: RestoreOptions,
    logs_options: Option<&RestoreLogs>,
    reach: impl Fn(Step) -> io::Result<()>,
) -> Result<RestoreReport, EngineError> {
    restore_with(now, backup, directory, options, logs_options, reach, false)
}

/// Restores a copy for replicas, as [`restore`] does, to check it. The copy is in the same data directory, nothing
/// changes it, and it is deleted once it is in place, so a segment that is as its list says becomes a link to the
/// copy's file, where the file system can do that: the check then needs room only for the small files. A disk without
/// that room fails with [`EngineError::DiskFull`], since nothing is wrong with the copy.
pub(crate) fn restore_copy(
    copy: &Path,
    directory: &Path,
    options: RestoreOptions,
) -> Result<RestoreReport, EngineError> {
    restore_with(
        system_time(),
        copy,
        directory,
        options,
        None,
        // Each step is one that a test may stop after.
        |_| {
            sync::step(directory);
            Ok(())
        },
        true,
    )
}

fn restore_with(
    now: i64,
    backup: &Path,
    directory: &Path,
    options: RestoreOptions,
    logs_options: Option<&RestoreLogs>,
    reach: impl Fn(Step) -> io::Result<()>,
    is_copy: bool,
) -> Result<RestoreReport, EngineError> {
    let reach = |step| reach(step).map_err(|error| at(directory, error));
    let this = nova_storage::needs::Version::this();
    nova_storage::needs::check_backup(backup, this).map_err(EngineError::NeedsNewerVersion)?;
    let checked = check_backup(backup)?;
    let damage = match options.allow_damage {
        _ if checked.is_intact() => Damage::default(),
        Some(allowed) => allowed_damage(backup, &checked, allowed)?,
        None => {
            return Err(EngineError::DamagedBackup(Box::new(DamagedBackup {
                path: backup.to_owned(),
                version: checked.backup.version,
                faults: checked.faults,
            })));
        }
    };
    check_directory(backup, directory)?;
    // Before anything is written, so that a refusal leaves nothing.
    let planned = match logs_options {
        Some(logs_options) => {
            // A backup moves every point to segments first, so its deletions are from earlier logs.
            let first_log = RestoreWriter::first_log_of(backup)?;
            if let Some(last) = Deletions::load(backup)?.last_log()
                && last > first_log
            {
                return Err(EngineError::RestoreRefused(format!(
                    "the deletions of the backup begin in log {last}, after its first log {first_log}, so its logs \
                     can't be replayed. Restore it without --logs"
                )));
            }
            let (stopped, parts) = until::plan(
                backup,
                first_log,
                checked.backup.timestamp,
                now,
                logs_options,
            )?;
            Some((stopped, parts))
        }
        None => None,
    };
    let log_bytes = planned
        .as_ref()
        .map_or(0, |(_, parts)| parts.iter().map(|part| part.cut).sum());
    let links = is_copy && nova_storage::can_link_in(existing(directory));
    let bytes = if links {
        let entries = checked.backup.files.iter();
        let small = entries.filter(|entry| !matches!(entry.file, BackupFile::Segment(_)));
        small.map(|entry| entry.bytes).fold(0, u64::saturating_add)
    } else {
        checked.backup.bytes()
    };
    let bytes = bytes.saturating_add(log_bytes);
    if is_copy {
        if let Some(usable) = usable_bytes(directory, options.disk)
            && bytes > usable
        {
            return Err(EngineError::DiskFull(usable));
        }
    } else {
        check_room(bytes, directory, options.disk)?;
    }

    let marker = create_marker(directory)?;
    let lock = lock_directory(directory)?;
    // Before the files that need it.
    nova_storage::needs::note(directory, nova_storage::needs::needed(backup))
        .map_err(|error| at(directory, error))?;
    reach(Step::Marked)?;

    let keep_expired = options.keep_expired || !damage.without.is_empty();
    let mut restore = Restore::start(now, backup, directory, &checked, keep_expired, damage)?;
    if links {
        restore.writer.link_checked_segments();
    }
    for number in restore.writer.numbers().to_vec() {
        restore.add_segment(number)?;
        reach(Step::Segment)?;
    }
    let mut report = restore.report;
    let (writer, first_log) = (restore.writer, restore.first_log);
    add_logs(directory, first_log)?;
    reach(Step::Files)?;
    writer.finish(first_log)?;
    if let Some((stopped, parts)) = planned {
        // The marker stays until every change is there.
        drop(lock);
        until::apply(directory, &parts, options.disk, || reach(Step::Changes))?;
        report.logs = Some(stopped);
    }
    reach(Step::Manifest)?;
    fs::remove_file(&marker)
        .and_then(|()| {
            sync::step(&marker);
            sync::parent(&marker)
        })
        .map_err(|error| at(&marker, error))?;
    Ok(report)
}

/// Creates `directory` with the marker in it, first of all, so that the directory is never taken for a database without
/// points. Returns the marker.
fn create_marker(directory: &Path) -> Result<PathBuf, EngineError> {
    sync::create_directory(directory, MARKER_FILE_NAME).map_err(|error| at(directory, error))?;
    sync::step(directory);
    let marker = directory.join(MARKER_FILE_NAME);
    let created = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&marker);
    created
        .and_then(|_| {
            sync::step(&marker);
            sync::parent(&marker)
        })
        .map_err(|error| at(&marker, error))?;
    Ok(marker)
}

/// What is damaged in a backup that is restored nevertheless.
#[derive(Debug, Default)]
struct Damage {
    /// Segments that aren't as they were.
    segments: Vec<u64>,
    /// Files with limits that are missing or damaged.
    without: Vec<LimitFile>,
}

/// Returns what is damaged in a backup, or an error if a restore would be wrong even with what [`AllowDamage`] allows.
fn allowed_damage(
    backup: &Path,
    checked: &CheckedBackup,
    allowed: AllowDamage,
) -> Result<Damage, EngineError> {
    let mut damage = Damage::default();
    let mut refused = Vec::new();
    for fault in &checked.faults {
        let mut entries = checked.backup.files.iter();
        let file = entries
            .find(|entry| entry.file.path(backup) == fault.path)
            .map(|entry| entry.file);
        let is_newer = matches!(
            &fault.reason,
            FaultReason::Unusable(StorageError::UnsupportedVersion { .. })
        );
        let reason = match file {
            _ if is_newer => "this build doesn't know its format",
            Some(BackupFile::Segment(number)) => {
                damage.segments.push(number);
                continue;
            }
            Some(BackupFile::Rules) if allowed.without_rules => {
                damage.without.push(LimitFile::Rules);
                continue;
            }
            Some(BackupFile::Descriptions) if allowed.without_descriptions => {
                damage.without.push(LimitFile::Descriptions);
                continue;
            }
            Some(BackupFile::Rules) => {
                "to restore without the limits and rollups in it, name it with --without RULES"
            }
            Some(BackupFile::Descriptions) => {
                "to restore without the limits and labels that series were created with, name it with --without \
                 DESCRIPTIONS"
            }
            Some(BackupFile::Deletions) => "without it, deleted points would be visible again",
            Some(BackupFile::Gaps) => "without it, queries wouldn't say which points are missing",
            Some(BackupFile::Manifest) | None => "nothing can be restored without it",
        };
        refused.push(format!("{fault}: {reason}"));
    }
    if refused.is_empty() {
        return Ok(damage);
    }
    Err(EngineError::RestoreRefused(format!(
        "the backup {} can't be restored, so nothing was written. Try another one. This is wrong:\n  {}",
        backup.display(),
        refused.join("\n  ")
    )))
}

/// Splits damaged segments of a backup into those that can be opened, and those that can't, which are also returned
/// with the reason.
fn sort_segments(backup: &Path, segments: &[u64]) -> (Vec<u64>, Vec<u64>, Vec<(PathBuf, String)>) {
    let (mut damaged, mut unusable, mut left_out) = (Vec::new(), Vec::new(), Vec::new());
    for &number in segments {
        let path = BackupFile::Segment(number).path(backup);
        match DiskSegment::open(&path) {
            Ok(_) => damaged.push(number),
            Err(error) => {
                unusable.push(number);
                left_out.push((path, error.to_string()));
            }
        }
    }
    (damaged, unusable, left_out)
}

/// Returns which points have expired by the time of the newest one in the segments of a backup that can be opened, and
/// what rollups still need of them.
fn find_expired(
    backup: &Path,
    (numbers, unusable): (&[u64], &[u64]),
    rollups: &[RollupProgress],
    deletions: &Deletions,
    rules: Arc<Rules>,
    now: i64,
) -> Result<(Cutoffs, Needs), EngineError> {
    let mut newest = i64::MIN;
    let lacking = rollups
        .iter()
        .map(|rollup| (rollup.number, Lacking::new(rollup.complete)));
    let mut lacking: HashMap<_, _> = lacking.collect();
    for (position, number) in (0..).zip(numbers) {
        if unusable.contains(number) {
            continue;
        }
        let segment = DiskSegment::open(BackupFile::Segment(*number).path(backup))?;
        let Some((oldest, last)) = segment.span() else {
            continue;
        };
        newest = newest.max(last);
        for rollup in rollups
            .iter()
            .filter(|rollup| rollup.done_segments <= position)
        {
            let rule = rules.rollups().get(rollup.number);
            let mut series = segment.series();
            if rule.is_some_and(|rule| series.any(|series| rule.selects(series.key())))
                && let Some(lacking) = lacking.get_mut(&rollup.number)
            {
                lacking.add(None, Some(oldest), now);
            }
        }
    }
    let needs = Needs::new(numbers, rollups, &lacking, deletions, None);
    Ok((Cutoffs::new(rules, now.min(newest)), needs))
}

/// Returns the note of a segment of a backup that can't be opened. A backup has no copy of its index, so nothing says
/// which series it had. When their points were is known if the backup has the times of its segments.
fn left_out_note(segment: u64, times: Option<SegmentTimes>, noticed_ms: i64) -> Gap {
    Gap {
        segment,
        block: None,
        fault: GapFault::Unusable,
        series: None,
        start: times.map_or(i64::MIN, |times| times.first),
        end: times.map_or(i64::MAX, |times| times.last),
        points: times.map_or(u64::MAX, |times| times.points),
        noticed_ms,
        summary: None,
    }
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

/// Returns how many bytes the disk of a directory can still take, if the system tells.
fn usable_bytes(directory: &Path, limits: DiskLimits) -> Option<u64> {
    let space = disk_space(existing(directory)).ok()?;
    Some(
        space
            .free_bytes
            .saturating_sub(limits.min_free(space.size_bytes)),
    )
}

/// Fails if the disk of a directory can't hold some more bytes.
fn check_room(bytes: u64, directory: &Path, limits: DiskLimits) -> Result<(), EngineError> {
    // If the system doesn't tell, it is still noticed later.
    let Some(usable) = usable_bytes(directory, limits) else {
        return Ok(());
    };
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
    directory: &'a Path,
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
    /// Segments that aren't as they were, but can be opened.
    damaged: Vec<u64>,
    /// Segments that can't be opened.
    unusable: Vec<u64>,
    report: RestoreReport,
}

impl<'a> Restore<'a> {
    /// Reads the limits and deletions of a backup, and writes them to the new database.
    fn start(
        now: i64,
        backup: &'a Path,
        directory: &'a Path,
        checked: &'a CheckedBackup,
        keep_expired: bool,
        damage: Damage,
    ) -> Result<Self, EngineError> {
        let contents = &checked.backup;
        let deletions = Deletions::load(backup)?;
        let default = Retention::from_millis(contents.retention_ms);
        // A file that is given up is empty in the new database, and read from there.
        let without = |file| damage.without.contains(&file);
        let from = |file| if without(file) { directory } else { backup };
        if without(LimitFile::Descriptions) {
            store_no_descriptions(directory)?;
        }
        if without(LimitFile::Rules) {
            let stored = StoredRules {
                default_ms: default.millis().map(std::num::NonZero::get),
                ..StoredRules::default()
            };
            store_rules(directory, &stored)?;
        }
        let descriptions = Descriptions::load_unchangeable(from(LimitFile::Descriptions))?;
        let rules = SharedRules::load(
            from(LimitFile::Rules),
            Some(default),
            Arc::new(descriptions),
        )?;

        let (damaged, unusable, left_out) = sort_segments(backup, &damage.segments);

        // Notes can be of segments that the backup lacks. New segments get other numbers, so that they don't apply to
        // those.
        let (generation, mut notes) = load_gaps(backup)?;
        let highest = notes.iter().map(|note| note.segment).max();
        let next_segment = highest.map_or(0, |number| number.saturating_add(1));
        let next_segment = next_segment.max(deletions.next_segment());
        let mut writer = RestoreWriter::start(backup, directory, next_segment)?;
        for entry in &contents.files {
            let is_copied = match entry.file {
                BackupFile::Deletions => true,
                BackupFile::Descriptions => !without(LimitFile::Descriptions),
                BackupFile::Gaps => unusable.is_empty(),
                _ => false,
            };
            if is_copied {
                writer.copy(entry)?;
            }
        }
        if !unusable.is_empty() {
            let note = |&number| left_out_note(number, backup_times(backup, number), now);
            notes.extend(unusable.iter().map(note));
            store_gaps(directory, generation.saturating_add(1), &notes)?;
        }
        if without(LimitFile::Rules) {
            // What they calculated is lost with them.
            writer.forget_rollups();
        } else {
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
        }

        let live = (writer.numbers(), &*unusable);
        let (cutoffs, needs) =
            find_expired(backup, live, writer.rollups(), &deletions, rules.get(), now)?;
        Ok(Self {
            backup,
            directory,
            checked,
            first_log: writer.first_log().max(deletions.last_log().unwrap_or(0)),
            writer,
            deletions,
            rules,
            keep: Keep {
                cutoffs: (!keep_expired).then(|| cutoffs.clone().with_needs(needs)),
                older: Vec::new(),
                unlisted: Vec::new(),
            },
            cutoffs,
            damaged,
            unusable,
            report: RestoreReport {
                backup: contents.clone(),
                points: 0,
                expired: 0,
                deleted: 0,
                still_expired: Vec::new(),
                default_retention: default,
                rules: checked.rules,
                descriptions: checked.descriptions,
                gaps: checked.gaps + left_out.len(),
                segment_gaps: checked.segment_gaps + left_out.len(),
                damaged_segments: Vec::new(),
                left_out,
                without: damage.without,
                logs: None,
            },
        })
    }

    /// Copies a segment, writes it again without the points that have expired, or leaves it out.
    fn add_segment(&mut self, number: u64) -> Result<(), EngineError> {
        if self.unusable.contains(&number) {
            return Ok(());
        }
        let entry = self.entry(number)?;
        let path = entry.file.path(self.backup);
        let segment = Arc::new(DiskSegment::open(path)?);
        if self.damaged.contains(&number) {
            // As it is, for `nova-server repair`. Nothing tells which of its points are intact.
            self.writer.copy_as_it_is(entry)?;
            let copied = entry.file.path(self.directory);
            self.report.damaged_segments.push(copied);
            self.report.points += segment.points();
            if self.count_expired(&segment)? {
                self.keep.older.push(segment);
            }
            return Ok(());
        }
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
mod until;
#[cfg(test)]
mod until_model;

pub use until::{RestoreLogs, Stopped, Until};
