//! The parsers must accept or reject any line without panicking, and read back what they accepted.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nova_protocol::{Command, parse, parse_result, write_result};

/// What to put before the input. Random text almost never spells a command, so without these, nearly
/// every line would be rejected at its first word.
const STARTS: [&str; 7] = [
    "",
    "WRITE ",
    "BATCH ",
    "RANGE ",
    "QUERY ",
    "QUERY cpu 0 9 ",
    "QUERY cpu 0 9 AVG ",
];

fuzz_target!(|line: &str| {
    for start in STARTS {
        match parse(&format!("{start}{line}")) {
            Ok(Command::Write { series, .. } | Command::Range { series, .. }) => {
                assert_eq!(series.to_string().parse(), Ok(series));
            }
            Ok(Command::Batch { writes }) => {
                assert!(!writes.is_empty());
                for write in writes {
                    assert_eq!(write.series.to_string().parse(), Ok(write.series));
                }
            }
            Ok(_) => {}
            Err(error) => assert!(!error.code().is_empty()),
        }
    }

    for start in ["", "SERIES 1 "] {
        if let Ok(result) = parse_result(&format!("{start}{line}")) {
            let written = write_result(&result);
            let again = parse_result(&written).expect("a written result can be read");
            assert_eq!(write_result(&again), written);
        }
    }
});
