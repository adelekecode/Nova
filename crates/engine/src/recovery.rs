//! What a start does with a log that isn't intact, so that Nova always starts by itself.
//!
//! What follows the last synchronization of a log was never promised to survive. If only that is damaged, the start
//! cuts the log there: the database then has exactly the state of an earlier moment, without gaps. Anything else means
//! that writes are missing that were promised. Then the start keeps every intact write and the original file, begins
//! a new log, and writes a note next to the old one. Where the old log would be deleted, it is renamed instead.

use std::{
    fmt::Write as _,
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

use nova_storage::{LogEnd, LogReport, LogStart, WalError, sync};

use crate::DamagedLog;

/// Added to the name of a log for its note.
pub const NOTE_SUFFIX: &str = ".damage";
/// Added to the name of a kept log, before a number, where it would have been deleted.
pub const KEPT_SUFFIX: &str = ".damaged-";

/// What a start does with a log.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Decision {
    /// Every write is there.
    Intact,
    /// Nothing after this position was synchronized, so the log is cut there, and goes on.
    Cut { at: u64 },
    /// Writes may be missing that were synchronized. The log is kept as it is, with all of its intact writes.
    Keep { reason: &'static str },
}

/// Decides what to do with a log from what is in it. `end` says whether a later log has writes.
pub fn decide(report: &LogReport, end: LogEnd) -> Decision {
    match report.start {
        LogStart::Known => {}
        LogStart::Unclear => {
            return Decision::Keep {
                reason: "its start is damaged, so its format is unclear",
            };
        }
        LogStart::Lost => {
            return Decision::Keep {
                reason: "its start is damaged, and nothing in it can be read",
            };
        }
    }
    let Some(first) = report.first_damage() else {
        // Before a new log replaces it, a log gets a mark that says it is complete. Without one, its end is missing.
        if end == LogEnd::Closed && report.is_salted && !report.is_complete() {
            return Decision::Keep {
                reason: "its end is missing, because a synchronization of it failed or its end is damaged",
            };
        }
        return Decision::Intact;
    };
    if end == LogEnd::Closed {
        return Decision::Keep {
            reason: "a later log replaced it, so all of it was synchronized",
        };
    }
    if !report.is_salted {
        // Earlier versions had no marks. Only an unfinished last write can be cut, as they did themselves.
        return if report.damage.is_empty() {
            Decision::Cut { at: first }
        } else {
            Decision::Keep {
                reason: "an earlier version wrote it, so nothing tells how much was synchronized",
            }
        };
    }
    if first >= report.known() {
        Decision::Cut { at: first }
    } else {
        Decision::Keep {
            reason: "a part that was synchronized is damaged",
        }
    }
}

/// What a note says about a log that was kept, or that is missing.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Note {
    /// The name of the log.
    pub log: String,
    /// What is wrong.
    pub reason: String,
    /// When a start found it, in Unix milliseconds.
    pub found_ms: i64,
    /// The size of the log, and how much of it is damaged.
    pub bytes: u64,
    pub damaged_bytes: u64,
    /// The intact writes and their points, which are all in the database.
    pub writes: u64,
    pub points: u64,
}

impl Note {
    /// Describes a log that a start keeps.
    pub fn of(path: &Path, report: &LogReport, reason: &str, found_ms: i64) -> Self {
        let damage = report
            .damage
            .iter()
            .map(|damage| damage.bytes.end - damage.bytes.start);
        Self {
            log: file_name(path),
            reason: reason.to_owned(),
            found_ms,
            bytes: report.len,
            damaged_bytes: damage.sum(),
            writes: report.writes,
            points: report.points,
        }
    }

    /// Describes a log that isn't there, although later ones are.
    pub fn missing(path: &Path, found_ms: i64) -> Self {
        Self {
            log: file_name(path),
            reason: "it is missing, although later logs are there".to_owned(),
            found_ms,
            ..Self::default()
        }
    }

    fn encode(&self) -> String {
        let mut text = String::new();
        let _ = writeln!(text, "log {}", self.log);
        let _ = writeln!(text, "reason {}", self.reason);
        for (name, value) in [
            ("found_ms", self.found_ms.to_string()),
            ("bytes", self.bytes.to_string()),
            ("damaged_bytes", self.damaged_bytes.to_string()),
            ("writes", self.writes.to_string()),
            ("points", self.points.to_string()),
        ] {
            let _ = writeln!(text, "{name} {value}");
        }
        text
    }

    fn decode(text: &str) -> Option<Self> {
        let mut note = Self::default();
        for line in text.lines() {
            let (name, value) = line.split_once(' ')?;
            match name {
                "log" => value.clone_into(&mut note.log),
                "reason" => value.clone_into(&mut note.reason),
                "found_ms" => note.found_ms = value.parse().ok()?,
                "bytes" => note.bytes = value.parse().ok()?,
                "damaged_bytes" => note.damaged_bytes = value.parse().ok()?,
                "writes" => note.writes = value.parse().ok()?,
                "points" => note.points = value.parse().ok()?,
                // From a newer version.
                _ => {}
            }
        }
        (!note.log.is_empty()).then_some(note)
    }

    /// Stores the note next to the log, replacing an earlier one, and makes it durable. A start does this before
    /// anything can delete the log.
    pub fn store(&self, directory: &Path) -> io::Result<()> {
        let path = directory.join(format!("{}{NOTE_SUFFIX}", self.log));
        let new = directory.join(format!("{}{NOTE_SUFFIX}.new", self.log));
        let mut file = crate::create_replacing(&new)?;
        io::Write::write_all(&mut file, self.encode().as_bytes())?;
        sync::file(&file)?;
        drop(file);
        fs::rename(&new, &path)?;
        sync::directory(directory)
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
}

/// Returns the note about a log, if there is one that can be read.
pub fn note_of(log: &Path) -> Option<Note> {
    let text = read_note(&with_suffix(log, NOTE_SUFFIX))?;
    let mut note = Note::decode(&text)?;
    // The note is about the log that its name says, whatever it says itself, which can lead elsewhere.
    note.log = file_name(log);
    Some(note)
}

/// Reads a note about a log. Nova's notes are a few lines, so a longer file isn't one and isn't read whole.
fn read_note(path: &Path) -> Option<String> {
    const MAX_NOTE_BYTES: u64 = 64 << 10;
    String::from_utf8(crate::read_whole(path, MAX_NOTE_BYTES).ok()?).ok()
}

/// Deletes the files that are kept for the note that was found first, and the note, to make room on a full disk. Only
/// files whose points are in segments, so the start no longer reads the log, and never a note about a missing log.
/// Returns that note, if there was one.
pub fn remove_oldest_kept(directory: &Path) -> io::Result<Option<Note>> {
    let is_read = |note: &Note| directory.join(&note.log).exists();
    let notes = notes(directory)?.into_iter();
    // A note about a log that had something, also one whose files a crash already took. Not one about a missing log.
    let oldest = notes
        .filter(|(note, _)| note.bytes > 0 && !is_read(note))
        .min_by_key(|(note, _)| note.found_ms);
    let Some((note, _)) = oldest else {
        return Ok(None);
    };
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        let name = file_name(&path);
        let is_kept = name
            .strip_prefix(note.log.as_str())
            .is_some_and(|rest| rest.starts_with(KEPT_SUFFIX));
        if is_kept {
            fs::remove_file(path)?;
        }
    }
    fs::remove_file(directory.join(format!("{}{NOTE_SUFFIX}", note.log)))?;
    sync::directory(directory)?;
    Ok(Some(note))
}

/// Returns whether a log has a note, so that it must be kept.
pub fn has_note(log: &Path) -> bool {
    with_suffix(log, NOTE_SUFFIX).exists()
}

/// Returns all notes in a directory, with the size of the files that are kept for them.
pub fn notes(directory: &Path) -> io::Result<Vec<(Note, u64)>> {
    let mut notes = Vec::new();
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        let name = file_name(&path);
        let Some(log) = name.strip_suffix(NOTE_SUFFIX) else {
            continue;
        };
        let Some(mut note) = read_note(&path).as_deref().and_then(Note::decode) else {
            continue;
        };
        // The note is about the log that its name says, whatever it says itself, which can lead elsewhere.
        log.clone_into(&mut note.log);
        let mut kept = 0;
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let other = file_name(&entry.path());
            let is_kept = other == log
                || other
                    .strip_prefix(log)
                    .is_some_and(|rest| rest.starts_with(KEPT_SUFFIX));
            if is_kept {
                kept += entry.metadata()?.len();
            }
        }
        notes.push((note, kept));
    }
    notes.sort_by(|first, second| first.0.log.cmp(&second.0.log));
    Ok(notes)
}

/// Returns what the notes in a directory say, for the status.
pub fn damaged_logs(directory: &Path) -> io::Result<Vec<DamagedLog>> {
    let notes = notes(directory)?;
    let logs = notes
        .into_iter()
        .map(|(note, kept_bytes)| DamagedLog {
            log: note.log,
            reason: note.reason,
            found_ms: note.found_ms,
            damaged_bytes: note.damaged_bytes,
            writes: note.writes,
            points: note.points,
            kept_bytes,
        })
        .collect();
    Ok(logs)
}

/// Gives a kept log a name that nothing else uses, where it would have been deleted. Returns the new name.
pub fn rename_kept(log: &Path) -> Result<PathBuf, WalError> {
    for number in 1.. {
        let kept = with_suffix(log, &format!("{KEPT_SUFFIX}{number}"));
        if kept.exists() {
            continue;
        }
        match fs::rename(log, &kept) {
            Ok(()) => {
                sync::parent(log)?;
                return Ok(kept);
            }
            // There is nothing to keep.
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(log.to_owned()),
            Err(error) => return Err(error.into()),
        }
    }
    unreachable!("there are not that many kept logs")
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

#[cfg(test)]
mod tests;
