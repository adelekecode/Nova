//! The `TOP` and `MEMORY` commands, which show what makes a database large.

use std::{fmt::Write, num::NonZeroUsize};

use nova_types::{Counted, InvalidSelector, InvalidSeries, NameKind, Selector, unquote};
use thiserror::Error;

use crate::{
    ParseError,
    mistakes::{Number, forms},
    number, split_words, write_name,
};

/// A parsed `TOP` command.
#[derive(Clone, Debug, PartialEq)]
pub struct TopCommand {
    /// Which names to compare.
    pub kind: NameKind,
    /// How many names to return at most. The server decides if there is no number.
    pub limit: Option<NonZeroUsize>,
}

/// Parses everything after the name of the `TOP` command:
///
/// ```text
/// METRICS | LABELS | VALUES <label> [LIMIT <count>]
/// ```
pub fn parse_top(arguments: &str) -> Result<TopCommand, ParseError> {
    let words = split_words(arguments)?;
    let (what, mut rest) = words
        .split_first()
        .ok_or(ParseError::WrongArity(forms::TOP))?;
    let kind = match what.to_ascii_uppercase().as_str() {
        "METRICS" => NameKind::Metric,
        "LABELS" => NameKind::Label,
        "VALUES" => {
            let (label, after) = rest
                .split_first()
                .ok_or(ParseError::WrongArity(forms::TOP))?;
            rest = after;
            NameKind::ValueOf(unquote(label).ok_or(ParseError::InvalidName)?)
        }
        _ => return Err(ParseError::UnknownCommand(Some(forms::TOP))),
    };
    let limit = match rest {
        [] => None,
        [keyword, count] if keyword.eq_ignore_ascii_case("LIMIT") => {
            Some(number(count, Number::Limit)?)
        }
        _ => return Err(ParseError::WrongArity(forms::TOP)),
    };
    Ok(TopCommand { kind, limit })
}

/// Parses everything after the name of the `MEMORY` command, which is a selector or nothing.
pub fn parse_memory(arguments: &str) -> Result<Option<Selector>, ParseError> {
    let words = split_words(arguments).map_err(|error| match error {
        // Braces that don't close hold conditions here, not labels.
        ParseError::InvalidLabels(InvalidSeries::Syntax) => InvalidSelector::Syntax.into(),
        error => error,
    })?;
    match words[..] {
        [] => Ok(None),
        [selector] => Ok(Some(Selector::from_client(selector)?)),
        _ => Err(ParseError::WrongArity(forms::MEMORY)),
    }
}

/// Formats the answer to a [`TopCommand`]: `TOP <count>`, followed by each name with its number of series.
/// Labels also have their number of values after that.
///
/// Names are written as in a list.
#[must_use]
pub fn write_top(kind: &NameKind, names: &[Counted]) -> String {
    let mut text = format!("TOP {}", names.len());
    for Counted {
        name,
        series,
        values,
    } in names
    {
        // Writing to a string cannot fail.
        let _ = write!(text, " {} {series}", write_name(name));
        if *kind == NameKind::Label {
            let _ = write!(text, " {values}");
        }
    }
    text
}

/// The text is not an answer to a [`TopCommand`].
#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
#[error("malformed ranking")]
pub struct MalformedTop;

/// Parses what [`write_top`] wrote, and returns each name with its one or two numbers.
///
/// # Errors
///
/// Returns an error if the text has another form.
pub fn parse_top_answer(text: &str) -> Result<Vec<(String, Vec<usize>)>, MalformedTop> {
    let words = split_words(text).map_err(|_| MalformedTop)?;
    let ["TOP", count, names @ ..] = &words[..] else {
        return Err(MalformedTop);
    };
    let count: usize = count.parse().map_err(|_| MalformedTop)?;
    if count == 0 && names.is_empty() {
        return Ok(Vec::new());
    }
    let width = names.len().checked_div(count).unwrap_or(0);
    if !matches!(width, 2 | 3) || names.len() != count * width {
        return Err(MalformedTop);
    }
    let names = names.chunks(width).map(|words| {
        let numbers = words[1..].iter().map(|word| word.parse().ok());
        Some((unquote(words[0])?, numbers.collect::<Option<_>>()?))
    });
    names.collect::<Option<_>>().ok_or(MalformedTop)
}

#[cfg(test)]
mod tests {
    use nova_types::{Counted, NameKind};

    use super::{MalformedTop, parse_top_answer, write_top};
    use crate::parse;

    #[test]
    fn mistakes_have_their_own_codes() {
        for (command, code) in [
            ("TOP", "WRONG_ARITY"),
            ("TOP SERIES", "UNKNOWN_COMMAND"),
            ("TOP METRICS cpu", "WRONG_ARITY"),
            ("TOP METRICS LIMIT", "WRONG_ARITY"),
            ("TOP METRICS LIMIT 0", "INVALID_NUMBER"),
            ("TOP VALUES", "WRONG_ARITY"),
            (r#"TOP VALUES "a"#, "INVALID_NAME"),
            ("MEMORY cpu mem", "WRONG_ARITY"),
            ("MEMORY bad/name", "INVALID_METRIC"),
            ("MEMORY cpu{", "INVALID_MATCHER"),
        ] {
            assert_eq!(parse(command).unwrap_err().code(), code, "{command}");
        }
    }

    #[test]
    fn answers_can_be_read() {
        let name = |name: &str, series, values| Counted {
            name: name.to_owned(),
            series,
            values,
        };
        let names = [name("a b", 12, 3), name("2", 1, 1)];
        let labels = write_top(&NameKind::Label, &names);
        assert_eq!(labels, r#"TOP 2 "a b" 12 3 2 1 1"#);
        let read = parse_top_answer(&labels).unwrap();
        assert_eq!(read[0], ("a b".to_owned(), vec![12, 3]));
        let metrics = write_top(&NameKind::Metric, &names);
        assert_eq!(metrics, r#"TOP 2 "a b" 12 2 1"#);
        assert_eq!(
            parse_top_answer(&metrics).unwrap()[1],
            ("2".to_owned(), vec![1])
        );
        assert_eq!(parse_top_answer("TOP 0"), Ok(Vec::new()));
        for text in [
            "",
            "TOP",
            "TOP 1",
            "TOP 0 a 1",
            "TOP 1 a",
            "TOP 2 a 1 b",
            "TOP 1 a b",
            "TOP x",
        ] {
            assert_eq!(parse_top_answer(text), Err(MalformedTop), "{text}");
        }
    }
}
