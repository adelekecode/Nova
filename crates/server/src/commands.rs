//! Carries out commands, whatever protocol they arrived in.

use std::{
    fmt::{self, Display, Write as _},
    num::NonZeroUsize,
};

use nova_engine::{Engine, EngineError, PreparedWrite, PreviewError, text_for_clients};
use nova_protocol::{
    BackupCommand, Command, DeleteCommand, ListCommand, ParseError, PreviewCommand, QueryCommand,
    RetentionCommand, RetentionList, RollupCommand, TopCommand, resp::Reply,
    timeseries::TimeSeriesError, write_retention_list,
};
use nova_query::QueryError;
use nova_types::{Point, Selector, SeriesKey};

use crate::{
    GIT_SHA, PROFILE, RUSTC_VERSION, Services, VERSION, backups,
    connection::Held,
    queries::{Answer, Queries},
    rollups,
    timeseries::{WriteAnswer, Writes},
    users::View,
    writer::{CommitError, Parts},
};

/// How many entries `AUDIT` shows without a count.
const DEFAULT_AUDIT_ENTRIES: usize = 100;

/// An error response, shown as `ERR <CODE> <message>`.
#[derive(Clone, Debug)]
pub struct Refusal {
    /// A stable, machine-readable identifier. See each crate's `code()` method.
    pub code: &'static str,
    /// The human-readable [`Display`] text.
    pub message: String,
}

impl Refusal {
    /// Names in a message can have any text, and an answer has to stay one line, so control characters and the line
    /// separators are written as escapes, as in names.
    pub fn new(code: &'static str, message: impl Display) -> Self {
        Self {
            code,
            message: one_line(message.to_string()),
        }
    }

    /// Answers a command that only administrators have. Unlike the answers to reads and writes, it says where a file
    /// is that can't be read or written.
    pub fn for_admin(error: EngineError) -> Self {
        Self::new(error.code(), error)
    }

    /// Returns this as clients of Redis expect it, with the code as the first word.
    pub fn to_resp(&self) -> String {
        // Some clients of Redis know this word.
        let code = if self.code == "READ_ONLY" {
            "READONLY"
        } else {
            self.code
        };
        format!("{code} {}", self.message)
    }
}

/// Writes control characters, U+2028, and U+2029 as `\n`, `\r`, `\t`, or `\u{1b}`, and leaves the rest as it is.
pub(crate) fn one_line(text: String) -> String {
    let is_break =
        |character: char| character.is_control() || matches!(character, '\u{2028}' | '\u{2029}');
    if !text.contains(is_break) {
        return text;
    }
    let mut written = String::with_capacity(text.len() + 8);
    for character in text.chars() {
        match character {
            '\n' => written.push_str("\\n"),
            '\r' => written.push_str("\\r"),
            '\t' => written.push_str("\\t"),
            character if is_break(character) => {
                let _ = write!(written, "\\u{{{:x}}}", u32::from(character));
            }
            character => written.push(character),
        }
    }
    written
}

impl Display for Refusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "ERR {} {}", self.code, self.message)
    }
}

impl From<ParseError> for Refusal {
    fn from(error: ParseError) -> Self {
        Self::new(error.code(), error)
    }
}

impl From<EngineError> for Refusal {
    fn from(error: EngineError) -> Self {
        Self::new(error.code(), text_for_clients(&error))
    }
}

impl From<QueryError> for Refusal {
    fn from(error: QueryError) -> Self {
        Self::new(error.code(), text_for_clients(&error))
    }
}

/// Previews are for administrators, as in [`Refusal::for_admin`].
impl From<PreviewError> for Refusal {
    fn from(error: PreviewError) -> Self {
        Self::new(error.code(), error)
    }
}

impl From<CommitError> for Refusal {
    fn from(error: CommitError) -> Self {
        match error {
            CommitError::Failed(error) => Self::new(error.code(), text_for_clients(&*error)),
            CommitError::Stopped => Self::new(error.code(), error),
        }
    }
}

impl From<TimeSeriesError> for Refusal {
    fn from(error: TimeSeriesError) -> Self {
        Self::new("ERR", error)
    }
}

/// Separates writes from other commands, because several of them can be stored at once. One that can't be
/// prepared is refused on its own, so it never affects those it would have been stored with.
pub fn prepare(command: Command) -> Result<Prepared, Refusal> {
    Ok(match command {
        Command::Write {
            series,
            timestamp,
            value,
        } => write(PreparedWrite::point(series, Point::new(timestamp, value))?),
        Command::Batch { writes } => {
            let points = writes.into_iter();
            let points =
                points.map(|write| (write.series, Point::new(write.timestamp, write.value)));
            write(PreparedWrite::batch(points)?)
        }
        Command::Range { series, start, end } => Prepared::Read(Read::Range { series, start, end }),
        Command::Query(query) => Prepared::Read(Read::Query(query, Answer::Result)),
        Command::Explain(query) => Prepared::Read(Read::Query(query, Answer::Explanation)),
        Command::Preview(command) => Prepared::Read(Read::Preview(command)),
        Command::Retention(command) => Prepared::Read(Read::Retention(command)),
        Command::Rollup(command) => Prepared::Read(Read::Rollup(command)),
        Command::List(list) => Prepared::Read(Read::List(list)),
        Command::Top(top) => Prepared::Read(Read::Top(top)),
        Command::Memory(selector) => Prepared::Read(Read::Memory(selector)),
        Command::Delete(command) => Prepared::Read(Read::Delete(command)),
        Command::Backup(command) => Prepared::Read(Read::Backup(command)),
        Command::Audit(count) => Prepared::Read(Read::Audit(count)),
        Command::Ping => Prepared::Read(Read::Ping),
        Command::Info => Prepared::Read(Read::Info),
    })
}

fn write(write: PreparedWrite) -> Prepared {
    Prepared::Write(Writes {
        parts: Parts::Ready(vec![write]),
        answer: WriteAnswer::Ok,
    })
}

/// A command that can be carried out.
pub enum Prepared {
    /// Points to store.
    Write(Writes),
    /// Anything else.
    Read(Read),
}

/// A command that doesn't write points.
pub enum Read {
    Ping,
    Range {
        series: SeriesKey,
        start: i64,
        end: i64,
    },
    Query(QueryCommand, Answer),
    Preview(PreviewCommand),
    Retention(RetentionCommand),
    Rollup(RollupCommand),
    List(ListCommand),
    Top(TopCommand),
    Memory(Option<Selector>),
    Delete(DeleteCommand),
    Backup(BackupCommand),
    Audit(Option<NonZeroUsize>),
    Info,
}

impl Read {
    /// Whether this is answered at once, without a turn, a thread, or the disk.
    pub const fn is_immediate(&self) -> bool {
        matches!(self, Self::Ping | Self::Info | Self::Audit(_))
    }
}

/// Carries out a command that doesn't write points. Returns the memory that was taken for a long answer, which is
/// held until the client has it.
pub async fn execute(
    command: Read,
    services: &Services,
    queries: &Queries,
) -> Result<(Reply, Option<Held>), Refusal> {
    let Services {
        engine, monitor, ..
    } = services;
    let answered = match command {
        Read::Ping => return Ok((Reply::Simple("PONG".to_owned()), None)),
        Read::Range { series, start, end } => queries.range(series, start, end).await?,
        Read::Query(query, answer) => queries.answer(query, answer).await?,
        Read::Preview(command) => queries.preview(command).await?,
        Read::Retention(command) => {
            return Ok((
                execute_retention(command, services, queries.view()).await?,
                None,
            ));
        }
        Read::Rollup(command) => {
            return Ok((
                rollups::execute(command, services, queries.view()).await?,
                None,
            ));
        }
        Read::List(list) => queries.list(list).await?,
        Read::Top(top) => queries.top(top).await?,
        Read::Memory(selector) => queries.memory(selector).await?,
        Read::Delete(command) => return Ok((delete(command, services).await?, None)),
        Read::Backup(command) => return Ok((backups::execute(command, engine).await?, None)),
        Read::Audit(count) => {
            let count = count.map_or(DEFAULT_AUDIT_ENTRIES, NonZeroUsize::get);
            return Ok((Reply::Bulk(monitor.audit.show(count)), None));
        }
        Read::Info => {
            let facts = info_for(engine, queries.view().is_some());
            let facts = facts
                .into_iter()
                .map(|(name, value)| format!(" {name}={value}"));
            return Ok((
                Reply::Bulk(format!("INFO{}", facts.collect::<String>())),
                None,
            ));
        }
    };
    Ok((Reply::Bulk(answered.answer), Some(answered.room)))
}

/// The facts of `INFO` that are about the server, and not about series. Only these are shown to a user that may only
/// use some metrics, so that a count that is added later is left out for it until it is put here.
const ABOUT_THE_SERVER: [&str; 6] = [
    "version",
    "git",
    "rustc",
    "profile",
    "durability",
    "retention",
];

/// Returns what [`info`] returns, with only the facts about the server if the user may only use some metrics.
pub fn info_for(engine: &Engine, limited: bool) -> Vec<(&'static str, String)> {
    let facts = info(engine).into_iter();
    facts
        .filter(|(name, _)| !limited || ABOUT_THE_SERVER.contains(name))
        .collect()
}

/// Returns what is known about the server and its database.
pub fn info(engine: &Engine) -> [(&'static str, String); 16] {
    let status = engine.status();
    [
        ("version", VERSION.to_owned()),
        ("git", GIT_SHA.to_owned()),
        ("rustc", RUSTC_VERSION.to_owned()),
        ("profile", PROFILE.to_owned()),
        ("durability", engine.durability().to_string()),
        ("retention", engine.default_retention().to_string()),
        (
            "retention_rules",
            engine.retention_rules().len().to_string(),
        ),
        ("metrics", status.metrics.to_string()),
        ("series", status.series.to_string()),
        ("memory_bytes", status.memory_bytes.to_string()),
        ("segments", status.disk_segments.to_string()),
        ("points", status.points.to_string()),
        // What is missing, under the names that `/status` has. All are 0 while the database is whole.
        ("segments_unusable", status.unusable_segments.to_string()),
        ("gaps", status.gaps.to_string()),
        ("points_missing", status.missing_points.to_string()),
        ("damaged_logs", status.damaged_logs.len().to_string()),
    ]
}

async fn execute_retention(
    command: RetentionCommand,
    services: &Services,
    view: Option<&View>,
) -> Result<Reply, Refusal> {
    let engine = &services.engine;
    if command == RetentionCommand::List {
        let rules = engine.retention_rules().into_iter();
        // A user that may only use some metrics sees the rules of those. Each selector has one metric.
        let rules =
            rules.filter(|rule| view.is_none_or(|view| view.allows(rule.selector.metric.as_str())));
        return Ok(Reply::Bulk(write_retention_list(&RetentionList {
            default: engine.default_retention(),
            rules: rules.map(|rule| (rule.selector, rule.retention)).collect(),
        })));
    }
    // Rules are stored before they apply, which blocks on the disk.
    let work = |engine: &Engine, command| match command {
        RetentionCommand::List => Ok(true),
        RetentionCommand::Set {
            selector,
            retention,
        } => engine.set_retention(selector, retention).map(|()| true),
        RetentionCommand::Remove { selector } => engine.remove_retention(selector),
    };
    let database = (engine, &*services.monitor);
    let is_known = services.changes.change_rule(command, database, work);
    if is_known.await?.map_err(Refusal::for_admin)? {
        Ok(Reply::ok())
    } else {
        Err(unknown_rule())
    }
}

/// Refuses to remove a rule that doesn't exist.
pub fn unknown_rule() -> Refusal {
    Refusal::new(
        "UNKNOWN_RULE",
        "there is no retention rule with exactly these conditions",
    )
}

/// Deletes points. The answer comes once they can't be read anymore, also after a crash.
async fn delete(command: DeleteCommand, services: &Services) -> Result<Reply, Refusal> {
    let database = (&services.engine, &*services.monitor);
    services.changes.delete(command, database).await?;
    Ok(Reply::ok())
}
