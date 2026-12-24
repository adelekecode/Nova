//! What errors say about a command that can't be read, so that a person knows what to type instead.
//!
//! Only the texts are here. Programs recognize an error by [`ParseError::code`](crate::ParseError::code), which
//! doesn't depend on them.

use std::fmt;

/// Most characters of a request that an error repeats.
const SHOWN_CHARACTERS: usize = 64;

/// How each command is written.
pub(crate) mod forms {
    pub const PING: &str = "PING";
    pub const INFO: &str = "INFO";
    pub const AUTH: &str = "AUTH [<user>] <password>";
    pub const HELLO: &str = "HELLO [<version>]";
    pub const WRITE: &str = "WRITE <series> <timestamp-ms> <value>";
    pub const BATCH: &str =
        "BATCH <series> <timestamp-ms> <value> [<series> <timestamp-ms> <value> ...]";
    pub const RANGE: &str = "RANGE <series> <start-ms> <end-ms>";
    pub const QUERY: &str = "QUERY <selector> <start-ms> <end-ms> [<operation>]";
    pub const QUERY_TEXT: &str = "<selector> <start> <end> [<operation>]";
    pub const POINT: &str = "<series> <timestamp-ms> <value>";
    pub const EXPLAIN: &str = "EXPLAIN QUERY <selector> <start-ms> <end-ms> [<operation>]";
    pub const EXPLAIN_ANY: &str = "EXPLAIN QUERY <selector> <start-ms> <end-ms> [<operation>], EXPLAIN DELETE and \
         what follows DELETE, EXPLAIN RETENTION SET <selector> <limit>, EXPLAIN RETENTION REMOVE <selector>, or \
         EXPLAIN MERGE";
    pub const EXPLAIN_MERGE: &str = "EXPLAIN MERGE";
    pub const RETENTION: &str =
        "RETENTION, RETENTION SET <selector> <limit>, or RETENTION REMOVE <selector>";
    pub const RETENTION_SET: &str = "RETENTION SET <selector> <limit>";
    pub const RETENTION_REMOVE: &str = "RETENTION REMOVE <selector>";
    pub const ROLLUP: &str = "ROLLUP, ROLLUP SET <selector> EVERY <width> [OF <function>,...] [KEEP <limit>] \
         [AS <name>], or ROLLUP REMOVE <name>";
    pub const ROLLUP_SET: &str =
        "ROLLUP SET <selector> EVERY <width> [OF <function>,...] [KEEP <limit>] [AS <name>]";
    pub const ROLLUP_REMOVE: &str = "ROLLUP REMOVE <name>";
    pub const DELETE: &str = "DELETE <series> <start-ms> <end-ms>, or DELETE MATCHING <selector> <start-ms> <end-ms>, \
         with ALL in place of both times to delete all points";
    pub const LIST: &str = "LIST METRICS, LIST LABELS [<selector>], LIST VALUES <label> [<selector>], or \
         LIST SERIES <selector>, with optional AFTER <name> and then LIMIT <count>";
    pub const TOP: &str =
        "TOP METRICS, TOP LABELS, or TOP VALUES <label>, with optional LIMIT <count>";
    pub const MEMORY: &str = "MEMORY [<selector>]";
    pub const BACKUP: &str = "BACKUP START [<name>], or BACKUP STATUS";
    pub const BACKUP_START: &str = "BACKUP START [<name>]";
    pub const BACKUP_STATUS: &str = "BACKUP STATUS";
    pub const AUDIT: &str = "AUDIT [<count>]";
}

/// A word that should be a number and isn't one.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InvalidNumber {
    expected: Number,
    /// What was there instead, as it can be shown.
    found: String,
}

/// What a number in a command is for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Number {
    Timestamp,
    Value,
    /// The length of time after `EVERY`.
    Period,
    /// How many points a query returns for each series.
    Count,
    /// How many names a list has.
    Limit,
}

impl InvalidNumber {
    pub(crate) fn new(expected: Number, found: &str) -> Self {
        let found = shown(found);
        Self { expected, found }
    }
}

impl fmt::Display for InvalidNumber {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { expected, found } = self;
        let (name, kind) = match expected {
            Number::Timestamp => ("timestamp", "a whole number of milliseconds since 1970"),
            Number::Value => ("value", "a number"),
            Number::Period => ("period", "a whole number of milliseconds"),
            Number::Count => ("count", "a whole number"),
            Number::Limit => ("limit", "a whole number of at least 1"),
        };
        write!(formatter, "the {name} `{found}` is not {kind}")?;
        // What works in nova-cli doesn't in other programs, because it only sends milliseconds.
        match expected {
            Number::Timestamp if found.starts_with(['+', '-', 'n', 'N']) => {
                formatter.write_str(". Relative times such as now and -1h only work in nova-cli, and in queries over HTTP")
            }
            Number::Period if found.starts_with(|first: char| first.is_ascii_digit()) => {
                formatter.write_str(". Units such as 5m only work in nova-cli, and in queries over HTTP")
            }
            _ => Ok(()),
        }
    }
}

/// Returns the start of a text from a request as an error can show it: not too long, and without characters that
/// would change a terminal or a log.
#[must_use]
pub fn shown(text: &str) -> String {
    let text = text.trim_ascii();
    let mut shown = String::new();
    for character in text.chars().take(SHOWN_CHARACTERS) {
        match character {
            // These would also be escaped, but are harmless and common.
            '"' | '\'' | '\\' => shown.push(character),
            _ => shown.extend(character.escape_debug()),
        }
    }
    if text.chars().nth(SHOWN_CHARACTERS).is_some() {
        shown.push_str("...");
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::{InvalidNumber, Number, shown};
    use crate::parse;

    #[test]
    fn a_wrong_number_is_named() {
        for (expected, found, text) in [
            (
                Number::Timestamp,
                "-1h",
                "the timestamp `-1h` is not a whole number of milliseconds since 1970. Relative times such as now \
                 and -1h only work in nova-cli, and in queries over HTTP",
            ),
            (
                Number::Timestamp,
                "2026-12-14",
                "the timestamp `2026-12-14` is not a whole number of milliseconds since 1970",
            ),
            (Number::Value, "1,5", "the value `1,5` is not a number"),
            (
                Number::Period,
                "5m",
                "the period `5m` is not a whole number of milliseconds. Units such as 5m only work in nova-cli, \
                 and in queries over HTTP",
            ),
            (Number::Count, "x", "the count `x` is not a whole number"),
            (
                Number::Limit,
                "0",
                "the limit `0` is not a whole number of at least 1",
            ),
        ] {
            assert_eq!(InvalidNumber::new(expected, found).to_string(), text);
        }
    }

    #[test]
    fn the_right_form_is_shown() {
        for (line, text) in [
            (
                "WRITE cpu 42.5",
                "wrong number of arguments, expected WRITE <series> <timestamp-ms> <value>",
            ),
            (
                "QUERY cpu",
                "wrong number of arguments, expected QUERY <selector> <start-ms> <end-ms> [<operation>]",
            ),
            (
                "RETENTION SET cpu",
                "wrong number of arguments, expected RETENTION SET <selector> <limit>",
            ),
            (
                "EXPLAIN RANGE cpu 1 2",
                "unknown command, expected EXPLAIN QUERY <selector> <start-ms> <end-ms> [<operation>], EXPLAIN DELETE \
                 and what follows DELETE, EXPLAIN RETENTION SET <selector> <limit>, EXPLAIN RETENTION REMOVE \
                 <selector>, or EXPLAIN MERGE",
            ),
            (
                "GET cpu",
                "unknown command. Nova only stores time series, and docs/COMMANDS.md lists its commands",
            ),
            ("WRITE cpu 1 1,5", "the value `1,5` is not a number"),
        ] {
            assert_eq!(parse(line).unwrap_err().to_string(), text, "{line}");
        }
        // The same form as for the command without EXPLAIN, which is longer.
        let error = parse("EXPLAIN QUERY cpu").unwrap_err().to_string();
        assert!(
            error.ends_with("expected EXPLAIN QUERY <selector> <start-ms> <end-ms> [<operation>]")
        );
    }

    /// Any of these words could be a password.
    #[test]
    fn nothing_of_a_login_is_repeated() {
        for line in [
            "HELLO 3 AUTH default hunter2",
            "AUHT hunter2",
            "hunter2",
            "hunter2 hunter2",
        ] {
            let error = parse(line).unwrap_err();
            assert!(!format!("{error} {error:?}").contains("hunter2"), "{line}");
        }
        let error = crate::parse_auth("AUTH hunter2 hunter2 hunter2").unwrap();
        let error = error.unwrap_err();
        assert!(!format!("{error} {error:?}").contains("hunter2"));
        assert!(
            error
                .to_string()
                .ends_with("expected AUTH [<user>] <password>")
        );
    }

    #[test]
    fn what_is_shown_is_short_and_harmless() {
        assert_eq!(shown(" a\"b' \\ ä "), "a\"b' \\ ä");
        assert_eq!(
            shown("a\n\u{1b}[31m\u{202e}\u{85}"),
            "a\\n\\u{1b}[31m\\u{202e}\\u{85}"
        );
        assert_eq!(shown(&"ä".repeat(64)), "ä".repeat(64));
        assert_eq!(shown(&"ä".repeat(65)), "ä".repeat(64) + "...");
    }
}
