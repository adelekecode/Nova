use std::{error::Error, fmt};

use crate::{Kind, Known};

/// Where people find the list of what is supported.
const DOCUMENTATION: &str = "https://github.com/adelekecode/Nova/blob/main/docs/PROMQL.md";

/// Longest part of a query that is repeated in an error, in characters.
const MAX_SHOWN: usize = 64;

/// Why a query was refused.
///
/// It is shown as one line, such as `at 1:5: unknown function "rat"`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    /// Where in the query.
    pub position: Position,
    /// What is wrong there.
    pub problem: Problem,
}

/// A place in a query. Both numbers start at 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Position {
    /// The line.
    pub line: usize,
    /// The character in this line.
    pub column: usize,
}

/// What is wrong with a query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Problem {
    /// Prometheus knows it, and Nova doesn't support it.
    Unsupported(&'static Known),
    /// Prometheus refuses it too.
    Invalid(String),
    /// It is larger or more complicated than Nova allows.
    TooLarge(String),
}

impl ParseError {
    /// What Nova would have to support for this query, if Prometheus knows it.
    ///
    /// It is from the fixed list [`KNOWN`](crate::KNOWN), so it can be counted by name.
    #[must_use]
    pub const fn unsupported(&self) -> Option<&'static Known> {
        match self.problem {
            Problem::Unsupported(known) => Some(known),
            Problem::Invalid(_) | Problem::TooLarge(_) => None,
        }
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "at {}: {}", self.position, self.problem)
    }
}

impl Error for ParseError {}

impl fmt::Display for Position {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}:{}", self.line, self.column)
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(known) => {
                let name = known.name;
                match known.kind {
                    Kind::Function => write!(formatter, "the function {name} isn't"),
                    Kind::Aggregation => write!(formatter, "the aggregation {name} isn't"),
                    Kind::Operator => write!(formatter, "the operator {name} isn't"),
                    Kind::Modifier => write!(formatter, "the modifier {name} isn't"),
                    Kind::Form => write!(formatter, "{name} aren't"),
                }?;
                write!(formatter, " supported by Nova. See {DOCUMENTATION}")
            }
            Self::Invalid(message) | Self::TooLarge(message) => formatter.write_str(message),
        }
    }
}

impl Position {
    /// The line and column of a byte in `text`.
    pub(crate) fn of(text: &str, offset: usize) -> Self {
        let before = &text[..offset];
        let line_start = before.rfind('\n').map_or(0, |end| end + 1);
        Self {
            line: before.matches('\n').count() + 1,
            column: before[line_start..].chars().count() + 1,
        }
    }
}

/// Quotes a part of the query for an error, on one line and not longer than is useful.
pub fn quote(text: &str) -> String {
    match text.char_indices().nth(MAX_SHOWN) {
        Some((end, _)) => format!("{:?}…", &text[..end]),
        None => format!("{text:?}"),
    }
}
