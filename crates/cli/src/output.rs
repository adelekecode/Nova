//! Shows answers of the server.

use std::{
    fmt::{Display, Write as _},
    iter,
};

use nova_protocol::{parse_result, parse_retention_list};

#[derive(Clone, Copy)]
pub struct OutputMode {
    pub color: bool,
    pub raw: bool,
}

pub fn print_response(response: &str, output: OutputMode) {
    println!("{}", format_response(response, output));
}

pub fn colorize(color: bool, code: &str, text: &str) -> String {
    if color {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

/// Formats a raw protocol response for terminal display.
pub fn format_response(response: &str, output: OutputMode) -> String {
    let response = response.trim_end();
    if output.raw {
        return response.to_owned();
    }

    if let Some(reason) = response.strip_prefix("ERR ") {
        return colorize(output.color, "31", &format!("ERR {reason}"));
    }
    if response == "OK" || response == "PONG" {
        return colorize(output.color, "32", response);
    }
    if let Some(rest) = response.strip_prefix("POINTS ") {
        return format_points(rest, output.color);
    }
    if response.starts_with("SERIES ")
        && let Some(formatted) = format_series(response, output.color)
    {
        return formatted;
    }
    if let Ok(list) = parse_retention_list(response) {
        let rows = iter::once(("(all others)".to_owned(), list.default)).chain(
            list.rules
                .iter()
                .map(|(selector, limit)| (selector.to_string(), *limit)),
        );
        return format_rows(&rows.collect::<Vec<_>>());
    }
    if let Some(rest) = response
        .strip_prefix("INFO ")
        .or_else(|| response.strip_prefix("EXPLAIN "))
    {
        return format_info(rest, output.color);
    }
    response.to_owned()
}

fn format_points(rest: &str, color: bool) -> String {
    let Some((count, body)) = rest.split_once(' ') else {
        if rest == "0" {
            return colorize(color, "90", "(0 points)");
        }
        return format!("POINTS {rest}");
    };

    let rows: Vec<(&str, &str)> = body
        .split(';')
        .filter(|pair| !pair.is_empty())
        .filter_map(|pair| pair.split_once(' '))
        .collect();

    if rows.is_empty() {
        return colorize(color, "90", "(0 points)");
    }

    let mut output = format_table(&rows);
    output.push_str(&colorize(color, "90", &format!("({count} points)")));
    output
}

/// Formats the result of a query, or returns `None` if it is malformed.
fn format_series(response: &str, color: bool) -> Option<String> {
    let series = parse_result(response).ok()?;
    let mut output = String::new();
    for result in &series {
        let rows: Vec<(String, String)> = result
            .points
            .iter()
            .map(|point| (point.timestamp.to_string(), point.value.to_string()))
            .collect();
        let _ = writeln!(
            output,
            "{}\n{}",
            colorize(color, "36", &result.key.to_string()),
            format_table(&rows)
        );
    }
    let points: usize = series.iter().map(|result| result.points.len()).sum();
    let total = format!("({} series, {points} points)", series.len());
    output.push_str(&colorize(color, "90", &total));
    Some(output)
}

/// Formats timestamps and values as a table that ends with a line break.
fn format_table(rows: &[(impl AsRef<str>, impl AsRef<str>)]) -> String {
    let timestamp_width = rows
        .iter()
        .map(|(timestamp, _)| timestamp.as_ref().len())
        .max()
        .unwrap_or("timestamp".len())
        .max("timestamp".len())
        + 2;

    let mut output = format!("{:<timestamp_width$}{}\n", "timestamp", "value");
    for (timestamp, value) in rows {
        let (timestamp, value) = (timestamp.as_ref(), value.as_ref());
        let _ = writeln!(output, "{timestamp:<timestamp_width$}{value}");
    }
    output
}

fn format_info(rest: &str, color: bool) -> String {
    let fields: Vec<(&str, &str)> = rest
        .split_ascii_whitespace()
        .filter_map(|field| field.split_once('='))
        .collect();

    if fields.is_empty() {
        return colorize(color, "90", "(empty)");
    }

    format_rows(&fields)
}

/// Formats names and values in two columns.
fn format_rows(rows: &[(impl AsRef<str>, impl Display)]) -> String {
    let key_width = rows
        .iter()
        .map(|(key, _)| key.as_ref().chars().count())
        .max()
        .unwrap_or(0)
        + 2;
    let mut output = String::new();
    for (index, (key, value)) in rows.iter().enumerate() {
        let key = key.as_ref();
        if index > 0 {
            output.push('\n');
        }
        let _ = write!(output, "{key:<key_width$}{value}");
    }
    output
}

#[cfg(test)]
mod tests {
    use super::{OutputMode, format_response};

    fn plain_output() -> OutputMode {
        OutputMode {
            color: false,
            raw: false,
        }
    }

    #[test]
    fn lists_retention_rules_in_columns() {
        let response = r#"RETENTION 30d 2 cpu{host="a b"} 1d mem forever"#;
        assert_eq!(
            format_response(response, plain_output()),
            "(all others)     30d\ncpu{host=\"a b\"}  1d\nmem              forever"
        );
    }

    #[test]
    fn formats_points_with_dynamic_columns() {
        assert_eq!(
            format_response("POINTS 2 1 2.5;100000 3.5", plain_output()),
            "timestamp  value\n1          2.5\n100000     3.5\n(2 points)"
        );
    }

    #[test]
    fn formats_zero_points() {
        assert_eq!(format_response("POINTS 0 ", plain_output()), "(0 points)");
    }

    #[test]
    fn formats_query_results_by_series() {
        assert_eq!(
            format_response(
                r#"SERIES 2 cpu 1 100 2.5 cpu{host="web 1"} 2 1 3 2 4"#,
                plain_output()
            ),
            "cpu\ntimestamp  value\n100        2.5\n\n\
             cpu{host=\"web 1\"}\ntimestamp  value\n1          3\n2          4\n\n\
             (2 series, 3 points)"
        );
        assert_eq!(
            format_response("SERIES 0", plain_output()),
            "(0 series, 0 points)"
        );
        assert_eq!(format_response("SERIES 1", plain_output()), "SERIES 1");
    }

    #[test]
    fn formats_info_as_key_value_rows() {
        assert_eq!(
            format_response(
                "INFO version=0.1.0 git=unknown rustc=1.90.0 profile=debug metrics=1 series=1 memory_bytes=4096 segments=1 points=2",
                plain_output()
            ),
            "version       0.1.0\ngit           unknown\nrustc         1.90.0\nprofile       debug\nmetrics       1\nseries        1\nmemory_bytes  4096\nsegments      1\npoints        2"
        );
    }

    #[test]
    fn raw_output_skips_formatting() {
        assert_eq!(
            format_response(
                "POINTS 1 100 42",
                OutputMode {
                    color: false,
                    raw: true,
                },
            ),
            "POINTS 1 100 42"
        );
    }
}
