//! The file with the record, which a thread of its own writes.
//!
//! Its disk can be slow, full, or gone. Then the commands go on, and `/status` says that the file lacks some.

use std::{
    collections::VecDeque,
    ffi::OsString,
    fmt::{self, Write as _},
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind, Write as _},
    os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc},
    thread,
    time::{Duration, Instant, SystemTime},
};

use anyhow::ensure;
use rustix::fs::OFlags;
use tokio::sync::oneshot;
use tracing::warn;

use super::{AuditSettings, Client, Entry, Line, Text, millis};
use crate::backups::resolve;

/// How long a client waits for its line. After that, its disk counts as one that doesn't answer.
pub const PATIENCE: Duration = Duration::from_secs(10);
/// The memory for lines that wait for the disk. The file lacks those that don't fit.
const MAX_WAITING_BYTES: usize = 1024 * 1024;

/// How much is written with one synchronization, except for a single line that is longer.
const GROUP_BYTES: usize = 64 * 1024;

/// What the disk does with the file. The tests have one that fails, and a server that ends after any step. The
/// synchronizations of the real one go through [`nova_engine::durable`] like all others, and so does that of the
/// directory, which no test needs to fail here.
trait Disk {
    fn write(&mut self, mut file: &File, bytes: &[u8]) -> io::Result<usize> {
        file.write(bytes)
    }

    fn sync(&mut self, file: &File) -> io::Result<()> {
        nova_engine::durable::file(file)
    }

    fn cut(&mut self, file: &File, length: u64) -> io::Result<()> {
        file.set_len(length)
    }

    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }
}

struct RealDisk;

impl Disk for RealDisk {}

/// Where the lines go.
#[derive(Clone, Debug)]
pub struct RecordFile {
    path: PathBuf,
    max_bytes: u64,
}

impl RecordFile {
    pub const fn new(path: PathBuf, max_bytes: u64) -> Self {
        Self { path, max_bytes }
    }

    /// Adds lines, and returns once they are on the disk. As many as fit in the file and in [`GROUP_BYTES`] share one
    /// synchronization.
    ///
    /// The file is opened each time, which such rare commands can afford. So it can be moved away while the server runs,
    /// and its disk can come back.
    pub fn add(&self, lines: &[String]) -> Added {
        self.add_with(lines, &mut RealDisk)
    }

    fn add_with(&self, lines: &[String], disk: &mut impl Disk) -> Added {
        // Before anything is written, only the first one has failed. The file may be back for the next.
        self.try_to_add(lines, disk)
            .unwrap_or_else(|error| Added::failed(1, error))
    }

    fn try_to_add(&self, lines: &[String], disk: &mut impl Disk) -> io::Result<Added> {
        let mut file = self.open()?;
        let mut length = file.metadata()?.len();
        // One more for the end of a line that was cut off.
        let bytes = lines.first().map_or(0, String::len) as u64 + 2;
        if length > 0 && length + bytes > self.max_bytes {
            drop(file);
            disk.rename(&self.path, &self.earlier())?;
            nova_engine::durable::step(&self.path);
            self.sync_directory()?;
            file = self.open()?;
            length = file.metadata()?.len();
        }
        let mut text = String::new();
        if length > 0 {
            let mut last = [0];
            file.read_exact_at(&mut last, length - 1)?;
            if last != *b"\n" {
                text.push('\n');
            }
        }
        // Where each line ends in the text.
        let mut ends = Vec::new();
        for line in lines {
            let bytes = text.len() + line.len() + 1;
            let is_full = bytes > GROUP_BYTES || length + bytes as u64 > self.max_bytes;
            if is_full && !ends.is_empty() {
                break;
            }
            text.push_str(line);
            text.push('\n');
            ends.push(text.len());
        }
        let (written, error) = append(&file, length, &text, &ends, disk);
        if written > 0
            && let Err(error) = disk.sync(&file)
        {
            // Nobody knows which of them are on the disk, and the system may forget that it didn't write them. If they
            // stayed, a later synchronization could succeed with a hole in front of its lines.
            let _ = disk.cut(&file, length);
            return Ok(Added::failed(written, error));
        }
        let failure = error.map(|error| (1, error));
        Ok(Added { written, failure })
    }

    /// Opens the file. If it is a new one, its name is on the disk before anything is in it.
    fn open(&self) -> io::Result<File> {
        // Whoever can write to the directory could otherwise lead Nova to any other file with a link, or make it wait
        // forever with a pipe.
        let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK;
        let mut options = OpenOptions::new();
        options
            .read(true)
            .append(true)
            .mode(0o600)
            .custom_flags(flags.bits().cast_signed());
        let file = match options.clone().create_new(true).open(&self.path) {
            Err(error) if error.kind() == ErrorKind::AlreadyExists => options.open(&self.path)?,
            created => {
                let created = created?;
                if let Err(error) = self.sync_directory() {
                    // Otherwise the next time finds the file, and lines would be confirmed in it although its name may
                    // be gone after a loss of power. Nothing is in it yet.
                    drop(created);
                    if fs::remove_file(&self.path).is_ok() {
                        nova_engine::durable::step(&self.path);
                    }
                    return Err(error);
                }
                created
            }
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::other("it isn't a normal file"));
        }
        // Another name could lead to another file in the same way.
        if metadata.nlink() > 1 {
            return Err(io::Error::other("the file has another name as well"));
        }
        Ok(file)
    }

    /// Returns where the lines go that were there before the file was full.
    fn earlier(&self) -> PathBuf {
        let mut path = OsString::from(&self.path);
        path.push(".1");
        path.into()
    }

    fn sync_directory(&self) -> io::Result<()> {
        nova_engine::durable::parent(&self.path)
    }
}

/// What became of lines, beginning with the first. Those after them weren't tried.
#[derive(Debug)]
pub struct Added {
    /// How many are on the disk.
    written: usize,
    /// How many after those aren't, and why.
    failure: Option<(usize, io::Error)>,
}

impl Added {
    #[cfg(test)]
    pub const fn all(lines: &[String]) -> Self {
        Self {
            written: lines.len(),
            failure: None,
        }
    }

    const fn failed(lines: usize, error: io::Error) -> Self {
        Self {
            written: 0,
            failure: Some((lines, error)),
        }
    }

    fn count(&self) -> usize {
        self.written + self.failure.as_ref().map_or(0, |(lines, _)| *lines)
    }
}

/// Writes lines, which end at `ends` in the text, to the end of a file with a length. Returns how many are in it whole,
/// and why the next one isn't.
fn append(
    file: &File,
    length: u64,
    text: &str,
    ends: &[usize],
    disk: &mut impl Disk,
) -> (usize, Option<io::Error>) {
    let mut done = 0;
    let error = loop {
        match disk.write(file, &text.as_bytes()[done..]) {
            Ok(0) => break ErrorKind::WriteZero.into(),
            Ok(bytes) => done += bytes,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => break error,
        }
        if done == text.len() {
            return (ends.len(), None);
        }
    };
    let whole = ends.partition_point(|end| *end <= done);
    let end = whole.checked_sub(1).map_or(0, |last| ends[last]);
    // A part of a line helps nobody. If it stays, the next line begins after it.
    let _ = disk.cut(file, length + end as u64);
    (whole, Some(error))
}

impl AuditSettings {
    /// Returns the file, if there is one.
    #[must_use]
    pub fn file(&self) -> Option<RecordFile> {
        let path = self.file.clone()?;
        Some(RecordFile::new(path, self.file_bytes))
    }
}

/// Checks the file for the record before the server starts. Whether it can be written isn't checked here: its disk may
/// be away, and the database isn't.
///
/// # Errors
///
/// Returns an error if it is in the data directory.
pub fn check_audit_file(settings: &AuditSettings, data_directory: &Path) -> anyhow::Result<()> {
    if let Some(path) = &settings.file {
        ensure!(
            !resolve(path).starts_with(resolve(data_directory)),
            "audit_file can't be used: {} is in the data directory. Choose a file in another directory",
            path.display()
        );
    }
    Ok(())
}

/// Says that a line is on the disk, or won't be.
pub type Written = oneshot::Receiver<()>;

/// Hands lines to the thread that writes them, and never waits for it.
#[derive(Debug)]
pub struct Writer {
    lines: mpsc::Sender<(String, oneshot::Sender<()>)>,
    state: Arc<Mutex<State>>,
    path: PathBuf,
}

#[derive(Debug, Default)]
struct State {
    waiting_bytes: usize,
    /// Since when each of them waits, the oldest first. Opening the file at the start counts too.
    waiting: VecDeque<Instant>,
    /// Why the last line couldn't be written.
    failure: Option<String>,
    /// How many lines the file lacks since one was written.
    missing: u64,
}

impl State {
    fn is_stuck(&self) -> bool {
        self.waiting
            .front()
            .is_some_and(|since| since.elapsed() >= PATIENCE)
    }

    /// Notes how the oldest ones ended, or without any, opening the file. Returns how many lines the file lacks if these
    /// are the first ones after them.
    fn finish(&mut self, lines: &[String], added: &Added) -> Option<u64> {
        let count = self.waiting.len().min(lines.len().max(1));
        self.waiting.drain(..count);
        self.waiting_bytes -= lines.iter().map(String::len).sum::<usize>();
        let mut lacked = None;
        if added.written > 0 || added.failure.is_none() {
            let missing = std::mem::take(&mut self.missing);
            lacked = self.failure.take().map(|_| missing);
        }
        if let Some((failed, error)) = &added.failure {
            self.missing += *failed as u64;
            self.failure = Some(error.to_string());
        }
        lacked
    }
}

impl Writer {
    /// Starts the thread. Nobody waits for it when the server stops, since its disk may never answer.
    pub fn start(file: RecordFile) -> Self {
        let path = file.path.clone();
        Self::start_with(path, move |lines| {
            if !lines.is_empty() {
                return file.add(lines);
            }
            // This finds out early whether the file can be written at all. An earlier server may have ended before the
            // name of the file was on the disk.
            let opened = file.open().and_then(|_| file.sync_directory());
            Added {
                written: 0,
                failure: opened.err().map(|error| (0, error)),
            }
        })
    }

    /// Does the same with something else that writes at least the first of some lines, or says why it can't. It is first
    /// called without any.
    pub(super) fn start_with(
        path: PathBuf,
        mut write: impl FnMut(&[String]) -> Added + Send + 'static,
    ) -> Self {
        let (lines, receiver) = mpsc::channel::<(String, oneshot::Sender<()>)>();
        let state = Arc::new(Mutex::new(State {
            waiting: VecDeque::from([Instant::now()]),
            ..State::default()
        }));
        let (shared, shown) = (Arc::clone(&state), path.clone());
        // Returns how many lines are done with.
        let mut carry_out = move |lines: &[String]| {
            let added = write(lines);
            let count = added.count().min(lines.len());
            // The log may be slow, so it is written after the lock.
            let missing = lock(&shared).finish(&lines[..count], &added);
            if let Some(missing) = missing {
                warn!(path = %shown.display(), missing, "audit_file can be written again, and lacks some entries");
            }
            if let Some((lines, error)) = &added.failure {
                warn!(path = %shown.display(), lines, %error, "can't write the record of commands to audit_file");
            }
            count
        };
        let work = move || {
            carry_out(&[]);
            while let Ok(first) = receiver.recv() {
                // While a disk synchronizes one line, others arrive. They take at most `MAX_WAITING_BYTES`.
                let (lines, written): (Vec<_>, Vec<_>) =
                    std::iter::once(first).chain(receiver.try_iter()).unzip();
                let (mut lines, mut written) = (&lines[..], written.into_iter());
                while !lines.is_empty() {
                    let count = carry_out(lines);
                    lines = &lines[count..];
                    for written in written.by_ref().take(count) {
                        let _ = written.send(());
                    }
                }
            }
        };
        let thread = thread::Builder::new().name("nova-audit".to_owned());
        if let Err(error) = thread.spawn(work) {
            let _ = lock(&state).finish(&[], &Added::failed(0, error));
        }
        Self { lines, state, path }
    }

    /// Hands over a line. Returns what to wait for, or nothing if waiting makes no sense.
    pub fn add(&self, entry: &Entry) -> Option<Written> {
        self.add_line(to_json(entry))
    }

    pub(super) fn add_line(&self, line: String) -> Option<Written> {
        let mut state = lock(&self.state);
        if state.waiting_bytes + line.len() > MAX_WAITING_BYTES {
            state.missing += 1;
            state.failure = Some("too many entries wait for its disk".to_owned());
            return None;
        }
        state.waiting_bytes += line.len();
        state.waiting.push_back(Instant::now());
        let is_stuck = state.is_stuck();
        drop(state);
        let (sender, written) = oneshot::channel();
        if let Err(mpsc::SendError((line, _))) = self.lines.send((line, sender)) {
            // The thread couldn't be started.
            let mut state = lock(&self.state);
            state.waiting.pop_back();
            state.waiting_bytes -= line.len();
            state.missing += 1;
            return None;
        }
        (!is_stuck).then_some(written)
    }

    /// Says what is wrong with the file, if anything.
    pub fn problem(&self) -> Option<String> {
        let state = lock(&self.state);
        let reason = if state.is_stuck() {
            let seconds = state.waiting.front()?.elapsed().as_secs();
            format!("its disk hasn't answered for {seconds} seconds")
        } else {
            state.failure.clone()?
        };
        let missing = state.missing;
        drop(state);
        let mut text = format!(
            "the record of commands can't be written to audit_file, {}: {reason}",
            self.path.display()
        );
        if missing > 0 {
            write!(text, "; entries that only the log has: {missing}")
                .expect("writing to memory never fails");
        }
        Some(text)
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Writes an entry as one JSON object.
pub fn to_json(entry: &Entry) -> String {
    let time = millis(entry.time);
    let mut text = format!(r#"{{"time":{time},"number":{},"user":"#, entry.number);
    match &entry.client.user {
        Some(user) => write_string(&mut text, user),
        None => text.push_str("null"),
    }
    text.push_str(r#","address":"#);
    match entry.client.address {
        Some(address) => write_string(&mut text, &address.to_string()),
        None => text.push_str("null"),
    }
    text.push_str(r#","command":"#);
    write_string(&mut text, &entry.command);
    text.push_str(r#","result":"#);
    write_string(&mut text, entry.result);
    text.push('}');
    text
}

fn write_string(text: &mut String, value: &str) {
    text.push('"');
    for character in value.chars() {
        match character {
            '"' | '\\' => text.extend(['\\', character]),
            character if character.is_control() => {
                write!(text, "\\u{:04x}", u32::from(character))
                    .expect("writing to memory never fails");
            }
            character => text.push(character),
        }
    }
    text.push('"');
}

/// Records a command that was carried out without a server, in the log and the file.
///
/// A file that can't be written is only reported, since the command has ended already.
pub fn record_offline(settings: &AuditSettings, command: impl fmt::Display, has_succeeded: bool) {
    let entry = Entry {
        number: 0,
        time: SystemTime::now(),
        client: Client::default(),
        command: Text::new(command).finish(),
        result: if has_succeeded { "OK" } else { "FAILED" },
        count: 1,
    };
    Line::from(&entry).log();
    if let Some(file) = settings.file()
        && let Some((_, error)) = file.add(&[to_json(&entry)]).failure
    {
        warn!(path = %file.path.display(), %error, "can't write the record of commands to audit_file");
    }
}

#[cfg(test)]
mod tests;
