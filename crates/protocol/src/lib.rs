//! Nova's intentionally small v0.1 text protocol.

mod arguments;
mod audit;
mod backup;
mod delete;
mod full;
mod hello;
mod list;
mod login;
mod mistakes;
mod preview;
#[cfg(test)]
mod properties;
mod query;
pub mod resp;
mod retention;
mod rollup;
mod size;
pub mod times;
pub mod timeseries;

use std::{num::NonZeroUsize, str::FromStr};

pub use arguments::parse_arguments;
pub use audit::{AuditEntry, MalformedAudit, parse_audit, write_audit};
pub use backup::{
    BackupCommand, CompleteBackup, MalformedBackup, parse_backup, parse_backup_status,
    write_backup, write_backup_status,
};
pub use delete::{DeleteCommand, DeleteTarget};
pub use full::{NO_PLACE, read_first_line};
pub use hello::{Feature, Hello, NEWEST_PROTOCOL, OLDEST_PROTOCOL, parse_hello};
pub use list::{ListCommand, MalformedList, NameList, parse_list, write_list, write_name};
pub use login::{DEFAULT_USER, Login, parse_auth};
pub use mistakes::{InvalidNumber, shown};
use mistakes::{Number, forms};
use nova_types::{InvalidRetention, InvalidSelector, InvalidSeries, Point, Selector, SeriesKey};
pub use preview::PreviewCommand;
pub use query::{
    MAX_INCOMPLETE, MalformedResult, QueryAnswer, QueryCommand, estimated_bytes, parse_query,
    parse_result, write_result, write_value,
};
pub use retention::{
    MalformedRetentionList, RetentionCommand, RetentionList, parse_retention_list,
    write_retention_list,
};
pub use rollup::{
    ListedRollup, MalformedRollupList, RollupCommand, RollupDefinition, parse_rollup_list,
    write_functions, write_rollup_list,
};
pub use size::{MalformedTop, TopCommand, parse_top_answer, write_top};
use thiserror::Error;

/// One parsed write operation.
#[derive(Clone, Debug, PartialEq)]
pub struct WriteCommand {
    /// Target series.
    pub series: SeriesKey,
    /// Unix timestamp in milliseconds.
    pub timestamp: i64,
    /// Sample value.
    pub value: f64,
}

/// A parsed client command.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// Health check.
    Ping,
    /// Persist a point.
    Write {
        /// Target series.
        series: SeriesKey,
        /// Unix timestamp in milliseconds.
        timestamp: i64,
        /// Sample value.
        value: f64,
    },
    /// Persist multiple points atomically.
    Batch {
        /// Writes to apply as one durable batch.
        writes: Vec<WriteCommand>,
    },
    /// Read an inclusive time range.
    Range {
        /// Target series.
        series: SeriesKey,
        /// Inclusive lower bound.
        start: i64,
        /// Inclusive upper bound.
        end: i64,
    },
    /// Read or aggregate every series that matches some conditions.
    Query(QueryCommand),
    /// Run a query and report what it cost instead of its result.
    Explain(QueryCommand),
    /// Show what a command would remove, without carrying it out.
    Preview(PreviewCommand),
    /// Show or change how long points are kept.
    Retention(RetentionCommand),
    /// Show, add, or remove values that are kept for each period.
    Rollup(RollupCommand),
    /// List metrics, labels, their values, or series.
    List(ListCommand),
    /// Show the metrics, labels, or values that most series have.
    Top(TopCommand),
    /// Show how much memory the database uses, or only the series that match.
    Memory(Option<Selector>),
    /// Delete points for good.
    Delete(DeleteCommand),
    /// Make a copy of the database, or show how far that is.
    Backup(BackupCommand),
    /// Show the newest administrative commands, or this many of them.
    Audit(Option<NonZeroUsize>),
    /// Engine statistics.
    Info,
}

/// Protocol parsing errors.
#[derive(Clone, Debug, Error, PartialEq)]
pub enum ParseError {
    /// The command is empty or unknown.
    ///
    /// Contains how to write the command if only its second word is wrong.
    #[error("unknown command{}", .0.map_or_else(
        || ". Nova only stores time series, and docs/COMMANDS.md lists its commands".to_owned(),
        |form| format!(", expected {form}"),
    ))]
    UnknownCommand(Option<&'static str>),
    /// A command has the wrong number of arguments. Contains how to write it.
    #[error("wrong number of arguments, expected {0}")]
    WrongArity(&'static str),
    /// One argument of a Redis client holds several words. Contains the start of it.
    #[error("the argument `{0}` has more than one word. Send each word as an argument of its own")]
    SeveralWords(String),
    /// The metric name is invalid.
    #[error("invalid metric name")]
    InvalidMetric,
    /// The labels are malformed or invalid. The message says how.
    #[error("{0}")]
    InvalidLabels(InvalidSeries),
    /// The conditions of a query are malformed.
    #[error("{0}")]
    InvalidMatcher(InvalidSelector),
    /// What a query should compute is malformed.
    #[error(
        "expected FIRST <count>, LAST <count>, or MIN, MAX, SUM, COUNT, AVG, or RATE with optional EVERY <ms> and \
         BY <label>,... or COMBINED"
    )]
    InvalidOperation,
    /// A name in quotes is malformed.
    #[error(r#"a name that starts with a quote must end with one, and have \ before every other " and \"#)]
    InvalidName,
    /// A number could not be parsed.
    #[error("{0}")]
    InvalidNumber(InvalidNumber),
    /// The time to keep points for is malformed.
    #[error("{0}")]
    InvalidRetention(InvalidRetention),
    /// A rollup is malformed. The message says how.
    #[error("{0}")]
    InvalidRollup(&'static str),
}

impl ParseError {
    /// A stable, machine-readable identifier for this error, suitable for wire responses and
    /// client-side matching. Unlike the [`std::fmt::Display`] message, this string does not
    /// change across releases.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnknownCommand(_) => "UNKNOWN_COMMAND",
            Self::WrongArity(_) => "WRONG_ARITY",
            Self::SeveralWords(_) => "INVALID_ARGUMENT",
            Self::InvalidMetric => "INVALID_METRIC",
            Self::InvalidLabels(_) => "INVALID_LABELS",
            Self::InvalidMatcher(_) => "INVALID_MATCHER",
            Self::InvalidOperation => "INVALID_OPERATION",
            Self::InvalidName => "INVALID_NAME",
            Self::InvalidNumber(_) => "INVALID_NUMBER",
            Self::InvalidRetention(_) => "INVALID_RETENTION",
            Self::InvalidRollup(_) => "INVALID_ROLLUP",
        }
    }
}

impl From<InvalidSeries> for ParseError {
    fn from(error: InvalidSeries) -> Self {
        match error {
            InvalidSeries::Metric(_) => Self::InvalidMetric,
            InvalidSeries::Syntax | InvalidSeries::Labels(_) | InvalidSeries::TooLong => {
                Self::InvalidLabels(error)
            }
        }
    }
}

impl From<InvalidSelector> for ParseError {
    fn from(error: InvalidSelector) -> Self {
        match error {
            InvalidSelector::Metric(_) => Self::InvalidMetric,
            InvalidSelector::Syntax | InvalidSelector::UnquotedName => Self::InvalidMatcher(error),
        }
    }
}

/// Parses a single newline-delimited command.
///
/// # Errors
///
/// Returns [`ParseError`] when the command, arity, series, or numeric arguments are invalid.
pub fn parse(input: &str) -> Result<Command, ParseError> {
    let (name, arguments) = next_word(input)?.ok_or(ParseError::UnknownCommand(None))?;
    match name.to_ascii_uppercase().as_str() {
        "PING" => words::<0>(arguments, forms::PING).map(|[]| Command::Ping),
        "INFO" => words::<0>(arguments, forms::INFO).map(|[]| Command::Info),
        "WRITE" => {
            let WriteCommand {
                series,
                timestamp,
                value,
            } = write(words(arguments, forms::WRITE)?)?;
            Ok(Command::Write {
                series,
                timestamp,
                value,
            })
        }
        "BATCH" => {
            let words = split_words(arguments)?;
            let (points, rest) = words.as_chunks();
            if points.is_empty() || !rest.is_empty() {
                return Err(ParseError::WrongArity(forms::BATCH));
            }
            let writes = points
                .iter()
                .copied()
                .map(write)
                .collect::<Result<_, _>>()?;
            Ok(Command::Batch { writes })
        }
        "RANGE" => {
            let [series, start, end] = words(arguments, forms::RANGE)?;
            Ok(Command::Range {
                series: series.parse()?,
                start: number(start, Number::Timestamp)?,
                end: number(end, Number::Timestamp)?,
            })
        }
        "QUERY" => query::parse(arguments, forms::QUERY).map(Command::Query),
        "EXPLAIN" => match next_word(arguments)? {
            Some((name, arguments)) if name.eq_ignore_ascii_case("QUERY") => {
                query::parse(arguments, forms::EXPLAIN).map(Command::Explain)
            }
            Some((name, arguments)) => preview::parse(name, arguments).map(Command::Preview),
            None => Err(ParseError::UnknownCommand(Some(forms::EXPLAIN_ANY))),
        },
        "RETENTION" => retention::parse(arguments).map(Command::Retention),
        "ROLLUP" => rollup::parse(arguments).map(Command::Rollup),
        "LIST" => list::parse(arguments).map(Command::List),
        "TOP" => size::parse_top(arguments).map(Command::Top),
        "MEMORY" => size::parse_memory(arguments).map(Command::Memory),
        "DELETE" => delete::parse(arguments).map(Command::Delete),
        "BACKUP" => backup::parse(arguments).map(Command::Backup),
        "AUDIT" => audit::parse(arguments).map(Command::Audit),
        _ => Err(ParseError::UnknownCommand(None)),
    }
}

/// Parses a point as it is written after `WRITE`. The series is only split off, because many points in a row often have
/// the same.
///
/// # Errors
///
/// Returns [`ParseError`] when there is something else than three words, or a number is malformed.
pub fn parse_point(text: &str) -> Result<(&str, Point), ParseError> {
    let [series, timestamp, value] = words(text, forms::POINT)?;
    let timestamp = number(timestamp, Number::Timestamp)?;
    Ok((series, Point::new(timestamp, number(value, Number::Value)?)))
}

fn write([series, timestamp, value]: [&str; 3]) -> Result<WriteCommand, ParseError> {
    Ok(WriteCommand {
        series: series.parse()?,
        timestamp: number(timestamp, Number::Timestamp)?,
        value: number(value, Number::Value)?,
    })
}

fn number<T: FromStr>(word: &str, expected: Number) -> Result<T, ParseError> {
    word.parse()
        .map_err(|_| ParseError::InvalidNumber(InvalidNumber::new(expected, word)))
}

/// Splits the arguments of a command that has a certain number of them. Errors show `form`.
fn words<'a, const N: usize>(
    input: &'a str,
    form: &'static str,
) -> Result<[&'a str; N], ParseError> {
    split_words(input)?
        .try_into()
        .map_err(|_| ParseError::WrongArity(form))
}

fn split_words(mut input: &str) -> Result<Vec<&str>, ParseError> {
    let mut words = Vec::new();
    while let Some((word, rest)) = next_word(input)? {
        words.push(word);
        input = rest;
    }
    Ok(words)
}

/// Splits off the first word. Words are separated by ASCII whitespace, but whitespace between
/// braces belongs to the word, since label values can contain it. So does whitespace between quotes, as in
/// `host,"http route"`.
fn next_word(input: &str) -> Result<Option<(&str, &str)>, ParseError> {
    let input = input.trim_ascii_start();
    let (mut in_labels, mut in_value, mut escaped) = (false, false, false);
    for (position, byte) in input.bytes().enumerate() {
        if escaped {
            escaped = false;
        } else if in_value {
            escaped = byte == b'\\';
            in_value = byte != b'"';
        } else if in_labels {
            in_value = byte == b'"';
            in_labels = byte != b'}';
        } else if byte == b'"' {
            in_value = true;
        } else if byte == b'{' {
            in_labels = true;
        } else if byte.is_ascii_whitespace() {
            return Ok(Some(input.split_at(position)));
        }
    }
    if in_labels {
        return Err(ParseError::InvalidLabels(InvalidSeries::Syntax));
    }
    Ok((!input.is_empty()).then_some((input, "")))
}

#[cfg(test)]
mod tests {
    use super::{Command, InvalidNumber, Number, ParseError, forms, parse};

    #[test]
    fn parses_write_case_insensitively() {
        let command = parse("write cpu.usage 1000 42.5").unwrap();
        assert!(matches!(
            command,
            Command::Write {
                timestamp: 1000,
                value: 42.5,
                ..
            }
        ));
    }

    #[test]
    fn rejects_bad_arity() {
        assert_eq!(
            parse("RANGE cpu 1"),
            Err(ParseError::WrongArity(forms::RANGE))
        );
        assert_eq!(
            parse("BATCH cpu 1"),
            Err(ParseError::WrongArity(forms::BATCH))
        );
    }

    #[test]
    fn parses_batch_writes_atomically() {
        let command = parse("BATCH cpu.usage 1000 42.5 mem.used 1000 12").unwrap();
        let Command::Batch { writes } = command else {
            panic!("expected batch command");
        };

        assert_eq!(writes.len(), 2);
        assert_eq!(writes[0].series.to_string(), "cpu.usage");
        assert_eq!(writes[0].timestamp, 1000);
        assert_eq!(writes[0].value.to_bits(), 42.5_f64.to_bits());
        assert_eq!(writes[1].series.to_string(), "mem.used");
        assert_eq!(writes[1].timestamp, 1000);
        assert_eq!(writes[1].value.to_bits(), 12.0_f64.to_bits());
    }

    #[test]
    fn rejects_invalid_batch_members() {
        assert_eq!(
            parse("BATCH cpu.usage 1000 42.5 bad/name 1000 12"),
            Err(ParseError::InvalidMetric)
        );
        assert_eq!(
            parse("BATCH cpu.usage nope 42.5"),
            Err(ParseError::InvalidNumber(InvalidNumber::new(
                Number::Timestamp,
                "nope"
            )))
        );
    }

    #[test]
    fn labels_can_contain_whitespace_braces_and_quotes() {
        let series = r#"cpu{host="web 1} \"x\" \\", az = "b"}"#;
        let canonical = r#"cpu{az="b",host="web 1} \"x\" \\"}"#;
        let command = parse(&format!("BATCH {series} 1 2  cpu\t3 4 ")).unwrap();
        let Command::Batch { writes } = command else {
            panic!("expected batch command");
        };
        assert_eq!(writes[0].series.to_string(), canonical);
        assert_eq!(writes[1].series.to_string(), "cpu");

        let command = parse(&format!("RANGE {series} 1 2")).unwrap();
        assert!(
            matches!(command, Command::Range { series, .. } if series.to_string() == canonical)
        );
    }

    #[test]
    fn malformed_labels_are_reported_as_such() {
        for command in [
            r#"WRITE cpu{host="a" 1 2"#,
            r#"WRITE cpu{host="a 1 2"#,
            "WRITE cpu{host=a} 1 2",
            r#"WRITE cpu{1="a"} 1 2"#,
            r#"RANGE cpu{a="1",a="2"} 1 2"#,
        ] {
            assert_eq!(
                parse(command).unwrap_err().code(),
                "INVALID_LABELS",
                "{command}"
            );
        }
        assert_eq!(
            parse(r#"WRITE {a="1"} 1 2"#),
            Err(ParseError::InvalidMetric)
        );
        assert_eq!(
            parse(r#"WRITE cpu{a="1"} 1"#),
            Err(ParseError::WrongArity(forms::WRITE))
        );
    }

    /// A client writes a name of a label that isn't plain in quotes. What a file or log has is read as before.
    #[test]
    fn names_of_labels_in_conditions_need_quotes_unless_they_are_plain() {
        let commands = [
            "QUERY {} 0 300",
            "EXPLAIN QUERY {} 0 300",
            "LIST LABELS {}",
            "LIST VALUES host {}",
            "LIST SERIES {}",
            "MEMORY {}",
            "DELETE MATCHING {} ALL",
            "RETENTION SET {} 1d",
            "RETENTION REMOVE {}",
            "ROLLUP SET {} EVERY 1h AS hourly",
        ];
        for command in commands {
            for selector in ["cpu{1a}", r#"cpu{a b="1"}"#, "cpu{!my-host}"] {
                let text = command.replace("{}", selector);
                let error = parse(&text).unwrap_err();
                assert_eq!(error.code(), "INVALID_MATCHER", "{text}");
            }
            for selector in [
                r#"cpu{"1a"}"#,
                r#"cpu{"a b"="1"}"#,
                r#"cpu{!"my-host"}"#,
                "cpu{a.b}",
            ] {
                let text = command.replace("{}", selector);
                assert!(parse(&text).is_ok(), "{text}");
            }
        }
    }

    #[test]
    fn error_codes_are_stable() {
        assert_eq!(ParseError::UnknownCommand(None).code(), "UNKNOWN_COMMAND");
        assert_eq!(ParseError::WrongArity(forms::WRITE).code(), "WRONG_ARITY");
        assert_eq!(ParseError::InvalidMetric.code(), "INVALID_METRIC");
        assert_eq!(
            ParseError::InvalidNumber(InvalidNumber::new(Number::Value, "")).code(),
            "INVALID_NUMBER"
        );
    }
}
