//! A command that arrives as separate arguments must mean the same as in one line, and no argument may add words to
//! it.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nova_fuzz::{Input, check_message, words};
use nova_protocol::{Command, ParseError, parse, parse_arguments};

/// Words that mean something in a command. Random text almost never spells one.
const WORDS: [&str; 48] = [
    "PING",
    "INFO",
    "WRITE",
    "BATCH",
    "RANGE",
    "QUERY",
    "EXPLAIN",
    "RETENTION",
    "LIST",
    "TOP",
    "MEMORY",
    "SET",
    "REMOVE",
    "METRICS",
    "LABELS",
    "VALUES",
    "SERIES",
    "AFTER",
    "LIMIT",
    "FIRST",
    "LAST",
    "AVG",
    "RATE",
    "EVERY",
    "BY",
    "COMBINED",
    "cpu",
    "cpu{host=\"a",
    "b\"}",
    "cpu{host=\"a b\"}",
    "cpu{host=~\"a|b\",",
    "rack}",
    "{",
    "}",
    "\"",
    "\"a",
    "\\\"",
    "host,rack",
    "0",
    "1",
    "9000",
    "1.5",
    "nan",
    "12h",
    "cpu 1 2",
    " ",
    "\t",
    "",
];

fuzz_target!(|input: &[u8]| {
    let arguments = words(&mut Input(input), &WORDS);
    let arguments: Vec<_> = arguments.iter().map(String::as_str).collect();
    let line = arguments.join(" ");
    let expected = parse(&line);
    let found = parse_arguments(&arguments);
    if let Err(error) = &found {
        check_message(error);
    }
    if let Err(ParseError::SeveralWords(_)) = &found {
        // Only whitespace can begin another word.
        let is_space = |byte: &u8| byte.is_ascii_whitespace();
        let has_space = |argument: &&str| argument.as_bytes().iter().any(is_space);
        assert!(arguments.iter().any(has_space), "{arguments:?}");
    } else {
        // As text, since NaN doesn't equal itself.
        assert_eq!(format!("{found:?}"), format!("{expected:?}"));
    }
    let words = match &found {
        Ok(Command::Write { .. } | Command::Range { .. }) => 4,
        Ok(Command::Batch { writes }) => 1 + 3 * writes.len(),
        _ => 0,
    };
    assert!(words <= arguments.len(), "{arguments:?}");

    // Clients can split a command at any space, also within braces and quotes.
    let line = line.replace(|letter: char| letter.is_ascii_whitespace(), " ");
    let split: Vec<_> = line.split(' ').collect();
    let (found, expected) = (parse_arguments(&split), parse(&line));
    assert_eq!(format!("{found:?}"), format!("{expected:?}"));
});
