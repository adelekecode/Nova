//! The changes that only an old primary had, set aside before it gets a new copy, as [RFC
//! 0021](../../../../docs/rfcs/0021-replication.md#an-old-primary-comes-back) says.
//!
//! A file in the directory `replaced` has them as the logs had them: after a header, each change with its length and its
//! CRC-32. `nova-server changes <file>` prints them as commands, so that a person can decide which to send again.

use std::{
    fs::{self, File},
    io::{self, BufWriter, Read, Write},
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

use anyhow::{Context, bail};
use nova_engine::{Engine, Gap, UtcTime, describe_change};

/// The directory, in the data directory, with the changes that only an old primary had, one file for each time.
pub const REPLACED_DIRECTORY: &str = "replaced";

/// What a file with changes begins with.
const MAGIC: &[u8; 16] = b"NOVA CHANGES 1\n\0";

/// How many bytes of changes are read at once.
const READ_BYTES: usize = 1 << 20;

/// What a file of changes holds.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Summary {
    /// The position after which they come.
    pub after: u64,
    pub changes: u64,
    /// The points that they write, and the times of the first and the last.
    pub points: u64,
    pub first: Option<i64>,
    pub last: Option<i64>,
}

impl Summary {
    fn add(&mut self, payload: &[u8]) -> anyhow::Result<Vec<String>> {
        let lines = describe_change(payload).context("a change is damaged")?;
        self.changes += 1;
        for timestamp in lines.iter().filter_map(|line| line.timestamp) {
            self.points += 1;
            self.first = Some(self.first.map_or(timestamp, |first| first.min(timestamp)));
            self.last = Some(self.last.map_or(timestamp, |last| last.max(timestamp)));
        }
        Ok(lines.into_iter().map(|line| line.text).collect())
    }

    /// Says how many changes and points there are, and over which time.
    #[must_use]
    pub fn describe(&self) -> String {
        let changes = counted(self.changes, "change");
        match (self.first, self.last) {
            (Some(first), Some(last)) => format!(
                "{changes} with {} from {} to {}",
                counted(self.points, "point"),
                UtcTime::from_millis(first),
                UtcTime::from_millis(last)
            ),
            _ => format!("{changes} without points"),
        }
    }
}

/// Why the changes weren't set aside.
#[derive(Debug)]
pub enum NotSetAside {
    /// The logs don't have them anymore.
    Lost,
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for NotSetAside {
    fn from(error: anyhow::Error) -> Self {
        Self::Failed(error)
    }
}

/// Writes the changes after `after`, up to `last`, to a new file in [`REPLACED_DIRECTORY`] of `directory`. Its name
/// begins with `term`, the last term of this server, then the time. Returns the path of the file and what it holds.
/// Reads and writes files, so it runs on a thread for blocking work.
///
/// # Errors
///
/// [`NotSetAside::Lost`] if the logs don't have every change anymore, and [`NotSetAside::Failed`] if a log or the file
/// can't be read or written.
pub fn set_aside(
    engine: &Engine,
    directory: &Path,
    term: u64,
    after: u64,
    last: u64,
) -> Result<(PathBuf, Summary), NotSetAside> {
    let replaced = directory.join(REPLACED_DIRECTORY);
    if let Some(found) = find_complete(&replaced, term, after, last) {
        return Ok(found);
    }
    let mut cursor = engine
        .find_change(after)
        .context("failed to read the logs")?
        .ok_or(NotSetAside::Lost)?;
    // Only now, so that changes that can't be kept leave nothing behind.
    fs::create_dir_all(&replaced)
        .with_context(|| format!("failed to create {}", replaced.display()))?;
    let path = new_name(&replaced, term);
    let temporary = path.with_extension("new");
    let mut summary = Summary {
        after,
        ..Summary::default()
    };
    let mut write = || -> anyhow::Result<()> {
        let mut file = BufWriter::new(nova_engine::create_replacing(&temporary)?);
        file.write_all(MAGIC)?;
        file.write_all(&after.to_le_bytes())?;
        let mut payloads = Vec::new();
        let mut idle = 0;
        while cursor.position < last {
            payloads.clear();
            engine.read_changes(&mut cursor, READ_BYTES, &mut payloads)?;
            if payloads.is_empty() {
                // Every change is durable once writes stopped, so this hardly happens.
                idle += 1;
                if idle > 100 {
                    bail!(
                        "only {} of the {} changes after position {after} could be read",
                        summary.changes,
                        last - after
                    );
                }
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            idle = 0;
            for payload in &payloads {
                summary.add(payload)?;
                let len = u32::try_from(payload.len()).context("a change is too long")?;
                file.write_all(&len.to_le_bytes())?;
                file.write_all(payload)?;
                file.write_all(&crc32fast::hash(payload).to_le_bytes())?;
            }
        }
        let file = file.into_inner().map_err(io::IntoInnerError::into_error)?;
        nova_engine::durable::file(&file)?;
        fs::rename(&temporary, &path)?;
        nova_engine::durable::step(&path);
        nova_engine::durable::directory(&replaced)?;
        Ok(())
    };
    let written = write().with_context(|| format!("failed to write {}", path.display()));
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written?;
    Ok((path, summary))
}

/// What the names of files with points that a copy from the primary lacked begin with, before the time.
pub const LACKED_PREFIX: &str = "copy-";

/// Writes the points of this replica that `notes` name, which a copy from the primary lacks, to a new file in
/// [`REPLACED_DIRECTORY`] of `directory`: `copy-<time>.changes`, in the format of changes that were set aside, so that
/// `nova-server changes` prints them as commands. The file is complete and on the disk before this returns, so it is
/// before the copy goes in place. If the newest such file has the same points, as after a crash before the copy was
/// complete, it is used again. Returns its path and what it holds, or `None` if there are no such points. Reads and
/// writes files, so it runs on a thread for blocking work.
///
/// # Errors
///
/// Returns an error if the points can't be read, or the file can't be written.
pub fn set_aside_lacked(
    engine: &Engine,
    directory: &Path,
    notes: &[Gap],
) -> anyhow::Result<Option<(PathBuf, Summary)>> {
    let replaced = directory.join(REPLACED_DIRECTORY);
    fs::create_dir_all(&replaced)
        .with_context(|| format!("failed to create {}", replaced.display()))?;
    let path = new_name(&replaced, LACKED_PREFIX.trim_end_matches('-'));
    let temporary = path.with_extension("new");
    let mut summary = Summary::default();
    let mut write = || -> anyhow::Result<u64> {
        let mut file = BufWriter::new(nova_engine::create_replacing(&temporary)?);
        file.write_all(MAGIC)?;
        file.write_all(&0_u64.to_le_bytes())?;
        let points = engine.points_in_notes(notes, |payload| -> anyhow::Result<()> {
            summary.add(payload)?;
            let len = u32::try_from(payload.len()).context("a change is too long")?;
            file.write_all(&len.to_le_bytes())?;
            file.write_all(payload)?;
            file.write_all(&crc32fast::hash(payload).to_le_bytes())?;
            Ok(())
        })?;
        let file = file.into_inner().map_err(io::IntoInnerError::into_error)?;
        nova_engine::durable::file(&file)?;
        Ok(points)
    };
    let written = write().with_context(|| format!("failed to write {}", path.display()));
    let points = match written {
        Ok(points) => points,
        Err(error) => {
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }
    };
    if points == 0 {
        fs::remove_file(&temporary)
            .with_context(|| format!("failed to delete {}", temporary.display()))?;
        return Ok(None);
    }
    if let Some(newest) = newest_lacked(&replaced)
        && is_same(&newest, &temporary)
    {
        fs::remove_file(&temporary)
            .with_context(|| format!("failed to delete {}", temporary.display()))?;
        return Ok(Some((newest, summary)));
    }
    let finish = || -> io::Result<()> {
        fs::rename(&temporary, &path)?;
        nova_engine::durable::step(&path);
        nova_engine::durable::directory(&replaced)
    };
    finish().with_context(|| format!("failed to write {}", path.display()))?;
    Ok(Some((path, summary)))
}

/// Returns whether two files have the same bytes. The lengths come first, and then the contents in parts, so that large
/// files take little memory. A file that can't be read counts as different.
fn is_same(one: &Path, other: &Path) -> bool {
    let compare = || -> io::Result<bool> {
        let (one, other) = (File::open(one)?, File::open(other)?);
        if one.metadata()?.len() != other.metadata()?.len() {
            return Ok(false);
        }
        let (mut one, mut other) = (io::BufReader::new(one), io::BufReader::new(other));
        let (mut ones, mut others) = (vec![0; READ_BYTES], vec![0; READ_BYTES]);
        loop {
            let read = read_full(&mut one, &mut ones)?;
            if read != read_full(&mut other, &mut others)? || ones[..read] != others[..read] {
                return Ok(false);
            }
            if read == 0 {
                return Ok(true);
            }
        }
    };
    compare().unwrap_or(false)
}

/// Fills `buffer` as far as the file goes. Returns how many bytes it read.
fn read_full(file: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    let mut read = 0;
    while read < buffer.len() {
        match file.read(&mut buffer[read..]) {
            Ok(0) => break,
            Ok(more) => read += more,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(read)
}

/// Returns how many bytes [`set_aside_lacked`] writes for `notes`, so that the disk can be checked for room first.
///
/// # Errors
///
/// Returns an error if the points can't be read.
pub fn lacked_bytes(engine: &Engine, notes: &[Gap]) -> anyhow::Result<u64> {
    let mut bytes = 0;
    let points = engine.points_in_notes(notes, |payload| -> anyhow::Result<()> {
        bytes += 8 + payload.len() as u64;
        Ok(())
    })?;
    Ok(if points == 0 {
        0
    } else {
        (MAGIC.len() + 8) as u64 + bytes
    })
}

/// Returns the newest file in `replaced` with points that a copy lacked.
pub fn newest_lacked(replaced: &Path) -> Option<PathBuf> {
    let names = fs::read_dir(replaced).ok()?;
    let names = names.filter_map(|entry| entry.ok()?.file_name().into_string().ok());
    let names = names.filter(|name| name.starts_with(LACKED_PREFIX) && name.ends_with(".changes"));
    // The time in the name sorts as text, and a second file in the same second has a count after it.
    let order = |name: &String| {
        let stem = name[LACKED_PREFIX.len()..].trim_end_matches(".changes");
        let (time, count) = stem.split_once('-').unwrap_or((stem, "1"));
        (time.to_owned(), count.parse::<u32>().unwrap_or(0))
    };
    names.max_by_key(order).map(|name| replaced.join(name))
}

/// Deletes what a set-aside that a crash ended left: files in `replaced` of `directory` whose names end in `.new`.
///
/// # Errors
///
/// Returns an error if one can't be deleted.
pub fn remove_unfinished(directory: &Path) -> anyhow::Result<()> {
    let replaced = directory.join(REPLACED_DIRECTORY);
    let entries = match fs::read_dir(&replaced) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context(format!("failed to read {}", replaced.display())),
    };
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|extension| extension == "new") {
            fs::remove_file(&path)
                .with_context(|| format!("failed to delete {}", path.display()))?;
        }
    }
    Ok(())
}

/// Returns a complete file in `replaced` with the changes of `term` after `after` up to `last`, and what it holds: a
/// set-aside that a crash or another primary ended before the server followed one. A damaged file doesn't count.
fn find_complete(replaced: &Path, term: u64, after: u64, last: u64) -> Option<(PathBuf, Summary)> {
    let prefix = format!("{term}-");
    let mut names: Vec<_> = fs::read_dir(replaced)
        .ok()?
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.starts_with(&prefix) && name.ends_with(".changes"))
        .collect();
    names.sort();
    names.into_iter().find_map(|name| {
        let path = replaced.join(name);
        let summary = print_changes(&path, &mut io::sink()).ok()?;
        (summary.after == after && after + summary.changes == last).then_some((path, summary))
    })
}

/// Returns a name that no file in `replaced` has: the term, or another beginning, then the time in UTC.
fn new_name(replaced: &Path, term: impl std::fmt::Display) -> PathBuf {
    let now = super::primary::now_ms();
    let UtcTime {
        year,
        month,
        day,
        hour,
        minute,
        second,
    } = UtcTime::from_millis(now);
    let stem = format!("{term}-{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z");
    let mut path = replaced.join(format!("{stem}.changes"));
    let mut count = 1;
    while path.exists() {
        count += 1;
        path = replaced.join(format!("{stem}-{count}.changes"));
    }
    path
}

/// Prints the changes in a file that [`set_aside`] wrote, as commands, to `out`. Returns what it holds.
///
/// # Errors
///
/// Returns an error if the file can't be read, isn't a file of changes, or is damaged. What came before the damage is
/// printed.
pub fn print_changes(path: &Path, out: &mut impl Write) -> anyhow::Result<Summary> {
    let opened = File::open(path).with_context(|| format!("failed to read {}", path.display()))?;
    // Change by change, so that a large file takes no more memory than its largest change.
    let mut left = opened.metadata()?.len();
    let mut input = io::BufReader::new(opened);
    let mut header = [0; MAGIC.len() + 8];
    if input.read_exact(&mut header).is_err() || &header[..MAGIC.len()] != MAGIC {
        bail!(
            "{} isn't a file of changes that a replaced primary set aside",
            path.display()
        );
    }
    let mut summary = Summary {
        after: u64::from_le_bytes(header[MAGIC.len()..].try_into()?),
        ..Summary::default()
    };
    let is_lacked = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(LACKED_PREFIX));
    if is_lacked {
        writeln!(
            out,
            "# Points that this server had and a copy from the primary may lack, as commands: the copy's notes name \
             these series and times. Nova sends none of them again by itself: the primary's data decides."
        )?;
    } else {
        writeln!(
            out,
            "# The changes after position {} that only this server had, as commands. Nova sends none of them again by \
             itself: somebody may have written a newer value since.",
            summary.after
        )?;
    }
    if path
        .extension()
        .is_some_and(|extension| extension == super::rejoin::RESTORED_EXTENSION)
    {
        writeln!(
            out,
            "# These changes are part of this server's data again: it was promoted with its own data before a new copy \
             was in place. Nobody needs to send them."
        )?;
    }
    left = left.saturating_sub(header.len() as u64);
    let mut payload = Vec::new();
    while left > 0 {
        let position = summary.after + summary.changes + 1;
        let damaged = || format!("{} is damaged at change {position}", path.display());
        let mut len = [0; 4];
        input.read_exact(&mut len).with_context(damaged)?;
        let len = u64::from(u32::from_le_bytes(len));
        // The length is checked against what is left before anything is read for it, so a damaged one costs no memory.
        if left < 4 + len + 4 {
            bail!(damaged());
        }
        left -= 4 + len + 4;
        payload.resize(usize::try_from(len)?, 0);
        let mut checksum = [0; 4];
        input
            .read_exact(&mut payload)
            .and_then(|()| input.read_exact(&mut checksum))
            .with_context(damaged)?;
        if crc32fast::hash(&payload).to_le_bytes() != checksum {
            bail!(damaged());
        }
        writeln!(out, "# change {position}")?;
        for line in summary.add(&payload).with_context(damaged)? {
            writeln!(out, "{line}")?;
        }
    }
    writeln!(out, "# {}", summary.describe())?;
    Ok(summary)
}

pub(super) fn counted(count: u64, what: &str) -> String {
    if count == 1 {
        format!("1 {what}")
    } else {
        format!("{count} {what}s")
    }
}

#[cfg(test)]
mod tests {
    use nova_engine::{EngineOptions, ReplicationOptions};
    use nova_types::{Point, Selector};
    use tempfile::tempdir;

    use super::*;

    fn engine(directory: &Path) -> Engine {
        let options = EngineOptions {
            replication: Some(ReplicationOptions {
                stream: [5; 16],
                term: (1, [1; 16]),
                start: 0,
                keep_log_bytes: 1 << 30,
            }),
            ..EngineOptions::default()
        };
        Engine::open_with_options(directory, options).unwrap()
    }

    #[test]
    fn changes_set_aside_are_printed_as_commands() {
        let directory = tempdir().unwrap();
        let engine = engine(directory.path());
        for timestamp in 1..=3 {
            let point = Point::new(timestamp * 1000, 2.5);
            engine.write("cpu".parse().unwrap(), &point).unwrap();
        }
        let selector: Selector = "cpu{host=\"a\"}".parse().unwrap();
        engine.delete_matching(selector, 0, 1500).unwrap();
        let last = engine.durable_position().unwrap().unwrap();

        let (path, summary) = set_aside(&engine, directory.path(), 3, 1, last).unwrap();
        assert!(path.starts_with(directory.path().join(REPLACED_DIRECTORY)));
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(
            name.starts_with("3-") && name.ends_with("Z.changes"),
            "{name}"
        );
        let expected = Summary {
            after: 1,
            changes: 3,
            points: 2,
            first: Some(2000),
            last: Some(3000),
        };
        assert_eq!(summary, expected);
        assert_eq!(
            summary.describe(),
            "3 changes with 2 points from 1970-01-01 00:00:02 UTC to 1970-01-01 00:00:03 UTC"
        );
        // The same changes again use the complete file, as after a crash before the server followed another primary.
        let (again, summary) = set_aside(&engine, directory.path(), 3, 1, last).unwrap();
        assert_eq!((&again, &summary), (&path, &expected));
        // Others get another file, also in the same second.
        let (other, _) = set_aside(&engine, directory.path(), 3, 2, last).unwrap();
        assert_ne!(other, path);
        // What a crash left while one was written goes at the next start.
        std::fs::write(other.with_extension("new"), "part").unwrap();
        remove_unfinished(directory.path()).unwrap();
        assert!(!other.with_extension("new").exists());

        let mut out = Vec::new();
        assert_eq!(print_changes(&path, &mut out).unwrap(), expected);
        let out = String::from_utf8(out).unwrap();
        let commands: Vec<_> = out.lines().filter(|line| !line.starts_with('#')).collect();
        assert_eq!(
            commands,
            [
                "WRITE cpu 2000 2.5",
                "WRITE cpu 3000 2.5",
                "DELETE MATCHING cpu{host=\"a\"} 0 1500"
            ]
        );
        assert!(out.contains("# change 2\n"), "{out}");

        // A damaged byte is found, after what came before it is printed.
        let mut bytes = fs::read(&path).unwrap();
        let end = bytes.len() - 6;
        bytes[end] ^= 1;
        fs::write(&path, &bytes).unwrap();
        let mut out = Vec::new();
        let error = print_changes(&path, &mut out).unwrap_err();
        assert!(
            format!("{error:#}").contains("damaged at change 4"),
            "{error:#}"
        );
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains("WRITE cpu 3000 2.5")
        );
        fs::write(&path, b"something else").unwrap();
        assert!(print_changes(&path, &mut Vec::new()).is_err());
    }

    #[test]
    fn changes_that_the_logs_lack_are_lost() {
        let directory = tempdir().unwrap();
        let engine = engine(directory.path());
        engine
            .write("cpu".parse().unwrap(), &Point::new(1, 1.0))
            .unwrap();
        // Nothing comes after the last change.
        let missing = set_aside(&engine, directory.path(), 1, 5, 6);
        assert!(matches!(missing, Err(NotSetAside::Lost)), "{missing:?}");
    }

    fn note(series: Option<&str>, start: i64, end: i64) -> Gap {
        Gap {
            segment: 1,
            block: None,
            fault: nova_engine::GapFault::Missing,
            series: series.map(|series| series.parse().unwrap()),
            start,
            end,
            points: 1,
            noticed_ms: 0,
            summary: None,
        }
    }

    #[test]
    fn points_that_a_copy_lacks_are_set_aside_once() {
        let directory = tempdir().unwrap();
        let engine = engine(directory.path());
        for timestamp in 1..=4 {
            let point = Point::new(timestamp, 2.5);
            engine.write("cpu".parse().unwrap(), &point).unwrap();
        }
        let notes = [note(Some("cpu"), 2, 3)];
        let bytes = lacked_bytes(&engine, &notes).unwrap();
        let (path, summary) = set_aside_lacked(&engine, directory.path(), &notes)
            .unwrap()
            .unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), bytes);
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(
            name.starts_with("copy-") && name.ends_with("Z.changes"),
            "{name}"
        );
        assert_eq!(
            (summary.points, summary.first, summary.last),
            (2, Some(2), Some(3))
        );
        let mut listed = Vec::new();
        print_changes(&path, &mut listed).unwrap();
        let listed = String::from_utf8(listed).unwrap();
        assert!(
            listed.starts_with("# Points that this server had and a copy"),
            "{listed}"
        );
        assert!(
            listed.contains("\nWRITE cpu 2 2.5\nWRITE cpu 3 2.5\n"),
            "{listed}"
        );
        // The same points again, as after a crash before the copy was complete, use the same file.
        let (again, _) = set_aside_lacked(&engine, directory.path(), &notes)
            .unwrap()
            .unwrap();
        assert_eq!(again, path);
        // Others get a file of their own, which is the newest then.
        let (other, _) = set_aside_lacked(&engine, directory.path(), &[note(None, 4, 4)])
            .unwrap()
            .unwrap();
        assert_ne!(other, path);
        let replaced = directory.path().join(REPLACED_DIRECTORY);
        assert_eq!(newest_lacked(&replaced), Some(other));
        // Without points, no file.
        let none = [note(Some("cpu"), 10, 20)];
        assert_eq!(lacked_bytes(&engine, &none).unwrap(), 0);
        assert!(
            set_aside_lacked(&engine, directory.path(), &none)
                .unwrap()
                .is_none()
        );
        assert_eq!(fs::read_dir(&replaced).unwrap().count(), 2);
    }

    /// What is at the name of the unfinished file is replaced, and never written through, also if it leads elsewhere.
    #[cfg(unix)]
    #[test]
    fn an_unfinished_file_is_new() {
        let directory = tempdir().unwrap();
        let engine = engine(directory.path());
        engine
            .write("cpu".parse().unwrap(), &Point::new(2, 2.5))
            .unwrap();
        let elsewhere = tempdir().unwrap();
        let target = elsewhere.path().join("other");
        fs::write(&target, b"not Nova's").unwrap();
        let replaced = directory.path().join(REPLACED_DIRECTORY);
        fs::create_dir(&replaced).unwrap();
        let now = super::super::primary::now_ms();
        for second in 0..10 {
            let UtcTime {
                year,
                month,
                day,
                hour,
                minute,
                second,
            } = UtcTime::from_millis(now + second * 1_000);
            let name =
                format!("copy-{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z.new");
            std::os::unix::fs::symlink(&target, replaced.join(name)).unwrap();
        }

        let (path, _) = set_aside_lacked(&engine, directory.path(), &[note(Some("cpu"), 2, 2)])
            .unwrap()
            .unwrap();
        assert!(path.exists());
        assert_eq!(fs::read(&target).unwrap(), b"not Nova's");
    }

    #[test]
    fn a_damaged_file_is_printed_up_to_the_damage() {
        let directory = tempdir().unwrap();
        let engine = engine(directory.path());
        for timestamp in 1..=3 {
            let point = Point::new(timestamp * 1000, 2.5);
            engine.write("cpu".parse().unwrap(), &point).unwrap();
        }
        let last = engine.durable_position().unwrap().unwrap();
        let (path, _) = set_aside(&engine, directory.path(), 3, 0, last).unwrap();
        let bytes = fs::read(&path).unwrap();
        let first = (MAGIC.len() + 8) as u64;
        let first_len = u64::from(u32::from_le_bytes(bytes[24..28].try_into().unwrap()));
        let second = usize::try_from(first + 4 + first_len + 4).unwrap();
        // Cut in the middle of the last change, and a length far beyond the end of the file.
        let mut cut = bytes.clone();
        cut.truncate(bytes.len() - 3);
        let mut long = bytes.clone();
        long[second..second + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        for (name, damaged) in [("cut.changes", cut), ("long.changes", long)] {
            let damaged_path = directory.path().join(name);
            fs::write(&damaged_path, damaged).unwrap();
            let mut listed = Vec::new();
            let error = print_changes(&damaged_path, &mut listed).unwrap_err();
            assert!(
                format!("{error:#}").contains("is damaged at change"),
                "{error:#}"
            );
            let listed = String::from_utf8(listed).unwrap();
            assert!(
                listed.contains("\nWRITE cpu 1000 2.5\n"),
                "{name}: {listed}"
            );
        }
    }
}
