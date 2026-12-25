//! A copy from the primary is checked at the start before anything of the replica's data or state changes. One that
//! fails the check, because the disk damaged it after it arrived or because it can't be restored here, is deleted. The
//! replica keeps its data and its place in the stream, joins the primary again, and gets a new copy as it would have
//! without one.
//!
//! A copy is a lot of work for both, and a cause that stays, such as a disk that keeps damaging what is written, would
//! make every copy fail. So the replica counts the copies in a row that failed, in a file that outlives a restart, and
//! waits before it joins again: a minute after the first, doubling up to an hour. It answers reads meanwhile. A copy
//! that is put in place deletes the file with the old data, which ends the count.

use std::{path::Path, time::Duration};

use anyhow::Context;
use nova_replication::Role;
use tracing::warn;

use super::refused::now_ms;

/// The file, in the data directory, that counts the copies in a row that failed their check.
pub const BAD_COPY_NAME: &str = "BAD-COPY";

/// How long the replica waits after the first copy that failed, which doubles for each one after it.
const FIRST_WAIT: Duration = if cfg!(test) {
    Duration::from_secs(2)
} else {
    Duration::from_secs(60)
};
/// How long it waits at most.
const MAX_WAIT: Duration = if cfg!(test) {
    Duration::from_secs(8)
} else {
    Duration::from_secs(60 * 60)
};
/// Length of the longest file, far more than its three numbers take.
const MAX_BYTES: u64 = 1024;

/// The copies in a row that failed their check, and when the replica joins its primary again.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BadCopies {
    /// How many copies in a row failed.
    pub copies: u32,
    /// When the replica joins again, in milliseconds since 1970.
    pub due_ms: u64,
    /// How long the wait before `due_ms` is, so that a clock that went back never makes it longer.
    pub wait_ms: u64,
}

impl BadCopies {
    /// Returns what is known after another copy failed at `now_ms`.
    #[must_use]
    pub fn after_another(self, now_ms: u64) -> Self {
        let copies = self.copies.saturating_add(1);
        let wait = wait_after(copies);
        let wait_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX);
        Self {
            copies,
            due_ms: now_ms.saturating_add(wait_ms),
            wait_ms,
        }
    }

    /// Returns how long the replica still waits before it joins at `now_ms`, if it does. Never longer than the wait
    /// that belongs to the count, also if the clock went back.
    #[must_use]
    pub fn wait(self, now_ms: u64) -> Option<Duration> {
        let left = self.due_ms.saturating_sub(now_ms).min(self.wait_ms);
        (left > 0).then(|| Duration::from_millis(left))
    }

    fn encode(self) -> String {
        format!("{}\n{}\n{}\n", self.copies, self.due_ms, self.wait_ms)
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(bytes).ok()?;
        let mut lines = text.lines();
        let mut next = || lines.next()?.parse().ok();
        let copies = u32::try_from(next()?).ok()?;
        Some(Self {
            copies,
            due_ms: next()?,
            wait_ms: next()?,
        })
    }

    /// Reads the file in `directory`. One that isn't there, or can't be read as one, counts as none: the worst that
    /// follows is a copy that comes sooner.
    ///
    /// # Errors
    ///
    /// Returns an error if the file is there, but can't be read.
    pub fn read(directory: &Path) -> anyhow::Result<Self> {
        let path = directory.join(BAD_COPY_NAME);
        match nova_engine::read_whole(&path, MAX_BYTES) {
            Ok(bytes) => Ok(Self::decode(&bytes).unwrap_or_default()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => Ok(Self::default()),
            Err(error) => Err(error).with_context(|| format!("failed to read {}", path.display())),
        }
    }

    /// Writes the file in `directory`, so that it outlives a crash.
    ///
    /// # Errors
    ///
    /// Returns an error if it can't be written.
    pub fn write(self, directory: &Path) -> anyhow::Result<()> {
        super::copy::write_durably(&directory.join(BAD_COPY_NAME), self.encode().as_bytes())
    }

    /// Counts a copy that failed now, and stores it.
    ///
    /// # Errors
    ///
    /// Returns an error if the file can't be read or written.
    pub fn count_another(directory: &Path) -> anyhow::Result<Self> {
        let next = Self::read(directory)?.after_another(now_ms());
        next.write(directory)?;
        Ok(next)
    }
}

/// Reads the count at a start. Only a replica waits. One that can't be read counts as none, since it only decides how
/// long to wait for the next copy.
pub(super) fn at_start(directory: &Path, role: Role) -> BadCopies {
    if role != Role::Replica {
        return BadCopies::default();
    }
    BadCopies::read(directory).unwrap_or_else(|error| {
        warn!(
            error = format!("{error:#}"),
            "can't read how many copies in a row failed their check"
        );
        BadCopies::default()
    })
}

/// Returns how long the replica waits after `copies` copies in a row failed.
fn wait_after(copies: u32) -> Duration {
    let doublings = copies.saturating_sub(1).min(31);
    FIRST_WAIT.saturating_mul(1 << doublings).min(MAX_WAIT)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::{BAD_COPY_NAME, BadCopies, FIRST_WAIT, MAX_WAIT, wait_after};

    #[test]
    fn the_wait_doubles_up_to_its_limit() {
        assert_eq!(wait_after(1), FIRST_WAIT);
        assert_eq!(wait_after(2), FIRST_WAIT * 2);
        assert_eq!(wait_after(3), FIRST_WAIT * 4);
        assert_eq!(wait_after(1000), MAX_WAIT);
        assert_eq!(wait_after(u32::MAX), MAX_WAIT);
    }

    #[test]
    fn the_wait_ends_at_its_time_and_never_lasts_longer_than_it_should() {
        let first = BadCopies::default().after_another(10_000);
        assert_eq!(first.copies, 1);
        assert_eq!(first.wait(10_000), Some(FIRST_WAIT));
        assert_eq!(
            first.wait(10_500),
            Some(FIRST_WAIT - std::time::Duration::from_millis(500))
        );
        assert_eq!(first.wait(first.due_ms), None);
        // The clock went back by a day.
        assert_eq!(first.wait(0), Some(FIRST_WAIT));
        let second = first.after_another(first.due_ms);
        assert_eq!(
            (second.copies, second.wait(first.due_ms)),
            (2, Some(FIRST_WAIT * 2))
        );
    }

    #[test]
    fn the_count_outlives_a_restart_and_a_damaged_file_counts_as_none() {
        let directory = tempdir().unwrap();
        let directory = directory.path();
        assert_eq!(BadCopies::read(directory).unwrap(), BadCopies::default());
        let first = BadCopies::count_another(directory).unwrap();
        assert_eq!(first.copies, 1);
        assert_eq!(BadCopies::read(directory).unwrap(), first);
        assert_eq!(BadCopies::count_another(directory).unwrap().copies, 2);
        for damaged in [
            &b"x\n1\n2\n"[..],
            b"99999999999\n1\n2\n",
            &[0xFF; 3],
            &[b'1'; 2000],
        ] {
            fs::write(directory.join(BAD_COPY_NAME), damaged).unwrap();
            assert_eq!(BadCopies::read(directory).unwrap(), BadCopies::default());
        }
    }
}
