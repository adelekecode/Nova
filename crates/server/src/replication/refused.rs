//! A replica that refuses a change of its primary can't store anything after it, and the change comes again each time
//! it joins. It asks for a new copy then, which has the change already.
//!
//! A refusal can come back after the copy: the primary and the replica each check new rollups against the series that
//! they still have points for, and their points expire by their own clocks. Between versions, a newer primary can
//! accept what an older replica refuses, every time. So the replica counts the copies that ended in another refusal,
//! in a file that outlives the copy and a restart, and waits longer before each of them: a minute, doubling up to an
//! hour. It goes on by itself, keeps its data and answers reads meanwhile.
//!
//! The wait belongs to the primary that sent the change: another one may not have it, so the replica joins it at once,
//! and counts on if it sends the same change. And the time is that of the clock, which can be corrected, so the replica
//! never waits longer than the wait that belongs to the count.

use std::{
    fs, io,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::Context;

/// The file, in the data directory, that says which change of the primary this replica refused, and how many copies
/// that cost so far. A copy keeps it.
pub const REFUSED_NAME: &str = "REFUSED";

/// How long the replica waits before the second copy in a row, which doubles for each one after it.
const FIRST_WAIT: Duration = if cfg!(test) {
    Duration::from_secs(2)
} else {
    Duration::from_secs(60)
};
/// How long it waits at most.
pub(super) const MAX_WAIT: Duration = if cfg!(test) {
    Duration::from_secs(8)
} else {
    Duration::from_secs(60 * 60)
};

/// A change of the primary that this replica refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refused {
    /// The address of the primary that sent the change.
    pub primary: String,
    /// The position before the change, which was as far as the replica got.
    pub after: u64,
    /// Why, as the code of the error.
    pub code: String,
    /// Why, in words.
    pub text: String,
    /// How many copies in a row this replica asked for, or is to ask for, because it refused a change.
    pub copies: u32,
    /// When the next copy is due, in milliseconds since 1970.
    pub due_ms: u64,
    /// Whether the replica asked for that copy already.
    pub asked: bool,
}

impl Refused {
    /// Returns what is known after a refusal. The first one asks for a copy at once. One that comes before the
    /// replica stored anything after the last one waits.
    pub fn after_refusal(
        previous: Option<&Self>,
        primary: &str,
        after: u64,
        code: &str,
        text: &str,
        now_ms: u64,
    ) -> Self {
        let copies = previous
            .map_or(0, |previous| previous.copies)
            .saturating_add(1);
        Self {
            primary: primary.to_owned(),
            after,
            code: code.to_owned(),
            text: text.to_owned(),
            copies,
            due_ms: now_ms.saturating_add(millis(wait_before(copies))),
            asked: false,
        }
    }

    /// Moves the next copy forward if the clock went back since the time was set, so that it never comes later than the
    /// wait for this count from now. Returns whether it moved.
    pub fn correct_clock(&mut self, now_ms: u64) -> bool {
        let latest = now_ms.saturating_add(millis(wait_before(self.copies)));
        let is_late = !self.asked && self.due_ms > latest;
        if is_late {
            self.due_ms = latest;
        }
        is_late
    }

    /// Returns how long the next copy waits from `now_ms`, or `None` if it is to be asked for now. Zero once it was.
    pub fn wait(&self, now_ms: u64) -> Option<Duration> {
        if self.asked {
            return Some(Duration::ZERO);
        }
        let left =
            Duration::from_millis(self.due_ms.saturating_sub(now_ms)).min(wait_before(self.copies));
        (!left.is_zero()).then_some(left)
    }

    /// Says what was refused, and what happens next, for `REPLICA` and the status.
    pub fn describe(&self, now_ms: u64) -> String {
        let next = if self.asked {
            "it asked for a new copy, which has the change".to_owned()
        } else {
            match self.wait(now_ms) {
                Some(wait) => format!(
                    "it asks for a new copy in {} s, since this is copy number {} in a row",
                    wait.as_secs().max(1),
                    self.copies
                ),
                None => "it asks for a new copy now".to_owned(),
            }
        };
        format!(
            "this replica refused the primary's change after position {} with {}: {}; {next}",
            self.after, self.code, self.text
        )
    }

    fn encode(&self) -> String {
        let one_line = self.text.replace(['\r', '\n'], " ");
        format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n{one_line}\n",
            self.primary.replace(['\r', '\n'], " "),
            self.after,
            self.code,
            self.copies,
            self.due_ms,
            u8::from(self.asked)
        )
    }

    fn decode(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        let mut next = || lines.next();
        Some(Self {
            primary: next()?.to_owned(),
            after: next()?.parse().ok()?,
            code: next()?.to_owned(),
            copies: next()?.parse().ok()?,
            due_ms: next()?.parse().ok()?,
            asked: match next()? {
                "0" => false,
                "1" => true,
                _ => return None,
            },
            text: next()?.to_owned(),
        })
    }

    /// Reads the file in `directory`. A file that can't be read as one counts as none, since the worst that follows is
    /// one copy too early.
    ///
    /// # Errors
    ///
    /// Returns an error if the file is there, but can't be read.
    pub fn read(directory: &Path) -> anyhow::Result<Option<Self>> {
        let path = directory.join(REFUSED_NAME);
        // The file has a line.
        let text = nova_engine::read_whole(&path, 1 << 20).and_then(|bytes| {
            String::from_utf8(bytes)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
        });
        match text {
            Ok(text) => Ok(Self::decode(&text)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).with_context(|| format!("failed to read {}", path.display())),
        }
    }

    /// Writes the file in `directory`, so that it outlives a crash.
    ///
    /// # Errors
    ///
    /// Returns an error if it can't be written.
    pub fn write(&self, directory: &Path) -> anyhow::Result<()> {
        super::copy::write_durably(&directory.join(REFUSED_NAME), self.encode().as_bytes())
    }

    /// Deletes the file in `directory`, once the replica stored a change after the one it refused.
    ///
    /// # Errors
    ///
    /// Returns an error if it is there, but can't be deleted.
    pub fn remove(directory: &Path) -> anyhow::Result<()> {
        let path = directory.join(REFUSED_NAME);
        match fs::remove_file(&path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                Err(error).with_context(|| format!("failed to delete {}", path.display()))
            }
            _ => Ok(()),
        }
    }
}

/// Returns how long the copy number `copies` in a row waits: the first not at all.
fn wait_before(copies: u32) -> Duration {
    match copies {
        0 | 1 => Duration::ZERO,
        more => FIRST_WAIT
            .saturating_mul(1 << (more - 2).min(16))
            .min(MAX_WAIT),
    }
}

fn millis(wait: Duration) -> u64 {
    u64::try_from(wait.as_millis()).unwrap_or(u64::MAX)
}

/// Returns the time now, in milliseconds since 1970.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_refusal_asks_at_once_and_the_next_ones_wait_longer_each_time() {
        let first = Refused::after_refusal(None, "primary:1", 7, "RULE_LIMIT", "too many", 1000);
        assert_eq!((first.copies, first.wait(1000)), (1, None));
        let mut waits = Vec::new();
        let mut last = first;
        for _ in 0..6 {
            last =
                Refused::after_refusal(Some(&last), "primary:1", 7, "RULE_LIMIT", "too many", 1000);
            waits.push(last.wait(1000).unwrap().as_millis());
        }
        assert_eq!(waits, [2000, 4000, 8000, 8000, 8000, 8000]);
        assert_eq!(last.copies, 7);
        assert_eq!(last.wait(last.due_ms), None);
        let asked = Refused {
            asked: true,
            ..last
        };
        assert_eq!(asked.wait(0), Some(Duration::ZERO));
    }

    #[test]
    fn a_clock_that_was_ahead_never_makes_the_wait_longer_than_its_count_says() {
        let now = 1_700_000_000_000;
        let first = Refused::after_refusal(None, "primary:1", 7, "RULE_LIMIT", "too many", now);
        // Written while the clock was ten years ahead, and read after it was corrected.
        let years = 10 * 365 * 24 * 60 * 60 * 1000;
        let mut third = Refused::after_refusal(
            Some(&first),
            "primary:1",
            7,
            "RULE_LIMIT",
            "too many",
            now + years,
        );
        third.copies = 3;
        assert_eq!(third.wait(now), Some(Duration::from_secs(4)));
        assert!(
            third
                .describe(now)
                .contains("in 4 s, since this is copy number 3 in a row"),
            "{}",
            third.describe(now)
        );
        assert!(third.correct_clock(now));
        assert_eq!(third.due_ms, now + 4000);
        assert!(!third.correct_clock(now));
        assert_eq!(third.wait(now + 4000), None);
        // A copy that was asked for already stays so.
        let mut asked = Refused {
            asked: true,
            due_ms: now + years,
            ..third
        };
        assert!(!asked.correct_clock(now));
        assert_eq!(asked.wait(now), Some(Duration::ZERO));
    }

    #[test]
    fn the_file_keeps_everything_and_a_damaged_one_counts_as_none() {
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(Refused::read(directory.path()).unwrap(), None);
        let refused = Refused {
            primary: "10.0.0.1:7379".to_owned(),
            after: 41,
            code: "INVALID_ROLLUP".to_owned(),
            text: "a reason\non two lines".to_owned(),
            copies: 3,
            due_ms: 1_700_000_000_000,
            asked: true,
        };
        refused.write(directory.path()).unwrap();
        let read = Refused::read(directory.path()).unwrap().unwrap();
        assert_eq!(
            read,
            Refused {
                text: "a reason on two lines".to_owned(),
                ..refused
            }
        );
        fs::write(
            directory.path().join(REFUSED_NAME),
            "10.0.0.1:7379\n41\nCODE\nthree\n",
        )
        .unwrap();
        assert_eq!(Refused::read(directory.path()).unwrap(), None);
        Refused::remove(directory.path()).unwrap();
        Refused::remove(directory.path()).unwrap();
        assert_eq!(Refused::read(directory.path()).unwrap(), None);
    }
}
