//! The commands that Redis has for time series, as far as Nova has them.
//!
//! What isn't supported is refused and never ignored, unless it makes no difference in Nova.

use std::borrow::Cow;

use nova_query::Function;
use nova_types::{LabelFilter, Retention, SeriesKey};
use thiserror::Error;

use crate::{WriteCommand, shown};

/// A parsed command.
#[derive(Clone, Debug, PartialEq)]
pub enum TimeSeriesCommand {
    /// Creates a series without points.
    Create {
        /// The series.
        series: SeriesKey,
        /// What is known about it.
        options: CreateOptions,
    },
    /// Writes a point.
    Add {
        /// The series.
        series: SeriesKey,
        /// Unix timestamp in milliseconds, or `None` for the present time.
        timestamp: Option<i64>,
        /// The value.
        value: f64,
        /// What to say about the series if it doesn't exist yet.
        options: CreateOptions,
    },
    /// Writes several points. Each can be invalid on its own.
    AddMany(Vec<Result<NewPoint, TimeSeriesError>>),
    /// Reads the newest point of a series. With `LATEST`, the value of the period of a rule that hasn't ended counts.
    Get(SeriesKey, bool),
    /// Reads the points of a series.
    Range(SeriesKey, RangeOptions),
    /// Reads the newest point of every series that is found, with `LATEST` as for [`TimeSeriesCommand::Get`].
    GetMany(Search, bool),
    /// Reads the points of every series that is found.
    RangeMany(Search, RangeOptions),
    /// Describes a series.
    Info(SeriesKey),
    /// Keeps one value per period of a series in another one.
    CreateRule(Rule),
    /// Stops keeping the values of a series in another one. Those that are there stay.
    DeleteRule {
        /// The series whose points the values come from.
        source: SeriesKey,
        /// The series with the values.
        destination: SeriesKey,
    },
}

/// A rule that keeps one value per period of a series in another one.
#[derive(Clone, Debug, PartialEq)]
pub struct Rule {
    /// The series whose points the values come from.
    pub source: SeriesKey,
    /// The series with the values.
    pub destination: SeriesKey,
    /// What is calculated for each period.
    pub function: Function,
    /// The length of a period in milliseconds, at least 1. Periods are aligned to timestamp zero.
    pub width_ms: i64,
}

/// A point to write.
#[derive(Clone, Debug, PartialEq)]
pub struct NewPoint {
    /// The series.
    pub series: SeriesKey,
    /// Unix timestamp in milliseconds, or `None` for the present time.
    pub timestamp: Option<i64>,
    /// The value.
    pub value: f64,
}

impl NewPoint {
    /// Returns the write for this point, given the present time.
    #[must_use]
    pub fn at(self, now: i64) -> WriteCommand {
        WriteCommand {
            series: self.series,
            timestamp: self.timestamp.unwrap_or(now),
            value: self.value,
        }
    }
}

/// What can be said about a series when it is created.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CreateOptions {
    /// How long to keep its points.
    pub retention: Option<Retention>,
    /// Labels to find it by.
    pub labels: Vec<(String, String)>,
}

/// Which series to read, and what to show of them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Search {
    /// Conditions that all have to apply. At least one requires a value.
    pub filters: Vec<LabelFilter>,
    /// The labels to show.
    pub labels: ShownLabels,
}

/// Which labels of a series to show.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum ShownLabels {
    /// None.
    #[default]
    None,
    /// All.
    All,
    /// Those with these names.
    Some(Vec<String>),
}

/// Which points to read, and what to compute from them.
#[derive(Clone, Debug, PartialEq)]
pub struct RangeOptions {
    /// Inclusive lower bound.
    pub start: i64,
    /// Inclusive upper bound.
    pub end: i64,
    /// Most points or buckets to return, starting with the oldest.
    pub count: Option<usize>,
    /// The smallest and the largest value to return.
    pub values: Option<(f64, f64)>,
    /// What to compute, instead of returning the points.
    pub aggregation: Option<Buckets>,
    /// Whether the value of the period of a rule that hasn't ended is shown, for the destination of a rule.
    pub latest: bool,
}

/// A function that is computed for each bucket of time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Buckets {
    /// The function.
    pub function: Function,
    /// Width of a bucket in milliseconds.
    pub width: i64,
    /// Which of its timestamps stands for a bucket.
    pub timestamp: BucketTimestamp,
}

/// Which of its timestamps stands for a bucket.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BucketTimestamp {
    /// The first.
    #[default]
    Start,
    /// The one in the middle.
    Middle,
    /// The first of the next bucket.
    End,
}

impl Buckets {
    /// Returns the timestamp that stands for the bucket that starts at `start`.
    #[must_use]
    pub const fn timestamp(&self, start: i64) -> i64 {
        start.saturating_add(match self.timestamp {
            BucketTimestamp::Start => 0,
            BucketTimestamp::Middle => self.width / 2,
            BucketTimestamp::End => self.width,
        })
    }
}

/// Why a command was refused. Where Redis has a message for it, this is the same, since programs compare
/// them.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum TimeSeriesError {
    /// The name starts like one of these commands, but there is no such command.
    #[error("unknown command '{0}'. docs/REDIS.md lists those that Nova has")]
    UnknownCommand(String),
    /// The wrong number of arguments for a command.
    #[error("wrong number of arguments for '{0}' command")]
    WrongArity(&'static str),
    /// A key isn't a valid series. The message says why.
    #[error("TSDB: invalid key: {0}")]
    Key(String),
    /// Anything else.
    #[error("TSDB: {0}")]
    Argument(&'static str),
    /// An option that Nova doesn't have, or not with this value.
    #[error("TSDB: {0} is not supported")]
    Unsupported(String),
}

type Parsed<T> = Result<T, TimeSeriesError>;

const fn wrong<T>(reason: &'static str) -> Parsed<T> {
    Err(TimeSeriesError::Argument(reason))
}

fn unsupported<T>(what: impl Into<String>) -> Parsed<T> {
    Err(TimeSeriesError::Unsupported(what.into()))
}

/// Parses a command whose name starts with `TS.`, from its name and arguments.
///
/// # Errors
///
/// Returns an error if the command or one of its options is unknown, malformed, or not supported.
pub fn parse(name: &str, arguments: &[&str]) -> Parsed<TimeSeriesCommand> {
    match &*upper(name) {
        "TS.CREATE" => match arguments {
            [series, options @ ..] => Ok(TimeSeriesCommand::Create {
                series: key(series)?,
                options: create_options(options)?,
            }),
            [] => Err(TimeSeriesError::WrongArity("ts.create")),
        },
        "TS.ADD" => match arguments {
            [series, timestamp, value, options @ ..] => {
                let options = create_options(options)?;
                let point = point(series, timestamp, value)?;
                Ok(TimeSeriesCommand::Add {
                    series: point.series,
                    timestamp: point.timestamp,
                    value: point.value,
                    options,
                })
            }
            _ => Err(TimeSeriesError::WrongArity("ts.add")),
        },
        "TS.MADD" => {
            let (points, rest) = arguments.as_chunks();
            if points.is_empty() || !rest.is_empty() {
                return Err(TimeSeriesError::WrongArity("ts.madd"));
            }
            let points = points
                .iter()
                .map(|[series, timestamp, value]| point(series, timestamp, value));
            Ok(TimeSeriesCommand::AddMany(points.collect()))
        }
        "TS.GET" => match arguments {
            [series] => Ok(TimeSeriesCommand::Get(key(series)?, false)),
            [series, latest] if latest.eq_ignore_ascii_case("LATEST") => {
                Ok(TimeSeriesCommand::Get(key(series)?, true))
            }
            _ => Err(TimeSeriesError::WrongArity("ts.get")),
        },
        "TS.RANGE" => match arguments {
            [series, start, end, options @ ..] => {
                let series = key(series)?;
                let (range, search) = range_options(start, end, options)?;
                if search.is_some() {
                    return wrong("FILTER and labels need TS.MRANGE");
                }
                Ok(TimeSeriesCommand::Range(series, range))
            }
            _ => Err(TimeSeriesError::WrongArity("ts.range")),
        },
        "TS.MRANGE" => match arguments {
            [start, end, options @ ..] => {
                let (range, search) = range_options(start, end, options)?;
                let search = search.unwrap_or_default().finish()?;
                Ok(TimeSeriesCommand::RangeMany(search, range))
            }
            _ => Err(TimeSeriesError::WrongArity("ts.mrange")),
        },
        "TS.INFO" => match arguments {
            [series] => Ok(TimeSeriesCommand::Info(key(series)?)),
            [_, debug] if debug.eq_ignore_ascii_case("DEBUG") => unsupported("DEBUG"),
            _ => Err(TimeSeriesError::WrongArity("ts.info")),
        },
        "TS.CREATERULE" => create_rule(arguments),
        "TS.DELETERULE" => match arguments {
            [source, destination] => Ok(TimeSeriesCommand::DeleteRule {
                source: key(source)?,
                destination: key(destination)?,
            }),
            _ => Err(TimeSeriesError::WrongArity("ts.deleterule")),
        },
        "TS.MGET" => {
            let mut search = PartialSearch::default();
            let mut options = Options(arguments);
            let mut latest = false;
            while let Some(option) = options.next() {
                if option == "LATEST" {
                    latest = true;
                } else if !search.accept(&option, &mut options)? {
                    return unsupported(shown(&option));
                }
            }
            Ok(TimeSeriesCommand::GetMany(search.finish()?, latest))
        }
        _ => Err(TimeSeriesError::UnknownCommand(shown(
            name.split_ascii_whitespace().next().unwrap_or_default(),
        ))),
    }
}

/// Parses the arguments of `TS.CREATERULE`.
fn create_rule(arguments: &[&str]) -> Parsed<TimeSeriesCommand> {
    let [
        source,
        destination,
        aggregation,
        function,
        width,
        align @ ..,
    ] = arguments
    else {
        return Err(TimeSeriesError::WrongArity("ts.createrule"));
    };
    if align.len() > 1 {
        return Err(TimeSeriesError::WrongArity("ts.createrule"));
    }
    if !aggregation.eq_ignore_ascii_case("AGGREGATION") {
        // As in Redis.
        return Err(TimeSeriesError::WrongArity("ts.createrule"));
    }
    let function = self::function(function)?;
    let width_ms = width.parse().ok().filter(|width: &i64| *width > 0);
    let width_ms = width_ms.ok_or(TimeSeriesError::Argument(
        "bucketDuration must be greater than zero",
    ))?;
    if align.first().is_some_and(|align| *align != "0") {
        return unsupported("an alignTimestamp other than 0");
    }
    Ok(TimeSeriesCommand::CreateRule(Rule {
        source: key(source)?,
        destination: key(destination)?,
        function,
        width_ms,
    }))
}

fn key(text: &str) -> Parsed<SeriesKey> {
    text.parse()
        .map_err(|error: nova_types::InvalidSeries| TimeSeriesError::Key(error.to_string()))
}

fn point(series: &str, timestamp: &str, value: &str) -> Parsed<NewPoint> {
    let timestamp = match timestamp {
        "*" => None,
        number => Some(number.parse().or_else(|_| wrong("invalid timestamp"))?),
    };
    Ok(NewPoint {
        series: key(series)?,
        timestamp,
        value: value.parse().or_else(|_| wrong("invalid value"))?,
    })
}

/// Options that were not read yet.
struct Options<'a>(&'a [&'a str]);

impl<'a> Options<'a> {
    /// Returns the next word.
    fn word(&mut self) -> Option<&'a str> {
        let (word, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(word)
    }

    /// Returns the name of the next option in capital letters.
    fn next(&mut self) -> Option<Cow<'a, str>> {
        self.word().map(upper)
    }

    /// Returns the next word as a number.
    fn number<T: std::str::FromStr>(&mut self, reason: &'static str) -> Parsed<T> {
        let word = self.word().and_then(|word| word.parse().ok());
        word.map_or_else(|| wrong(reason), Ok)
    }
}

/// Returns a word in capital letters. Clients mostly send them so, and then it isn't copied.
fn upper(word: &str) -> Cow<'_, str> {
    if word.bytes().any(|byte| byte.is_ascii_lowercase()) {
        Cow::Owned(word.to_ascii_uppercase())
    } else {
        Cow::Borrowed(word)
    }
}

fn create_options(words: &[&str]) -> Parsed<CreateOptions> {
    let mut found = CreateOptions::default();
    let mut options = Options(words);
    while let Some(option) = options.next() {
        match &*option {
            "RETENTION" => {
                let millis = options.number("Couldn't parse RETENTION")?;
                found.retention = Some(Retention::from_millis(millis));
            }
            // How points are stored is up to Nova, and doesn't change any answer.
            "CHUNK_SIZE" => {
                options.number::<u64>("Couldn't parse CHUNK_SIZE")?;
            }
            "ENCODING" => match options.next().as_deref() {
                Some("COMPRESSED" | "UNCOMPRESSED") => {}
                _ => return wrong("unknown ENCODING parameter"),
            },
            // Nova always replaces the value.
            "DUPLICATE_POLICY" | "ON_DUPLICATE" => match options.next().as_deref() {
                Some("LAST") => {}
                Some(policy) => {
                    return unsupported(format!(
                        "{option} {}, or any other than LAST,",
                        shown(policy)
                    ));
                }
                None => return wrong("Unknown DUPLICATE_POLICY"),
            },
            // Everything after this belongs to it.
            "LABELS" => {
                let (labels, rest) = options.0.as_chunks();
                if !rest.is_empty() {
                    return wrong("Couldn't parse LABELS");
                }
                let labels = labels.iter();
                found.labels = labels
                    .map(|[name, value]| ((*name).to_owned(), (*value).to_owned()))
                    .collect();
                break;
            }
            _ => return unsupported(shown(&option)),
        }
    }
    Ok(found)
}

/// Parses the two ends of a range and what follows them. Returns what was said about which series to read,
/// if anything was.
fn range_options(
    start: &str,
    end: &str,
    words: &[&str],
) -> Parsed<(RangeOptions, Option<PartialSearch>)> {
    let mut range = RangeOptions {
        start: match start {
            "-" => i64::MIN,
            start => start.parse().or_else(|_| wrong("wrong fromTimestamp"))?,
        },
        end: match end {
            "+" => i64::MAX,
            end => end.parse().or_else(|_| wrong("wrong toTimestamp"))?,
        },
        count: None,
        values: None,
        aggregation: None,
        latest: false,
    };
    let mut search = None;
    let mut bucket_timestamp = None;
    let mut options = Options(words);
    while let Some(option) = options.next() {
        match &*option {
            "LATEST" => range.latest = true,
            "COUNT" => {
                let count = options.number("Couldn't parse COUNT")?;
                if count == 0 {
                    return wrong("Invalid COUNT value");
                }
                range.count = Some(count);
            }
            "FILTER_BY_VALUE" => {
                let reason = "Couldn't parse FILTER_BY_VALUE";
                range.values = Some((options.number(reason)?, options.number(reason)?));
            }
            "AGGREGATION" => {
                let function = function(options.word().unwrap_or_default())?;
                let width = options.number("Couldn't parse AGGREGATION")?;
                if width <= 0 {
                    return wrong("bucketDuration must be greater than zero");
                }
                range.aggregation = Some(Buckets {
                    function,
                    width,
                    timestamp: BucketTimestamp::default(),
                });
            }
            "BUCKETTIMESTAMP" => {
                bucket_timestamp = Some(match options.next().as_deref() {
                    Some("-" | "START" | "LOW") => BucketTimestamp::Start,
                    Some("~" | "MID") => BucketTimestamp::Middle,
                    Some("+" | "END" | "HIGH") => BucketTimestamp::End,
                    _ => return wrong("unknown BUCKETTIMESTAMP parameter"),
                });
            }
            // Buckets always start at multiples of their width.
            "ALIGN" => match options.word() {
                Some("0") => {}
                _ => return unsupported("ALIGN other than 0"),
            },
            _ => {
                let search = search.get_or_insert_with(PartialSearch::default);
                if !search.accept(&option, &mut options)? {
                    return unsupported(shown(&option));
                }
            }
        }
    }
    if let Some(timestamp) = bucket_timestamp {
        match &mut range.aggregation {
            Some(buckets) => buckets.timestamp = timestamp,
            None => return wrong("BUCKETTIMESTAMP needs AGGREGATION"),
        }
    }
    if range.values.is_some() && range.aggregation.is_some() {
        return unsupported("FILTER_BY_VALUE together with AGGREGATION");
    }
    Ok((range, search))
}

fn function(name: &str) -> Parsed<Function> {
    Ok(match name.to_ascii_lowercase().as_str() {
        "avg" => Function::Avg,
        "sum" => Function::Sum,
        "min" => Function::Min,
        "max" => Function::Max,
        "count" => Function::Count,
        "first" | "last" | "range" | "std.p" | "std.s" | "var.p" | "var.s" | "twa" | "countnan"
        | "countall" => return unsupported(format!("AGGREGATION {name}")),
        name if name.contains(',') => return unsupported("more than one AGGREGATION"),
        _ => return wrong("Unknown aggregation type"),
    })
}

/// What was said so far about which series to read.
#[derive(Default)]
struct PartialSearch {
    filters: Option<Vec<LabelFilter>>,
    labels: ShownLabels,
}

impl PartialSearch {
    /// Parses an option if it is one about series. Returns false if it isn't.
    fn accept(&mut self, option: &str, options: &mut Options) -> Parsed<bool> {
        match option {
            "WITHLABELS" | "SELECTED_LABELS" if self.labels != ShownLabels::None => {
                return wrong("cannot accept WITHLABELS and SELECTED_LABELS together");
            }
            "WITHLABELS" => self.labels = ShownLabels::All,
            "SELECTED_LABELS" => {
                let names = take_until(options, &RANGE_OPTIONS);
                if names.is_empty() {
                    return wrong("SELECTED_LABELS should have at least 1 parameter");
                }
                self.labels = ShownLabels::Some(names);
            }
            "FILTER" => {
                let conditions = take_until(options, &["GROUPBY"]);
                let filters = conditions.iter().map(|condition| filter(condition));
                self.filters = Some(filters.collect::<Parsed<_>>()?);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn finish(self) -> Parsed<Search> {
        let Some(filters) = self.filters else {
            return wrong("missing FILTER argument");
        };
        if !filters.iter().any(LabelFilter::requires_value) {
            return wrong("please provide at least one matcher");
        }
        Ok(Search {
            filters,
            labels: self.labels,
        })
    }
}

/// Options that end a list of label names.
const RANGE_OPTIONS: [&str; 9] = [
    "FILTER",
    "COUNT",
    "AGGREGATION",
    "ALIGN",
    "BUCKETTIMESTAMP",
    "EMPTY",
    "LATEST",
    "FILTER_BY_VALUE",
    "FILTER_BY_TS",
];

/// Returns all words before one that is one of `ends`.
fn take_until(options: &mut Options, ends: &[&str]) -> Vec<String> {
    let is_end = |word: &&str| ends.iter().any(|end| word.eq_ignore_ascii_case(end));
    let count = options.0.iter().position(is_end);
    let (taken, rest) = options.0.split_at(count.unwrap_or(options.0.len()));
    options.0 = rest;
    taken.iter().map(|word| (*word).to_owned()).collect()
}

/// Parses a condition such as `name=value`, `name!=(a,b)`, or `name=`.
fn filter(text: &str) -> Parsed<LabelFilter> {
    let malformed = || TimeSeriesError::Argument("failed parsing labels");
    let (name, value) = text.split_once('=').ok_or_else(malformed)?;
    let (name, is_negated) = match name.strip_suffix('!') {
        Some(name) => (name, true),
        None => (name, false),
    };
    if name.is_empty() {
        return Err(malformed());
    }
    let values = match value.strip_prefix('(') {
        Some(list) => {
            let list = list.strip_suffix(')').ok_or_else(malformed)?;
            let values = split_values(list).ok_or_else(malformed)?;
            if values.is_empty() {
                return Err(malformed());
            }
            values
        }
        None if value.is_empty() => Vec::new(),
        None => vec![unquote(value).ok_or_else(malformed)?],
    };
    Ok(LabelFilter {
        name: name.to_owned(),
        values,
        is_negated,
    })
}

/// Splits values at the commas outside of quotes. Returns `None` if a quote isn't closed or a value is
/// missing.
fn split_values(list: &str) -> Option<Vec<String>> {
    let mut quote = None;
    let parts = list.split(|character| {
        match quote {
            Some(open) if character == open => quote = None,
            None if matches!(character, '"' | '\'') => quote = Some(character),
            _ => {}
        }
        character == ',' && quote.is_none()
    });
    let values = parts.map(|part| unquote(part.trim()).filter(|value| !value.is_empty()));
    values.collect()
}

/// Removes the quotes around a value, if there are any.
fn unquote(value: &str) -> Option<String> {
    for quote in ['"', '\''] {
        if let Some(rest) = value.strip_prefix(quote) {
            return rest.strip_suffix(quote).map(ToOwned::to_owned);
        }
    }
    Some(value.to_owned())
}

#[cfg(test)]
mod tests {
    use nova_query::Function;
    use nova_types::{LabelFilter, Retention};

    use super::{
        BucketTimestamp, Buckets, CreateOptions, NewPoint, RangeOptions, Rule, Search, ShownLabels,
        TimeSeriesCommand, parse,
    };

    /// Parses words that are separated by spaces, with `_` for a space in a word.
    fn run(line: &str) -> Result<TimeSeriesCommand, String> {
        let words = line.split(' ').map(|word| word.replace('_', " "));
        let words: Vec<_> = words.collect();
        // Options have this character in their names.
        let words: Vec<_> = words
            .into_iter()
            .map(|word| {
                let name = word.replace(' ', "_");
                let is_option = name
                    .chars()
                    .all(|letter| letter.is_uppercase() || letter == '_');
                if is_option { name } else { word }
            })
            .collect();
        let words: Vec<&str> = words.iter().map(String::as_str).collect();
        parse(words[0], &words[1..]).map_err(|error| error.to_string())
    }

    fn range(start: i64, end: i64) -> RangeOptions {
        RangeOptions {
            start,
            end,
            count: None,
            values: None,
            aggregation: None,
            latest: false,
        }
    }

    fn filter(name: &str, values: &[&str], is_negated: bool) -> LabelFilter {
        LabelFilter {
            name: name.to_owned(),
            values: values.iter().map(|value| (*value).to_owned()).collect(),
            is_negated,
        }
    }

    #[test]
    fn series_are_created_with_options() {
        let series = "a:1".parse().unwrap();
        let options = CreateOptions {
            retention: Some(Retention::from_millis(5)),
            labels: vec![
                ("sensor id".to_owned(), "1".to_owned()),
                ("RETENTION".to_owned(), "x".to_owned()),
            ],
        };
        let line = "ts.create a:1 ENCODING compressed CHUNK_SIZE 128 retention 5 DUPLICATE_POLICY last \
                    LABELS sensor_id 1 RETENTION x";
        assert_eq!(run(line), Ok(TimeSeriesCommand::Create { series, options }));
        assert_eq!(
            run("TS.ADD a * 1.5 ON_DUPLICATE LAST RETENTION 0"),
            Ok(TimeSeriesCommand::Add {
                series: "a".parse().unwrap(),
                timestamp: None,
                value: 1.5,
                options: CreateOptions {
                    retention: Some(Retention::FOREVER),
                    labels: Vec::new(),
                },
            })
        );
    }

    #[test]
    fn each_of_many_points_can_be_invalid() {
        let Ok(TimeSeriesCommand::AddMany(points)) = run("TS.MADD a 1 2 a x 2 a 1 y b{ 1 2") else {
            panic!("not accepted");
        };
        let points: Vec<_> = points
            .into_iter()
            .map(|point| point.map_err(|error| error.to_string()))
            .collect();
        let point = NewPoint {
            series: "a".parse().unwrap(),
            timestamp: Some(1),
            value: 2.0,
        };
        assert_eq!(points[0], Ok(point));
        assert_eq!(points[1], Err("TSDB: invalid timestamp".to_owned()));
        assert_eq!(points[2], Err("TSDB: invalid value".to_owned()));
        assert!(
            points[3]
                .as_ref()
                .unwrap_err()
                .starts_with("TSDB: invalid key: ")
        );
    }

    #[test]
    fn ranges_take_options_in_any_order() {
        let series = "a".parse().unwrap();
        let expected = RangeOptions {
            count: Some(3),
            aggregation: Some(Buckets {
                function: Function::Avg,
                width: 10,
                timestamp: BucketTimestamp::Middle,
            }),
            ..range(i64::MIN, 9)
        };
        for (options, latest) in [
            ("COUNT 3 AGGREGATION avg 10 BUCKETTIMESTAMP mid", false),
            (
                "BUCKETTIMESTAMP ~ latest ALIGN 0 aggregation AVG 10 COUNT 3",
                true,
            ),
        ] {
            let found = run(&format!("TS.RANGE a - 9 {options}"));
            let expected = RangeOptions {
                latest,
                ..expected.clone()
            };
            assert_eq!(
                found,
                Ok(TimeSeriesCommand::Range(Clone::clone(&series), expected))
            );
        }
        let Ok(TimeSeriesCommand::Range(_, found)) = run("TS.RANGE a 1 + FILTER_BY_VALUE -1 inf")
        else {
            panic!("not accepted");
        };
        assert_eq!(found.values, Some((-1.0, f64::INFINITY)));

        let buckets = |timestamp| Buckets {
            function: Function::Sum,
            width: 10,
            timestamp,
        };
        assert_eq!(buckets(BucketTimestamp::Start).timestamp(20), 20);
        assert_eq!(buckets(BucketTimestamp::Middle).timestamp(20), 25);
        assert_eq!(buckets(BucketTimestamp::End).timestamp(20), 30);
        assert_eq!(buckets(BucketTimestamp::End).timestamp(i64::MAX), i64::MAX);
    }

    #[test]
    fn filters_have_six_forms() {
        let line = "TS.MGET SELECTED_LABELS x filter FILTER a=1 b!=2 c=(3,\"4,5\") d!=(6,'7') e= f!= g=\"8_9\"";
        let expected = Search {
            filters: vec![
                filter("a", &["1"], false),
                filter("b", &["2"], true),
                filter("c", &["3", "4,5"], false),
                filter("d", &["6", "7"], true),
                filter("e", &[], false),
                filter("f", &[], true),
                filter("g", &["8 9"], false),
            ],
            labels: ShownLabels::Some(vec!["x".to_owned()]),
        };
        // `filter` ends the list of names, whatever its case.
        let line = line.replace("filter FILTER", "filter");
        assert_eq!(
            run(&line),
            Ok(TimeSeriesCommand::GetMany(expected.clone(), false))
        );
        // As in Redis, it comes before the filters.
        assert_eq!(
            run(&line.replace("TS.MGET", "TS.MGET LATEST")),
            Ok(TimeSeriesCommand::GetMany(expected, true))
        );
        let Ok(TimeSeriesCommand::RangeMany(search, options)) =
            run("TS.MRANGE 1 2 WITHLABELS COUNT 5 FILTER a=1")
        else {
            panic!("not accepted");
        };
        assert_eq!(search.labels, ShownLabels::All);
        assert_eq!(options.count, Some(5));
    }

    #[test]
    fn rules_are_created_and_deleted() {
        let rule = |function, width_ms| {
            TimeSeriesCommand::CreateRule(Rule {
                source: "cpu".parse().unwrap(),
                destination: "avg1".parse().unwrap(),
                function,
                width_ms,
            })
        };
        assert_eq!(
            run("TS.CREATERULE cpu avg1 AGGREGATION AVG 60000"),
            Ok(rule(Function::Avg, 60_000))
        );
        assert_eq!(
            run("ts.createrule cpu avg1 aggregation count 1 0"),
            Ok(rule(Function::Count, 1))
        );
        assert_eq!(
            run("TS.DELETERULE cpu avg1"),
            Ok(TimeSeriesCommand::DeleteRule {
                source: "cpu".parse().unwrap(),
                destination: "avg1".parse().unwrap(),
            })
        );
    }

    #[test]
    fn what_is_not_supported_is_refused() {
        for (line, expected) in [
            (
                "TS.CREATE",
                "wrong number of arguments for 'ts.create' command",
            ),
            (
                "TS.ALTER a",
                "unknown command 'TS.ALTER'. docs/REDIS.md lists those that Nova has",
            ),
            ("TS.INFO a DEBUG", "TSDB: DEBUG is not supported"),
            ("TS.CREATE a RETENTION x", "TSDB: Couldn't parse RETENTION"),
            ("TS.CREATE a LABELS x", "TSDB: Couldn't parse LABELS"),
            (
                "TS.CREATE a DUPLICATE_POLICY BLOCK",
                "TSDB: DUPLICATE_POLICY BLOCK, or any other than LAST, is not supported",
            ),
            ("TS.CREATE a IGNORE 1 1", "TSDB: IGNORE is not supported"),
            (
                "TS.ADD a 1",
                "wrong number of arguments for 'ts.add' command",
            ),
            ("TS.ADD a 1.5 1", "TSDB: invalid timestamp"),
            (
                "TS.MADD a 1",
                "wrong number of arguments for 'ts.madd' command",
            ),
            ("TS.RANGE a x +", "TSDB: wrong fromTimestamp"),
            ("TS.RANGE a - x", "TSDB: wrong toTimestamp"),
            (
                "TS.RANGE a - + AGGREGATION x 5",
                "TSDB: Unknown aggregation type",
            ),
            (
                "TS.RANGE a - + AGGREGATION twa 5",
                "TSDB: AGGREGATION twa is not supported",
            ),
            (
                "TS.RANGE a - + AGGREGATION avg 0",
                "TSDB: bucketDuration must be greater than zero",
            ),
            ("TS.RANGE a - + EMPTY", "TSDB: EMPTY is not supported"),
            (
                "TS.RANGE a - + FILTER x=1",
                "TSDB: FILTER and labels need TS.MRANGE",
            ),
            (
                "TS.RANGE a - + BUCKETTIMESTAMP -",
                "TSDB: BUCKETTIMESTAMP needs AGGREGATION",
            ),
            (
                "TS.RANGE a - + FILTER_BY_VALUE 1 2 AGGREGATION avg 5",
                "TSDB: FILTER_BY_VALUE together with AGGREGATION is not supported",
            ),
            ("TS.MGET WITHLABELS", "TSDB: missing FILTER argument"),
            (
                "TS.MGET FILTER a!=1 b=",
                "TSDB: please provide at least one matcher",
            ),
            ("TS.MGET FILTER a", "TSDB: failed parsing labels"),
            ("TS.MGET FILTER a=()", "TSDB: failed parsing labels"),
            ("TS.MGET FILTER a=(1", "TSDB: failed parsing labels"),
            (
                "TS.MRANGE - + FILTER a=1 GROUPBY a REDUCE max",
                "TSDB: GROUPBY is not supported",
            ),
            (
                "TS.CREATERULE a b",
                "wrong number of arguments for 'ts.createrule' command",
            ),
            (
                "TS.CREATERULE a b AGGREGATION avg 60000 0 1",
                "wrong number of arguments for 'ts.createrule' command",
            ),
            (
                "TS.CREATERULE a b COUNT avg 60000",
                "wrong number of arguments for 'ts.createrule' command",
            ),
            (
                "TS.CREATERULE a b AGGREGATION std.p 60000",
                "TSDB: AGGREGATION std.p is not supported",
            ),
            (
                "TS.CREATERULE a b AGGREGATION avg 0",
                "TSDB: bucketDuration must be greater than zero",
            ),
            (
                "TS.CREATERULE a b AGGREGATION avg 60000 5",
                "TSDB: an alignTimestamp other than 0 is not supported",
            ),
            (
                "TS.DELETERULE a",
                "wrong number of arguments for 'ts.deleterule' command",
            ),
        ] {
            assert_eq!(run(line), Err(expected.to_owned()), "{line}");
        }
    }
}
