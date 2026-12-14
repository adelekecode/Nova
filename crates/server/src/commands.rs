//! Carries out commands, whatever protocol they arrived in.

use std::{
    fmt::{self, Display},
    sync::Arc,
};

use nova_engine::{Engine, EngineError, PreparedWrite};
use nova_protocol::{
    Command, ParseError, QueryCommand, RetentionCommand, RetentionList, resp::Reply,
    write_retention_list,
};
use nova_types::{Point, SeriesKey};
use tokio::task;

use crate::{
    GIT_SHA, PROFILE, RUSTC_VERSION, Services, SharedEngine, VERSION, queries::Answer,
    writer::CommitError,
};

/// An error response, shown as `ERR <CODE> <message>`.
#[derive(Debug)]
pub struct Refusal {
    /// A stable, machine-readable identifier. See each crate's `code()` method.
    pub code: &'static str,
    /// The human-readable [`Display`] text.
    pub message: String,
}

impl Refusal {
    pub fn new(code: &'static str, message: impl Display) -> Self {
        Self {
            code,
            message: message.to_string(),
        }
    }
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
        Self::new(error.code(), error)
    }
}

impl From<CommitError> for Refusal {
    fn from(error: CommitError) -> Self {
        Self::new(error.code(), error)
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
        } => Prepared::Write(PreparedWrite::point(series, Point::new(timestamp, value))?),
        Command::Batch { writes } => {
            let points = writes.into_iter();
            let points =
                points.map(|write| (write.series, Point::new(write.timestamp, write.value)));
            Prepared::Write(PreparedWrite::batch(points)?)
        }
        Command::Range { series, start, end } => Prepared::Read(Read::Range { series, start, end }),
        Command::Query(query) => Prepared::Read(Read::Query(query, Answer::Result)),
        Command::Explain(query) => Prepared::Read(Read::Query(query, Answer::Explanation)),
        Command::Retention(command) => Prepared::Read(Read::Retention(command)),
        Command::Ping => Prepared::Read(Read::Ping),
        Command::Info => Prepared::Read(Read::Info),
    })
}

/// A command that can be carried out.
pub enum Prepared {
    /// Points to store. The answer is `OK`.
    Write(PreparedWrite),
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
    Retention(RetentionCommand),
    Info,
}

/// Carries out a command that doesn't write points.
pub async fn execute(command: Read, services: &Services) -> Result<Reply, Refusal> {
    let Services {
        engine, queries, ..
    } = services;
    let answer = match command {
        Read::Ping => return Ok(Reply::Simple("PONG".to_owned())),
        Read::Range { series, start, end } => {
            let points = read_range(engine, &series, start, end).await?;
            let body = points
                .iter()
                .map(|point| format!("{} {}", point.timestamp, point.value))
                .collect::<Vec<_>>()
                .join(";");
            format!("POINTS {} {body}", points.len())
        }
        Read::Query(query, answer) => queries.answer(query, answer).await?,
        Read::Retention(command) => return execute_retention(command, engine).await,
        Read::Info => {
            let status = engine.status();
            format!(
                "INFO version={VERSION} git={GIT_SHA} rustc={RUSTC_VERSION} profile={PROFILE} durability={} retention={} retention_rules={} metrics={} series={} memory_bytes={} segments={} points={}",
                engine.durability(),
                engine.default_retention(),
                engine.retention_rules().len(),
                status.metrics,
                status.series,
                status.memory_bytes,
                status.disk_segments,
                status.points
            )
        }
    };
    Ok(Reply::Bulk(answer))
}

async fn execute_retention(
    command: RetentionCommand,
    engine: &SharedEngine,
) -> Result<Reply, Refusal> {
    if command == RetentionCommand::List {
        let rules = engine.retention_rules().into_iter();
        return Ok(Reply::Bulk(write_retention_list(&RetentionList {
            default: engine.default_retention(),
            rules: rules.map(|rule| (rule.selector, rule.retention)).collect(),
        })));
    }
    let engine = Arc::clone(engine);
    // Rules are stored before they apply, which blocks on the disk.
    let is_known = task::spawn_blocking(move || match command {
        RetentionCommand::List => Ok(true),
        RetentionCommand::Set {
            selector,
            retention,
        } => engine.set_retention(selector, retention).map(|()| true),
        RetentionCommand::Remove { selector } => engine.remove_retention(selector),
    })
    .await
    .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))?;
    if is_known {
        Ok(Reply::ok())
    } else {
        Err(Refusal::new(
            "UNKNOWN_RULE",
            "there is no retention rule with exactly these conditions",
        ))
    }
}

/// Reads a range, on a thread where blocking on the disk doesn't hold up connections if it needs to.
async fn read_range(
    engine: &Engine,
    series: &SeriesKey,
    start: i64,
    end: i64,
) -> Result<Vec<Point>, EngineError> {
    let read = engine.start_range(series, start, end)?;
    if !read.needs_disk() {
        return read.finish();
    }
    task::spawn_blocking(move || read.finish())
        .await
        .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
}
