//! Commands from clients that send each word on its own, as those of Redis do.

use crate::{Command, ParseError, next_word, parse};

/// Most characters of an argument in an error.
const SHOWN_CHARACTERS: usize = 64;

/// Parses a command that arrived as a name and arguments, with the same words as in a line.
///
/// A client may split what is between braces or quotes into several arguments, as `cpu{a="b c"}` at its space.
/// But a word can only start where an argument starts. Otherwise, text that a program passes on as the name of a
/// series could add words to the command, such as more points.
///
/// # Errors
///
/// Returns [`ParseError::SeveralWords`] if another word starts within an argument, and otherwise the same errors
/// as [`parse`].
pub fn parse_arguments(arguments: &[&str]) -> Result<Command, ParseError> {
    let line = arguments.join(" ");
    let command = parse(&line);
    // For commands that don't exist, clients have to see just that.
    if command != Err(ParseError::UnknownCommand)
        && let Some(argument) = with_several_words(arguments, &line)
    {
        let shown = argument.trim_ascii().chars().take(SHOWN_CHARACTERS);
        return Err(ParseError::SeveralWords(shown.collect()));
    }
    command
}

/// Returns the first argument in which a word starts after something else. `line` has all arguments, with a space
/// between them.
fn with_several_words<'a>(arguments: &[&'a str], line: &str) -> Option<&'a str> {
    let mut arguments = arguments.iter();
    let mut argument = arguments.next()?;
    // Where the argument starts in the line.
    let mut start = 0;
    let mut rest = line;
    // After an error, there are no more words.
    while let Ok(Some((word, after))) = next_word(rest) {
        let position = line.len() - after.len() - word.len();
        while position > start + argument.len() {
            start += argument.len() + 1;
            argument = arguments.next()?;
        }
        if !line[start..position].trim_ascii().is_empty() {
            return Some(argument);
        }
        rest = after;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::parse_arguments;
    use crate::{ParseError, parse};

    #[test]
    fn braces_and_quotes_can_be_split() {
        for arguments in [
            &["WRITE", "cpu", "1", "2"][..],
            // In one argument, or at any space.
            &["WRITE", r#"cpu{host="a b"}"#, "1", "2"],
            &["WRITE", r#"cpu{host="a"#, r#"b"}"#, "1", "2"],
            &[
                "WRITE",
                r#"cpu{host="a"#,
                "",
                r#"b","#,
                r#"rack="1"}"#,
                "1",
                "2",
            ],
            &["LIST", "VALUES", r#""sensor id""#, "cpu"],
            &["LIST", "VALUES", r#""sensor"#, r#"id""#, "cpu"],
            // Whitespace around a word, or on its own, doesn't start another one.
            &["WRITE", " cpu", "1\n", "\t2 ", "", " "],
        ] {
            let command = parse_arguments(arguments);
            assert!(command.is_ok(), "{arguments:?}: {command:?}");
            assert_eq!(command, parse(&arguments.join(" ")), "{arguments:?}");
        }
    }

    #[test]
    fn an_argument_never_adds_words() {
        for (arguments, expected) in [
            (&["BATCH", "cpu 1 5 mem", "1", "2"][..], "cpu 1 5 mem"),
            (&["BATCH", "cpu", "1", "5\nmem 1 2"], "5\nmem 1 2"),
            (&["WRITE", "cpu 1 2"], "cpu 1 2"),
            (&["WRITE cpu", "1", "2"], "WRITE cpu"),
            (&["RETENTION SET", "cpu", "1d"], "RETENTION SET"),
            (&["QUERY", "cpu 0", "9"], "cpu 0"),
            (&["QUERY", r#"cpu{a="b"} 0"#, "9"], r#"cpu{a="b"} 0"#),
            // The end of one word, and another.
            (&["QUERY", r#"cpu{a="b"#, r#"c"} 0"#, "9"], r#"c"} 0"#),
            // This would otherwise be a wrong number of arguments, which is harder to understand.
            (&["LIST", "VALUES", "sensor id here"], "sensor id here"),
            (&["LIST", "VALUES", r#""a" b"#], r#""a" b"#),
        ] {
            let error = ParseError::SeveralWords(expected.to_owned());
            assert_eq!(parse_arguments(arguments), Err(error), "{arguments:?}");
        }
    }

    #[test]
    fn other_errors_stay_as_they_are() {
        for (arguments, code) in [
            (&[][..], "UNKNOWN_COMMAND"),
            (&[""], "UNKNOWN_COMMAND"),
            (&["SET", "a", "b c"], "UNKNOWN_COMMAND"),
            (&["WRITE", "cpu{", "1", "2"], "INVALID_LABELS"),
            (&["WRITE", "cpu", "", "2"], "WRONG_ARITY"),
            (&["BATCH", "cpu{a", "1 2"], "INVALID_LABELS"),
        ] {
            let error = parse_arguments(arguments).unwrap_err();
            assert_eq!(error.code(), code, "{arguments:?}");
        }
        let long = format!("{} 1 2", "ä".repeat(100_000));
        let error = parse_arguments(&["WRITE", &long]).unwrap_err();
        assert_eq!(error, ParseError::SeveralWords("ä".repeat(64)));
    }
}
