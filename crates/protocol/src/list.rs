//! The `LIST` command and its response.

use std::{borrow::Cow, num::NonZeroUsize};

use nova_types::{InvalidSelector, InvalidSeries, Listed, Selector, SeriesKey, quote, unquote};
use thiserror::Error;

use crate::{
    ParseError,
    mistakes::{Number, forms},
    number, split_words,
};

/// A parsed `LIST` command.
#[derive(Clone, Debug, PartialEq)]
pub struct ListCommand {
    /// What to list.
    pub listed: Listed,
    /// The list starts after this name, which doesn't have to exist.
    pub after: Option<String>,
    /// How many names to return at most. The server decides if there is no number.
    pub limit: Option<NonZeroUsize>,
}

/// Parses everything after the command's name:
///
/// ```text
/// METRICS | LABELS [<selector>] | VALUES <label> [<selector>] | SERIES <selector>
///     [AFTER <name>] [LIMIT <count>]
/// ```
pub fn parse(arguments: &str) -> Result<ListCommand, ParseError> {
    let words = split_words(arguments).map_err(|error| match error {
        // Braces that don't close hold conditions here, not labels.
        ParseError::InvalidLabels(InvalidSeries::Syntax) => InvalidSelector::Syntax.into(),
        error => error,
    })?;
    let (what, mut rest) = words
        .split_first()
        .ok_or(ParseError::WrongArity(forms::LIST))?;
    let listed = match what.to_ascii_uppercase().as_str() {
        "METRICS" => Listed::Metrics,
        "LABELS" => Listed::Labels(optional_selector(&mut rest)?),
        "VALUES" => {
            let (label, after) = rest
                .split_first()
                .ok_or(ParseError::WrongArity(forms::LIST))?;
            rest = after;
            Listed::Values {
                label: unquote(label).ok_or(ParseError::InvalidName)?,
                selector: optional_selector(&mut rest)?,
            }
        }
        "SERIES" => {
            let (selector, after) = rest
                .split_first()
                .ok_or(ParseError::WrongArity(forms::LIST))?;
            rest = after;
            Listed::Series(Selector::from_client(selector)?)
        }
        _ => return Err(ParseError::UnknownCommand(Some(forms::LIST))),
    };

    let mut after = None;
    if let [keyword, name, others @ ..] = rest
        && keyword.eq_ignore_ascii_case("AFTER")
    {
        after = Some(if matches!(listed, Listed::Series(_)) {
            // Labels can be in any order, but the list is in the order of the text.
            name.parse::<SeriesKey>()?.to_string()
        } else {
            unquote(name).ok_or(ParseError::InvalidName)?
        });
        rest = others;
    }
    let mut limit = None;
    if let [keyword, count, others @ ..] = rest
        && keyword.eq_ignore_ascii_case("LIMIT")
    {
        limit = Some(number(count, Number::Limit)?);
        rest = others;
    }
    if !rest.is_empty() {
        return Err(ParseError::WrongArity(forms::LIST));
    }
    Ok(ListCommand {
        listed,
        after,
        limit,
    })
}

/// Takes the next word as a selector, unless it is one of the options. A metric with such a name has to be
/// written with braces, such as `limit{}`.
fn optional_selector(words: &mut &[&str]) -> Result<Option<Selector>, ParseError> {
    let Some((word, rest)) = words.split_first() else {
        return Ok(None);
    };
    if word.eq_ignore_ascii_case("AFTER") || word.eq_ignore_ascii_case("LIMIT") {
        return Ok(None);
    }
    *words = rest;
    Ok(Some(Selector::from_client(word)?))
}

/// The answer to a [`ListCommand`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NameList {
    /// What was listed, in ascending order. Series are written as in every other command.
    pub names: Vec<String>,
    /// Whether there are more after these.
    pub has_more: bool,
}

/// The text is not an answer to a [`ListCommand`].
#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
#[error("malformed list")]
pub struct MalformedList;

/// Formats as `LIST <count> MORE` or `LIST <count> END`, followed by the names.
///
/// Words are separated by single spaces. Names are in quotes if they have any character that can't be in the
/// name of a metric. Series can have spaces and quotes, but only between braces.
#[must_use]
pub fn write_list(list: &NameList) -> String {
    let state = if list.has_more { "MORE" } else { "END" };
    let mut text = format!("LIST {} {state}", list.names.len());
    for name in &list.names {
        text.push(' ');
        text.push_str(&write_name(name));
    }
    text
}

/// Writes a name or series as it is in a list, and as a [`ListCommand`] expects it.
#[must_use]
pub fn write_name(name: &str) -> Cow<'_, str> {
    if is_series(name) {
        Cow::Borrowed(name)
    } else {
        quote(name)
    }
}

/// Returns whether text is one word as it is, because it names a series with labels.
fn is_series(text: &str) -> bool {
    text.contains('{')
        && text
            .parse()
            .is_ok_and(|key: SeriesKey| key.to_string() == text)
}

/// Parses what [`write_list`] wrote.
///
/// # Errors
///
/// Returns an error if the text has another form.
pub fn parse_list(text: &str) -> Result<NameList, MalformedList> {
    let words = split_words(text).map_err(|_| MalformedList)?;
    let ["LIST", count, state @ ("MORE" | "END"), names @ ..] = &words[..] else {
        return Err(MalformedList);
    };
    if *count != names.len().to_string() {
        return Err(MalformedList);
    }
    let names = names.iter().map(|name| unquote(name));
    Ok(NameList {
        names: names.collect::<Option<_>>().ok_or(MalformedList)?,
        has_more: *state == "MORE",
    })
}

#[cfg(test)]
mod tests {
    use nova_types::Listed;

    use super::{NameList, parse_list, write_list};
    use crate::{Command, parse};

    fn read(command: &str) -> (String, Option<String>, Option<usize>) {
        let Ok(Command::List(list)) = parse(command) else {
            panic!("{command}: {:?}", parse(command));
        };
        let limit = list.limit.map(std::num::NonZeroUsize::get);
        (format!("{:?}", list.listed), list.after, limit)
    }

    #[test]
    fn options_can_be_left_out() {
        assert_eq!(read("list metrics"), ("Metrics".to_owned(), None, None));
        assert_eq!(read("LIST LABELS limit 5").0, "Labels(None)");
        assert_eq!(read("LIST LABELS LIMIT 5").2, Some(5));
        assert!(read("LIST LABELS limit{} LIMIT 5").0.contains("\"limit\""));
        assert!(
            read("LIST VALUES limit LIMIT 5")
                .0
                .contains("label: \"limit\"")
        );
        let expected = Listed::Values {
            label: r#"sensor "id""#.to_owned(),
            selector: Some(r#"cpu{a="b c"}"#.parse().unwrap()),
        };
        let (listed, after, limit) =
            read(r#"LIST VALUES "sensor \"id\"" cpu{a="b c"} after "x y" LIMIT 2"#);
        assert_eq!(listed, format!("{expected:?}"));
        assert_eq!((after.as_deref(), limit), (Some("x y"), Some(2)));
        let (_, after, _) = read(r#"LIST SERIES cpu AFTER cpu{b="1", a="2"}"#);
        assert_eq!(after.as_deref(), Some(r#"cpu{a="2",b="1"}"#));
    }

    #[test]
    fn mistakes_have_their_own_codes() {
        for (command, code) in [
            ("LIST", "WRONG_ARITY"),
            ("LIST THINGS", "UNKNOWN_COMMAND"),
            ("LIST METRICS cpu", "WRONG_ARITY"),
            ("LIST METRICS LIMIT", "WRONG_ARITY"),
            ("LIST METRICS LIMIT 1 AFTER a", "WRONG_ARITY"),
            ("LIST METRICS LIMIT 0", "INVALID_NUMBER"),
            ("LIST METRICS LIMIT -1", "INVALID_NUMBER"),
            (r#"LIST METRICS AFTER "a"#, "INVALID_NAME"),
            (r#"LIST VALUES "a"b"#, "INVALID_NAME"),
            ("LIST VALUES", "WRONG_ARITY"),
            ("LIST SERIES", "WRONG_ARITY"),
            ("LIST SERIES bad/name", "INVALID_METRIC"),
            ("LIST SERIES cpu{a=1}", "INVALID_MATCHER"),
            ("LIST SERIES cpu{", "INVALID_MATCHER"),
            ("LIST SERIES cpu AFTER cpu{a=1}", "INVALID_LABELS"),
        ] {
            assert_eq!(parse(command).unwrap_err().code(), code, "{command}");
        }
    }

    #[test]
    fn names_are_quoted_if_they_have_to_be() {
        let list = NameList {
            names: [
                "web-1",
                "a b",
                "\"",
                "{",
                r#"cpu{a="b c"}"#,
                r#"cpu{a="b"} "#,
            ]
            .map(str::to_owned)
            .to_vec(),
            has_more: true,
        };
        let text = write_list(&list);
        assert_eq!(
            text,
            r#"LIST 6 MORE web-1 "a b" "\"" "{" cpu{a="b c"} "cpu{a=\"b\"} ""#
        );
        assert_eq!(parse_list(&text), Ok(list));
        for text in [
            "",
            "LIST",
            "LIST 0",
            "LIST 1 END",
            "LIST 0 END a",
            "LIST 1 END \"a",
            "LIST 0 end",
        ] {
            assert!(parse_list(text).is_err(), "{text}");
        }
    }
}
