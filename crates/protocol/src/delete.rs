//! The command that deletes points.

use nova_types::{Selector, SeriesKey};

use crate::{
    ParseError,
    mistakes::{Number, forms},
    number, split_words,
};

/// A parsed `DELETE` command.
#[derive(Clone, Debug, PartialEq)]
pub struct DeleteCommand {
    /// Whose points to delete.
    pub target: DeleteTarget,
    /// Inclusive lower bound.
    pub start: i64,
    /// Inclusive upper bound.
    pub end: i64,
}

/// Whose points to delete.
#[derive(Clone, Debug, PartialEq)]
pub enum DeleteTarget {
    /// Exactly one series.
    Series(SeriesKey),
    /// Every series that satisfies a selector.
    Matching(Selector),
}

/// Parses `[MATCHING] <series or selector> <start> <end>`, or `ALL` in place of both times.
///
/// Without a range, nothing is deleted. The first word is never taken for a metric that is called `MATCHING`, since
/// the two would delete very different things.
pub(crate) fn parse(arguments: &str) -> Result<DeleteCommand, ParseError> {
    let words = split_words(arguments)?;
    let (is_matching, words) = match &words[..] {
        [first, rest @ ..] if first.eq_ignore_ascii_case("MATCHING") => (true, rest),
        words => (false, words),
    };
    let (target, start, end) = match words {
        [target, all] if all.eq_ignore_ascii_case("ALL") => (target, i64::MIN, i64::MAX),
        [target, start, end] => (
            target,
            number(start, Number::Timestamp)?,
            number(end, Number::Timestamp)?,
        ),
        _ => return Err(ParseError::WrongArity(forms::DELETE)),
    };
    Ok(DeleteCommand {
        target: if is_matching {
            DeleteTarget::Matching(Selector::from_client(target)?)
        } else {
            DeleteTarget::Series(target.parse()?)
        },
        start,
        end,
    })
}

#[cfg(test)]
mod tests {
    use super::{DeleteCommand, DeleteTarget};
    use crate::{Command, ParseError, parse};

    fn delete(command: &str) -> Result<DeleteCommand, ParseError> {
        parse(command).map(|command| match command {
            Command::Delete(command) => command,
            other => panic!("not a deletion: {other:?}"),
        })
    }

    #[test]
    fn one_series_or_many_in_a_range_or_all_of_it() {
        let everything = (i64::MIN, i64::MAX);
        for (command, is_matching, target, range) in [
            ("DELETE cpu 1 2", false, "cpu", (1, 2)),
            ("delete cpu -5 -5", false, "cpu", (-5, -5)),
            ("DELETE cpu all", false, "cpu", everything),
            (
                r#"DELETE cpu{a="b c"} ALL"#,
                false,
                r#"cpu{a="b c"}"#,
                everything,
            ),
            ("DELETE MATCHING cpu 1 2", true, "cpu", (1, 2)),
            ("DELETE matching cpu ALL", true, "cpu", everything),
            (
                r#"DELETE MATCHING cpu{a=~"b",!c} ALL"#,
                true,
                r#"cpu{a=~"b",!c}"#,
                everything,
            ),
            // Metrics with the names of keywords.
            ("DELETE all ALL", false, "all", everything),
            ("DELETE MATCHING MATCHING ALL", true, "MATCHING", everything),
        ] {
            let found = delete(command).unwrap();
            let text = match &found.target {
                DeleteTarget::Series(series) if !is_matching => series.to_string(),
                DeleteTarget::Matching(selector) if is_matching => selector.to_string(),
                target => panic!("{command}: {target:?}"),
            };
            assert_eq!(
                (text.as_str(), (found.start, found.end)),
                (target, range),
                "{command}"
            );
        }
    }

    #[test]
    fn nothing_is_guessed() {
        for (command, code) in [
            ("DELETE", "WRONG_ARITY"),
            ("DELETE cpu", "WRONG_ARITY"),
            ("DELETE cpu 1", "WRONG_ARITY"),
            ("DELETE cpu 1 2 3", "WRONG_ARITY"),
            ("DELETE cpu ALL 1", "INVALID_NUMBER"),
            ("DELETE cpu 1 ALL", "INVALID_NUMBER"),
            ("DELETE cpu 1.5 2", "INVALID_NUMBER"),
            ("DELETE ALL", "WRONG_ARITY"),
            ("DELETE MATCHING", "WRONG_ARITY"),
            ("DELETE MATCHING cpu", "WRONG_ARITY"),
            ("DELETE MATCHING ALL", "WRONG_ARITY"),
            // Not a metric that is called `MATCHING`.
            ("DELETE MATCHING 1 2", "WRONG_ARITY"),
            // Conditions need the keyword.
            (r#"DELETE cpu{a=~"b"} ALL"#, "INVALID_LABELS"),
            ("DELETE cpu{!a} ALL", "INVALID_LABELS"),
            (r#"DELETE MATCHING cpu{a="b" ALL"#, "INVALID_LABELS"),
            (r#"DELETE MATCHING cpu{a~"b"} ALL"#, "INVALID_MATCHER"),
        ] {
            assert_eq!(delete(command).unwrap_err().code(), code, "{command}");
        }
    }
}
