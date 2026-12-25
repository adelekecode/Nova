//! The time series commands of Redis must be read or refused without panicking, and what was read must keep its
//! meaning if it is written in another way.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nova_fuzz::{Input, check_message, words};
use nova_protocol::timeseries::{
    BucketTimestamp, CreateOptions, RangeOptions, Search, ShownLabels, TimeSeriesCommand,
    TimeSeriesError,
};
use nova_types::{LabelFilter, Retention};

const COMMANDS: [&str; 10] = [
    "TS.CREATE",
    "TS.ADD",
    "TS.MADD",
    "TS.GET",
    "TS.RANGE",
    "TS.MGET",
    "TS.MRANGE",
    "TS.INFO",
    "TS.CREATERULE",
    "TS.DELETERULE",
];

/// Words that mean something in these commands. Random text almost never spells one.
const WORDS: [&str; 56] = [
    "cpu",
    r#"cpu{host="a b"}"#,
    "a:1",
    "*",
    "-",
    "+",
    "~",
    "0",
    "1",
    "5000",
    "-9223372036854775808",
    "9223372036854775807",
    "18446744073709551615",
    "1.5",
    "nan",
    "-inf",
    "1e999",
    "RETENTION",
    "CHUNK_SIZE",
    "ENCODING",
    "COMPRESSED",
    "DUPLICATE_POLICY",
    "ON_DUPLICATE",
    "LAST",
    "FIRST",
    "LABELS",
    "LATEST",
    "COUNT",
    "FILTER_BY_VALUE",
    "FILTER_BY_TS",
    "AGGREGATION",
    "avg",
    "sum",
    "min",
    "max",
    "count",
    "twa",
    "BUCKETTIMESTAMP",
    "start",
    "mid",
    "end",
    "ALIGN",
    "EMPTY",
    "WITHLABELS",
    "SELECTED_LABELS",
    "FILTER",
    "GROUPBY",
    "host",
    "host=a",
    "host!=a",
    "host=",
    "host!=",
    "host=(a,b)",
    r#"host=("a,b",'c"d')"#,
    r#"host="a=b""#,
    "host=()",
];

/// Options with their values, since words rarely follow each other in an order that makes sense.
const OPTIONS: [&str; 14] = [
    "cpu 1 2",
    "- +",
    "cpu avg1",
    "AGGREGATION max 60000 0",
    "RETENTION 5000",
    "ON_DUPLICATE LAST",
    "LABELS host a",
    "COUNT 5",
    "FILTER_BY_VALUE 1 5",
    "AGGREGATION avg 10",
    "BUCKETTIMESTAMP mid",
    "SELECTED_LABELS host rack",
    "FILTER host=a",
    "FILTER host=a rack!=b",
];

/// Reads a command as the server does, from words that it borrows from the request.
fn parse(name: &str, arguments: &[String]) -> Result<TimeSeriesCommand, TimeSeriesError> {
    let words: Vec<&str> = arguments.iter().map(String::as_str).collect();
    nova_protocol::timeseries::parse(name, &words)
}

fuzz_target!(|input: &[u8]| {
    let mut input = Input(input);
    let name = COMMANDS[usize::from(input.byte()) % COMMANDS.len()];
    let mut arguments = Vec::new();
    for word in words(&mut input, &[&WORDS[..], &OPTIONS].concat()) {
        if OPTIONS.contains(&word.as_str()) {
            arguments.extend(word.split(' ').map(str::to_owned));
        } else {
            arguments.push(word);
        }
    }
    check_list(&arguments);
    let found = parse(name, &arguments);
    let again = parse(&name.to_ascii_lowercase(), &arguments);
    assert_eq!(format!("{again:?}"), format!("{found:?}"));
    match found {
        Ok(command) => {
            check(&command, &arguments);
            if let Some(written) = write(&command) {
                let again = parse(written[0].as_str(), &written[1..]);
                // As text, since NaN doesn't equal itself.
                let expected = format!("{:?}", Ok::<_, ()>(command));
                assert_eq!(format!("{again:?}"), expected, "{written:?}");
            }
        }
        Err(error) => check_message(&error),
    }
});

/// Checks what the rest of the server relies on.
fn check(command: &TimeSeriesCommand, arguments: &[String]) {
    match command {
        TimeSeriesCommand::AddMany(points) => assert_eq!(points.len() * 3, arguments.len()),
        TimeSeriesCommand::Range(_, range) => check_range(range),
        TimeSeriesCommand::GetMany(search, _) => check_search(search, arguments),
        TimeSeriesCommand::RangeMany(search, range) => {
            check_range(range);
            check_search(search, arguments);
        }
        TimeSeriesCommand::CreateRule(rule) => assert!(rule.width_ms > 0),
        _ => {}
    }
}

fn check_range(range: &RangeOptions) {
    assert_ne!(range.count, Some(0));
    assert!(range.aggregation.is_none() || range.values.is_none());
    if let Some(buckets) = range.aggregation {
        assert!(buckets.width > 0);
        for start in [i64::MIN, range.start, range.end, i64::MAX] {
            assert!(buckets.timestamp(start) >= start);
        }
    }
}

/// Without a value that is required, a search would have to look at every series.
fn check_search(search: &Search, arguments: &[String]) {
    assert!(search.filters.iter().any(LabelFilter::requires_value));
    // Conditions are the last option. What each one means must not get lost.
    let is_filter = |word: &&String| word.eq_ignore_ascii_case("FILTER");
    let conditions = arguments.iter().skip_while(|word| !is_filter(word)).skip(1);
    assert_eq!(conditions.clone().count(), search.filters.len());
    for (condition, filter) in conditions.zip(&search.filters) {
        let sign = if filter.is_negated { "!=" } else { "=" };
        let value = condition.strip_prefix(&format!("{}{sign}", filter.name));
        let value = value.expect("a condition starts with its name");
        assert!(filter.values.iter().all(|part| value.contains(part)));
        assert_eq!(value.is_empty(), filter.values.is_empty());
    }
}

/// A list of values in quotes has to be accepted, and to give exactly these values.
fn check_list(values: &[String]) {
    let values: Vec<_> = values.iter().filter(|value| !value.is_empty()).collect();
    let quoted: Option<Vec<_>> = values.iter().map(|value| quote(value)).collect();
    let Some(quoted) = quoted.filter(|quoted| !quoted.is_empty()) else {
        return;
    };
    let words = [
        "FILTER".to_owned(),
        format!("host=({})", quoted.join(" , ")),
    ];
    match parse("TS.MGET", &words) {
        Ok(TimeSeriesCommand::GetMany(search, _)) => {
            assert!(search.filters[0].values.iter().eq(values), "{words:?}");
        }
        other => panic!("{words:?}: {other:?}"),
    }
}

/// Writes a command in one fixed way, or returns `None` if it has no command without invalid points, or a
/// value that can't be in a list.
fn write(command: &TimeSeriesCommand) -> Option<Vec<String>> {
    let time = |time: Option<i64>| time.map_or("*".to_owned(), |time| time.to_string());
    let mut words = Vec::new();
    let mut add = |word: &dyn ToString| words.push(word.to_string());
    match command {
        TimeSeriesCommand::Create { series, options } => {
            add(&"TS.CREATE");
            add(series);
            words.extend(create_options(options));
        }
        TimeSeriesCommand::Add {
            series,
            timestamp,
            value,
            options,
        } => {
            add(&"TS.ADD");
            add(series);
            add(&time(*timestamp));
            add(value);
            words.extend(create_options(options));
        }
        TimeSeriesCommand::AddMany(points) => {
            add(&"TS.MADD");
            for point in points {
                let point = point.as_ref().ok()?;
                add(&point.series);
                add(&time(point.timestamp));
                add(&point.value);
            }
        }
        TimeSeriesCommand::Get(series, latest) => {
            add(&"TS.GET");
            add(series);
            if *latest {
                add(&"LATEST");
            }
        }
        TimeSeriesCommand::Range(series, range) => {
            add(&"TS.RANGE");
            add(series);
            words.extend(range_options(range));
        }
        TimeSeriesCommand::GetMany(search, latest) => {
            add(&"TS.MGET");
            if *latest {
                add(&"LATEST");
            }
            words.extend(search_options(search)?);
        }
        TimeSeriesCommand::RangeMany(search, range) => {
            add(&"TS.MRANGE");
            words.extend(range_options(range));
            words.extend(search_options(search)?);
        }
        TimeSeriesCommand::Info(series) => {
            add(&"TS.INFO");
            add(series);
        }
        TimeSeriesCommand::CreateRule(rule) => {
            add(&"TS.CREATERULE");
            add(&rule.source);
            add(&rule.destination);
            add(&"AGGREGATION");
            add(&format!("{:?}", rule.function));
            add(&rule.width_ms);
        }
        TimeSeriesCommand::DeleteRule {
            source,
            destination,
        } => {
            add(&"TS.DELETERULE");
            add(source);
            add(destination);
        }
    }
    Some(words)
}

fn create_options(options: &CreateOptions) -> Vec<String> {
    let mut words = Vec::new();
    if let Some(retention) = options.retention {
        let millis = retention.millis().map_or(0, u64::from);
        assert_eq!(Retention::from_millis(millis), retention);
        words.extend(["RETENTION".to_owned(), millis.to_string()]);
    }
    if !options.labels.is_empty() {
        words.push("LABELS".to_owned());
        let labels = options.labels.iter();
        words.extend(labels.flat_map(|(name, value)| [name.clone(), value.clone()]));
    }
    words
}

fn range_options(range: &RangeOptions) -> Vec<String> {
    let mut words = vec![range.start.to_string(), range.end.to_string()];
    let mut add = |word: &dyn ToString| words.push(word.to_string());
    if range.latest {
        add(&"LATEST");
    }
    if let Some(count) = range.count {
        add(&"COUNT");
        add(&count);
    }
    if let Some((smallest, largest)) = range.values {
        add(&"FILTER_BY_VALUE");
        add(&smallest);
        add(&largest);
    }
    if let Some(buckets) = range.aggregation {
        add(&"AGGREGATION");
        add(&format!("{:?}", buckets.function));
        add(&buckets.width);
        add(&"BUCKETTIMESTAMP");
        add(&match buckets.timestamp {
            BucketTimestamp::Start => "-",
            BucketTimestamp::Middle => "~",
            BucketTimestamp::End => "+",
        });
    }
    words
}

fn search_options(search: &Search) -> Option<Vec<String>> {
    let mut words = Vec::new();
    match &search.labels {
        ShownLabels::None => {}
        ShownLabels::All => words.push("WITHLABELS".to_owned()),
        ShownLabels::Some(names) => {
            words.push("SELECTED_LABELS".to_owned());
            words.extend(names.iter().cloned());
        }
    }
    words.push("FILTER".to_owned());
    for LabelFilter {
        name,
        values,
        is_negated,
    } in &search.filters
    {
        let equals = if *is_negated { "!=" } else { "=" };
        let value = match &values[..] {
            [] => String::new(),
            [value] => format!("\"{value}\""),
            values => {
                let quoted = values.iter().map(|value| quote(value));
                format!("({})", quoted.collect::<Option<Vec<_>>>()?.join(","))
            }
        };
        words.push(format!("{name}{equals}{value}"));
    }
    Some(words)
}

/// Puts a value of a list in quotes. There is no way to have both kinds of them in one value.
fn quote(value: &str) -> Option<String> {
    let quotes = ['"', '\''].into_iter();
    let quote = quotes.into_iter().find(|quote| !value.contains(*quote))?;
    Some(format!("{quote}{value}{quote}"))
}
