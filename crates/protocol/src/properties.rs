//! Properties of the parser that must hold for any input.

use nova_types::{LabelSet, MAX_METRIC_NAME_BYTES, MetricName, SeriesKey};
use proptest::{
    collection::{btree_map, vec},
    prelude::*,
    sample::select,
};

use crate::{Command, WriteCommand, parse};

fn metric() -> impl Strategy<Value = MetricName> {
    let characters = ('a'..='z')
        .chain('A'..='Z')
        .chain('0'..='9')
        .chain("_-.:".chars())
        .collect::<Vec<_>>();
    vec(select(characters), 1..=MAX_METRIC_NAME_BYTES)
        .prop_map(|name| MetricName::new(name.into_iter().collect::<String>()).unwrap())
}

fn labels() -> impl Strategy<Value = LabelSet> {
    // Characters that the parser treats specially are more likely than others.
    let character = prop_oneof![
        select(r#"{}",=\ "#.chars().collect::<Vec<_>>()),
        any::<char>()
    ]
    .prop_filter("control characters are not allowed", |character| {
        !character.is_control()
    });
    let value = vec(character, 1..20).prop_map(String::from_iter);
    btree_map("[a-z_][a-z0-9_]{0,10}", value, 0..5)
        .prop_map(|labels| LabelSet::new(labels).unwrap())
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
    }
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
