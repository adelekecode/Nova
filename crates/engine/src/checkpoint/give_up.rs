//! Giving up live segments that can't be read, once a running server has tried long enough.
//!
//! A segment whose file is missing or damaged may come back: someone can put the file back. So the store waits for it,
//! and tries to read it again every hour, as long as the server runs. Only those hours count, and the file `WAITING`
//! keeps them across restarts, so neither a server that was off nor a clock that jumps makes this happen sooner. One
//! successful read ends it.
//!
//! Tries count only while the points can't be intact: the file is missing, or both it and the copy of its index are
//! damaged, as `nova-server repair --accept-loss` requires. A damaged place on a disk also shows as an error of input
//! and output for one file, for good, so that counts too, if the count itself could be written and read back on the same
//! disk in that try. Missing rights, too many open files, or too little memory never count, since a person or a setting
//! causes those. Nor does a try while the manifest can't be read, or most other segments can't be read either, since the
//! disk is then more likely at fault than the segment. The count stands still then.
//!
//! Giving up does what `repair --accept-loss` would, apart from ending the notes, in three steps that each are durable
//! before the next one starts:
//!
//! 1. Notes about the segment's points join `GAPS`, as if a restore had left it out. Answers go on saying what they
//!    lack, and `INFO` goes on counting it, until the points would have expired or were deleted, or someone accepts the
//!    loss.
//! 2. Its file and the copy of its index get second names that end with `.lost-1`, which nothing reads or deletes.
//! 3. The manifest no longer lists it, so merges, rollups, and expiry go on without it.
//!
//! A stop after the first or second step leaves the segment live, and the next try, soon after the start, does all
//! three again. Its notes then replace the same notes from before, and the files get another second name.

use std::{path::Path, sync::Arc, time::Duration};

use nova_storage::{
    Covered, RequiredFiles, Segment as DiskSegment, StorageError, Tried, UnusableSegment, Waiting,
    is_lost, keep_lost_files, live_segment_numbers, store_gaps,
};
use tracing::warn;

use super::Checkpointer;
#[cfg(test)]
use super::Stage;
use crate::{EngineError, SEGMENTS_DIRECTORY_NAME, backup::left_out_notes, gaps};

/// How long after the last try that counted the next one counts. Tries are an hour apart once a segment has failed for a
/// minute, and each that counts stands for an hour. The next try is planned by another clock than the one
/// this reads, from a moment just before this one read it, so it can come a little less than an hour later by this
/// clock. If it then didn't count, only every second try would, and a week would take two. A try that comes after
/// half an hour, at a restart, still doesn't count.
const COUNTS_AFTER: Duration = Duration::from_secs(59 * 60);
const HOUR_MS: i64 = 60 * 60 * 1000;
/// The tries that a promotion always leaves before a segment is given up.
const DAY_OF_TRIES: u32 = 24;
/// Where people read what to do.
const GUIDE: &str = "docs/guides/problems/segments-missing.md";

/// A live segment that can't be read, and how long that has been tried.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SegmentWait {
    /// Its number in the manifest.
    pub number: u64,
    /// Where its file is, or was.
    pub path: std::path::PathBuf,
    /// The hours of failed tries that counted, also before restarts.
    pub hours: u32,
    /// When the first of them was, in Unix milliseconds, by the system's clock.
    pub since_ms: Option<i64>,
    /// When it is given up, in Unix milliseconds, if it can't be read until then and tries go on counting. Not set if
    /// the setting says never, or while tries don't count.
    pub gives_up_at_ms: Option<i64>,
    /// Why tries don't count, if they don't: something says that its points may still be intact.
    pub not_counted: Option<String>,
    /// Whether it isn't given up, since this server follows a primary that may still have the points.
    pub is_held: bool,
    /// How many hours of failed tries are left until it is given up, with the same conditions as `gives_up_at_ms`.
    pub hours_left: Option<u32>,
}

/// A segment that a running server gave up.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GivenUpSegment {
    /// Its number in the manifest.
    pub number: u64,
    /// The names of its files that are kept: what is left of the segment, and the copy of its index.
    pub kept: Vec<std::path::PathBuf>,
    /// After how many hours of failed tries.
    pub hours: u32,
    /// How many points it can have had at most, by what is known about it.
    pub points: u64,
    /// When, in Unix milliseconds.
    pub at_ms: i64,
}

/// What the background thread tells the engine about it.
pub struct Waits {
    /// See [`crate::EngineOptions::give_up_hours`].
    pub limit: Option<u32>,
    /// See [`crate::Engine::hold_give_up`].
    pub is_held: bool,
    /// The live segments that can't be read, as of the last try.
    pub segments: Vec<SegmentWait>,
    /// Those that were given up since the engine was opened.
    pub given_up: Vec<GivenUpSegment>,
    /// Those of them that [`crate::Engine::take_given_up`] hasn't returned yet.
    pub untold: Vec<GivenUpSegment>,
    /// How often the background thread looked at them.
    pub looks: u64,
    /// Whether giving up was held at the last look, so that the end of a hold is noticed.
    pub was_held: bool,
    /// Whether the next try that counts warns, as after a hold ended.
    pub must_warn: bool,
    /// How many warnings said when a segment is given up, or that it is held.
    pub warnings: u64,
}

impl Waits {
    pub const fn new(limit: Option<u32>) -> Self {
        Self {
            limit,
            is_held: false,
            segments: Vec::new(),
            given_up: Vec::new(),
            untold: Vec::new(),
            looks: 0,
            was_held: false,
            must_warn: false,
            warnings: 0,
        }
    }
}

impl Checkpointer {
    /// Reads how long segments have been tried, as a start does. What is there of others goes.
    pub(super) fn load_waiting(&mut self) {
        let directory = self.shared.directory.join(SEGMENTS_DIRECTORY_NAME);
        self.waiting = Waiting::read(&directory);
        self.look_at_waits(false);
    }

    /// Counts a try of the segments that can't be read if an hour has passed since the last one that counted, says
    /// what that means, and gives up those that have been tried for long enough.
    pub(super) fn count_tries(&mut self) {
        self.look_at_waits(true);
    }

    /// Gives up only if `may_count`, so that a start only says what it found.
    fn look_at_waits(&mut self, may_count: bool) {
        let shared = Arc::clone(&self.shared);
        let now = shared.now();
        let is_hour = may_count && now.steady.saturating_sub(self.counted_at) >= COUNTS_AFTER;
        let directory = shared.directory.join(SEGMENTS_DIRECTORY_NAME);
        let (limit, is_held, must_warn) = hold_state(&shared);
        let files = shared.lock_files();
        let unusable: Vec<_> = files
            .store
            .unusable()
            .iter()
            .filter(|segment| !segment.is_released)
            .collect();
        let mut before = self.waiting.clone();
        let is_waiting = |number: &u64| unusable.iter().any(|segment| segment.number == *number);
        self.waiting.segments.retain(|number, _| is_waiting(number));
        // Those that wait for memory weren't tried, so they say nothing about the disk.
        let waits_for_memory =
            |segment: &UnusableSegment| matches!(segment.error, StorageError::NoMemory { .. });
        let tried_on_disk: Vec<_> = unusable
            .iter()
            .copied()
            .filter(|segment| !waits_for_memory(segment))
            .collect();
        let disk = (!tried_on_disk.is_empty())
            .then(|| disk_problem(&directory, files.store.segments(), &tried_on_disk))
            .flatten();
        let mut found: Vec<_> = unusable
            .iter()
            .map(|segment| match &disk {
                Some(problem) if !waits_for_memory(segment) => Counts::No(problem.clone()),
                _ => counts(segment),
            })
            .collect();
        let (on_trial, first) = if is_hour {
            self.count_hour(&unusable, &found, now.wall, limit.filter(|_| is_held))
        } else {
            (Vec::new(), Vec::new())
        };
        if !on_trial.is_empty() && self.store_on_trial(&directory, &unusable, &on_trial, &mut found)
        {
            before.clone_from(&self.waiting);
        }
        let (mut waits, mut due, mut warnings) =
            (Vec::with_capacity(unusable.len()), Vec::new(), 0);
        for (segment, counts) in unusable.iter().zip(found) {
            let not_counted = match counts {
                Counts::No(reason) => Some(reason),
                Counts::Yes | Counts::IfStored => None,
            };
            let tried = self.waiting.segments.get(&segment.number).copied();
            let hours = tried.map_or(0, |tried| tried.hours);
            let is_due_to_warn = if is_held {
                first.contains(&segment.number)
            } else {
                must_warn || hours == 1 || (hours > 0 && hours.is_multiple_of(24))
            };
            if is_hour && not_counted.is_none() && tried.is_some() && is_due_to_warn {
                warnings += u64::from(warn_ahead(segment, hours, limit, is_held, now.wall));
            }
            let hours_left = limit
                .filter(|_| not_counted.is_none() && !is_held)
                .map(|limit| limit.saturating_sub(hours));
            let gives_up_at_ms = hours_left.map(|left| {
                now.wall
                    .saturating_add(i64::from(left).saturating_mul(HOUR_MS))
            });
            if may_count && gives_up_at_ms.is_some() && limit.is_some_and(|limit| hours >= limit) {
                due.push(segment.number);
            }
            waits.push(SegmentWait {
                number: segment.number,
                path: segment.path.clone(),
                hours,
                since_ms: tried.map(|tried| tried.since_ms),
                gives_up_at_ms,
                not_counted,
                is_held,
                hours_left,
            });
        }
        drop(files);
        if is_hour {
            self.counted_at = now.steady;
        }
        if self.waiting != before {
            self.store_waiting();
        }
        let mut shared_waits = shared.waits();
        shared_waits.segments = waits;
        shared_waits.looks += 1;
        shared_waits.warnings += warnings;
        shared_waits.must_warn &= !is_hour;
        drop(shared_waits);
        for number in due {
            self.give_up(number);
        }
    }

    /// Counts a try for each segment whose tries count. While giving up is held, as on a replica, the count stays at
    /// least a day of tries short of `held_limit`, so that a promotion always leaves a day with its warnings before the
    /// segment is given up. Returns the segments whose tries count only if the count can be stored, and those whose
    /// first try counted now.
    fn count_hour(
        &mut self,
        unusable: &[&UnusableSegment],
        found: &[Counts],
        now_ms: i64,
        held_limit: Option<u32>,
    ) -> (Vec<u64>, Vec<u64>) {
        let (mut on_trial, mut first) = (Vec::new(), Vec::new());
        for (segment, counts) in unusable.iter().zip(found) {
            if matches!(counts, Counts::No(_)) {
                continue;
            }
            if !self.waiting.segments.contains_key(&segment.number) {
                first.push(segment.number);
            }
            let tried = self
                .waiting
                .segments
                .entry(segment.number)
                .or_insert(Tried {
                    hours: 0,
                    since_ms: now_ms,
                });
            tried.hours = tried.hours.saturating_add(1);
            if let Some(limit) = held_limit {
                tried.hours = tried.hours.min(limit.saturating_sub(DAY_OF_TRIES));
            }
            if matches!(counts, Counts::IfStored) {
                on_trial.push(segment.number);
            }
        }
        (on_trial, first)
    }

    /// Stores the count, and takes back the tries in `on_trial` unless it could be read back: an error of input and
    /// output counts only if the disk could store the count. Returns whether it was stored.
    fn store_on_trial(
        &mut self,
        directory: &Path,
        unusable: &[&UnusableSegment],
        on_trial: &[u64],
        found: &mut [Counts],
    ) -> bool {
        if self.waiting.store(directory).is_ok() && Waiting::read(directory) == self.waiting {
            return true;
        }
        for (segment, counts) in unusable.iter().zip(found) {
            if !on_trial.contains(&segment.number) {
                continue;
            }
            *counts = Counts::No(
                "the count of tries couldn't be written and read back, so the disk may be at fault"
                    .to_owned(),
            );
            if let Some(tried) = self.waiting.segments.get_mut(&segment.number) {
                tried.hours = tried.hours.saturating_sub(1);
                if tried.hours == 0 {
                    self.waiting.segments.remove(&segment.number);
                }
            }
        }
        false
    }

    fn store_waiting(&self) {
        let directory = self.shared.directory.join(SEGMENTS_DIRECTORY_NAME);
        let stored = self
            .shared
            .with_reserve(|| Ok(self.waiting.store(&directory)?));
        if let Err(error) = stored {
            // The hours since the last stored count only count again, which only makes giving up later.
            warn!(%error, "failed to store for how long segments that can't be read were tried");
        }
    }

    fn give_up(&mut self, number: u64) {
        // A merge may be about to remove it, and its manifest has to find it.
        if self.merged.is_some() {
            return;
        }
        match self.try_give_up(number) {
            Ok(Some(given_up)) => {
                warn!(
                    segment = number,
                    kept = ?given_up.kept,
                    hours = given_up.hours,
                    points = given_up.points,
                    see = GUIDE,
                    "a segment that couldn't be read for so long is given up: its points count as lost, answers go on \
                     saying that they lack them, and its files are kept under the names above"
                );
                self.waiting.segments.remove(&number);
                self.store_waiting();
                self.shared.metrics.segments_given_up.add(1);
                // Merges and rollups may have waited for it.
                self.shared.signals.request();
                self.shared.rollup_signals.request();
            }
            Ok(None) => {}
            Err(error) => {
                warn!(
                    %error,
                    segment = number,
                    "failed to give up a segment that can't be read, which is tried again with the next try"
                );
            }
        }
    }

    /// Returns what was given up, or nothing if the segment can be read again or isn't live.
    fn try_give_up(&self, number: u64) -> Result<Option<GivenUpSegment>, EngineError> {
        let shared = &self.shared;
        let mut files = shared.settled_files()?;
        // A backup that starts lists the files as they are. The next try is soon enough.
        if files.notes.is_backup_starting {
            return Ok(None);
        }
        let unusable = files.store.unusable().iter();
        let Some(segment) = unusable
            .filter(|segment| !segment.is_released)
            .find(|segment| segment.number == number)
        else {
            return Ok(None);
        };
        let now = shared.now().wall;
        let notes = left_out_notes(segment, now);
        let points = notes
            .iter()
            .fold(0_u64, |sum, note| sum.saturating_add(note.points));
        let index = segment.index.clone();
        let kept = keep_lost_files_of(segment);
        // First the notes, so that whichever step a stop interrupts, the points never count as missing without one.
        // Until the manifest no longer lists the segment, it counts among those that can't be read, but its points count
        // in `points_missing` only by these notes, so never twice.
        let again = Covered::by(&notes);
        let mut wide = shared.gaps.wide();
        wide.retain(|note| !(note.segment == number && again.covers(note)));
        wide.extend(notes);
        let wide = gaps::fit(wide);
        let generation = shared.gaps.next_generation();
        let stored = shared.gaps.notes_with(&wide);
        shared.with_reserve(|| Ok(store_gaps(&shared.directory, generation, &stored)?))?;
        #[cfg(test)]
        shared.reach(Stage::GiveUpNoted)?;
        let kept = kept()?;
        #[cfg(test)]
        shared.reach(Stage::GiveUpKept)?;
        files.store.require_next(RequiredFiles::GAPS);
        let (indexed, unlisted) = match index {
            Some(index) => (vec![index], Vec::new()),
            None => (Vec::new(), vec![number]),
        };
        shared.with_reserve(|| Ok(files.store.remove_with_unlisted(&indexed, &unlisted)?))?;
        shared.gaps.set_wide(wide.clone());
        let hours = self
            .waiting
            .segments
            .get(&number)
            .map_or(0, |tried| tried.hours);
        let given_up = GivenUpSegment {
            number,
            kept,
            hours,
            points,
            at_ms: now,
        };
        // Before memory, which the status reads after this.
        let mut waits = shared.waits();
        waits.segments.retain(|wait| wait.number != number);
        waits.given_up.push(given_up.clone());
        waits.untold.push(given_up.clone());
        drop(waits);
        let mut memory = shared.write_memory();
        memory.set_unusable(&files.store);
        memory.set_left_out(wide);
        Ok(Some(given_up))
    }
}

/// Returns what keeps the files of a segment once it is called, so that it can be called after the segment is no
/// longer borrowed.
fn keep_lost_files_of(
    segment: &UnusableSegment,
) -> impl FnOnce() -> Result<Vec<std::path::PathBuf>, StorageError> + use<> {
    let segment = UnusableSegment {
        number: segment.number,
        path: segment.path.clone(),
        error: StorageError::MissingSegment(segment.path.clone()),
        index: None,
        times: None,
        is_released: false,
    };
    move || keep_lost_files(&segment)
}

/// Whether a try of a segment that can't be read counts.
enum Counts {
    Yes,
    /// Only if the count can be written and read back on the same disk.
    IfStored,
    /// No, for this reason.
    No(String),
}

/// The number of the error of input and output, the same on Linux and macOS.
const EIO: i32 = 5;

/// Says whether a failed try of a segment counts, by what made it fail.
fn counts(segment: &UnusableSegment) -> Counts {
    if is_lost(segment) {
        return Counts::Yes;
    }
    match &segment.error {
        StorageError::Io { source, .. } if source.raw_os_error() == Some(EIO) => Counts::IfStored,
        // The disk wasn't tried: memory is what it waits for.
        StorageError::NoMemory { .. } => Counts::No(format!("{}", segment.error)),
        StorageError::Damaged { .. } => Counts::No(
            "the copy of its index can be read, so `nova-server repair` can still keep the blocks that are intact"
                .to_owned(),
        ),
        error => Counts::No(format!("its points may be intact: {error}")),
    }
}

/// Says what makes it likely that the disk, and not a segment, is at fault, if anything does: the manifest can't be
/// read again, or most other segments can't be read either.
fn disk_problem(
    directory: &Path,
    readable: &[Arc<DiskSegment>],
    unusable: &[&UnusableSegment],
) -> Option<String> {
    match live_segment_numbers(directory) {
        Err(error) => {
            return Some(format!(
                "the manifest can't be read either, so the disk or the directory may be out of reach: {error}"
            ));
        }
        Ok(live)
            if unusable
                .iter()
                .any(|segment| !live.contains(&segment.number)) =>
        {
            return Some(
                "the manifest on the disk doesn't list it, so the directory may be out of reach"
                    .to_owned(),
            );
        }
        Ok(_) => {}
    }
    let others = readable.len() + unusable.len() - 1;
    if others > 0 && readable.len() * 2 < others {
        return Some(
            "most other segments can't be read either, which looks like a problem of the disk"
                .to_owned(),
        );
    }
    let is_gone = |segment: &&Arc<DiskSegment>| segment.path().metadata().is_err();
    (!readable.is_empty() && readable.iter().all(|segment| is_gone(&segment))).then(|| {
        "the files of the segments that can be read are out of reach too, which looks like a problem of the disk"
            .to_owned()
    })
}

/// Says when a segment will be given up, or that it is held. Returns whether it said anything.
fn warn_ahead(
    segment: &UnusableSegment,
    hours: u32,
    limit: Option<u32>,
    is_held: bool,
    now_ms: i64,
) -> bool {
    let Some(limit) = limit else {
        return false;
    };
    if hours >= limit {
        return false;
    }
    if is_held {
        warn!(
            path = %segment.path.display(),
            error = %segment.error,
            hours_tried = hours,
            see = GUIDE,
            "a segment can't be read because its file is missing or damaged. This server follows a primary, so it \
             isn't given up: a new copy from the primary brings its points back"
        );
        return true;
    }
    let left = limit - hours;
    let at =
        crate::UtcTime::from_millis(now_ms.saturating_add(i64::from(left).saturating_mul(HOUR_MS)))
            .to_string();
    warn!(
        path = %segment.path.display(),
        error = %segment.error,
        hours_tried = hours,
        days_left = left.div_ceil(24),
        about = at,
        see = GUIDE,
        "a segment can't be read because its file is missing or damaged. Unless it can be read again, it is given up \
         after so many more days of failed tries, at about the time above, and its points then count as lost. To keep \
         them, put the file back, or restore a backup"
    );
    true
}

/// Returns the limit, whether giving up is held, and whether the next try that counts has to warn, as after a hold
/// ended.
fn hold_state(shared: &crate::Shared) -> (Option<u32>, bool, bool) {
    let mut waits = shared.waits();
    waits.must_warn |= waits.was_held && !waits.is_held;
    waits.was_held = waits.is_held;
    (waits.limit, waits.is_held, waits.must_warn)
}

#[cfg(test)]
mod tests {
    use std::io;

    use nova_storage::{StorageError, UnusableSegment};

    use super::{Counts, counts};

    fn failing_with(error: io::Error) -> Counts {
        let path = std::path::PathBuf::from("/nowhere/00000000000000000001.seg");
        counts(&UnusableSegment {
            number: 1,
            error: StorageError::Io {
                path: path.clone(),
                source: error,
            },
            path,
            index: None,
            times: None,
            is_released: false,
        })
    }

    #[test]
    fn only_errors_that_a_damaged_disk_causes_count() {
        assert!(matches!(
            failing_with(io::Error::from_raw_os_error(super::EIO)),
            Counts::IfStored
        ));
        for error in [
            io::ErrorKind::PermissionDenied.into(),
            io::Error::from_raw_os_error(24),
            io::ErrorKind::OutOfMemory.into(),
        ] {
            assert!(matches!(failing_with(error), Counts::No(_)));
        }
    }
}
