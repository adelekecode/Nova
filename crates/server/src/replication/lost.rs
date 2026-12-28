//! A replica that can't read one of its segments asks its primary for a new copy, which has the segment's points.
//!
//! It asks only once a try has failed for an hour, so that a disk that is gone for a moment doesn't cost a whole copy,
//! and only for a segment whose points can't be intact by what the tries found, as the engine counts tries before it
//! gives a segment up. It asks at most once a day, also across restarts. Until the copy is complete, the replica keeps
//! its own data, follows nothing meanwhile, and still stands in elections and can be promoted: it lacks only that
//! segment, and what the primary confirmed since it dropped its connection to ask.
//!
//! A copy can lack points too: its notes say which. If they say that it lacks points which this replica doesn't say it
//! lacks, the copy would take points that only the replica still has. Its notes come before its segments, so the
//! replica drops it then, keeps its data, warns, follows the primary again, and asks again after a week at the
//! earliest. This also catches points that the primary lost while it made the copy.
//!
//! A file of its own says whether a copy is asked for, and when the next one may be. A copy keeps it, so that the day
//! counts across the copy. An older build ignores the file.

use std::{io, path::Path, sync::PoisonError};

use anyhow::Context;
use nova_replication::Role;
use tracing::{info, warn};

use super::{Hub, refused::now_ms};

/// The file, in the data directory, that says whether this replica asked for a copy because a segment can't be read,
/// and when it may ask again. A copy keeps it.
pub const LOST_COPY_NAME: &str = "LOST-COPY";

const HOUR_MS: u64 = 60 * 60 * 1000;
/// How long a try has to have failed before the replica asks.
const FAILED_FOR_MS: u64 = HOUR_MS;
/// How long after a copy was asked for the next one may be.
const DAY_MS: u64 = 24 * HOUR_MS;
/// How long after a copy that lacked points this replica has the next one may be asked for.
const WEEK_MS: u64 = 7 * DAY_MS;

/// Whether this replica asked for a copy because a segment can't be read, and when it may ask again.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LostCopy {
    /// Whether it asked for a copy that it hasn't received or dropped yet.
    pub is_asked: bool,
    /// The earliest time that it asks again, in milliseconds since 1970.
    pub next_ms: u64,
    /// How long the wait before `next_ms` is, so that a clock that went back never makes it longer.
    pub wait_ms: u64,
}

impl LostCopy {
    /// After asking at `now_ms`.
    const fn asked(now_ms: u64) -> Self {
        Self {
            is_asked: true,
            next_ms: now_ms.saturating_add(DAY_MS),
            wait_ms: DAY_MS,
        }
    }

    /// After dropping a copy, at `now_ms`, that lacked points which this replica has.
    const fn dropped(now_ms: u64) -> Self {
        Self {
            is_asked: false,
            next_ms: now_ms.saturating_add(WEEK_MS),
            wait_ms: WEEK_MS,
        }
    }

    /// Returns whether to ask for a copy now, given when the first try that counted was for the segment that has failed
    /// for the longest, if one fails. Moves the next time forward first if the clock went back since it was set, so that
    /// it never comes later than its wait from now, and then returns that it changed.
    fn is_due(&mut self, lost_since_ms: Option<i64>, now_ms: u64) -> (bool, bool) {
        let latest = now_ms.saturating_add(self.wait_ms);
        let corrected = self.next_ms > latest;
        if corrected {
            self.next_ms = latest;
        }
        let failed_long = lost_since_ms.is_some_and(|since| {
            u64::try_from(since).is_ok_and(|since| now_ms.saturating_sub(since) >= FAILED_FOR_MS)
        });
        (
            failed_long && !self.is_asked && now_ms >= self.next_ms,
            corrected,
        )
    }

    fn encode(self) -> String {
        format!(
            "{}\n{}\n{}\n",
            u8::from(self.is_asked),
            self.next_ms,
            self.wait_ms
        )
    }

    fn decode(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        let mut next = || lines.next();
        let is_asked = match next()? {
            "0" => false,
            "1" => true,
            _ => return None,
        };
        Some(Self {
            is_asked,
            next_ms: next()?.parse().ok()?,
            // Never a wait longer than the one that Nova writes, which a file can't make longer either.
            wait_ms: next()?.parse::<u64>().ok()?.min(WEEK_MS),
        })
    }

    /// Reads the file in `directory`. One that isn't there, or can't be read as one, counts as none: the worst that
    /// follows is a copy a day too early.
    ///
    /// # Errors
    ///
    /// Returns an error if the file is there, but can't be read.
    pub fn read(directory: &Path) -> anyhow::Result<Self> {
        let path = directory.join(LOST_COPY_NAME);
        // The file has three numbers.
        match nova_engine::read_whole(&path, 1024) {
            Ok(bytes) => Ok(std::str::from_utf8(&bytes)
                .ok()
                .and_then(Self::decode)
                .unwrap_or_default()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) if error.kind() == io::ErrorKind::InvalidData => Ok(Self::default()),
            Err(error) => Err(error).with_context(|| format!("failed to read {}", path.display())),
        }
    }

    /// Writes the file in `directory`, so that it outlives a crash.
    ///
    /// # Errors
    ///
    /// Returns an error if it can't be written.
    pub fn write(self, directory: &Path) -> anyhow::Result<()> {
        super::copy::write_durably(&directory.join(LOST_COPY_NAME), self.encode().as_bytes())
    }
}

/// Reads what a replica asked for at a start. A copy that was put in place, or a server that isn't a replica anymore,
/// ends the request.
///
/// # Errors
///
/// Returns an error if the file can't be read or written.
pub(super) fn at_start(directory: &Path, role: Role, installed: bool) -> anyhow::Result<LostCopy> {
    let mut lost = LostCopy::read(directory)?;
    if lost.is_asked && (installed || role != Role::Replica) {
        lost.is_asked = false;
        lost.write(directory)?;
    }
    Ok(lost)
}

impl Hub {
    fn lock_lost_copy(&self) -> std::sync::MutexGuard<'_, LostCopy> {
        self.lost_copy
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns whether this replica asked for a copy because a segment can't be read, and hasn't received or dropped it
    /// yet.
    pub(super) fn asks_for_lost(&self) -> bool {
        self.lock_lost_copy().is_asked
    }

    /// Asks the primary for a copy if this server is a replica and a segment has failed for long enough, given when the
    /// first try that counted was for the segment that has failed for the longest. The replica drops its connection, and
    /// joins again with the request. Writes a file, so it runs on a thread for blocking work.
    pub fn look_at_lost(&self, lost_since_ms: Option<i64>, now_ms: u64) {
        if self.role() != Role::Replica {
            return;
        }
        let mut lost = self.lock_lost_copy();
        let (is_due, corrected) = lost.is_due(lost_since_ms, now_ms);
        let next = if is_due {
            LostCopy::asked(now_ms)
        } else if corrected {
            *lost
        } else {
            return;
        };
        if let Err(error) = next.write(self.directory()) {
            // It asks only once it can say so after a restart, and tries again at the next look.
            warn!(
                error = format!("{error:#}"),
                "can't store that this replica asks for a new copy, so it asks later"
            );
            return;
        }
        *lost = next;
        drop(lost);
        if is_due {
            info!(
                "a segment of this replica has failed for an hour, so it asks the primary for a new copy. It keeps its \
                 data until the copy is complete"
            );
            self.retarget.send_modify(|count| *count += 1);
        }
    }

    /// Drops the request for a copy that lacks points which this replica has, says so once, and waits a week before
    /// the next.
    pub(super) fn drop_lost_copy(&self, lacking: &[nova_engine::Gap]) {
        let first = lacking.first().map_or_else(String::new, |note| {
            let series = note
                .series
                .as_ref()
                .map_or_else(|| "all series".to_owned(), ToString::to_string);
            format!(
                ", the first for {series} from {} to {}",
                note.start, note.end
            )
        });
        warn!(
            notes = lacking.len(),
            "the copy from the primary lacks points that this replica still has{first}. The replica keeps its own data, \
             follows the primary again, and asks for a copy again in a week at the earliest"
        );
        let mut lost = self.lock_lost_copy();
        *lost = LostCopy::dropped(now_ms());
        if let Err(error) = lost.write(self.directory()) {
            // It doesn't ask again before this server starts again.
            warn!(
                error = format!("{error:#}"),
                "can't store when this replica asks for a copy again"
            );
        }
    }

    /// Ends the request for a copy, as a promotion does, and a copy whose notes can't be read. The next may be asked for
    /// a day after this one was. Writes a file, so it runs on a thread for blocking work.
    pub(super) fn end_lost_copy(&self) {
        let mut lost = self.lock_lost_copy();
        if !lost.is_asked {
            return;
        }
        lost.is_asked = false;
        if let Err(error) = lost.write(self.directory()) {
            // The next start ends it, since the server isn't a replica then.
            warn!(
                error = format!("{error:#}"),
                "can't store that this server doesn't ask for a copy anymore"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000_000;

    fn since(ago_ms: u64) -> Option<i64> {
        i64::try_from(NOW - ago_ms).ok()
    }

    /// A file can't make a replica wait longer than a week before it asks again.
    #[test]
    fn a_file_never_makes_the_wait_longer() {
        let text = format!("0\n{max}\n{max}\n", max = u64::MAX);
        let mut lost = LostCopy::decode(&text).unwrap();
        assert_eq!(lost.wait_ms, WEEK_MS);
        assert_eq!(lost.is_due(since(FAILED_FOR_MS), NOW), (false, true));
        assert_eq!(lost.next_ms, NOW + WEEK_MS);
        assert!(lost.is_due(since(FAILED_FOR_MS), NOW + WEEK_MS).0);
    }

    #[test]
    fn a_replica_asks_once_a_segment_failed_for_an_hour_and_at_most_once_a_day() {
        let mut lost = LostCopy::default();
        assert_eq!(lost.is_due(None, NOW), (false, false));
        assert_eq!(lost.is_due(since(HOUR_MS - 1), NOW), (false, false));
        assert_eq!(lost.is_due(since(HOUR_MS), NOW), (true, false));
        let mut lost = LostCopy::asked(NOW);
        // Not while it is asked for.
        assert_eq!(lost.is_due(since(DAY_MS * 2), NOW + DAY_MS), (false, false));
        lost.is_asked = false;
        assert_eq!(lost.is_due(since(DAY_MS), NOW + DAY_MS - 1), (false, false));
        assert_eq!(lost.is_due(since(DAY_MS), NOW + DAY_MS), (true, false));
    }

    #[test]
    fn after_a_copy_that_lacked_points_the_replica_waits_a_week() {
        let mut lost = LostCopy::dropped(NOW);
        assert!(!lost.is_due(since(HOUR_MS), NOW + WEEK_MS - 1).0);
        assert!(lost.is_due(since(HOUR_MS), NOW + WEEK_MS).0);
    }

    #[test]
    fn a_clock_that_went_back_never_makes_the_wait_longer() {
        let mut lost = LostCopy::dropped(NOW);
        let earlier = NOW - 30 * DAY_MS;
        assert_eq!(lost.is_due(None, earlier), (false, true));
        assert_eq!(lost.next_ms, earlier + WEEK_MS);
        assert_eq!(lost.is_due(None, earlier), (false, false));
    }

    #[test]
    fn the_file_outlives_a_restart_and_a_damaged_one_counts_as_none() {
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(
            LostCopy::read(directory.path()).unwrap(),
            LostCopy::default()
        );
        LostCopy::asked(NOW).write(directory.path()).unwrap();
        assert_eq!(
            LostCopy::read(directory.path()).unwrap(),
            LostCopy::asked(NOW)
        );
        // A copy that was put in place ends the request, but the day goes on.
        let lost = at_start(directory.path(), Role::Replica, true).unwrap();
        assert_eq!(
            lost,
            LostCopy {
                is_asked: false,
                ..LostCopy::asked(NOW)
            }
        );
        assert_eq!(LostCopy::read(directory.path()).unwrap(), lost);
        LostCopy::asked(NOW).write(directory.path()).unwrap();
        assert!(
            at_start(directory.path(), Role::Replica, false)
                .unwrap()
                .is_asked
        );
        assert!(
            !at_start(directory.path(), Role::Primary, false)
                .unwrap()
                .is_asked
        );
        std::fs::write(directory.path().join(LOST_COPY_NAME), "2\nx\n").unwrap();
        assert_eq!(
            LostCopy::read(directory.path()).unwrap(),
            LostCopy::default()
        );
    }
}
