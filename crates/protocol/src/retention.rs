//! Commands that set how long points are kept, and the text that lists it.

use std::fmt::Write;

use nova_types::{Retention, Selector};
use thiserror::Error;

use crate::{ParseError, mistakes::forms, next_word, split_words, words};

/// A parsed `RETENTION` command.
#[derive(Clone, Debug, PartialEq)]
pub enum RetentionCommand {
    /// Show the limit of the database and every rule.
    List,
    /// Add or change the rule for the series that match a selector.
    Set {
        /// Which series the rule is for.
        selector: Selector,
        /// How long to keep their points.
        retention: Retention,
    },
    /// Remove the rule with these conditions.
    Remove {
        /// The conditions of the rule.
        selector: Selector,
    },
}

pub(crate) fn parse(arguments: &str) -> Result<RetentionCommand, ParseError> {
    let Some((name, arguments)) = next_word(arguments)? else {
        return Ok(RetentionCommand::List);
    };
    if name.eq_ignore_ascii_case("SET") {
        let [selector, retention] = words(arguments, forms::RETENTION_SET)?;
        Ok(RetentionCommand::Set {
            selector: Selector::from_client(selector)?,
            retention: retention.parse().map_err(ParseError::InvalidRetention)?,
        })
    } else if name.eq_ignore_ascii_case("REMOVE") {
        let [selector] = words(arguments, forms::RETENTION_REMOVE)?;
        Ok(RetentionCommand::Remove {
            selector: Selector::from_client(selector)?,
        })
    } else {
        Err(ParseError::UnknownCommand(Some(forms::RETENTION)))
    }
}

/// How long a database keeps points: the answer to [`RetentionCommand::List`].
#[derive(Clone, Debug, PartialEq)]
pub struct RetentionList {
    /// The limit for series that no rule matches.
    pub default: Retention,
    /// The rules.
    pub rules: Vec<(Selector, Retention)>,
}

/// The text is not a list of limits.
#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
#[error("malformed list of retention rules")]
pub struct MalformedRetentionList;

/// Formats as `RETENTION <default> <count>`, followed by the selector and limit of each rule.
#[must_use]
pub fn write_retention_list(list: &RetentionList) -> String {
    let mut text = format!("RETENTION {} {}", list.default, list.rules.len());
    for (selector, retention) in &list.rules {
        write!(text, " {selector} {retention}").expect("writing to a string never fails");
    }
    text
}

/// Parses what [`write_retention_list`] wrote.
///
/// # Errors
///
/// Returns an error if the text has another form.
pub fn parse_retention_list(text: &str) -> Result<RetentionList, MalformedRetentionList> {
    let words = split_words(text).map_err(|_| MalformedRetentionList)?;
    let ["RETENTION", default, count, rules @ ..] = &words[..] else {
        return Err(MalformedRetentionList);
    };
    let (rules, rest) = rules.as_chunks::<2>();
    if !rest.is_empty() || *count != rules.len().to_string() {
        return Err(MalformedRetentionList);
    }
    let rules = rules.iter().map(|[selector, retention]| {
        let selector = selector.parse().map_err(|_| MalformedRetentionList)?;
        let retention = retention.parse().map_err(|_| MalformedRetentionList)?;
        Ok((selector, retention))
    });
    Ok(RetentionList {
        default: default.parse().map_err(|_| MalformedRetentionList)?,
        rules: rules.collect::<Result<_, _>>()?,
    })
}

#[cfg(test)]
mod tests {
    use super::parse_retention_list;
    use crate::parse;

    #[test]
    fn mistakes_have_their_own_codes() {
        for (command, code) in [
            ("RETENTION SET cpu", "WRONG_ARITY"),
            ("RETENTION SET cpu 1 d", "WRONG_ARITY"),
            ("RETENTION REMOVE", "WRONG_ARITY"),
            ("RETENTION SET cpu 0d", "INVALID_RETENTION"),
            ("RETENTION SET cpu 30", "INVALID_RETENTION"),
            ("RETENTION SET bad/name 1d", "INVALID_METRIC"),
            ("RETENTION SET cpu{a=1} 1d", "INVALID_MATCHER"),
            ("RETENTION cpu 1d", "UNKNOWN_COMMAND"),
        ] {
            assert_eq!(parse(command).unwrap_err().code(), code, "{command}");
        }
    }

    #[test]
    fn malformed_lists_are_refused() {
        for text in [
            "",
            "RETENTION",
            "RETENTION 1d",
            "RETENTION 1d 1",
            "RETENTION 1d 1 cpu",
            "RETENTION 1d 2 cpu 1d",
            "RETENTION 0d 0",
            "RETENTION 1d 1 cpu 0d",
            "RETENTION 1d 1 cpu{ 1d",
            "RETENTION 1d 1 bad/name 1d",
        ] {
            assert!(parse_retention_list(text).is_err(), "{text}");
        }
    }
}
