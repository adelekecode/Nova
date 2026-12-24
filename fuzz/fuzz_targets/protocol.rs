//! The parsers must accept or reject any line without panicking, and read back what they accepted.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nova_fuzz::check_message;
use nova_protocol::{
    Command, DeleteTarget, Hello, RetentionCommand, parse, parse_auth, parse_hello, parse_list,
    parse_result, parse_retention_list, parse_top_answer, write_list, write_result,
    write_retention_list,
};

/// What to put before the input. Random text almost never spells a command, so without these, nearly
/// every line would be rejected at its first word.
const STARTS: [&str; 17] = [
    "",
    "WRITE ",
    "BATCH ",
    "RANGE ",
    "QUERY ",
    "QUERY cpu 0 9 ",
    "QUERY cpu 0 9 AVG ",
    "RETENTION SET ",
    "RETENTION REMOVE ",
    "LIST ",
    "LIST VALUES ",
    "LIST SERIES cpu ",
    "TOP ",
    "MEMORY ",
    "DELETE ",
    "DELETE MATCHING ",
    "BACKUP START ",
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
            Ok(Command::Retention(RetentionCommand::Set {
                selector,
                retention,
            })) => {
                assert_eq!(selector.to_string().parse(), Ok(selector));
                assert_eq!(retention.to_string().parse(), Ok(retention));
            }
            Ok(Command::Delete(command)) => match command.target {
                DeleteTarget::Series(series) => {
                    assert_eq!(series.to_string().parse(), Ok(series));
                }
                DeleteTarget::Matching(selector) => {
                    assert_eq!(selector.to_string().parse(), Ok(selector));
                }
            },
            Ok(_) => {}
            Err(error) => {
                assert!(!error.code().is_empty());
                check_message(&error);
            }
        }
    }

    // Any part of a login can be a password, so it makes no difference to the errors.
    for start in ["AUTH ", "HELLO 3 AUTH "] {
        assert_eq!(parse(&format!("{start}{line}")), parse("AUTH"));
    }
    match parse_auth(&format!("AUTH {line}")).expect("this is a login") {
        Ok(login) => assert_eq!(format!("{login:?}"), "Login([hidden])"),
        error => assert_eq!(Some(error), parse_auth("AUTH")),
    }

    let hello = format!("HELLO {line}");
    let asked = parse_hello(&hello).expect("this is a HELLO");
    assert_eq!(asked.is_ok(), line.split_ascii_whitespace().count() <= 1);
    for start in ["", "HELLO server=nova version=1 protocol=1 protocols=1-1 "] {
        if let Some(hello) = Hello::parse(&format!("{start}{line}")) {
            assert_eq!(Hello::parse(&hello.to_string()), Some(hello));
        }
    }

    for start in ["", "SERIES 1 "] {
        if let Ok(result) = parse_result(&format!("{start}{line}")) {
            let written = write_result(&result.series, &result.incomplete);
            let again = parse_result(&written).expect("a written result can be read");
            assert_eq!(write_result(&again.series, &again.incomplete), written);
        }
    }

    for start in ["", "LIST 1 END "] {
        if let Ok(list) = parse_list(&format!("{start}{line}")) {
            assert_eq!(parse_list(&write_list(&list)), Ok(list));
        }
    }

    for start in ["", "TOP 1 "] {
        let _ = parse_top_answer(&format!("{start}{line}"));
    }

    for start in ["", "RETENTION 1d 1 "] {
        if let Ok(list) = parse_retention_list(&format!("{start}{line}")) {
            assert_eq!(parse_retention_list(&write_retention_list(&list)), Ok(list));
        }
    }
});
