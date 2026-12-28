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

    /// Adds a line, and returns once it is on the disk.
    ///
    /// The file is opened each time, which such rare commands can afford. So it can be moved away while the server runs,
    /// and its disk can come back.
    pub fn add(&self, line: &str) -> io::Result<()> {
        let (mut file, mut is_new) = self.open()?;
        let mut length = file.metadata()?.len();
        // One more for the end of a line that was cut off.
        let bytes = line.len() as u64 + 2;
        if length > 0 && length + bytes > self.max_bytes {
            drop(file);
            fs::rename(&self.path, self.earlier())?;
            self.sync_directory()?;
            (file, is_new) = self.open()?;
            length = file.metadata()?.len();
        }
        let mut text = String::with_capacity(line.len() + 2);
        if length > 0 {
            let mut last = [0];
            file.read_exact_at(&mut last, length - 1)?;
            if last != *b"\n" {
                text.push('\n');
            }
        }
        text.push_str(line);
        text.push('\n');
        if let Err(error) = file.write_all(text.as_bytes()) {
            // A part of a line helps nobody. If it stays, the next line begins after it.
            let _ = file.set_len(length);
            return Err(error);
        }
        file.sync_all()?;
        if is_new {
            self.sync_directory()?;
        }
        Ok(())
    }

    /// Opens the file, and returns whether it is a new one.
    fn open(&self) -> io::Result<(File, bool)> {
        // Whoever can write to the directory could otherwise lead Nova to any other file with a link, or make it wait
        // forever with a pipe.
        let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK;
        let mut options = OpenOptions::new();
        options
            .read(true)
            .append(true)
            .mode(0o600)
            .custom_flags(flags.bits().cast_signed());
        let (file, is_new) = match options.clone().create_new(true).open(&self.path) {
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                (options.open(&self.path)?, false)
            }
            created => (created?, true),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::other("it isn't a normal file"));
        }
        // Another name could lead to another file in the same way.
        if metadata.nlink() > 1 {
            return Err(io::Error::other("the file has another name as well"));
        }
        Ok((file, is_new))
    }

    /// Returns where the lines go that were there before the file was full.
    fn earlier(&self) -> PathBuf {
        let mut path = OsString::from(&self.path);
        path.push(".1");
        path.into()
    }

    fn sync_directory(&self) -> io::Result<()> {
        let parent = self.path.parent();
        let parent = parent.filter(|parent| !parent.as_os_str().is_empty());
        File::open(parent.unwrap_or(Path::new(".")))?.sync_all()
    }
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

    /// Notes how the oldest one ended. Returns how many lines the file lacks if this is the first one after them.
    fn finish(&mut self, bytes: usize, result: &io::Result<()>) -> Option<u64> {
        self.waiting.pop_front();
        self.waiting_bytes -= bytes;
        match result {
            Ok(()) => {
                let missing = std::mem::take(&mut self.missing);
                self.failure.take().map(|_| missing)
            }
            Err(error) => {
                // Opening the file at the start is no line.
                self.missing += u64::from(bytes > 0);
                self.failure = Some(error.to_string());
                None
            }
        }
    }
}

impl Writer {
    /// Starts the thread. Nobody waits for it when the server stops, since its disk may never answer.
    pub fn start(file: RecordFile) -> Self {
        let path = file.path.clone();
        Self::start_with(path, move |line| match line {
            // This finds out early whether the file can be written at all.
            None => file.open().map(|_| ()),
            Some(line) => file.add(line),
        })
    }

    /// Does the same with something else that writes lines, which is first called without one.
    pub(super) fn start_with(
        path: PathBuf,
        mut write: impl FnMut(Option<&str>) -> io::Result<()> + Send + 'static,
    ) -> Self {
        let (lines, receiver) = mpsc::channel::<(String, oneshot::Sender<()>)>();
        let state = Arc::new(Mutex::new(State {
            waiting: VecDeque::from([Instant::now()]),
            ..State::default()
        }));
        let (shared, shown) = (Arc::clone(&state), path.clone());
        let mut carry_out = move |line: Option<&str>| {
            let result = write(line);
            // The log may be slow, so it is written after the lock.
            let missing = lock(&shared).finish(line.map_or(0, str::len), &result);
            if let Err(error) = &result {
                warn!(path = %shown.display(), %error, "can't write the record of commands to audit_file");
            } else if let Some(missing) = missing {
                warn!(path = %shown.display(), missing, "audit_file can be written again, and lacks some entries");
            }
        };
        let work = move || {
            carry_out(None);
            for (line, written) in receiver {
                carry_out(Some(&line));
                let _ = written.send(());
            }
        };
        let thread = thread::Builder::new().name("nova-audit".to_owned());
        if let Err(error) = thread.spawn(work) {
            let _ = lock(&state).finish(0, &Err(error));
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
        && let Err(error) = file.add(&to_json(&entry))
    {
        warn!(path = %file.path.display(), %error, "can't write the record of commands to audit_file");
    }
}

#[cfg(test)]
mod tests;
