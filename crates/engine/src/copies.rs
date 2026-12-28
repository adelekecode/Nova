//! Copies of a whole database for replicas, and putting one in place of a replica's data (RFC 0021).
//!
//! A primary makes a copy with the steps of a backup, into a directory of its own data directory, and sends its files.
//! A replica restores the files that it received into a new directory, and moves them in place of its old data while no
//! engine has it open.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, ErrorKind, Read},
    path::{Path, PathBuf},
    time::Instant,
};

use nova_storage::{Backup, BackupFile, Gap, StorageError, load_gaps, sync, uncovered};
use nova_storage::{Wal, WalError, WalFrame, WalRecord};
use nova_types::{MetricName, NameKind, Point, Selector, SeriesKey};

use crate::{
    DiskLimits, Engine, EngineError, RestoreOptions,
    backup::{left_out_notes, name_at},
    files::at,
    logs,
    restore::MARKER_FILE_NAME,
};

/// Where a primary makes copies for replicas, in its data directory.
pub const COPIES_DIRECTORY_NAME: &str = "replica-copies";
/// Where a replica restores a copy before it takes the place of its data.
pub const INSTALLING_DIRECTORY_NAME: &str = "installing";
/// Exists while the old data is gone and the new data is being moved in.
pub const MOVING_FILE_NAME: &str = "MOVING-COPY";
/// What [`INSTALLING_DIRECTORY_NAME`] is renamed to before it is deleted. Nothing in it is ever used.
pub const SET_ASIDE_DIRECTORY_NAME: &str = "installing.old";

/// A copy of a database for a replica.
#[derive(Clone, Debug)]
pub struct ReplicaCopy {
    /// Its directory. Paths of its files are relative to it.
    pub path: PathBuf,
    /// How many changes of the stream it has. The stream goes on after this one.
    pub position: u64,
    /// The CRC-32 of the payload of its last change, or 0 if it has none or its log is gone already.
    pub checksum: u32,
    /// All of its files.
    pub files: Vec<CopyFile>,
}

/// A file of a copy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CopyFile {
    /// Relative to the directory of the copy, with `/` between parts.
    pub path: String,
    pub len: u64,
    /// The CRC-32 of all of it.
    pub checksum: u32,
}

impl Engine {
    /// Makes a copy of the database for a replica, as a backup would, in [`COPIES_DIRECTORY_NAME`]. Its files stay until
    /// [`Engine::remove_copy`]. Only one copy or backup is made at a time, and a backup that waits comes first.
    ///
    /// # Errors
    ///
    /// Returns an error without replication, if a backup or copy is running, a backup waits, there is too little space, or the logs
    /// can't be read.
    pub fn make_copy(&self) -> Result<ReplicaCopy, EngineError> {
        let shared = &self.shared;
        if shared.replication.get().is_none() {
            return Err(StorageError::InvalidInput("a copy needs replication").into());
        }
        let directory = shared.directory.join(COPIES_DIRECTORY_NAME);
        fs::create_dir_all(&directory).map_err(|error| at(&directory, error))?;
        let now = shared.now().wall;
        let name = format!("copy-{}", name_at(now));
        let running = shared.backups.start_copy(&directory, &name, now)?;
        // A copy stays until it was sent, and another replica can ask in the same second. No other copy begins now.
        let name = free_name(&directory, &name)?;
        let report = shared.back_up_twice(&directory, &name, Instant::now());
        drop(running);
        let report = report?;
        let removing = |error| {
            let _ = fs::remove_dir_all(&report.path);
            error
        };
        let position = log_position(&shared.directory, report.first_log).map_err(removing)?;
        let checksum = if position == 0 {
            0
        } else {
            // Without logs for replicas, the log of the last change is soon gone.
            self.change_checksum(position)
                .map_err(removing)?
                .unwrap_or(0)
        };
        let files = list_files(&report.path).map_err(|error| removing(at(&report.path, error)))?;
        Ok(ReplicaCopy {
            path: report.path,
            position,
            checksum,
            files,
        })
    }

    /// Returns the notes of the copy whose files are in `copy` that say that it lacks points which this database doesn't
    /// say it lacks, by series and time: a database that the copy took the place of would lose them. What this one
    /// lacks is what its notes say, and all points of each of its segments that can't be read. A copy without notes
    /// lacks nothing.
    ///
    /// # Errors
    ///
    /// Returns an error if the copy's notes are damaged or can't be read.
    pub fn lacks_beyond(&self, copy: &Path) -> Result<Vec<Gap>, EngineError> {
        let (_, theirs) = load_gaps(copy)?;
        if theirs.is_empty() {
            return Ok(Vec::new());
        }
        let shared = &self.shared;
        let now = shared.now().wall;
        let mut own = shared.gaps.notes();
        let files = shared.lock_files();
        for segment in files.store.unusable() {
            own.extend(left_out_notes(segment, now));
        }
        drop(files);
        Ok(uncovered(&theirs, &own).into_iter().cloned().collect())
    }

    /// Calls `each` with the payloads of changes that write the points of this engine which `notes` name: those of a
    /// series in its times, or of every series in them for a note about all series. Each payload is a batch, as a write
    /// stores it. Returns how many points there were. A series is read in parts of at most [`POINTS_PER_READ`] points,
    /// so that the memory that this takes stays bounded however many points there are.
    ///
    /// # Errors
    ///
    /// Returns an error if a segment can't be read for another reason than damage, or what `each` returns.
    pub fn points_in_notes<E: From<EngineError>>(
        &self,
        notes: &[Gap],
        mut each: impl FnMut(&[u8]) -> Result<(), E>,
    ) -> Result<u64, E> {
        let mut ranges: BTreeMap<SeriesKey, Vec<(i64, i64)>> = BTreeMap::new();
        let mut every = Vec::new();
        for note in notes {
            match &note.series {
                Some(series) => ranges
                    .entry(series.clone())
                    .or_default()
                    .push((note.start, note.end)),
                None => every.push((note.start, note.end)),
            }
        }
        if !every.is_empty() {
            for series in self.every_series() {
                ranges.entry(series).or_default().extend(&every);
            }
        }
        let mut batch = Batch::default();
        for (series, mut times) in ranges {
            times.sort_unstable();
            let mut merged: Vec<(i64, i64)> = Vec::new();
            for (start, end) in times {
                match merged.last_mut() {
                    Some(last) if start <= last.1.saturating_add(1) => last.1 = last.1.max(end),
                    _ => merged.push((start, end)),
                }
            }
            for (start, end) in merged {
                self.read_in_parts(
                    &series,
                    start,
                    end,
                    POINTS_PER_READ,
                    |points| -> Result<(), E> {
                        for point in points {
                            batch.add(&series, point, &mut each)?;
                        }
                        Ok(())
                    },
                )?;
            }
        }
        batch.flush(&mut each)?;
        Ok(batch.points)
    }

    /// Returns every series that the index knows.
    fn every_series(&self) -> Vec<SeriesKey> {
        let mut found = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let part = self.shared.read_memory().index.names_after(
                &NameKind::Metric,
                after.as_deref(),
                METRICS_PER_PART,
            );
            for counted in part.items {
                let Ok(metric) = MetricName::new(counted.name) else {
                    continue;
                };
                let selector = Selector {
                    metric,
                    matchers: Vec::new(),
                };
                let memory = self.shared.read_memory();
                let ids = memory.index.select_without_patterns(&selector);
                found.extend(ids.iter().filter_map(|&id| memory.index.key(id).cloned()));
            }
            match part.next {
                Some(next) => after = Some(next),
                None => return found,
            }
        }
    }

    /// Reads the points of a series between `start` and `end`, and calls `each` with them in order, in parts of at most
    /// `max_points`: a part with more is read again in halves.
    fn read_in_parts<E: From<EngineError>>(
        &self,
        series: &SeriesKey,
        start: i64,
        end: i64,
        max_points: usize,
        mut each: impl FnMut(Vec<Point>) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut waiting = vec![(start, end)];
        while let Some((start, end)) = waiting.pop() {
            let read = self.start_range(series, start, end)?;
            match read.finish_at_most(max_points)? {
                Some(read) => each(read.points)?,
                // Within one millisecond, a series has one point, and maybe one more until a merge.
                None if start == end => each(self.range(series, start, end)?)?,
                None => {
                    let middle = i64::try_from((i128::from(start) + i128::from(end)).div_euclid(2))
                        .unwrap_or(start);
                    waiting.push((middle + 1, end));
                    waiting.push((start, middle));
                }
            }
        }
        Ok(())
    }

    /// Deletes a copy that [`Engine::make_copy`] made.
    ///
    /// # Errors
    ///
    /// Returns an error if the files can't be deleted.
    pub fn remove_copy(&self, copy: &ReplicaCopy) -> Result<(), EngineError> {
        match fs::remove_dir_all(&copy.path) {
            Err(error) if error.kind() != ErrorKind::NotFound => Err(at(&copy.path, error)),
            _ => Ok(()),
        }
    }
}

/// Returns the name, with a count after it if there is a copy with that name.
fn free_name(directory: &Path, name: &str) -> Result<String, EngineError> {
    let mut free = name.to_owned();
    let mut count = 1;
    loop {
        let path = directory.join(&free);
        if !path.try_exists().map_err(|error| at(&path, error))? {
            return Ok(free);
        }
        count += 1;
        free = format!("{name}-{count}");
    }
}

/// How many points [`Engine::points_in_notes`] reads of a series at once.
const POINTS_PER_READ: usize = 1 << 20;
/// How many metrics [`Engine::points_in_notes`] lists at once, between which others may use the index.
const METRICS_PER_PART: usize = 1000;

/// Points that become the payload of one change, as a write would store them.
#[derive(Default)]
struct Batch {
    records: Vec<WalRecord>,
    bytes: usize,
    /// How many points all batches had.
    points: u64,
}

impl Batch {
    fn add<E: From<EngineError>>(
        &mut self,
        series: &SeriesKey,
        point: Point,
        each: &mut impl FnMut(&[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        let size = WalFrame::record_size(series);
        if self.bytes + size > WalFrame::MAX_BATCH_BYTES
            || self.records.len() >= usize::from(u16::MAX)
        {
            self.flush(each)?;
        }
        self.records.push(WalRecord {
            series: series.clone(),
            point,
        });
        self.bytes += size;
        self.points += 1;
        Ok(())
    }

    fn flush<E: From<EngineError>>(
        &mut self,
        each: &mut impl FnMut(&[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        if self.records.is_empty() {
            return Ok(());
        }
        let frame = WalFrame::batch(&self.records).map_err(EngineError::from)?;
        each(frame.payload())?;
        self.records.clear();
        self.bytes = 0;
        Ok(())
    }
}

/// Deletes all copies that a primary made for replicas, as those that a crash left behind. Only while no engine has the
/// directory open.
///
/// # Errors
///
/// Returns an error if they can't be deleted.
pub fn remove_copies(directory: &Path) -> Result<(), EngineError> {
    let copies = directory.join(COPIES_DIRECTORY_NAME);
    match fs::remove_dir_all(&copies) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(at(&copies, error)),
        _ => Ok(()),
    }
}

/// Where the log `number` begins in the stream, also if it was kept for replicas already.
fn log_position(directory: &Path, number: u64) -> Result<u64, EngineError> {
    for path in [
        logs::path(directory, number),
        logs::kept_path(directory, number),
    ] {
        match Wal::read_position(&path) {
            Ok(Some(position)) => return Ok(position.position),
            Ok(None) => break,
            Err(WalError::Io(error)) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Err(WalError::Corrupt("the log after a copy has no position").into())
}

/// Returns every file under `root`, in order, with its length and checksum.
fn list_files(root: &Path) -> io::Result<Vec<CopyFile>> {
    let mut files = Vec::new();
    let mut directories = vec![PathBuf::new()];
    while let Some(relative) = directories.pop() {
        for entry in fs::read_dir(root.join(&relative))? {
            let entry = entry?;
            let path = relative.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                directories.push(path);
                continue;
            }
            let (len, checksum) = checksum(&root.join(&path))?;
            let parts: Vec<_> = path
                .components()
                .map(|part| part.as_os_str().to_string_lossy().into_owned())
                .collect();
            files.push(CopyFile {
                path: parts.join("/"),
                len,
                checksum,
            });
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

/// Returns the length and CRC-32 of a file.
///
/// # Errors
///
/// Returns an error if it can't be read.
pub fn checksum(path: &Path) -> io::Result<(u64, u32)> {
    let mut file = File::open(path)?;
    let mut hasher = crc32fast::Hasher::new();
    let mut buffer = vec![0; 1 << 16];
    let mut len = 0;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok((len, hasher.finalize()));
        }
        hasher.update(&buffer[..read]);
        len += read as u64;
    }
}

/// Checks the copy in `copy`, which has to be in `directory`, by restoring it next to the database, where
/// [`install_copy`] takes it from. Nothing of the database changes. The restore leaves as much room on the disk as
/// `disk` says, the same as the database once it is open. A copy that was checked before isn't checked again,
/// nor one that [`install_copy`] has begun to move into place.
///
/// # Errors
///
/// Returns an error if the copy is damaged or can't be restored, for example because there is too little space. What
/// was restored of it is deleted then.
pub fn check_copy(directory: &Path, copy: &Path, disk: DiskLimits) -> Result<(), EngineError> {
    name_in(directory, copy)?;
    remove_set_aside(directory)?;
    // The copy was checked before the old data went, and what was restored is moving into place, so none of it is
    // restored again: an installation that was interrupted is only finished.
    if directory.join(MOVING_FILE_NAME).exists() {
        return Ok(());
    }
    let installing = directory.join(INSTALLING_DIRECTORY_NAME);
    let restored = installing.exists() && !installing.join(MARKER_FILE_NAME).exists();
    if restored && has_whole_copy(&installing, copy) {
        return Ok(());
    }
    remove_restored_copy(directory)?;
    let options = RestoreOptions {
        keep_expired: true,
        disk,
        ..RestoreOptions::default()
    };
    match crate::restore::restore_copy(copy, &installing, options) {
        Ok(_) => Ok(()),
        Err(error) => {
            // The error says what is wrong. A part that stays would only take space until the next copy.
            let _ = remove_restored_copy(directory);
            Err(error)
        }
    }
}

/// Returns whether `installing` has every file in the list of the copy in `copy`, each segment as long as it was. One
/// that was interrupted lacks some, and so can one that was partly deleted, whatever deleted it. One that was finished
/// lacks some if segments were rewritten, and is only restored again then.
fn has_whole_copy(installing: &Path, copy: &Path) -> bool {
    let Ok(backup) = Backup::load(copy) else {
        return false;
    };
    backup.files.iter().all(|entry| {
        let path = entry.file.path(installing);
        match entry.file {
            BackupFile::Segment(_) => fs::symlink_metadata(&path)
                .is_ok_and(|metadata| metadata.is_file() && metadata.len() == entry.bytes),
            _ => path.exists(),
        }
    })
}

/// Deletes what a restore of a copy left in `directory`, which a replica doesn't need. It gets another name first, in
/// one step that is made durable, and only then is it deleted: what a stop in the middle leaves is never taken for a
/// restore that was finished. If the rename fails, nothing is deleted.
///
/// # Errors
///
/// Returns an error if it can't be renamed or deleted.
pub fn remove_restored_copy(directory: &Path) -> Result<(), EngineError> {
    remove_set_aside(directory)?;
    let installing = directory.join(INSTALLING_DIRECTORY_NAME);
    match fs::rename(&installing, directory.join(SET_ASIDE_DIRECTORY_NAME)) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        renamed => renamed.map_err(|error| at(&installing, error))?,
    }
    sync::step(&installing);
    sync::directory(directory).map_err(|error| at(directory, error))?;
    remove_set_aside(directory)
}

/// Deletes what [`remove_restored_copy`] renamed, if a stop came before it was deleted.
///
/// # Errors
///
/// Returns an error if it can't be deleted.
pub fn remove_set_aside(directory: &Path) -> Result<(), EngineError> {
    let set_aside = directory.join(SET_ASIDE_DIRECTORY_NAME);
    match sync::remove_tree(&set_aside) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(at(&set_aside, error)),
        _ => Ok(()),
    }
}

/// Returns the name of the entry in `directory` that `copy` is in.
fn name_in(directory: &Path, copy: &Path) -> Result<std::ffi::OsString, EngineError> {
    let name = copy
        .strip_prefix(directory)
        .ok()
        .and_then(|relative| relative.components().next())
        .map(|first| first.as_os_str().to_owned());
    Ok(name.ok_or(StorageError::InvalidInput(
        "a copy has to be in the data directory",
    ))?)
}

/// Puts the copy in `copy` in place of the database in `directory`. Everything in `directory` is deleted except the
/// names in `keep` and `copy` itself, which has to be in it. If this is interrupted, calling it again finishes it. No
/// engine may have the directory open.
///
/// # Errors
///
/// Returns an error if the copy is damaged, there is too little space, or a file can't be moved or deleted.
pub fn install_copy(
    directory: &Path,
    copy: &Path,
    keep: &[&str],
    disk: DiskLimits,
) -> Result<(), EngineError> {
    let installing = directory.join(INSTALLING_DIRECTORY_NAME);
    let moving = directory.join(MOVING_FILE_NAME);
    let copy_name = name_in(directory, copy)?;
    remove_set_aside(directory)?;
    if !moving.exists() {
        check_copy(directory, copy, disk)?;
        // The old data goes first, so that nothing of it is mixed with the new.
        for entry in fs::read_dir(directory).map_err(|error| at(directory, error))? {
            let entry = entry.map_err(|error| at(directory, error))?;
            let name = entry.file_name();
            let stays = name == copy_name
                || name == INSTALLING_DIRECTORY_NAME
                || keep.iter().any(|kept| name == *kept);
            if stays {
                continue;
            }
            let path = entry.path();
            sync::remove_tree(&path).map_err(|error| at(&path, error))?;
        }
        sync::directory(directory).map_err(|error| at(directory, error))?;
        sync::create_replacing(&moving)
            .and_then(|_| {
                sync::step(&moving);
                sync::parent(&moving)
            })
            .map_err(|error| at(&moving, error))?;
    }
    if installing.exists() {
        for entry in fs::read_dir(&installing).map_err(|error| at(&installing, error))? {
            let entry = entry.map_err(|error| at(&installing, error))?;
            let target = directory.join(entry.file_name());
            fs::rename(entry.path(), &target).map_err(|error| at(&target, error))?;
            sync::step(&target);
        }
        sync::directory(directory).map_err(|error| at(directory, error))?;
        fs::remove_dir(&installing).map_err(|error| at(&installing, error))?;
        sync::step(&installing);
    }
    let copy_root = directory.join(&copy_name);
    match sync::remove_tree(&copy_root) {
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(at(&copy_root, error)),
        _ => {}
    }
    fs::remove_file(&moving)
        .and_then(|()| {
            sync::step(&moving);
            sync::directory(directory)
        })
        .map_err(|error| at(&moving, error))?;
    Ok(())
}

#[cfg(test)]
mod tests;
