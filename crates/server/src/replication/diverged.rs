//! A replica whose history split from that of its primary is refused with `DIVERGED` each time it joins. It goes on by
//! itself, as a server that the voters replaced does: it sets the changes that only it has aside, in a file of their
//! own in `replaced/`, asks for a new copy, and follows the primary again once the copy is in place. `nova-server
//! changes` prints what was set aside, so that a person can decide what to send again.
//!
//! The primary refuses with `DIVERGED` only for the same database, whose stream the replica has. A replica of another
//! database is refused with `OTHER_STREAM` instead, and stays refused with its data untouched.
//!
//! It does so at most once a day by itself: a refusal that comes again within a day of the last set-aside waits until
//! the day is over, so that a primary whose history keeps changing doesn't cost a copy each time. A file that outlives
//! the copy and a restart counts the set-asides, and says when the next may be.

use std::{fs, io, path::Path};

use anyhow::Context;

/// The file, in the data directory, that counts the times that this replica set its changes aside because the primary
/// refused it with `DIVERGED`, and says when it may do so again. A copy keeps it.
pub const DIVERGED_NAME: &str = "DIVERGED";

/// How long after a set-aside the next may be.
const DAY_MS: u64 = 24 * 60 * 60 * 1000;

/// The last time that this replica set its changes aside because its primary refused it with `DIVERGED`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diverged {
    /// The address of the primary that refused it.
    pub primary: String,
    /// How many times it set its changes aside for this.
    pub set_asides: u32,
    /// When it may do so again, in milliseconds since 1970.
    pub next_ms: u64,
    /// The file in `replaced/` with the changes, if it had changes after the history that both share.
    pub file: Option<String>,
}

impl Diverged {
    /// Returns what is known after a set-aside at `now_ms`.
    pub fn after(
        previous: Option<&Self>,
        primary: &str,
        file: Option<String>,
        now_ms: u64,
    ) -> Self {
        Self {
            primary: primary.to_owned(),
            set_asides: previous
                .map_or(0, |previous| previous.set_asides)
                .saturating_add(1),
            next_ms: now_ms.saturating_add(DAY_MS),
            file,
        }
    }

    /// Moves the next time forward if the clock went back since it was set, so that it never comes later than a day
    /// from now. Returns whether it moved.
    pub fn correct_clock(&mut self, now_ms: u64) -> bool {
        let latest = now_ms.saturating_add(DAY_MS);
        let is_late = self.next_ms > latest;
        if is_late {
            self.next_ms = latest;
        }
        is_late
    }

    /// Returns whether it may set its changes aside again at `now_ms`.
    pub const fn is_due(&self, now_ms: u64) -> bool {
        now_ms >= self.next_ms
    }

    /// Says what happened, and what happens next, for `REPLICA` and the status, while the replica doesn't follow.
    pub fn describe(&self, now_ms: u64) -> String {
        let file = self.file.as_ref().map_or_else(
            || "it had no changes after the history that both share".to_owned(),
            |file| {
                format!(
                    "its own changes are in replaced/{file}, and nova-server changes lists them"
                )
            },
        );
        let next = if self.is_due(now_ms) {
            "If the primary refuses it with DIVERGED again, it sets its changes aside again and gets a new copy".to_owned()
        } else {
            format!(
                "If the primary refuses it with DIVERGED again, it sets its changes aside again in {} min, since it \
                 does so at most once a day",
                self.next_ms.saturating_sub(now_ms).div_ceil(60_000)
            )
        };
        format!(
            "the history of this replica split from that of {}, so it set its changes aside and gets a new copy \
             (time number {}): {file}. {next}",
            self.primary, self.set_asides
        )
    }

    fn encode(&self) -> String {
        format!(
            "{}\n{}\n{}\n{}\n",
            self.primary.replace(['\r', '\n'], " "),
            self.set_asides,
            self.next_ms,
            self.file.as_deref().unwrap_or("")
        )
    }

    fn decode(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        let mut next = || lines.next();
        Some(Self {
            primary: next()?.to_owned(),
            set_asides: next()?.parse().ok()?,
            next_ms: next()?.parse().ok()?,
            file: Some(next()?)
                .filter(|file| !file.is_empty())
                .map(str::to_owned),
        })
    }

    /// Reads the file in `directory`. A file that can't be read as one counts as none: the worst that follows is a
    /// set-aside a day too early.
    ///
    /// # Errors
    ///
    /// Returns an error if the file is there, but can't be read.
    pub fn read(directory: &Path) -> anyhow::Result<Option<Self>> {
        let path = directory.join(DIVERGED_NAME);
        // A primary's address, three numbers, and a file name: far less than this.
        match nova_engine::read_whole(&path, 64 << 10) {
            Ok(bytes) => Ok(String::from_utf8(bytes)
                .ok()
                .and_then(|text| Self::decode(&text))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) if error.kind() == io::ErrorKind::InvalidData => Ok(None),
            Err(error) => Err(error).with_context(|| format!("failed to read {}", path.display())),
        }
    }

    /// Writes the file in `directory`, so that it outlives a crash.
    ///
    /// # Errors
    ///
    /// Returns an error if it can't be written.
    pub fn write(&self, directory: &Path) -> anyhow::Result<()> {
        super::copy::write_durably(&directory.join(DIVERGED_NAME), self.encode().as_bytes())
    }

    /// Deletes the file in `directory`, on a server that isn't a replica anymore.
    ///
    /// # Errors
    ///
    /// Returns an error if it is there, but can't be deleted.
    pub fn remove(directory: &Path) -> anyhow::Result<()> {
        let path = directory.join(DIVERGED_NAME);
        match fs::remove_file(&path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                Err(error).with_context(|| format!("failed to delete {}", path.display()))
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000_000;

    #[test]
    fn a_replica_sets_its_changes_aside_at_most_once_a_day() {
        let first = Diverged::after(None, "primary:1", Some("1-x.changes".to_owned()), NOW);
        assert_eq!(first.set_asides, 1);
        assert!(!first.is_due(NOW + DAY_MS - 1));
        assert!(first.is_due(NOW + DAY_MS));
        let second = Diverged::after(Some(&first), "primary:1", None, NOW + DAY_MS);
        assert_eq!((second.set_asides, second.file), (2, None));
        assert!(first.describe(NOW).contains("replaced/1-x.changes"));
        assert!(first.describe(NOW).contains("in 1440 min"));
    }

    #[test]
    fn a_clock_that_went_back_never_makes_the_wait_longer() {
        let mut diverged = Diverged::after(None, "primary:1", None, NOW);
        let earlier = NOW - 30 * DAY_MS;
        assert!(diverged.correct_clock(earlier));
        assert_eq!(diverged.next_ms, earlier + DAY_MS);
        assert!(!diverged.correct_clock(earlier));
    }

    #[test]
    fn the_file_outlives_a_restart_and_a_damaged_one_counts_as_none() {
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(Diverged::read(directory.path()).unwrap(), None);
        for file in [Some("2-y.changes".to_owned()), None] {
            let diverged = Diverged::after(None, "primary:1", file, NOW);
            diverged.write(directory.path()).unwrap();
            assert_eq!(Diverged::read(directory.path()).unwrap(), Some(diverged));
        }
        fs::write(directory.path().join(DIVERGED_NAME), "x\ny\n").unwrap();
        assert_eq!(Diverged::read(directory.path()).unwrap(), None);
        Diverged::remove(directory.path()).unwrap();
        Diverged::remove(directory.path()).unwrap();
    }
}
