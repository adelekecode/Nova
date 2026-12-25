//! Commands for values that are kept for each period, and the text that lists what is kept.

use std::fmt::Write;

use nova_query::Function;
use nova_types::{Retention, Selector};
use thiserror::Error;

use crate::{ParseError, mistakes::forms, next_word, split_words, words};

/// The functions that a rollup can have, in the order in which they are listed.
const FUNCTIONS: [(Function, &str); 4] = [
    (Function::Min, "MIN"),
    (Function::Max, "MAX"),
    (Function::Sum, "SUM"),
    (Function::Count, "COUNT"),
];
/// The functions that a rollup can have in a list, which has those of rules that `TS.CREATERULE` made too.
const LISTED: [(Function, &str); 5] = [
    FUNCTIONS[0],
    FUNCTIONS[1],
    FUNCTIONS[2],
    FUNCTIONS[3],
    (Function::Avg, "AVG"),
];
/// How many words describe a rollup in the answer.
const WORDS: usize = 8;

/// A parsed `ROLLUP` command.
#[derive(Clone, Debug, PartialEq)]
pub enum RollupCommand {
    /// Show every rollup and how far it is.
    List,
    /// Add a rollup, or change how long the values of one are kept.
    Set {
        /// What to keep.
        definition: RollupDefinition,
        /// The name, if it isn't the usual one for this metric and width.
        name: Option<String>,
    },
    /// Stop to calculate the values of a rollup. Those that exist stay.
    Remove {
        /// Its name.
        name: String,
    },
}

/// Which values are kept for each period, and of which series.
#[derive(Clone, Debug, PartialEq)]
pub struct RollupDefinition {
    /// Which series have values.
    pub selector: Selector,
    /// The length of a period. It is never [`Retention::FOREVER`].
    pub width: Retention,
    /// The functions, each once, and in the order `MIN`, `MAX`, `SUM`, `COUNT`.
    pub functions: Vec<Function>,
    /// How long the values are kept.
    pub limit: Retention,
}

/// Parses everything after the command's name:
///
/// ```text
/// [SET <selector> EVERY <width> [OF <function>,...] [KEEP <limit>] [AS <name>] | REMOVE <name>]
/// ```
pub(crate) fn parse(arguments: &str) -> Result<RollupCommand, ParseError> {
    let Some((action, arguments)) = next_word(arguments)? else {
        return Ok(RollupCommand::List);
    };
    if action.eq_ignore_ascii_case("SET") {
        parse_set(&split_words(arguments)?)
    } else if action.eq_ignore_ascii_case("REMOVE") {
        let [name] = words(arguments, forms::ROLLUP_REMOVE)?;
        Ok(RollupCommand::Remove {
            name: name.to_owned(),
        })
    } else {
        Err(ParseError::UnknownCommand(Some(forms::ROLLUP)))
    }
}

fn parse_set(words: &[&str]) -> Result<RollupCommand, ParseError> {
    let wrong_arity = || ParseError::WrongArity(forms::ROLLUP_SET);
    let (selector, options) = words.split_first().ok_or_else(wrong_arity)?;
    let selector = Selector::from_client(selector)?;
    let (options, rest) = options.as_chunks::<2>();
    if !rest.is_empty() {
        return Err(wrong_arity());
    }
    let (mut width, mut functions, mut limit, mut name) = (None, None, None, None);
    for [keyword, value] in options {
        let is_repeated = match keyword.to_ascii_uppercase().as_str() {
            "EVERY" => width.replace(parse_width(value)?).is_some(),
            "OF" => functions.replace(parse_functions(value)?).is_some(),
            "KEEP" => {
                let parsed = value.parse().map_err(ParseError::InvalidRetention)?;
                limit.replace(parsed).is_some()
            }
            "AS" => name.replace((*value).to_owned()).is_some(),
            _ => return Err(wrong_arity()),
        };
        if is_repeated {
            return Err(wrong_arity());
        }
    }
    Ok(RollupCommand::Set {
        definition: RollupDefinition {
            selector,
            width: width.ok_or_else(wrong_arity)?,
            functions: functions.unwrap_or_else(|| FUNCTIONS.map(|(function, _)| function).into()),
            limit: limit.unwrap_or(Retention::FOREVER),
        },
        name,
    })
}

fn parse_width(text: &str) -> Result<Retention, ParseError> {
    let width = text.parse().ok();
    width
        .filter(|width| *width != Retention::FOREVER)
        .ok_or(ParseError::InvalidRollup(
            "the width after EVERY must be a whole number and one of the units s, m, h, d, w, such as 1m or 1h",
        ))
}

fn parse_functions(text: &str) -> Result<Vec<Function>, ParseError> {
    functions_among(text, &FUNCTIONS).ok_or(ParseError::InvalidRollup(
        "the functions after OF can be MIN, MAX, SUM, and COUNT, with commas between them. An average is the sum \
         divided by the count",
    ))
}

/// Parses functions with commas between them, which must all be known.
fn functions_among(text: &str, known: &[(Function, &str)]) -> Option<Vec<Function>> {
    let names: Vec<_> = text.split(',').collect();
    let is_known = |name: &&str| {
        known
            .iter()
            .any(|(_, known)| name.eq_ignore_ascii_case(known))
    };
    if !names.iter().all(is_known) {
        return None;
    }
    let is_named = |function: &str| names.iter().any(|name| name.eq_ignore_ascii_case(function));
    let functions = known.iter().filter(|(_, name)| is_named(name));
    Some(functions.map(|(function, _)| *function).collect())
}

/// A rollup and how far it is.
#[derive(Clone, Debug, PartialEq)]
pub struct ListedRollup {
    /// What the metric of each value starts with.
    pub name: String,
    /// What it keeps.
    pub definition: RollupDefinition,
    /// Every point that arrived before this time is in the rollup, in Unix milliseconds. Not set while a new rollup
    /// catches up.
    pub complete: Option<i64>,
    /// Values of periods that start before this time can't change anymore. Not set if all of them can.
    pub frozen: Option<i64>,
    /// How many files have points that aren't in the rollup, or may have some. Not shown to a user that may only use
    /// some metrics, since the files have the points of all series.
    pub waiting_segments: Option<u64>,
}

/// The text is not a list of rollups.
#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
#[error("malformed list of rollups")]
pub struct MalformedRollupList;

/// Formats as `ROLLUPS <count>`, followed by `<name> <selector> <width> <functions> <limit> <complete> <frozen>
/// <waiting>` for each. A time that isn't set is a hyphen.
#[must_use]
pub fn write_rollup_list(rollups: &[ListedRollup]) -> String {
    let mut text = format!("ROLLUPS {}", rollups.len());
    for rollup in rollups {
        let ListedRollup {
            name,
            definition:
                RollupDefinition {
                    selector,
                    width,
                    functions,
                    limit,
                },
            complete,
            frozen,
            waiting_segments,
        } = rollup;
        let time =
            |time: &Option<i64>| time.map_or_else(|| "-".to_owned(), |time| time.to_string());
        let functions = write_functions(functions);
        let (complete, frozen) = (time(complete), time(frozen));
        let waiting_segments =
            waiting_segments.map_or_else(|| "-".to_owned(), |count| count.to_string());
        write!(
            text,
            " {name} {selector} {width} {functions} {limit} {complete} {frozen} {waiting_segments}"
        )
        .expect("writing to a string never fails");
    }
    text
}

/// Writes functions of a rollup as they are after `OF`.
#[must_use]
pub fn write_functions(functions: &[Function]) -> String {
    let known = LISTED.iter();
    let names = known.filter(|(function, _)| functions.contains(function));
    names.map(|(_, name)| *name).collect::<Vec<_>>().join(",")
}

/// Parses what [`write_rollup_list`] wrote. Later versions may add words at the end of each rollup, which are ignored.
///
/// # Errors
///
/// Returns an error if the text has another form.
pub fn parse_rollup_list(text: &str) -> Result<Vec<ListedRollup>, MalformedRollupList> {
    let words = split_words(text).map_err(|_| MalformedRollupList)?;
    let ["ROLLUPS", count, words @ ..] = &words[..] else {
        return Err(MalformedRollupList);
    };
    let count: usize = count.parse().map_err(|_| MalformedRollupList)?;
    if count == 0 && words.is_empty() {
        return Ok(Vec::new());
    }
    let size = words.len().checked_div(count).unwrap_or(0);
    if size < WORDS || size.checked_mul(count) != Some(words.len()) {
        return Err(MalformedRollupList);
    }
    let rollups = words.chunks(size).map(parse_listed);
    rollups.collect::<Option<_>>().ok_or(MalformedRollupList)
}

fn parse_listed(words: &[&str]) -> Option<ListedRollup> {
    let [
        name,
        selector,
        width,
        functions,
        limit,
        complete,
        frozen,
        waiting,
        ..,
    ] = words
    else {
        return None;
    };
    let time = |word: &str| match word {
        "-" => Some(None),
        word => word.parse().ok().map(Some),
    };
    Some(ListedRollup {
        name: (*name).to_owned(),
        definition: RollupDefinition {
            selector: selector.parse().ok()?,
            width: parse_width(width).ok()?,
            functions: functions_among(functions, &LISTED)?,
            limit: limit.parse().ok()?,
        },
        complete: time(complete)?,
        frozen: time(frozen)?,
        waiting_segments: match *waiting {
            "-" => None,
            count => Some(count.parse().ok()?),
        },
    })
}

#[cfg(test)]
mod tests {
    use nova_query::Function;
    use nova_types::Retention;

    use super::{
        ListedRollup, RollupCommand, RollupDefinition, parse_rollup_list, write_rollup_list,
    };
    use crate::{Command, parse};

    fn definition(text: &str) -> (RollupDefinition, Option<String>) {
        match parse(text) {
            Ok(Command::Rollup(RollupCommand::Set { definition, name })) => (definition, name),
            other => panic!("{text}: {other:?}"),
        }
    }

    #[test]
    fn options_can_be_left_out_and_in_any_order() {
        let (all, name) = definition("rollup set cpu every 1m");
        let functions = [Function::Min, Function::Max, Function::Sum, Function::Count];
        assert_eq!(all.functions, functions);
        assert_eq!(all.width, Retention::from_millis(60_000));
        assert_eq!((all.limit, name), (Retention::FOREVER, None));

        let expected =
            definition(r#"ROLLUP SET cpu{a="b c"} EVERY 1h OF MAX,COUNT KEEP 30d AS hourly"#);
        assert_eq!(expected.0.functions, [Function::Max, Function::Count]);
        assert_eq!(expected.0.limit, "30d".parse().unwrap());
        assert_eq!(expected.1.as_deref(), Some("hourly"));
        let other = r#"ROLLUP SET cpu{a="b c"} AS hourly KEEP 30d of count,max,count EVERY 60m"#;
        assert_eq!(definition(other), expected);
    }

    #[test]
    fn mistakes_have_their_own_codes() {
        for (command, code) in [
            ("ROLLUP SET", "WRONG_ARITY"),
            ("ROLLUP SET cpu", "WRONG_ARITY"),
            ("ROLLUP SET cpu 1m", "WRONG_ARITY"),
            ("ROLLUP SET cpu KEEP 1d", "WRONG_ARITY"),
            ("ROLLUP SET cpu EVERY", "WRONG_ARITY"),
            ("ROLLUP SET cpu EVERY 1m EVERY 1h", "WRONG_ARITY"),
            ("ROLLUP SET cpu EVERY 1m NAMED a", "WRONG_ARITY"),
            ("ROLLUP SET cpu EVERY 60000", "INVALID_ROLLUP"),
            ("ROLLUP SET cpu EVERY forever", "INVALID_ROLLUP"),
            ("ROLLUP SET cpu EVERY 1m OF AVG", "INVALID_ROLLUP"),
            ("ROLLUP SET cpu EVERY 1m OF MIN,", "INVALID_ROLLUP"),
            ("ROLLUP SET cpu EVERY 1m KEEP 0d", "INVALID_RETENTION"),
            ("ROLLUP SET bad/name EVERY 1m", "INVALID_METRIC"),
            ("ROLLUP SET cpu{a=1} EVERY 1m", "INVALID_MATCHER"),
            ("ROLLUP REMOVE", "WRONG_ARITY"),
            ("ROLLUP REMOVE a b", "WRONG_ARITY"),
            ("ROLLUP cpu:1m", "UNKNOWN_COMMAND"),
        ] {
            assert_eq!(parse(command).unwrap_err().code(), code, "{command}");
        }
    }

    #[test]
    fn lists_can_have_more_words_later() {
        let listed = |name: &str, complete| ListedRollup {
            name: name.to_owned(),
            definition: definition(r#"ROLLUP SET cpu{a="b c"} EVERY 1m OF SUM KEEP 1y"#).0,
            complete,
            frozen: Some(-5),
            waiting_segments: Some(3),
        };
        let list = [listed("cpu:1m", Some(7)), listed("b", None)];
        let text = write_rollup_list(&list);
        let expected =
            r#"ROLLUPS 2 cpu:1m cpu{a="b c"} 1m SUM 365d 7 -5 3 b cpu{a="b c"} 1m SUM 365d - -5 3"#;
        assert_eq!(text, expected);
        assert_eq!(parse_rollup_list(&text).unwrap(), list);
        let longer = text.replace(" -5 3", " -5 3 new");
        assert_eq!(parse_rollup_list(&longer).unwrap(), list);
        assert_eq!(parse_rollup_list("ROLLUPS 0").unwrap(), []);
        // A rule that `TS.CREATERULE` made can keep the average.
        let average = parse_rollup_list("ROLLUPS 1 b a 1m AVG forever - - 0").unwrap();
        assert_eq!(average[0].definition.functions, [Function::Avg]);
        for text in [
            "",
            "ROLLUPS",
            "ROLLUPS 0 a",
            "ROLLUPS 1",
            "ROLLUPS x",
            "ROLLUPS 2 a cpu 1m SUM 1d - - 0",
            "ROLLUPS 1 a cpu 1m SUM 1d - -",
            "ROLLUPS 1 a cpu 1m TWA 1d - - 0",
            "ROLLUPS 1 a cpu 1m SUM 1d x - 0",
            "ROLLUPS 18446744073709551615 a",
        ] {
            assert!(parse_rollup_list(text).is_err(), "{text}");
        }
    }
}
