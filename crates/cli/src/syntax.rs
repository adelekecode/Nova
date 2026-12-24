//! What a command consists of, for completing it and for showing what is missing.

/// Commands of the server and of the client, in the order in which they are offered.
pub const COMMANDS: &[&str] = &[
    "PING",
    "WRITE",
    "BATCH",
    "RANGE",
    "QUERY",
    "EXPLAIN",
    "RETENTION",
    "ROLLUP",
    "LIST",
    "TOP",
    "MEMORY",
    "DELETE",
    "BACKUP",
    "AUDIT",
    "INFO",
    "HELLO",
    "REPLICA",
    "IMPORT",
    "EXPORT",
    "CHART",
    "LIVE",
    "LATENCY",
    "AUTH",
    "HELP",
    "CLEAR",
    "DOCTOR",
    "QUIT",
    "EXIT",
];

const IMPORT: &[&str] = &[
    "<file>",
    "[INTO <series>]",
    "[PRECISION ns|us|ms|s]",
    "[AS csv|jsonl|influx]",
];
const EXPORT: &[&str] = &[
    "<file>",
    "<selector>",
    "[<start>",
    "<end>]",
    "[AS csv|jsonl]",
];
const FUNCTIONS: &[&str] = &["FIRST", "LAST", "MIN", "MAX", "SUM", "COUNT", "AVG", "RATE"];
const WRITE: &[&str] = &["<series>", "<time>", "<value>"];
const NEXT_WRITE: &[&str] = &["[<series> <time> <value> ...]"];
const RANGE: &[&str] = &["<series>", "<start>", "<end>"];
const QUERY: &[&str] = &["<selector>", "<start>", "<end>", "[<operation>]"];
const LIVE: &[&str] = &["<selector>", "[<period>]", "[<operation>]"];
const EXPLAIN: &[&str] = &[
    "QUERY <selector> <start> <end> [<operation>] | DELETE ... | RETENTION SET <selector> <limit> | RETENTION REMOVE <selector> | MERGE",
];
const EVERY: &[&str] = &["[EVERY <period>]", GROUPING];
const GROUPING: &str = "[BY <label>,... | COMBINED]";

const LIST: &[&str] = &[
    "METRICS | LABELS [<selector>] | VALUES <label> [<selector>] | SERIES <selector>",
    AFTER,
    LIMIT,
];
const LIST_VALUES: &[&str] = &["<label>", "[<selector>]", AFTER, LIMIT];
const LIST_SERIES: &[&str] = &["<selector>", AFTER, LIMIT];
const AFTER: &str = "[AFTER <name>]";
const LIMIT: &str = "[LIMIT <count>]";

/// What can follow the beginning of a command.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Following {
    /// Words of the language that can come next. Anything else is up to the user.
    pub keywords: &'static [&'static str],
    /// Everything that is still missing or possible, for people.
    pub arguments: &'static [&'static str],
}

impl Following {
    const fn arguments(arguments: &'static [&'static str]) -> Self {
        Self {
            keywords: &[],
            arguments,
        }
    }

    /// Whether the command can't continue, because it is complete or wrong.
    pub fn is_empty(self) -> bool {
        self.keywords.is_empty() && self.arguments.is_empty()
    }
}

/// Returns what can follow these complete words.
pub fn following(words: &[&str]) -> Following {
    let Some((name, arguments)) = words.split_first() else {
        return Following {
            keywords: COMMANDS,
            arguments: &[],
        };
    };
    match name.to_ascii_uppercase().as_str() {
        "WRITE" => positional(WRITE, arguments),
        "BATCH" if arguments.is_empty() => Following::arguments(WRITE),
        "BATCH" if arguments.len().is_multiple_of(WRITE.len()) => Following::arguments(NEXT_WRITE),
        "BATCH" => Following::arguments(&WRITE[arguments.len() % WRITE.len()..]),
        "RANGE" => positional(RANGE, arguments),
        "QUERY" | "CHART" => query(arguments),
        "LIVE" => live(arguments),
        "HELLO" if arguments.is_empty() => Following::arguments(&["[<version>]"]),
        "LATENCY" if arguments.is_empty() => Following::arguments(&["[<period>]"]),
        "EXPLAIN" => match arguments.split_first() {
            None => Following {
                keywords: &["QUERY", "DELETE", "RETENTION", "MERGE"],
                arguments: EXPLAIN,
            },
            Some((name, arguments)) => match name.to_ascii_uppercase().as_str() {
                "QUERY" => query(arguments),
                "DELETE" => delete(arguments),
                "RETENTION" if arguments.is_empty() => Following {
                    keywords: &["SET", "REMOVE"],
                    arguments: &["SET <selector> <limit> | REMOVE <selector>"],
                },
                "RETENTION" => retention(arguments),
                _ => Following::default(),
            },
        },
        "RETENTION" => retention(arguments),
        "ROLLUP" => rollup(arguments),
        "DELETE" => delete(arguments),
        "BACKUP" => backup(arguments),
        "REPLICA" => replica(arguments),
        "IMPORT" => match arguments {
            [] => Following::arguments(IMPORT),
            [.., option] if arguments.len() % 2 == 0 => {
                match option.to_ascii_uppercase().as_str() {
                    "INTO" => Following::arguments(&["<series>"]),
                    "PRECISION" => Following {
                        keywords: &["NS", "US", "MS", "S"],
                        arguments: &["ns|us|ms|s"],
                    },
                    "AS" => Following {
                        keywords: &["CSV", "JSONL", "INFLUX"],
                        arguments: &["csv|jsonl|influx"],
                    },
                    _ => Following::default(),
                }
            }
            _ => Following {
                keywords: &["INTO", "PRECISION", "AS"],
                arguments: &IMPORT[1..],
            },
        },
        "EXPORT" => match arguments {
            [_, _, .., option] if option.eq_ignore_ascii_case("AS") => Following {
                keywords: &["CSV", "JSONL"],
                arguments: &["csv|jsonl"],
            },
            [_, _] => Following {
                keywords: &["AS"],
                arguments: &EXPORT[2..],
            },
            [_, _, _, _] if !arguments[2].eq_ignore_ascii_case("AS") => Following {
                keywords: &["AS"],
                arguments: &EXPORT[4..],
            },
            [_, _, _, _, ..] => Following::default(),
            _ => Following::arguments(&EXPORT[arguments.len()..]),
        },
        "LIST" => list(arguments),
        "TOP" => top(arguments),
        "MEMORY" => positional(&["[<selector>]"], arguments),
        "AUDIT" => positional(&["[<count>]"], arguments),
        _ => Following::default(),
    }
}

fn positional(expected: &'static [&'static str], given: &[&str]) -> Following {
    Following::arguments(expected.get(given.len()..).unwrap_or_default())
}

fn retention(arguments: &[&str]) -> Following {
    let Some((action, arguments)) = arguments.split_first() else {
        return Following {
            keywords: &["SET", "REMOVE"],
            arguments: &["[SET <selector> <limit> | REMOVE <selector>]"],
        };
    };
    match action.to_ascii_uppercase().as_str() {
        "SET" => Following {
            keywords: if arguments.len() == 1 {
                &["FOREVER"]
            } else {
                &[]
            },
            ..positional(&["<selector>", "<limit>"], arguments)
        },
        "REMOVE" => positional(&["<selector>"], arguments),
        _ => Following::default(),
    }
}

fn rollup(arguments: &[&str]) -> Following {
    const OPTIONS: &[&str] = &["[OF <function>,...]", "[KEEP <limit>]", "[AS <name>]"];
    let Some((action, arguments)) = arguments.split_first() else {
        return Following {
            keywords: &["SET", "REMOVE"],
            arguments: &[
                "[SET <selector> EVERY <width> [OF <function>,...] [KEEP <limit>] [AS <name>] | REMOVE <name>]",
            ],
        };
    };
    match action.to_ascii_uppercase().as_str() {
        "REMOVE" => positional(&["<name>"], arguments),
        "SET" if arguments.is_empty() => Following::arguments(&[
            "<selector>",
            "EVERY <width>",
            "[OF <function>,...]",
            "[KEEP <limit>]",
            "[AS <name>]",
        ]),
        "SET" if arguments.len() % 2 == 0 => {
            match arguments[arguments.len() - 1].to_ascii_uppercase().as_str() {
                "EVERY" => Following::arguments(&["<width>"]),
                "OF" => Following {
                    keywords: &["MIN", "MAX", "SUM", "COUNT"],
                    arguments: &["<function>,..."],
                },
                "KEEP" => Following {
                    keywords: &["FOREVER"],
                    arguments: &["<limit>"],
                },
                "AS" => Following::arguments(&["<name>"]),
                _ => Following::default(),
            }
        }
        "SET" => {
            let options = arguments[1..].iter().step_by(2);
            if options
                .clone()
                .any(|option| option.eq_ignore_ascii_case("EVERY"))
            {
                Following {
                    keywords: &["OF", "KEEP", "AS"],
                    arguments: OPTIONS,
                }
            } else {
                Following {
                    keywords: &["EVERY", "OF", "KEEP", "AS"],
                    arguments: &[
                        "EVERY <width>",
                        "[OF <function>,...]",
                        "[KEEP <limit>]",
                        "[AS <name>]",
                    ],
                }
            }
        }
        _ => Following::default(),
    }
}

fn list(arguments: &[&str]) -> Following {
    let Some((what, arguments)) = arguments.split_first() else {
        return Following {
            keywords: &["METRICS", "LABELS", "VALUES", "SERIES"],
            arguments: LIST,
        };
    };
    let (expected, needed) = match what.to_ascii_uppercase().as_str() {
        "METRICS" => (&LIST_VALUES[2..], 0),
        "LABELS" => (&LIST_VALUES[1..], 0),
        "VALUES" => (LIST_VALUES, 1),
        "SERIES" => (LIST_SERIES, 1),
        _ => return Following::default(),
    };
    let is = |word: &str, keyword| word.eq_ignore_ascii_case(keyword);
    let mut rest = arguments.iter().skip(needed);
    let options = rest.position(|word| is(word, "AFTER") || is(word, "LIMIT"));
    let Some(options) = options else {
        return if arguments.len() > expected.len() - 2 {
            Following::default()
        } else {
            Following {
                keywords: if arguments.len() < needed {
                    &[]
                } else {
                    &["AFTER", "LIMIT"]
                },
                ..positional(expected, arguments)
            }
        };
    };
    match arguments[needed + options..] {
        [after] if is(after, "AFTER") => Following::arguments(&["<name>", LIMIT]),
        [after, _] if is(after, "AFTER") => Following {
            keywords: &["LIMIT"],
            arguments: &[LIMIT],
        },
        [limit] | [_, _, limit] if is(limit, "LIMIT") => Following::arguments(&["<count>"]),
        _ => Following::default(),
    }
}

fn top(arguments: &[&str]) -> Following {
    let Some((what, arguments)) = arguments.split_first() else {
        return Following {
            keywords: &["METRICS", "LABELS", "VALUES"],
            arguments: &["METRICS | LABELS | VALUES <label>", LIMIT],
        };
    };
    let rest = match (what.to_ascii_uppercase().as_str(), arguments) {
        ("METRICS" | "LABELS", rest) | ("VALUES", [_, rest @ ..]) => rest,
        ("VALUES", []) => return Following::arguments(&["<label>", LIMIT]),
        _ => return Following::default(),
    };
    match rest {
        [] => Following {
            keywords: &["LIMIT"],
            arguments: &[LIMIT],
        },
        [limit] if limit.eq_ignore_ascii_case("LIMIT") => Following::arguments(&["<count>"]),
        _ => Following::default(),
    }
}

fn delete(arguments: &[&str]) -> Following {
    let given = match arguments {
        [] => {
            return Following {
                keywords: &["MATCHING"],
                arguments: &["<series> | MATCHING <selector>", "<start>", "<end> | ALL"],
            };
        }
        [first, rest @ ..] if first.eq_ignore_ascii_case("MATCHING") => rest,
        _ => arguments,
    };
    match given {
        [] => Following::arguments(&["<selector>", "<start>", "<end> | ALL"]),
        [_] => Following {
            keywords: &["ALL"],
            arguments: &["<start>", "<end> | ALL"],
        },
        [_, start] if !start.eq_ignore_ascii_case("ALL") => Following::arguments(&["<end>"]),
        _ => Following::default(),
    }
}

fn backup(arguments: &[&str]) -> Following {
    match arguments {
        [] => Following {
            keywords: &["START", "STATUS"],
            arguments: &["START [<name>] | STATUS"],
        },
        [start] if start.eq_ignore_ascii_case("START") => Following::arguments(&["[<name>]"]),
        _ => Following::default(),
    }
}

fn replica(arguments: &[&str]) -> Following {
    match arguments {
        [] => Following {
            keywords: &["PROMOTE", "OF"],
            arguments: &["[PROMOTE [FORCE | ALONE] | OF <address>]"],
        },
        [promote] if promote.eq_ignore_ascii_case("PROMOTE") => Following {
            keywords: &["FORCE", "ALONE"],
            arguments: &["[FORCE | ALONE]"],
        },
        [of] if of.eq_ignore_ascii_case("OF") => Following::arguments(&["<address>"]),
        _ => Following::default(),
    }
}

fn query(arguments: &[&str]) -> Following {
    match arguments.get(3..) {
        Some(words) if !words.is_empty() => operation(words),
        _ => Following {
            keywords: if arguments.len() == 3 { FUNCTIONS } else { &[] },
            ..positional(QUERY, arguments)
        },
    }
}

fn live(arguments: &[&str]) -> Following {
    let has_period = |word: &str| word.starts_with(|first: char| first.is_ascii_digit());
    match arguments {
        [] => Following::arguments(LIVE),
        [_] => Following {
            keywords: FUNCTIONS,
            arguments: &LIVE[1..],
        },
        [_, period] if has_period(period) => Following {
            keywords: FUNCTIONS,
            arguments: &LIVE[2..],
        },
        [_, period, words @ ..] if has_period(period) => operation(words),
        [_, words @ ..] => operation(words),
    }
}

/// Returns what can follow the beginning of an operation, which has at least its first word.
fn operation(words: &[&str]) -> Following {
    let Some((function, options)) = words.split_first() else {
        return Following::default();
    };
    let function = function.to_ascii_uppercase();
    if matches!(function.as_str(), "FIRST" | "LAST") {
        return positional(&["<count>"], options);
    }
    if !FUNCTIONS.contains(&function.as_str()) {
        return Following::default();
    }
    match options {
        [] => Following {
            keywords: &["EVERY", "BY", "COMBINED"],
            arguments: EVERY,
        },
        [every] if every.eq_ignore_ascii_case("EVERY") => {
            Following::arguments(&["<period>", GROUPING])
        }
        [every, _] if every.eq_ignore_ascii_case("EVERY") => Following {
            keywords: &["BY", "COMBINED"],
            arguments: &[GROUPING],
        },
        [.., by] if by.eq_ignore_ascii_case("BY") && matches!(options.len(), 1 | 3) => {
            Following::arguments(&["<label>,..."])
        }
        _ => Following::default(),
    }
}

/// The beginning of a command, split where the cursor is.
#[derive(Debug, Eq, PartialEq)]
pub struct Beginning<'a> {
    /// The words before the one that the cursor is in or behind.
    pub words: Vec<&'a str>,
    /// The word that the cursor is in or behind, which is empty after a space.
    pub current: &'a str,
    /// Whether the braces of the current word are still open.
    pub in_labels: bool,
}

/// Splits into words like the server does: whitespace between braces doesn't separate them, since
/// values of labels can contain it, nor between quotes at the start of a word.
pub fn split(input: &str) -> Beginning<'_> {
    let mut words = Vec::new();
    let mut start = 0;
    let (mut in_labels, mut in_value, mut escaped) = (false, false, false);
    for (position, byte) in input.bytes().enumerate() {
        if escaped {
            escaped = false;
        } else if in_value {
            escaped = byte == b'\\';
            in_value = byte != b'"';
        } else if in_labels {
            in_value = byte == b'"';
            in_labels = byte != b'}';
        } else if position == start && byte == b'"' {
            in_value = true;
        } else if byte == b'{' {
            in_labels = true;
        } else if byte.is_ascii_whitespace() {
            if start < position {
                words.push(&input[start..position]);
            }
            start = position + 1;
        }
    }
    Beginning {
        words,
        current: &input[start..],
        in_labels,
    }
}

#[cfg(test)]
mod tests {
    use super::{COMMANDS, FUNCTIONS, following, split};

    /// What is shown as missing after some words, and the words that are offered.
    fn after(words: &str) -> (String, String) {
        let following = following(&words.split(' ').collect::<Vec<_>>());
        (following.arguments.join(" "), following.keywords.join(" "))
    }

    fn missing(words: &str) -> String {
        after(words).0
    }

    #[test]
    fn knows_what_can_be_explained() {
        for (words, expected) in [
            (
                "EXPLAIN",
                "QUERY <selector> <start> <end> [<operation>] | DELETE ... | RETENTION SET <selector> <limit> | \
                 RETENTION REMOVE <selector> | MERGE",
            ),
            ("EXPLAIN MERGE", ""),
            ("EXPLAIN DELETE cpu", "<start> <end> | ALL"),
            (
                "EXPLAIN RETENTION",
                "SET <selector> <limit> | REMOVE <selector>",
            ),
            ("EXPLAIN RETENTION SET cpu", "<limit>"),
            ("EXPLAIN query cpu", "<start> <end> [<operation>]"),
            ("EXPLAIN WRITE", ""),
        ] {
            assert_eq!(missing(words), expected, "{words}");
        }
    }

    #[test]
    fn knows_what_each_command_still_needs() {
        for (words, expected) in [
            ("PING", ""),
            ("write", "<series> <time> <value>"),
            ("WRITE cpu 1", "<value>"),
            ("WRITE cpu 1 2", ""),
            ("WRITE cpu 1 2 3", ""),
            ("BATCH", "<series> <time> <value>"),
            ("BATCH cpu 1 2", "[<series> <time> <value> ...]"),
            ("BATCH cpu 1 2 cpu", "<time> <value>"),
            ("RANGE cpu", "<start> <end>"),
            ("QUERY cpu 1", "<end> [<operation>]"),
            ("AUDIT", "[<count>]"),
            ("AUDIT 5", ""),
            ("RETENTION", "[SET <selector> <limit> | REMOVE <selector>]"),
            ("RETENTION set", "<selector> <limit>"),
            ("RETENTION SET cpu", "<limit>"),
            ("RETENTION SET cpu 1d", ""),
            ("RETENTION REMOVE", "<selector>"),
            ("RETENTION REMOVE cpu", ""),
            (
                "DELETE",
                "<series> | MATCHING <selector> <start> <end> | ALL",
            ),
            ("DELETE cpu", "<start> <end> | ALL"),
            ("DELETE cpu 1", "<end>"),
            ("DELETE cpu ALL", ""),
            ("DELETE matching", "<selector> <start> <end> | ALL"),
            ("DELETE MATCHING cpu", "<start> <end> | ALL"),
            ("DELETE MATCHING cpu 1 2", ""),
            ("EXPORT a", "<selector> [<start> <end>] [AS csv|jsonl]"),
            ("EXPORT a cpu", "[<start> <end>] [AS csv|jsonl]"),
            ("EXPORT a cpu 1", "<end>] [AS csv|jsonl]"),
            ("EXPORT a cpu 1 2", "[AS csv|jsonl]"),
            ("EXPORT a cpu 1 2 AS", "csv|jsonl"),
            ("EXPORT a cpu as", "csv|jsonl"),
            ("EXPORT a cpu as csv", ""),
            (
                "IMPORT",
                "<file> [INTO <series>] [PRECISION ns|us|ms|s] [AS csv|jsonl|influx]",
            ),
            ("IMPORT a into", "<series>"),
            ("IMPORT a into cpu as", "csv|jsonl|influx"),
            ("IMPORT a precision", "ns|us|ms|s"),
            ("CHART cpu", "<start> <end> [<operation>]"),
            (
                "CHART cpu 1 2 AVG EVERY",
                "<period> [BY <label>,... | COMBINED]",
            ),
            ("LIVE", "<selector> [<period>] [<operation>]"),
            ("LIVE cpu", "[<period>] [<operation>]"),
            ("LIVE cpu 5m", "[<operation>]"),
            (
                "LIVE cpu 5m MAX",
                "[EVERY <period>] [BY <label>,... | COMBINED]",
            ),
            ("LIVE cpu AVG BY", "<label>,..."),
            ("LATENCY", "[<period>]"),
            ("LATENCY 5m", ""),
            (
                "LIST",
                "METRICS | LABELS [<selector>] | VALUES <label> [<selector>] | SERIES <selector> \
                 [AFTER <name>] [LIMIT <count>]",
            ),
            ("LIST metrics", "[AFTER <name>] [LIMIT <count>]"),
            ("LIST METRICS cpu", ""),
            ("LIST LABELS", "[<selector>] [AFTER <name>] [LIMIT <count>]"),
            ("LIST LABELS cpu", "[AFTER <name>] [LIMIT <count>]"),
            (
                "LIST VALUES",
                "<label> [<selector>] [AFTER <name>] [LIMIT <count>]",
            ),
            (
                "LIST VALUES limit",
                "[<selector>] [AFTER <name>] [LIMIT <count>]",
            ),
            ("LIST VALUES host cpu after", "<name> [LIMIT <count>]"),
            ("LIST VALUES host AFTER a", "[LIMIT <count>]"),
            ("LIST VALUES host AFTER a LIMIT", "<count>"),
            ("LIST VALUES host AFTER a LIMIT 1", ""),
            ("LIST SERIES", "<selector> [AFTER <name>] [LIMIT <count>]"),
            ("LIST SERIES cpu LIMIT", "<count>"),
            ("LIST SERIES cpu LIMIT 1", ""),
            ("LIST THINGS", ""),
            ("TOP", "METRICS | LABELS | VALUES <label> [LIMIT <count>]"),
            ("TOP metrics", "[LIMIT <count>]"),
            ("TOP VALUES", "<label> [LIMIT <count>]"),
            ("TOP VALUES limit", "[LIMIT <count>]"),
            ("TOP LABELS LIMIT", "<count>"),
            ("TOP LABELS LIMIT 5", ""),
            ("TOP THINGS", ""),
            ("MEMORY", "[<selector>]"),
            ("MEMORY cpu", ""),
            ("DROP cpu", ""),
        ] {
            assert_eq!(missing(words), expected, "{words}");
        }
    }

    #[test]
    fn knows_what_a_rollup_still_needs() {
        for (words, expected) in [
            (
                "ROLLUP",
                "[SET <selector> EVERY <width> [OF <function>,...] [KEEP <limit>] [AS <name>] | REMOVE <name>]",
            ),
            (
                "ROLLUP set",
                "<selector> EVERY <width> [OF <function>,...] [KEEP <limit>] [AS <name>]",
            ),
            (
                "ROLLUP SET cpu",
                "EVERY <width> [OF <function>,...] [KEEP <limit>] [AS <name>]",
            ),
            ("ROLLUP SET cpu every", "<width>"),
            (
                "ROLLUP SET cpu EVERY 5m",
                "[OF <function>,...] [KEEP <limit>] [AS <name>]",
            ),
            (
                "ROLLUP SET cpu KEEP 1y",
                "EVERY <width> [OF <function>,...] [KEEP <limit>] [AS <name>]",
            ),
            ("ROLLUP SET cpu EVERY 5m of", "<function>,..."),
            ("ROLLUP SET cpu EVERY 5m KEEP", "<limit>"),
            ("ROLLUP SET cpu EVERY 5m AS", "<name>"),
            ("ROLLUP SET cpu EVERY 5m THEN", ""),
            ("ROLLUP REMOVE", "<name>"),
            ("ROLLUP REMOVE cpu:5m", ""),
            ("ROLLUP THINGS", ""),
        ] {
            assert_eq!(missing(words), expected, "{words}");
        }
    }

    #[test]
    fn knows_what_a_backup_still_needs() {
        for (words, expected) in [
            ("BACKUP", "START [<name>] | STATUS"),
            ("BACKUP start", "[<name>]"),
            ("BACKUP START nightly", ""),
            ("BACKUP STATUS", ""),
        ] {
            assert_eq!(missing(words), expected, "{words}");
        }
    }

    #[test]
    fn knows_what_a_replica_command_still_needs() {
        for (words, expected) in [
            ("REPLICA", "[PROMOTE [FORCE | ALONE] | OF <address>]"),
            ("HELLO", "[<version>]"),
            ("HELLO 1", ""),
            ("REPLICA promote", "[FORCE | ALONE]"),
            ("REPLICA PROMOTE FORCE", ""),
            ("REPLICA PROMOTE ALONE", ""),
            ("REPLICA of", "<address>"),
            ("REPLICA OF 10.0.0.5:7422", ""),
            ("REPLICA THINGS", ""),
        ] {
            assert_eq!(missing(words), expected, "{words}");
        }
    }

    #[test]
    fn knows_the_operations_of_queries() {
        for (operation, expected, keywords) in [
            ("", "[<operation>]", "FIRST LAST MIN MAX SUM COUNT AVG RATE"),
            (" LAST", "<count>", ""),
            (" LAST 5", "", ""),
            (" FIRST", "<count>", ""),
            (
                " avg",
                "[EVERY <period>] [BY <label>,... | COMBINED]",
                "EVERY BY COMBINED",
            ),
            (" AVG every", "<period> [BY <label>,... | COMBINED]", ""),
            (
                " AVG EVERY 60000",
                "[BY <label>,... | COMBINED]",
                "BY COMBINED",
            ),
            (" AVG BY", "<label>,...", ""),
            (" AVG EVERY 60000 BY", "<label>,...", ""),
            (
                " AVG EVERY BY",
                "[BY <label>,... | COMBINED]",
                "BY COMBINED",
            ),
            (" AVG BY BY", "", ""),
            (" AVG BY host", "", ""),
            (" AVG COMBINED", "", ""),
            (" MEDIAN", "", ""),
        ] {
            let words = format!("QUERY cpu 0 9{operation}");
            assert_eq!(after(&words), (expected.into(), keywords.into()), "{words}");
            assert_eq!(after(&format!("EXPLAIN {words}")), after(&words));
        }
    }

    /// Words that are offered have to be ones that the server accepts.
    #[test]
    fn agrees_with_the_parser_of_the_server() {
        for command in [
            "PING",
            "INFO",
            "WRITE cpu 1 2",
            "BATCH cpu 1 2 cpu 2 3",
            "RANGE cpu 1 2",
            "QUERY cpu 1 2",
            "EXPLAIN QUERY cpu 1 2 LAST 1",
            "EXPLAIN DELETE MATCHING cpu ALL",
            "EXPLAIN RETENTION SET cpu 1d",
            "EXPLAIN RETENTION REMOVE cpu",
            "EXPLAIN MERGE",
            "AUDIT",
            "AUDIT 5",
            "QUERY cpu 1 2 AVG EVERY 5 BY host",
            "QUERY cpu 1 2 AVG EVERY 5 COMBINED",
            "QUERY cpu 1 2 AVG BY host",
            "RETENTION",
            "RETENTION SET cpu FOREVER",
            "RETENTION REMOVE cpu",
            "ROLLUP",
            "ROLLUP SET cpu EVERY 5m OF MIN,MAX KEEP 1y AS cpu_5m",
            "ROLLUP REMOVE cpu_5m",
            "LIST METRICS",
            "LIST LABELS LIMIT 5",
            "LIST VALUES host cpu AFTER a LIMIT 5",
            "LIST SERIES cpu AFTER cpu",
            "TOP METRICS",
            "TOP VALUES host LIMIT 5",
            "MEMORY",
            "MEMORY cpu",
            "DELETE cpu 1 2",
            "DELETE cpu ALL",
            "DELETE MATCHING cpu 1 2",
            "DELETE MATCHING cpu ALL",
            "BACKUP START",
            "BACKUP STATUS",
        ] {
            assert!(nova_protocol::parse(command).is_ok(), "{command}");
        }
        for function in &FUNCTIONS[..2] {
            let command = format!("QUERY cpu 1 2 {function} 1");
            assert!(nova_protocol::parse(&command).is_ok(), "{command}");
        }
        for function in &FUNCTIONS[2..] {
            let command = format!("QUERY cpu 1 2 {function}");
            assert!(nova_protocol::parse(&command).is_ok(), "{command}");
        }
        // Commands that need arguments are known, and only refused because these are missing.
        for command in &COMMANDS[1..6] {
            let error = nova_protocol::parse(command).unwrap_err();
            assert!(
                *command == "EXPLAIN" || error.code() == "WRONG_ARITY",
                "{command}"
            );
        }
    }

    #[test]
    fn splits_like_the_server() {
        let beginning = split(r#" RANGE  cpu{host="a } \" b", az="1"} 1"#);
        assert_eq!(
            beginning.words,
            ["RANGE", r#"cpu{host="a } \" b", az="1"}"#]
        );
        assert_eq!(beginning.current, "1");
        assert!(!beginning.in_labels);

        let beginning = split(r#"LIST VALUES "a { \" b" cpu"#);
        assert_eq!(beginning.words, ["LIST", "VALUES", r#""a { \" b""#]);
        assert_eq!(beginning.current, "cpu");

        assert_eq!(split("PING ").current, "");
        for open in ["RANGE cpu{", r#"RANGE cpu{host="a b"#] {
            assert!(split(open).in_labels, "{open}");
            assert_eq!(split(open).words, ["RANGE"]);
        }
    }
}
