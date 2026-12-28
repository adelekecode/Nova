//! The record of administrative commands: who did what, when, from where, and how it ended.
//!
//! An entry is never made from what a client sent. It is made from the parsed command, by [`describe`], which names every
//! command and writes only the parts that may be seen. `docs/rfcs/0027-previews-and-record.md` describes this.

use std::{
    collections::VecDeque,
    fmt::{self, Write as _},
    net::IpAddr,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[cfg(test)]
pub use file::Added;
use file::Writer;
pub use file::{PATIENCE, Written, check_audit_file, record_offline};
use nova_protocol::{
    AuditEntry, BackupCommand, Command, DeleteCommand, DeleteTarget, RetentionCommand,
    RollupCommand, RollupDefinition, timeseries::TimeSeriesCommand, write_audit, write_functions,
};
use tracing::info;

use crate::{redis::Request, replication::ReplicaCommand, timeseries::function_name};

mod file;

/// How much of a command is kept. The rest is cut off, and its length noted.
const MAX_TEXT_BYTES: usize = 1024;
/// For how long equal refusals are counted in the same entry.
const GROUP_PERIOD: Duration = Duration::from_secs(60);
/// What an entry takes besides its texts: the entry itself, its place in the list with room to grow, and what the
/// allocator adds to each of the three.
const ENTRY_BYTES: usize = size_of::<Entry>() + 4 * size_of::<Box<Entry>>() + 3 * 16;
/// The result of a command whose client got no answer. It may have been carried out.
const UNANSWERED: &str = "UNANSWERED";

/// Where administrative commands are recorded, besides the log.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuditSettings {
    /// The memory for all entries that `AUDIT` can show.
    pub memory_bytes: usize,
    /// A file for the commands, if any. See [`check_audit_file`](crate::check_audit_file).
    pub file: Option<PathBuf>,
    /// The size from which the file is renamed, and a new one begun.
    pub file_bytes: u64,
}

impl Default for AuditSettings {
    fn default() -> Self {
        Self {
            memory_bytes: 1024 * 1024,
            file: None,
            file_bytes: 64 * 1024 * 1024,
        }
    }
}

/// Who sent a command.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Client {
    /// Not set if the server has no password, the user doesn't exist, or the server did it by itself.
    pub user: Option<Arc<str>>,
    /// Not set if the server did it by itself.
    pub address: Option<IpAddr>,
}

/// One command, or several equal ones that were refused.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Entry {
    /// Counts up from 1 since the server started.
    pub number: u64,
    /// When the command arrived. For several, when the first did.
    pub time: SystemTime,
    pub client: Client,
    pub command: Box<str>,
    /// `OK`, the code of the error, or `UNANSWERED`.
    pub result: &'static str,
    /// How many equal ones this stands for.
    pub count: u64,
}

impl Entry {
    fn bytes(&self) -> usize {
        // Other entries can share the name, but not all of them have to stay.
        let user = self.client.user.as_ref().map_or(0, |user| user.len());
        ENTRY_BYTES + self.command.len() + user
    }
}

/// Entries that together take a limited number of bytes. The oldest make room for new ones.
#[derive(Debug, Default)]
struct Part {
    entries: VecDeque<Box<Entry>>,
    bytes: usize,
}

impl Part {
    fn add(&mut self, entry: Entry, max_bytes: usize) {
        self.bytes += entry.bytes();
        self.entries.push_back(Box::new(entry));
        while self.bytes > max_bytes
            && let Some(oldest) = self.entries.pop_front()
        {
            self.bytes -= oldest.bytes();
        }
        // Many small ones can have made place for few large ones.
        if self.entries.capacity() > 4 * self.entries.len() {
            self.entries.shrink_to(2 * self.entries.len());
        }
    }
}

#[derive(Debug, Default)]
struct State {
    last_number: u64,
    /// Commands that were carried out, or failed.
    commands: Part,
    /// Failed logins, and commands that a user has no right to. Whoever guesses passwords only pushes out these.
    refusals: Part,
}

/// Remembers the latest administrative commands. Every entry is in the server's log too, and those that aren't refusals
/// in a file, if there is one.
#[derive(Debug)]
pub struct Audit {
    state: Mutex<State>,
    max_bytes: usize,
    file: Option<Writer>,
}

impl Default for Audit {
    fn default() -> Self {
        Self::new(&AuditSettings::default())
    }
}

impl Audit {
    pub fn new(settings: &AuditSettings) -> Self {
        Self {
            state: Mutex::default(),
            max_bytes: settings.memory_bytes,
            file: settings.file().map(Writer::start),
        }
    }

    /// Notes that a command begins. It is on record once the returned value is finished or dropped.
    pub fn begin(self: &Arc<Self>, client: Client, command: Text) -> Running {
        Running {
            audit: Arc::clone(self),
            begun: Some((SystemTime::now(), client, command)),
        }
    }

    /// Records something that has happened already. This never waits for the file.
    pub fn record(&self, client: Client, command: Text, result: &'static str) {
        let _ = self.add(SystemTime::now(), client, command, result);
    }

    /// Returns what to wait for until the entry is in the file, if there is one.
    fn add(
        &self,
        time: SystemTime,
        client: Client,
        command: Text,
        result: &'static str,
    ) -> Option<Written> {
        let mut state = self.lock();
        state.last_number += 1;
        let entry = Entry {
            number: state.last_number,
            time,
            client,
            command: command.finish(),
            result,
            count: 1,
        };
        let line = Line::from(&entry);
        // It is only handed over here, so that the file has the same order.
        let written = self.file.as_ref().and_then(|file| file.add(&entry));
        state
            .commands
            .add(entry, self.max_bytes - self.max_refusal_bytes());
        drop(state);
        line.log();
        written
    }

    pub const fn has_file(&self) -> bool {
        self.file.is_some()
    }

    /// Does the same as [`Audit::new`] with something else that writes the lines.
    #[cfg(test)]
    pub fn with_writer(write: impl FnMut(&[String]) -> file::Added + Send + 'static) -> Self {
        Self {
            file: Some(Writer::start_with("audit.json".into(), write)),
            ..Self::default()
        }
    }

    /// Says why the file lacks entries, if it does.
    pub fn problem(&self) -> Option<String> {
        self.file.as_ref()?.problem()
    }

    /// Records that a login failed, or that a user has no right to a command. The command is only named, without what
    /// follows it: whoever may not carry it out decides how many different ones there are.
    pub fn refuse(&self, client: Client, command: &'static str, code: &'static str) {
        self.refuse_at(SystemTime::now(), client, command, code);
    }

    fn refuse_at(
        &self,
        time: SystemTime,
        client: Client,
        command: &'static str,
        result: &'static str,
    ) {
        let mut state = self.lock();
        let is_recent = |entry: &&mut Box<Entry>| {
            // A clock that was set back also starts a new entry.
            let age = time.duration_since(entry.time);
            age.is_ok_and(|age| age < GROUP_PERIOD)
        };
        let recent = state.refusals.entries.iter_mut().rev();
        let equal = recent.take_while(is_recent).find(|entry| {
            *entry.command == *command && entry.result == result && entry.client == client
        });
        if let Some(entry) = equal {
            entry.count += 1;
            return;
        }
        state.last_number += 1;
        let entry = Entry {
            number: state.last_number,
            time,
            client,
            command: command.into(),
            result,
            count: 1,
        };
        let line = Line::from(&entry);
        state.refusals.add(entry, self.max_refusal_bytes());
        drop(state);
        line.log();
    }

    const fn max_refusal_bytes(&self) -> usize {
        self.max_bytes / 4
    }

    /// Returns the answer to `AUDIT`.
    pub fn show(&self, count: usize) -> String {
        let entries = self.newest(count).into_iter().map(|entry| AuditEntry {
            number: entry.number,
            timestamp: millis(entry.time),
            user: entry.client.user.map(|user| user.to_string()),
            address: entry.client.address,
            result: entry.result.to_owned(),
            count: entry.count,
            command: entry.command.into(),
        });
        write_audit(&entries.collect::<Vec<_>>())
    }

    /// Returns the newest entries, and those first.
    pub fn newest(&self, count: usize) -> Vec<Entry> {
        let state = self.lock();
        let mut commands = state.commands.entries.iter().rev().peekable();
        let mut refusals = state.refusals.entries.iter().rev().peekable();
        let next = || {
            let is_command = match (commands.peek(), refusals.peek()) {
                (Some(command), Some(refusal)) => command.number > refusal.number,
                (command, _) => command.is_some(),
            };
            let next = if is_command {
                commands.next()
            } else {
                refusals.next()
            };
            next.map(|entry| Entry::clone(entry))
        };
        std::iter::from_fn(next).take(count).collect()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Returns the milliseconds since 1970.
fn millis(time: SystemTime) -> i64 {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
}

/// What the log says about an entry. It is written once nobody waits for the lock anymore.
struct Line {
    number: u64,
    client: Client,
    command: Box<str>,
    result: &'static str,
}

impl From<&Entry> for Line {
    fn from(entry: &Entry) -> Self {
        Self {
            number: entry.number,
            client: entry.client.clone(),
            command: entry.command.clone(),
            result: entry.result,
        }
    }
}

impl Line {
    fn log(&self) {
        let user = self.client.user.as_deref().unwrap_or("-");
        let address = self.client.address.map(|address| address.to_string());
        info!(
            target: "nova::audit",
            number = self.number,
            user,
            address = address.as_deref().unwrap_or("-"),
            result = self.result,
            "{}",
            self.command
        );
    }
}

/// A command that is being carried out.
#[derive(Debug)]
pub struct Running {
    audit: Arc<Audit>,
    /// Nothing once it is on record.
    begun: Option<(SystemTime, Client, Text)>,
}

impl Running {
    /// Records how the command ended. Returns what to wait for before its client has the answer.
    pub fn finish(mut self, error: Option<&'static str>) -> Option<Written> {
        self.end(error.unwrap_or("OK"))
    }

    fn end(&mut self, result: &'static str) -> Option<Written> {
        let (time, client, command) = self.begun.take()?;
        self.audit.add(time, client, command, result)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.end(UNANSWERED);
    }
}

/// The text of a command, of which only the start is kept. It has no line breaks, other control characters, or invisible
/// ones, so nobody can make up a line of the log, or change how a terminal shows one.
#[derive(Debug, Default)]
pub struct Text {
    start: String,
    /// The length of everything.
    bytes: usize,
}

impl Text {
    /// Writes a command.
    pub fn new(command: impl fmt::Display) -> Self {
        let mut text = Self::default();
        write!(text, "{command}").expect("writing to memory never fails");
        text
    }

    fn finish(mut self) -> Box<str> {
        if self.bytes > self.start.len() {
            write!(self.start, "… ({} bytes)", self.bytes).expect("writing to memory never fails");
        }
        self.start.into_boxed_str()
    }

    fn add(&mut self, character: char) {
        let bytes = character.len_utf8();
        // Once something is left out, nothing after it is added.
        if self.bytes == self.start.len() && self.bytes + bytes <= MAX_TEXT_BYTES {
            self.start.push(character);
        }
        self.bytes += bytes;
    }
}

impl fmt::Write for Text {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for character in text.chars() {
            match character {
                // These would also be escaped, but are harmless, and part of most selectors.
                '"' | '\'' | '\\' => self.add(character),
                _ => character
                    .escape_debug()
                    .for_each(|character| self.add(character)),
            }
        }
        Ok(())
    }
}

/// What the record says about a request.
pub enum Description {
    /// It is recorded whenever it is carried out.
    Administrative {
        /// The command without what follows it.
        name: &'static str,
        text: Text,
    },
    /// Only recorded, by this name, if the user has no right to it.
    Other(&'static str),
}

impl Description {
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Administrative { name, .. } | Self::Other(name) => name,
        }
    }
}

/// Describes a request without anything that is secret, and without the value of any point.
///
/// Every command is named here, so that nobody can add one without deciding this.
pub fn describe(request: &Request) -> Description {
    use Description::Other;
    let administrative = |name, rest: fmt::Arguments<'_>| Description::Administrative {
        name,
        text: Text::new(format_args!("{name}{rest}")),
    };
    match request {
        Request::Login(_) => Other("LOGIN"),
        // It can have a password.
        Request::Connection(_) => Other("CONNECTION"),
        Request::Replicate(..) => Other("REPLICATE"),
        Request::Vote(..) => Other("VOTE"),
        Request::Hello => Other("HELLO"),
        Request::Info | Request::Nova(Command::Info) => Other("INFO"),
        Request::Replica(command) => match command {
            ReplicaCommand::Show => Other("REPLICA"),
            ReplicaCommand::Promote { force: false } => {
                administrative("REPLICA PROMOTE", format_args!(""))
            }
            ReplicaCommand::Promote { force: true } => {
                administrative("REPLICA PROMOTE", format_args!(" FORCE"))
            }
            ReplicaCommand::PromoteAlone => {
                administrative("REPLICA PROMOTE", format_args!(" ALONE"))
            }
            ReplicaCommand::Of(address) => {
                // Addresses of other programs can have a user and a password in front.
                let address = address.rsplit('@').next().unwrap_or_default();
                administrative("REPLICA OF", format_args!(" {address}"))
            }
        },
        Request::Nova(command) => match command {
            Command::Ping => Other("PING"),
            Command::Write { .. } => Other("WRITE"),
            Command::Batch { .. } => Other("BATCH"),
            Command::Range { .. } => Other("RANGE"),
            Command::Query(_) => Other("QUERY"),
            Command::Explain(_) | Command::Preview(_) => Other("EXPLAIN"),
            Command::Audit(_) => Other("AUDIT"),
            Command::List(_) => Other("LIST"),
            Command::Top(_) => Other("TOP"),
            Command::Memory(_) => Other("MEMORY"),
            Command::Info => Other("INFO"),
            Command::Retention(RetentionCommand::List) => Other("RETENTION"),
            Command::Retention(RetentionCommand::Set {
                selector,
                retention,
            }) => administrative("RETENTION SET", format_args!(" {selector} {retention}")),
            Command::Retention(RetentionCommand::Remove { selector }) => {
                administrative("RETENTION REMOVE", format_args!(" {selector}"))
            }
            Command::Rollup(RollupCommand::List) => Other("ROLLUP"),
            Command::Rollup(RollupCommand::Set { definition, name }) => administrative(
                "ROLLUP SET",
                format_args!("{}", Rollup(definition, name.as_deref())),
            ),
            Command::Rollup(RollupCommand::Remove { name }) => {
                administrative("ROLLUP REMOVE", format_args!(" {name}"))
            }
            Command::Delete(DeleteCommand { target, start, end }) => {
                let range = Range(*start, *end);
                match target {
                    DeleteTarget::Series(series) => {
                        administrative("DELETE", format_args!(" {series} {range}"))
                    }
                    DeleteTarget::Matching(selector) => {
                        administrative("DELETE MATCHING", format_args!(" {selector} {range}"))
                    }
                }
            }
            Command::Backup(BackupCommand::Status) => Other("BACKUP STATUS"),
            Command::Backup(BackupCommand::Start { name: None }) => {
                administrative("BACKUP START", format_args!(""))
            }
            Command::Backup(BackupCommand::Start { name: Some(name) }) => {
                administrative("BACKUP START", format_args!(" {name}"))
            }
        },
        Request::TimeSeries(command) => match command {
            TimeSeriesCommand::Get(..) => Other("TS.GET"),
            TimeSeriesCommand::GetMany(..) => Other("TS.MGET"),
            TimeSeriesCommand::Range(..) => Other("TS.RANGE"),
            TimeSeriesCommand::RangeMany(..) => Other("TS.MRANGE"),
            TimeSeriesCommand::Info(_) => Other("TS.INFO"),
            // Every client that may write can create series, a million of them, and that changes nothing about others.
            TimeSeriesCommand::Create { .. } => Other("TS.CREATE"),
            TimeSeriesCommand::Add { .. } => Other("TS.ADD"),
            TimeSeriesCommand::AddMany(_) => Other("TS.MADD"),
            TimeSeriesCommand::CreateRule(rule) => {
                let (source, destination) = (&rule.source, &rule.destination);
                let (function, width) = (function_name(rule.function), rule.width_ms);
                administrative(
                    "TS.CREATERULE",
                    format_args!(" {source} {destination} AGGREGATION {function} {width}"),
                )
            }
            TimeSeriesCommand::DeleteRule {
                source,
                destination,
            } => administrative("TS.DELETERULE", format_args!(" {source} {destination}")),
        },
    }
}

/// The times of a deletion.
struct Range(i64, i64);

impl fmt::Display for Range {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self(i64::MIN, i64::MAX) => formatter.write_str("ALL"),
            Self(start, end) => write!(formatter, "{start} {end}"),
        }
    }
}

/// What follows `ROLLUP SET`.
struct Rollup<'a>(&'a RollupDefinition, Option<&'a str>);

impl fmt::Display for Rollup<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let RollupDefinition {
            selector,
            width,
            functions,
            limit,
        } = self.0;
        let functions = write_functions(functions);
        write!(
            formatter,
            " {selector} EVERY {width} OF {functions} KEEP {limit}"
        )?;
        match self.1 {
            Some(name) => write!(formatter, " AS {name}"),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests;
