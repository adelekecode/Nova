//! Properties of the parser that must hold for any input.

use std::num::NonZeroUsize;

use nova_query::{Aggregation, Function, Incomplete, Operation, SeriesResult, TimeRange};
use nova_types::{
    LabelMatcher, LabelSet, Listed, MatchKind, MetricName, NameKind, Point, Retention, Selector,
    SeriesKey, quote,
};
use proptest::{
    collection::{btree_map, vec},
    option,
    prelude::*,
    sample::select,
};

use crate::{
    BackupCommand, Command, DeleteCommand, DeleteTarget, ListCommand, ListedRollup, NameList,
    ParseError, PreviewCommand, QueryAnswer, QueryCommand, RetentionCommand, RetentionList,
    RollupCommand, RollupDefinition, TopCommand, WriteCommand, next_word, parse, parse_arguments,
    parse_list, parse_result, parse_retention_list, parse_rollup_list, write_functions, write_list,
    write_result, write_retention_list, write_rollup_list,
};

fn metric() -> impl Strategy<Value = MetricName> {
    let characters = ('a'..='z')
        .chain('A'..='Z')
        .chain('0'..='9')
        .chain("_-.:".chars())
        .collect::<Vec<_>>();
    // Up to the length that metrics had before RFC 0016, which keeps cases fast. Longer ones have tests of their own.
    vec(select(characters), 1..=255)
        .prop_map(|name| MetricName::new(name.into_iter().collect::<String>()).unwrap())
}

fn label_value() -> impl Strategy<Value = String> {
    // Characters that the parser treats specially are more likely than others.
    let character = prop_oneof![
        select(r#"{}",=\ "#.chars().collect::<Vec<_>>()),
        any::<char>()
    ]
    .prop_filter("control characters are not allowed", |character| {
        !character.is_control()
    });
    vec(character, 1..20).prop_map(String::from_iter)
}

const LABEL_NAME: &str = "[a-z_][a-z0-9_]{0,10}";

fn labels() -> impl Strategy<Value = LabelSet> {
    btree_map(LABEL_NAME, label_value(), 0..5).prop_map(|labels| LabelSet::new(labels).unwrap())
}

fn series() -> impl Strategy<Value = SeriesKey> {
    (metric(), labels()).prop_map(|(metric, labels)| SeriesKey::new(metric, labels))
}

/// Any number except NaN, which is unequal to itself.
fn value() -> impl Strategy<Value = f64> {
    prop_oneof![
        8 => any::<f64>(),
        1 => select(vec![f64::INFINITY, f64::NEG_INFINITY, f64::MAX, f64::MIN_POSITIVE]),
    ]
}

fn write() -> impl Strategy<Value = WriteCommand> {
    (series(), any::<i64>(), value()).prop_map(|(series, timestamp, value)| WriteCommand {
        series,
        timestamp,
        value,
    })
}

fn matcher() -> impl Strategy<Value = LabelMatcher> {
    let kind = select(vec![
        MatchKind::Equal,
        MatchKind::NotEqual,
        MatchKind::Regex,
        MatchKind::NotRegex,
        MatchKind::Exists,
        MatchKind::Missing,
    ]);
    (LABEL_NAME, kind, label_value()).prop_map(|(name, kind, value)| LabelMatcher {
        name,
        kind,
        value: match kind {
            MatchKind::Exists | MatchKind::Missing => String::new(),
            _ => value,
        },
    })
}

fn operation() -> impl Strategy<Value = Operation> {
    let function = select(vec![
        Function::Min,
        Function::Max,
        Function::Sum,
        Function::Count,
        Function::Avg,
        Function::Rate,
    ]);
    let aggregation = (
        function,
        option::of(any::<i64>()),
        option::of(vec(LABEL_NAME, 0..4)),
    );
    prop_oneof![
        Just(Operation::Points),
        any::<usize>().prop_map(Operation::First),
        any::<usize>().prop_map(Operation::Last),
        aggregation.prop_map(|(function, bucket_width, group_by)| {
            Operation::Aggregate(Aggregation {
                function,
                bucket_width,
                group_by,
            })
        }),
    ]
}

fn selector() -> impl Strategy<Value = Selector> {
    (metric(), vec(matcher(), 0..5)).prop_map(|(metric, matchers)| Selector { metric, matchers })
}

fn retention() -> impl Strategy<Value = Retention> {
    prop_oneof![
        any::<u64>().prop_map(Retention::from_millis),
        (0_u64..1_000).prop_map(|days| Retention::from_millis(days * 24 * 60 * 60 * 1000)),
    ]
}

fn delete_command() -> impl Strategy<Value = DeleteCommand> {
    let target = prop_oneof![
        series().prop_map(DeleteTarget::Series),
        selector().prop_map(DeleteTarget::Matching),
    ];
    let range = prop_oneof![Just((i64::MIN, i64::MAX)), any::<(i64, i64)>()];
    (target, range).prop_map(|(target, (start, end))| DeleteCommand { target, start, end })
}

fn backup_command() -> impl Strategy<Value = BackupCommand> {
    prop_oneof![
        option::of("[A-Za-z0-9._-]{1,20}").prop_map(|name| BackupCommand::Start { name }),
        Just(BackupCommand::Status),
    ]
}

fn retention_command() -> impl Strategy<Value = RetentionCommand> {
    prop_oneof![
        Just(RetentionCommand::List),
        (selector(), retention()).prop_map(|(selector, retention)| RetentionCommand::Set {
            selector,
            retention
        }),
        selector().prop_map(|selector| RetentionCommand::Remove { selector }),
    ]
}

/// The words of a `ROLLUP` command, with keywords in mixed case and the options in another order.
fn rollup_words(command: &RollupCommand) -> Vec<String> {
    let words = match command {
        RollupCommand::List => vec![],
        RollupCommand::Set { definition, name } => {
            let mut words = vec![
                "set".to_owned(),
                selector_text(&definition.selector),
                "KEEP".to_owned(),
                definition.limit.to_string(),
                "of".to_owned(),
                write_functions(&definition.functions),
                "Every".to_owned(),
                definition.width.to_string(),
            ];
            if let Some(name) = name {
                words.extend(["AS".to_owned(), name.clone()]);
            }
            words
        }
        RollupCommand::Remove { name } => vec!["REMOVE".to_owned(), name.clone()],
    };
    std::iter::once("ROLLUP".to_owned()).chain(words).collect()
}

fn rollup_command() -> impl Strategy<Value = RollupCommand> {
    let functions = vec(
        select(vec![
            Function::Min,
            Function::Max,
            Function::Sum,
            Function::Count,
        ]),
        1..4,
    )
    .prop_map(|mut functions| {
        functions.sort_by_key(|function| *function as u8);
        functions.dedup();
        functions
    });
    let width = (1_u64..1_000).prop_map(|minutes| Retention::from_millis(minutes * 60_000));
    let name = option::of("[a-z][a-z0-9:_]{0,20}");
    let set = (selector(), width, functions, retention(), name).prop_map(
        |(selector, width, functions, limit, name)| RollupCommand::Set {
            definition: RollupDefinition {
                selector,
                width,
                functions,
                limit,
            },
            name,
        },
    );
    prop_oneof![
        Just(RollupCommand::List),
        set,
        "[a-z][a-z0-9:_]{0,20}".prop_map(|name| RollupCommand::Remove { name }),
    ]
}

fn list() -> impl Strategy<Value = ListCommand> {
    let selectors = || option::of(selector());
    let names = prop_oneof![
        Just(Listed::Metrics),
        selectors().prop_map(Listed::Labels),
        (label_value(), selectors())
            .prop_map(|(label, selector)| Listed::Values { label, selector }),
    ];
    let names = (names, option::of(label_value()));
    let series = (selector(), option::of(series())).prop_map(|(selector, after)| {
        let after = after.map(|series| series.to_string());
        (Listed::Series(selector), after)
    });
    let limit = option::of(any::<NonZeroUsize>());
    (prop_oneof![names, series], limit).prop_map(|((listed, after), limit)| ListCommand {
        listed,
        after,
        limit,
    })
}

fn top() -> impl Strategy<Value = TopCommand> {
    let kind = prop_oneof![
        Just(NameKind::Metric),
        Just(NameKind::Label),
        label_value().prop_map(NameKind::ValueOf),
    ];
    let limit = option::of(any::<NonZeroUsize>());
    (kind, limit).prop_map(|(kind, limit)| TopCommand { kind, limit })
}

fn query() -> impl Strategy<Value = QueryCommand> {
    (selector(), any::<i64>(), any::<i64>(), operation()).prop_map(
        |(selector, start, end, operation)| QueryCommand {
            selector,
            start,
            end,
            operation,
        },
    )
}

fn result() -> impl Strategy<Value = QueryAnswer> {
    let point = (any::<i64>(), value()).prop_map(|(time, value)| Point::new(time, value));
    let one = (series(), vec(point, 0..5));
    let all = vec(
        one.prop_map(|(key, points)| SeriesResult { key, points }),
        0..5,
    );
    let missing = (
        series(),
        any::<i64>(),
        any::<i64>(),
        proptest::option::of(any::<u64>()),
    );
    let missing = missing.prop_map(|(series, start, end, points)| Incomplete {
        series,
        range: TimeRange::new(start.min(end), start.max(end)).unwrap(),
        points,
    });
    (all, vec(missing, 0..3)).prop_map(|(series, incomplete)| QueryAnswer { series, incomplete })
}

fn preview() -> impl Strategy<Value = PreviewCommand> {
    prop_oneof![
        Just(PreviewCommand::Merge),
        delete_command().prop_map(PreviewCommand::Delete),
        retention_command().prop_filter_map("a list has no effect", |command| match command {
            RetentionCommand::List => None,
            RetentionCommand::Set {
                selector,
                retention,
            } => Some(PreviewCommand::SetRetention {
                selector,
                retention,
            }),
            RetentionCommand::Remove { selector } => {
                Some(PreviewCommand::RemoveRetention { selector })
            }
        }),
    ]
}

fn command() -> impl Strategy<Value = Command> {
    prop_oneof![
        Just(Command::Ping),
        Just(Command::Info),
        write().prop_map(|write| Command::Write {
            series: write.series,
            timestamp: write.timestamp,
            value: write.value,
        }),
        vec(write(), 1..20).prop_map(|writes| Command::Batch { writes }),
        (series(), any::<i64>(), any::<i64>()).prop_map(|(series, start, end)| Command::Range {
            series,
            start,
            end
        }),
        query().prop_map(Command::Query),
        query().prop_map(Command::Explain),
        retention_command().prop_map(Command::Retention),
        rollup_command().prop_map(Command::Rollup),
        list().prop_map(Command::List),
        top().prop_map(Command::Top),
        option::of(selector()).prop_map(Command::Memory),
        delete_command().prop_map(Command::Delete),
        backup_command().prop_map(Command::Backup),
        preview().prop_map(Command::Preview),
        option::of(1..usize::MAX)
            .prop_map(|count| Command::Audit(count.and_then(NonZeroUsize::new))),
    ]
}

/// The words a client sends for a command.
fn words(command: &Command) -> Vec<String> {
    match command {
        Command::Ping => vec!["PING".to_owned()],
        Command::Info => vec!["INFO".to_owned()],
        Command::Write {
            series,
            timestamp,
            value,
        } => vec![
            "WRITE".to_owned(),
            series.to_string(),
            timestamp.to_string(),
            value.to_string(),
        ],
        Command::Batch { writes } => std::iter::once("BATCH".to_owned())
            .chain(writes.iter().flat_map(|write| {
                [
                    write.series.to_string(),
                    write.timestamp.to_string(),
                    write.value.to_string(),
                ]
            }))
            .collect(),
        Command::Range { series, start, end } => vec![
            "RANGE".to_owned(),
            series.to_string(),
            start.to_string(),
            end.to_string(),
        ],
        Command::Query(query) => query_words(query),
        Command::Explain(query) => std::iter::once("EXPLAIN".to_owned())
            .chain(query_words(query))
            .collect(),
        Command::Preview(preview) => {
            let command = preview.clone().command();
            let rest = command.map_or_else(|| vec!["Merge".to_owned()], |command| words(&command));
            std::iter::once("Explain".to_owned()).chain(rest).collect()
        }
        Command::Audit(count) => std::iter::once("AUDIT".to_owned())
            .chain(count.map(|count| count.to_string()))
            .collect(),
        Command::Delete(command) => delete_words(command),
        Command::Retention(command) => {
            let words = match command {
                RetentionCommand::List => vec![],
                RetentionCommand::Set {
                    selector,
                    retention,
                } => vec![
                    "Set".to_owned(),
                    selector_text(selector),
                    retention.to_string(),
                ],
                RetentionCommand::Remove { selector } => {
                    vec!["REMOVE".to_owned(), selector_text(selector)]
                }
            };
            std::iter::once("RETENTION".to_owned())
                .chain(words)
                .collect()
        }
        Command::Rollup(command) => rollup_words(command),
        Command::Backup(command) => match command {
            BackupCommand::Start { name } => ["BACKUP", "Start"]
                .map(str::to_owned)
                .into_iter()
                .chain(name.clone())
                .collect(),
            BackupCommand::Status => vec!["backup".to_owned(), "STATUS".to_owned()],
        },
        Command::List(list) => list_words(list),
        Command::Top(TopCommand { kind, limit }) => {
            let mut words = vec!["TOP".to_owned()];
            match kind {
                NameKind::Metric => words.push("METRICS".to_owned()),
                NameKind::Label => words.push("Labels".to_owned()),
                NameKind::ValueOf(label) => {
                    words.extend(["VALUES".to_owned(), quote(label).into_owned()]);
                }
            }
            if let Some(limit) = limit {
                words.extend(["limit".to_owned(), limit.to_string()]);
            }
            words
        }
        Command::Memory(selector) => std::iter::once("MEMORY".to_owned())
            .chain(selector.as_ref().map(selector_text))
            .collect(),
    }
}

fn delete_words(command: &DeleteCommand) -> Vec<String> {
    let DeleteCommand { target, start, end } = command;
    let mut words = vec!["DELETE".to_owned()];
    match target {
        DeleteTarget::Series(series) => words.push(series.to_string()),
        DeleteTarget::Matching(selector) => {
            words.extend(["Matching".to_owned(), selector_text(selector)]);
        }
    }
    if (*start, *end) == (i64::MIN, i64::MAX) {
        words.push("ALL".to_owned());
    } else {
        words.extend([start.to_string(), end.to_string()]);
    }
    words
}

fn list_words(list: &ListCommand) -> Vec<String> {
    let mut words = vec!["List".to_owned()];
    match &list.listed {
        Listed::Metrics => words.push("METRICS".to_owned()),
        Listed::Labels(selector) => {
            words.push("labels".to_owned());
            words.extend(selector.as_ref().map(selector_text));
        }
        Listed::Values { label, selector } => {
            words.extend(["VALUES".to_owned(), quote(label).into_owned()]);
            words.extend(selector.as_ref().map(selector_text));
        }
        Listed::Series(selector) => {
            words.extend(["SERIES".to_owned(), selector_text(selector)]);
        }
    }
    if let Some(after) = &list.after {
        let is_series = matches!(list.listed, Listed::Series(_));
        let after = if is_series {
            after.clone()
        } else {
            quote(after).into_owned()
        };
        words.extend(["after".to_owned(), after]);
    }
    if let Some(limit) = list.limit {
        words.extend(["LIMIT".to_owned(), limit.to_string()]);
    }
    words
}

fn query_words(query: &QueryCommand) -> Vec<String> {
    let mut words = vec![
        "QUERY".to_owned(),
        selector_text(&query.selector),
        query.start.to_string(),
        query.end.to_string(),
    ];
    match &query.operation {
        Operation::Points => {}
        Operation::First(count) => words.extend(["FIRST".to_owned(), count.to_string()]),
        Operation::Last(count) => words.extend(["LAST".to_owned(), count.to_string()]),
        Operation::Aggregate(aggregation) => {
            words.push(format!("{:?}", aggregation.function));
            if let Some(width) = aggregation.bucket_width {
                words.extend(["EVERY".to_owned(), width.to_string()]);
            }
            match aggregation.group_by.as_deref() {
                None => {}
                Some([]) => words.push("COMBINED".to_owned()),
                Some(names) => words.extend([
                    "BY".to_owned(),
                    nova_types::write_label_names(names.iter().map(String::as_str)),
                ]),
            }
        }
    }
    words
}

fn selector_text(selector: &Selector) -> String {
    let matchers: Vec<_> = selector
        .matchers
        .iter()
        .map(|LabelMatcher { name, kind, value }| {
            let value = value.replace('\\', "\\\\").replace('"', "\\\"");
            match kind {
                MatchKind::Equal => format!("{name}=\"{value}\""),
                MatchKind::NotEqual => format!("{name} != \"{value}\""),
                MatchKind::Regex => format!("{name}=~ \"{value}\""),
                MatchKind::NotRegex => format!(" {name}!~\"{value}\" "),
                MatchKind::Exists => format!(" {name} "),
                MatchKind::Missing => format!("! {name}"),
            }
        })
        .collect();
    format!("{}{{{}}}", selector.metric, matchers.join(","))
}

/// Text with any characters, including control characters.
fn text() -> impl Strategy<Value = String> {
    vec(any::<char>(), 0..40).prop_map(String::from_iter)
}

/// Words that get further into the parser than random text does.
fn plausible_word() -> impl Strategy<Value = String> {
    let known = [
        "PING",
        "info",
        "WRITE",
        "batch",
        "Range",
        "QUERY",
        "explain",
        "LAST",
        "avg",
        "EVERY",
        "BY",
        "COMBINED",
        "RETENTION",
        "ROLLUP",
        "EVERY",
        "LIST",
        "TOP",
        "MEMORY",
        "metrics",
        "LABELS",
        "values",
        "SERIES",
        "AFTER",
        "limit",
        "\"a b\"",
        "\"",
        "set",
        "REMOVE",
        "DELETE",
        "matching",
        "ALL",
        "BACKUP",
        "AUDIT",
        "start",
        "STATUS",
        "30d",
        "forever",
        "18446744073709551615y",
        "host,rack",
        "cpu{host=~\"a.*\",!rack}",
        "cpu{host!}",
        "cpu.usage",
        "bad/name",
        "cpu{",
        "cpu{host=\"a b\"}",
        "\"}",
        "0",
        "-1",
        "1.5",
        "1e999",
        "NaN",
        "-inf",
        "9223372036854775808",
        "\u{e9}",
        "\0",
    ];
    prop_oneof![
        8 => select(known.map(str::to_owned).to_vec()),
        1 => text(),
    ]
}

/// What a program may pass on as one argument, with any number of words.
fn argument() -> impl Strategy<Value = String> {
    prop_oneof![
        4 => plausible_word(),
        2 => vec(plausible_word(), 0..5).prop_map(|words| words.join(" ")),
        1 => series().prop_map(|key| key.to_string()),
        1 => select(vec![" ", "cpu 1 5 mem", " cpu", "1\n", "\"} 1"]).prop_map(str::to_owned),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn arbitrary_text_never_panics(input in text()) {
        let _ = parse(&input);
    }

    #[test]
    fn plausible_text_never_panics(words in vec(plausible_word(), 0..12)) {
        let _ = parse(&words.join(" "));
    }

    /// Errors repeat parts of a request, which end up in terminals and logs.
    #[test]
    fn errors_are_short_and_harmless(
        name in select(vec!["", "WRITE", "BATCH", "RANGE", "QUERY", "RETENTION", "ROLLUP", "LIST", "TOP", "MEMORY", "BACKUP", "EXPLAIN", "AUDIT"]),
        arguments in vec(prop_oneof![argument(), text()], 0..5),
    ) {
        let mut all = vec![name];
        all.extend(arguments.iter().map(String::as_str));
        for error in [parse(&all.join(" ")).err(), parse_arguments(&all).err()].into_iter().flatten() {
            let text = error.to_string();
            prop_assert!(text.len() < 1_000 && !text.contains(char::is_control), "{:?}", text);
        }
    }

    /// What a program passes on as one argument can't add words to a command, whatever it is.
    #[test]
    fn no_argument_gives_more_than_one_word(
        name in select(vec!["WRITE", "BATCH", "RANGE", "QUERY", "RETENTION", "ROLLUP", "DELETE", "LIST", "TOP", "MEMORY", "BACKUP", "EXPLAIN", "AUDIT"]),
        arguments in vec(argument(), 0..8),
    ) {
        let mut all = vec![name];
        all.extend(arguments.iter().map(String::as_str));
        let line = all.join(" ");
        let mut words = Vec::new();
        let mut rest = line.as_str();
        while let Ok(Some((word, after))) = next_word(rest) {
            let end = line.len() - after.len();
            words.push(end - word.len()..end);
            rest = after;
        }
        let mut start = 0;
        let mut is_one_each = true;
        for argument in &all {
            let end = start + argument.len();
            let touched = words.iter().filter(|word| word.start < end && word.end > start);
            is_one_each &= touched.count() <= 1;
            start = end + 1;
        }
        let expected = parse(&line);
        match parse_arguments(&all) {
            Err(ParseError::SeveralWords(_)) => prop_assert!(!is_one_each),
            command => {
                prop_assert!(is_one_each || matches!(command, Err(ParseError::UnknownCommand(_))));
                // Compared as text, since a value of NaN is never equal to itself.
                prop_assert_eq!(format!("{command:?}"), format!("{expected:?}"));
            }
        }
    }

    #[test]
    fn a_valid_command_can_be_split_at_every_space(command in command()) {
        let line = words(&command).join(" ");
        let split: Vec<_> = line.split(' ').collect();
        prop_assert_eq!(parse_arguments(&split), parse(&line));
    }

    /// Labels can have any characters, and what is in the place of a series never adds a point.
    #[test]
    fn a_batch_never_has_more_points_than_were_passed_on(writes in vec(write(), 1..4), more in argument()) {
        let words = words(&Command::Batch { writes: writes.clone() });
        let mut arguments: Vec<_> = words.iter().map(String::as_str).collect();
        prop_assert_eq!(parse_arguments(&arguments), Ok(Command::Batch { writes: writes.clone() }));
        arguments[1] = &more;
        if let Ok(Command::Batch { writes: found }) = parse_arguments(&arguments) {
            prop_assert!(found.len() <= writes.len());
        }
    }

    #[test]
    fn query_results_round_trip(result in result()) {
        let text = write_result(&result.series, &result.incomplete);
        prop_assert_eq!(parse_result(&text), Ok(result));
    }

    #[test]
    fn lists_round_trip(
        names in vec(prop_oneof![label_value(), series().prop_map(|key| key.to_string())], 0..5),
        has_more in any::<bool>(),
    ) {
        let list = NameList { names, has_more };
        prop_assert_eq!(parse_list(&write_list(&list)), Ok(list));
    }

    #[test]
    fn retention_lists_round_trip(
        default in retention(),
        rules in vec((selector(), retention()), 0..5),
    ) {
        let list = RetentionList { default, rules };
        prop_assert_eq!(parse_retention_list(&write_retention_list(&list)), Ok(list));
    }

    #[test]
    fn rollup_lists_round_trip(
        rollups in vec(
            (rollup_command(), "[a-z][a-z0-9:_]{0,20}", option::of(any::<i64>()), option::of(any::<i64>()), option::of(any::<u64>())),
            0..4,
        ),
    ) {
        let rollups: Vec<_> = rollups
            .into_iter()
            .filter_map(|(command, name, complete, frozen, waiting_segments)| match command {
                RollupCommand::Set { definition, .. } => Some(ListedRollup {
                    name,
                    definition,
                    complete,
                    frozen,
                    waiting_segments,
                }),
                _ => None,
            })
            .collect();
        prop_assert_eq!(parse_rollup_list(&write_rollup_list(&rollups)), Ok(rollups));
    }

    #[test]
    fn valid_commands_round_trip(
        command in command(),
        separator in select(vec![" ", "\t", "  \t "]),
        lowercase in any::<bool>(),
    ) {
        let mut words = words(&command);
        if lowercase {
            words[0].make_ascii_lowercase();
        }
        let line = words.join(separator);
        prop_assert_eq!(parse(&line), Ok(command), "{:?}", line);
    }
}
