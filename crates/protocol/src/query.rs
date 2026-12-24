//! The `QUERY` command and its response.

use std::{fmt::Write, str::FromStr};

use nova_query::{Aggregation, Function, Incomplete, Operation, SeriesResult, TimeRange};
use nova_types::{InvalidSelector, InvalidSeries, Point, Selector, SeriesKey};
use thiserror::Error;

use crate::{
    ParseError,
    mistakes::{Number, forms},
    number, split_words,
    times::{parse_duration, parse_time},
};

/// A parsed query, which [`nova_query::Query::new`] still has to validate.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueryCommand {
    /// Which series to read.
    pub selector: Selector,
    /// Inclusive lower bound.
    pub start: i64,
    /// Inclusive upper bound.
    pub end: i64,
    /// What to compute.
    pub operation: Operation,
}

/// Parses a query as people write it, without the name of a command. Times can be relative to `now`, such as `-1h`,
/// and a period can have a unit, such as `5m`.
///
/// # Errors
///
/// Returns [`ParseError`] when a part is missing or malformed.
pub fn parse_query(text: &str, now: i64) -> Result<QueryCommand, ParseError> {
    parse_words(text, forms::QUERY_TEXT, Some(now))
}

/// Parses everything after the command's name:
///
/// ```text
/// <selector> <start> <end> [LAST <count> | <function> [EVERY <ms>] [BY <label>,... | COMBINED]]
/// ```
///
/// Errors show `form`, since the command can also start with `EXPLAIN`.
pub fn parse(arguments: &str, form: &'static str) -> Result<QueryCommand, ParseError> {
    parse_words(arguments, form, None)
}

fn parse_words(
    arguments: &str,
    form: &'static str,
    now: Option<i64>,
) -> Result<QueryCommand, ParseError> {
    let words = split_words(arguments).map_err(|error| match error {
        // Braces that don't close hold conditions here, not labels.
        ParseError::InvalidLabels(InvalidSeries::Syntax) => InvalidSelector::Syntax.into(),
        error => error,
    })?;
    let [selector, start, end, operation @ ..] = words.as_slice() else {
        return Err(ParseError::WrongArity(form));
    };
    let time = |word| match now.and_then(|now| parse_time(word, now)) {
        Some(millis) => Ok(millis),
        None => number(word, Number::Timestamp),
    };
    Ok(QueryCommand {
        selector: Selector::from_client(selector)?,
        start: time(start)?,
        end: time(end)?,
        operation: parse_operation(operation, now.is_some())?,
    })
}

fn parse_operation(words: &[&str], has_units: bool) -> Result<Operation, ParseError> {
    let Some((name, mut rest)) = words.split_first() else {
        return Ok(Operation::Points);
    };
    let function = match name.to_ascii_uppercase().as_str() {
        name @ ("FIRST" | "LAST") => {
            let [count] = rest else {
                return Err(ParseError::InvalidOperation);
            };
            let count = number(count, Number::Count)?;
            return Ok(if name == "FIRST" {
                Operation::First(count)
            } else {
                Operation::Last(count)
            });
        }
        "MIN" => Function::Min,
        "MAX" => Function::Max,
        "SUM" => Function::Sum,
        "COUNT" => Function::Count,
        "AVG" => Function::Avg,
        "RATE" => Function::Rate,
        _ => return Err(ParseError::InvalidOperation),
    };

    let mut bucket_width = None;
    if let [keyword, width, after @ ..] = rest
        && keyword.eq_ignore_ascii_case("EVERY")
    {
        let millis = parse_duration(width).filter(|_| has_units);
        bucket_width = Some(match millis {
            Some(millis) => millis,
            None => number(width, Number::Period)?,
        });
        rest = after;
    }
    let group_by = match rest {
        [] => None,
        [keyword] if keyword.eq_ignore_ascii_case("COMBINED") => Some(Vec::new()),
        [keyword, labels] if keyword.eq_ignore_ascii_case("BY") => Some(
            nova_types::parse_label_names(labels)
                .ok_or(ParseError::InvalidLabels(InvalidSeries::Syntax))?,
        ),
        _ => return Err(ParseError::InvalidOperation),
    };
    Ok(Operation::Aggregate(Aggregation {
        function,
        bucket_width,
        group_by,
    }))
}

/// How many times with missing points an answer lists at most.
pub const MAX_INCOMPLETE: usize = 100;

/// The response to a query.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct QueryAnswer {
    /// Series or groups with at least one point.
    pub series: Vec<SeriesResult>,
    /// Points that could be in the answer, but can't be read, so that the answer may lack them. At most
    /// [`MAX_INCOMPLETE`] are listed.
    pub incomplete: Vec<Incomplete>,
}

impl QueryAnswer {
    /// Returns whether points that could be in the answer can't be read, so that it may lack them.
    #[must_use]
    pub fn is_incomplete(&self) -> bool {
        !self.incomplete.is_empty()
    }
}

/// The series of the answer.
impl IntoIterator for QueryAnswer {
    type Item = SeriesResult;
    type IntoIter = std::vec::IntoIter<SeriesResult>;

    fn into_iter(self) -> Self::IntoIter {
        self.series.into_iter()
    }
}

/// Writes the response to a query:
///
/// ```text
/// SERIES <series> (<key> <points> (<timestamp> <value>)*)* [INCOMPLETE <times> (<key> <start> <end> <points>)*]
/// ```
///
/// Words are separated by single spaces. A key can contain spaces, but only between braces. The part about missing
/// points is only there if some are, with at most [`MAX_INCOMPLETE`] times, and `-` if their number isn't known.
#[must_use]
pub fn write_result(series: &[SeriesResult], incomplete: &[Incomplete]) -> String {
    let mut response = String::with_capacity(estimated_bytes(series));
    let _ = write!(response, "SERIES {}", series.len());
    for SeriesResult { key, points } in series {
        // Writing to a string cannot fail.
        let _ = write!(response, " {key} {}", points.len());
        for Point { timestamp, value } in points {
            let _ = write!(response, " {timestamp} ");
            write_value(&mut response, *value);
        }
    }
    if !incomplete.is_empty() {
        let listed = &incomplete[..incomplete.len().min(MAX_INCOMPLETE)];
        let _ = write!(response, " INCOMPLETE {}", listed.len());
        for Incomplete {
            series,
            range,
            points,
        } in listed
        {
            let _ = write!(response, " {series} {} {} ", range.start(), range.end());
            let _ = match points {
                Some(points) => write!(response, "{points}"),
                None => write!(response, "-"),
            };
        }
    }
    response
}

/// Estimates how long an answer with these series is, so that it doesn't have to grow and be copied while it is
/// written. A timestamp in milliseconds and a short value take about 24 bytes, and the key what its labels take.
#[must_use]
pub fn estimated_bytes(series: &[SeriesResult]) -> usize {
    let each = |SeriesResult { key, points }: &SeriesResult| {
        let labels: usize = key
            .labels
            .iter()
            .map(|(name, value)| name.len() + value.len() + 4)
            .sum();
        key.metric.as_str().len() + labels + 16 + points.len() * 24
    };
    16 + series.iter().map(each).sum::<usize>()
}

/// Writes very large and very small values with an exponent. They would otherwise take hundreds of
/// digits, so that a limit on points would hardly limit the response.
pub fn write_value(response: &mut String, value: f64) {
    let is_short = !value.is_finite() || value == 0.0 || (1e-7..1e17).contains(&value.abs());
    let _ = if is_short {
        write!(response, "{value}")
    } else {
        write!(response, "{value:e}")
    };
}

/// The response to a query is not what [`write_result`] writes.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[error("malformed query result")]
pub struct MalformedResult;

/// Parses the response to a query.
///
/// # Errors
///
/// Returns an error if the text is anything but a complete result.
pub fn parse_result(response: &str) -> Result<QueryAnswer, MalformedResult> {
    let words = split_words(response).map_err(|_| MalformedResult)?;
    let mut words = words.into_iter();
    if words.next() != Some("SERIES") {
        return Err(MalformedResult);
    }
    let count: usize = next(&mut words)?;
    // Capacity is never reserved for a count that the text may not live up to.
    let mut series = Vec::new();
    for _ in 0..count {
        let key: SeriesKey = next(&mut words)?;
        let count: usize = next(&mut words)?;
        let mut points = Vec::new();
        for _ in 0..count {
            let timestamp = next(&mut words)?;
            points.push(Point::new(timestamp, next(&mut words)?));
        }
        series.push(SeriesResult { key, points });
    }
    let mut incomplete = Vec::new();
    if let Some(word) = words.next() {
        if word != "INCOMPLETE" {
            return Err(MalformedResult);
        }
        let count: usize = next(&mut words)?;
        if count == 0 || count > MAX_INCOMPLETE {
            return Err(MalformedResult);
        }
        for _ in 0..count {
            let series: SeriesKey = next(&mut words)?;
            let range = TimeRange::new(next(&mut words)?, next(&mut words)?)
                .map_err(|_| MalformedResult)?;
            let points = match words.next().ok_or(MalformedResult)? {
                "-" => None,
                word => Some(word.parse().map_err(|_| MalformedResult)?),
            };
            incomplete.push(Incomplete {
                series,
                range,
                points,
            });
        }
        if words.next().is_some() {
            return Err(MalformedResult);
        }
    }
    Ok(QueryAnswer { series, incomplete })
}

fn next<'a, T: FromStr>(words: &mut impl Iterator<Item = &'a str>) -> Result<T, MalformedResult> {
    let word = words.next().ok_or(MalformedResult)?;
    word.parse().map_err(|_| MalformedResult)
}

#[cfg(test)]
mod tests {
    use nova_query::{Aggregation, Function, Incomplete, Operation, SeriesResult, TimeRange};
    use nova_types::{InvalidSeries, Point};

    use super::{
        MAX_INCOMPLETE, MalformedResult, QueryAnswer, parse_query, parse_result, write_result,
        write_value,
    };
    use crate::{Command, ParseError, parse};

    fn operation(text: &str) -> Result<Operation, ParseError> {
        match parse(&format!("QUERY cpu 1 2 {text}"))? {
            Command::Query(query) => Ok(query.operation),
            command => panic!("expected a query, not {command:?}"),
        }
    }

    fn aggregation(
        function: Function,
        bucket_width: Option<i64>,
        group_by: Option<&[&str]>,
    ) -> Operation {
        Operation::Aggregate(Aggregation {
            function,
            bucket_width,
            group_by: group_by.map(|names| names.iter().map(|&name| name.to_owned()).collect()),
        })
    }

    #[test]
    fn parses_selector_and_range() {
        let text = r#"query cpu{host=~"web 1|}", !rack} -5 10"#;
        let Command::Query(query) = parse(text).unwrap() else {
            panic!("expected a query");
        };
        assert_eq!(
            query.selector,
            r#"cpu{host=~"web 1|}",!rack}"#.parse().unwrap()
        );
        assert_eq!((query.start, query.end), (-5, 10));
        assert_eq!(query.operation, Operation::Points);

        let explain = parse(&format!("EXPLAIN {text}")).unwrap();
        assert_eq!(explain, Command::Explain(query));
    }

    #[test]
    fn people_can_write_times_and_periods() {
        let now = 1_700_000_000_000;
        let query = parse_query("cpu -1h now avg every 1m30s by host", now).unwrap();
        let same = parse("QUERY cpu 1699996400000 1700000000000 AVG EVERY 90000 BY host").unwrap();
        assert_eq!(same, Command::Query(query));
        // Names that aren't plain are in quotes, also with spaces in them.
        let query = parse_query(r#"cpu -1h now max by host,"http route",service.name"#, now);
        let Operation::Aggregate(aggregation) = query.unwrap().operation else {
            panic!("not an aggregation");
        };
        let names = ["host", "http route", "service.name"].map(str::to_owned);
        assert_eq!(aggregation.group_by, Some(names.to_vec()));
        // What a command understands means the same here.
        let query = parse_query(" cpu  -5 10 LAST 2 ", now).unwrap();
        assert_eq!(
            parse("QUERY cpu -5 10 LAST 2").unwrap(),
            Command::Query(query)
        );
        for (text, code) in [
            ("", "WRONG_ARITY"),
            ("cpu now", "WRONG_ARITY"),
            ("cpu -1x now", "INVALID_NUMBER"),
            ("cpu -1h now LAST 1h", "INVALID_NUMBER"),
            ("cpu -1h now AVG EVERY m", "INVALID_NUMBER"),
        ] {
            assert_eq!(parse_query(text, now).unwrap_err().code(), code, "{text}");
        }
        // A command only has milliseconds.
        assert!(parse("QUERY cpu -1h now").is_err());
        assert!(parse("QUERY cpu 1 2 AVG EVERY 5m").is_err());
    }

    #[test]
    fn parses_operations() {
        for (text, expected) in [
            ("first 2", Operation::First(2)),
            ("LAST 5", Operation::Last(5)),
            ("min", aggregation(Function::Min, None, None)),
            ("MAX EVERY 60", aggregation(Function::Max, Some(60), None)),
            ("sum by a", aggregation(Function::Sum, None, Some(&["a"]))),
            (
                "COUNT every 1 BY b,a",
                aggregation(Function::Count, Some(1), Some(&["b", "a"])),
            ),
            ("AVG COMBINED", aggregation(Function::Avg, None, Some(&[]))),
            (
                "RATE EVERY 9 COMBINED",
                aggregation(Function::Rate, Some(9), Some(&[])),
            ),
            // The query itself refuses these, with codes that say why.
            ("LAST 0", Operation::Last(0)),
            ("SUM EVERY -1", aggregation(Function::Sum, Some(-1), None)),
        ] {
            assert_eq!(operation(text), Ok(expected), "{text}");
        }
        // An empty name of a label.
        assert_eq!(
            operation("SUM BY a,"),
            Err(ParseError::InvalidLabels(InvalidSeries::Syntax))
        );
    }

    #[test]
    fn malformed_queries_are_refused() {
        for (text, code) in [
            ("QUERY", "WRONG_ARITY"),
            ("QUERY cpu 1", "WRONG_ARITY"),
            ("QUERY bad/name 1 2", "INVALID_METRIC"),
            ("QUERY cpu{host=a} 1 2", "INVALID_MATCHER"),
            (r#"QUERY cpu{host="a" 1 2"#, "INVALID_MATCHER"),
            ("QUERY cpu one 2", "INVALID_NUMBER"),
            ("QUERY cpu 1 2 MEDIAN", "INVALID_OPERATION"),
            ("QUERY cpu 1 2 LAST", "INVALID_OPERATION"),
            ("QUERY cpu 1 2 LAST 1 2", "INVALID_OPERATION"),
            ("QUERY cpu 1 2 LAST -1", "INVALID_NUMBER"),
            ("QUERY cpu 1 2 AVG EVERY", "INVALID_OPERATION"),
            ("QUERY cpu 1 2 AVG EVERY 1m", "INVALID_NUMBER"),
            ("QUERY cpu 1 2 AVG BY", "INVALID_OPERATION"),
            ("QUERY cpu 1 2 AVG BY a b", "INVALID_OPERATION"),
            ("QUERY cpu 1 2 AVG BY a EVERY 5", "INVALID_OPERATION"),
            ("QUERY cpu 1 2 AVG COMBINED BY a", "INVALID_OPERATION"),
            ("EXPLAIN", "UNKNOWN_COMMAND"),
            ("EXPLAIN RANGE cpu 1 2", "UNKNOWN_COMMAND"),
        ] {
            assert_eq!(parse(text).unwrap_err().code(), code, "{text}");
        }
    }

    #[test]
    fn results_have_a_fixed_form() {
        assert_eq!(write_result(&[], &[]), "SERIES 0");
        let series = [
            SeriesResult {
                key: r#"cpu{host="a b"}"#.parse().unwrap(),
                points: vec![
                    Point::new(-5, 1.5),
                    Point::new(0, f64::NAN),
                    Point::new(1, 1e300),
                ],
            },
            SeriesResult {
                key: "mem".parse().unwrap(),
                points: Vec::new(),
            },
        ];
        assert_eq!(
            write_result(&series, &[]),
            r#"SERIES 2 cpu{host="a b"} 3 -5 1.5 0 NaN 1 1e300 mem 0"#
        );
        assert_eq!(parse_result("SERIES 0"), Ok(QueryAnswer::default()));
        let write = |answer: QueryAnswer| write_result(&answer.series, &answer.incomplete);
        for text in [
            r#"SERIES 2 cpu 2 -1 0.5 7 NaN cpu{host="a 1 } \" x"} 1 3 -inf"#,
            r#"SERIES 1 cpu 1 1 2 INCOMPLETE 2 cpu 0 9 3 cpu{host="a b"} -5 -5 -"#,
            "SERIES 0 INCOMPLETE 1 cpu -9223372036854775808 9223372036854775807 -",
        ] {
            assert_eq!(write(parse_result(text).unwrap()), text);
        }
    }

    #[test]
    fn at_most_a_hundred_times_are_listed() {
        let missing = Incomplete {
            series: "cpu".parse().unwrap(),
            range: TimeRange::new(1, 2).unwrap(),
            points: Some(7),
        };
        let all = vec![missing; MAX_INCOMPLETE + 1];
        let answer = parse_result(&write_result(&[], &all)).unwrap();
        assert_eq!(answer.incomplete, all[..MAX_INCOMPLETE]);
    }

    #[test]
    fn values_are_never_long() {
        for (value, expected) in [
            (0.0, "0"),
            (-0.0, "-0"),
            (0.1, "0.1"),
            (-1_700_000_000_000.5, "-1700000000000.5"),
            (f64::MAX, "1.7976931348623157e308"),
            (-5e-324, "-5e-324"),
            (f64::NEG_INFINITY, "-inf"),
            (f64::NAN, "NaN"),
        ] {
            let mut text = String::new();
            write_value(&mut text, value);
            assert_eq!(text, expected);
        }
    }

    #[test]
    fn malformed_results_are_refused() {
        for text in [
            "",
            "POINTS 0",
            "SERIES",
            "SERIES x",
            "SERIES 1",
            "SERIES 1 cpu",
            "SERIES 1 cpu 1",
            "SERIES 1 cpu 1 5",
            "SERIES 1 cpu 1 5 x",
            "SERIES 1 cpu 1 5 6 7",
            "SERIES 0 cpu 0",
            "SERIES 18446744073709551615 cpu 0",
            "SERIES 1 cpu 18446744073709551615 1 2",
            r#"SERIES 1 cpu{host="a" 0"#,
            "SERIES 0 INCOMPLETE",
            "SERIES 0 INCOMPLETE 0",
            "SERIES 0 INCOMPLETE 101",
            "SERIES 0 INCOMPLETE 1 cpu 1 2",
            "SERIES 0 INCOMPLETE 1 cpu 2 1 -",
            "SERIES 0 INCOMPLETE 1 cpu 1 2 x",
            "SERIES 0 INCOMPLETE 1 cpu 1 2 - x",
            "SERIES 0 WARNING 1 cpu 1 2 -",
        ] {
            assert_eq!(parse_result(text), Err(MalformedResult), "{text}");
        }
    }
}
