//! Carries out commands, whatever protocol they arrived in.

use std::{
    fmt::{self, Display, Write as _},
    sync::Arc,
};

use nova_engine::{Engine, EngineError, PreparedWrite};
use nova_protocol::{
    Command, DeleteCommand, DeleteTarget, ListCommand, ParseError, QueryCommand, RetentionCommand,
    RetentionList, TopCommand, resp::Reply, timeseries::TimeSeriesError, write_retention_list,
};
use nova_types::{Point, Selector, SeriesKey};
use tokio::task;

use crate::{
    GIT_SHA, PROFILE, RUSTC_VERSION, Services, SharedEngine, VERSION,
    queries::Answer,
    timeseries::{WriteAnswer, Writes},
    writer::{CommitError, Parts},
};

/// An error response, shown as `ERR <CODE> <message>`.
#[derive(Clone, Debug)]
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

    /// Returns this as clients of Redis expect it, with the code as the first word.
    pub fn to_resp(&self) -> String {
        format!("{} {}", self.code, self.message)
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
        Command::Retention(command) => Prepared::Read(Read::Retention(command)),
        Command::List(list) => Prepared::Read(Read::List(list)),
        Command::Top(top) => Prepared::Read(Read::Top(top)),
        Command::Memory(selector) => Prepared::Read(Read::Memory(selector)),
        Command::Delete(command) => Prepared::Read(Read::Delete(command)),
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
    Retention(RetentionCommand),
    List(ListCommand),
    Top(TopCommand),
    Memory(Option<Selector>),
    Delete(DeleteCommand),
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
            range_answer(&points)
        }
        Read::Query(query, answer) => queries.answer(query, answer).await?,
        Read::Retention(command) => return execute_retention(command, engine).await,
        Read::List(list) => queries.list(list).await?,
        Read::Top(top) => queries.top(top).await?,
        Read::Memory(selector) => queries.memory(selector).await?,
        Read::Delete(command) => return delete(command, engine).await,
        Read::Info => {
            let facts = info(engine);
            let facts = facts.map(|(name, value)| format!(" {name}={value}"));
            format!("INFO{}", facts.concat())
        }
    };
    Ok(Reply::Bulk(answer))
}

/// Returns what is known about the server and its database.
pub fn info(engine: &Engine) -> [(&'static str, String); 12] {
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
    ]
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

/// Deletes points. The answer comes once they can't be read anymore, also after a crash.
async fn delete(command: DeleteCommand, engine: &SharedEngine) -> Result<Reply, Refusal> {
    let DeleteCommand { target, start, end } = command;
    let engine = Arc::clone(engine);
    // Deletions are stored before they apply, which blocks on the disk.
    task::spawn_blocking(move || match target {
        DeleteTarget::Series(series) => engine.delete_series(series, start, end),
        DeleteTarget::Matching(selector) => engine.delete_matching(selector, start, end),
    })
    .await
    .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))?;
    Ok(Reply::ok())
}

/// Reads a range, on a thread where blocking on the disk doesn't hold up connections if it needs to.
/// Writes the answer to `RANGE` into one string, without a string for each point.
fn range_answer(points: &[Point]) -> String {
    const FAILED: &str = "writing to a string never fails";
    // A timestamp in milliseconds and a short value take about this much.
    let mut answer = String::with_capacity(16 + points.len() * 24);
    write!(answer, "POINTS {} ", points.len()).expect(FAILED);
    for (index, point) in points.iter().enumerate() {
        if index > 0 {
            answer.push(';');
        }
        write!(answer, "{} {}", point.timestamp, point.value).expect(FAILED);
    }
    answer
}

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

#[cfg(test)]
mod tests {
    use nova_types::Point;

    use super::range_answer;

    #[test]
    fn the_answer_to_range_lists_each_point_once() {
        let points = [
            Point::new(-5, 1.5),
            Point::new(0, -0.0),
            Point::new(1_700_000_000_000, 1e300),
            Point::new(i64::MAX, f64::NAN),
        ];
        assert_eq!(range_answer(&[]), "POINTS 0 ");
        assert_eq!(range_answer(&points[..1]), "POINTS 1 -5 1.5");
        assert_eq!(
            range_answer(&points),
            format!(
                "POINTS 4 -5 1.5;0 -0;1700000000000 {};9223372036854775807 NaN",
                1e300
            )
        );
    }
}
