//! Shows answers of the server.

use std::{
    borrow::Cow,
    fmt::{Display, Write as _},
    iter,
};

use nova_protocol::{
    AuditEntry, parse_audit, parse_backup_status, parse_list, parse_result, parse_retention_list,
    parse_top_answer, write_name,
};
use nova_query::Incomplete;
use nova_types::Point;

use crate::{
    data::{Answer, TOP_NUMBERS, backup_fields},
    times::format_time,
};

/// How answers are shown.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Format {
    /// For people.
    #[default]
    Table,
    /// As the server sent them.
    Raw,
    Json,
    Csv,
}

#[derive(Clone, Copy, Default)]
pub struct OutputMode {
    pub format: Format,
    pub color: bool,
    /// Whether the output goes to a terminal, and not to a file or another program.
    pub terminal: bool,
    /// Whether a person types the commands and sees the answers, who can also get notes about them.
    pub notes: bool,
}

/// Prints an answer. An error in CSV goes to the error output, so that it can't be taken for data.
pub fn print_response(response: &str, output: OutputMode) {
    let response = response.trim_end();
    match output.format {
        Format::Table | Format::Raw => println!("{}", format_response(response, output)),
        Format::Json => {
            let answer = Answer::parse(response);
            println!("{}", printable(&answer.to_json(), output));
            warn_if_incomplete(&answer);
        }
        Format::Csv => {
            let shown = printable(response, output);
            let answer = Answer::parse(&shown);
            if let Some(csv) = answer.to_csv() {
                println!("{csv}");
                warn_if_incomplete(&answer);
            } else {
                eprintln!("{}", without_controls(response));
            }
        }
    }
}

/// Says on the error output that data lacks points, so that the data itself keeps its form.
fn warn_if_incomplete(answer: &Answer<'_>) {
    if let Answer::Series(answer) = answer
        && answer.is_incomplete()
    {
        eprintln!(
            "{}",
            without_controls(&describe_incomplete(&answer.incomplete))
        );
    }
}

/// Says which points the answer lacks because they can't be read.
pub fn describe_incomplete(incomplete: &[Incomplete]) -> String {
    let mut text = "Incomplete: points can't be read".to_owned();
    for (index, missing) in incomplete.iter().take(3).enumerate() {
        let separator = if index == 0 { " in" } else { "," };
        let _ = write!(
            text,
            "{separator} {} from {} to {}",
            missing.series,
            missing.range.start(),
            missing.range.end()
        );
        if let Some(points) = missing.points {
            let _ = write!(text, " ({points} points)");
        }
    }
    if incomplete.len() > 3 {
        let _ = write!(text, ", and {} more", incomplete.len() - 3);
    }
    text
}

/// Prints a note for a person, after an answer.
pub fn print_note(note: &str, output: OutputMode) {
    println!("{}", colorize(output.color, "33", &format!("Note: {note}")));
}

/// Whether the server refused a command.
pub fn is_refused(response: &str) -> bool {
    response.starts_with("ERR ")
}

/// Makes text from the server safe for a terminal. Programs that read the output get it as it is.
pub fn printable(text: &str, output: OutputMode) -> Cow<'_, str> {
    if output.terminal {
        without_controls(text)
    } else {
        Cow::Borrowed(text)
    }
}

/// Replaces control characters, which could change the terminal, with symbols such as ␛.
///
/// Symbols and not escape sequences, because the text can still be parsed then.
pub fn without_controls(text: &str) -> Cow<'_, str> {
    if !text.contains(char::is_control) {
        return Cow::Borrowed(text);
    }
    let symbol = |character: char| match character {
        // Unicode has a symbol for each, in the same order.
        '\0'..='\x1f' => char::from_u32(0x2400 + u32::from(character)).unwrap_or('\u{fffd}'),
        '\x7f' => '\u{2421}',
        _ if character.is_control() => '\u{fffd}',
        _ => character,
    };
    Cow::Owned(text.chars().map(symbol).collect())
}

pub fn colorize(color: bool, code: &str, text: &str) -> String {
    if color {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

/// Formats an answer for people, or leaves it as it is.
pub fn format_response(response: &str, output: OutputMode) -> String {
    let response = printable(response.trim_end(), output);
    let response = response.as_ref();
    if output.format == Format::Raw {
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
    if let Ok(list) = parse_list(response) {
        let names = list.names.iter().map(|name| write_name(name) + "\n");
        let more = match list.names.last() {
            Some(last) if list.has_more => format!(", more with AFTER {}", write_name(last)),
            _ => String::new(),
        };
        let total = format!("({} names{more})", list.names.len());
        return names.collect::<String>() + &colorize(output.color, "90", &total);
    }
    if let Ok(names) = parse_top_answer(response) {
        return format_top(&names, output.color);
    }
    if let Ok(entries) = parse_audit(response) {
        return format_audit(&entries, output.color);
    }
    if let Some(rest) = ["HELLO ", "INFO ", "EXPLAIN ", "MEMORY "]
        .iter()
        .find_map(|name| response.strip_prefix(name))
    {
        return format_info(rest, output.color);
    }
    if let Some(fields) = backup_fields(response).or_else(|| parse_backup_status(response)) {
        return format_rows(&fields.into_iter().map(readable).collect::<Vec<_>>());
    }
    response.to_owned()
}

/// Shows the times in the answer to `BACKUP STATUS` as people write them.
fn readable<'a>((name, value): (&'a str, &'a str)) -> (&'a str, Cow<'a, str>) {
    let is_time = matches!(
        name,
        "running_since" | "waiting_since" | "last_ended" | "newest_time"
    );
    let time = is_time.then(|| value.parse());
    match time {
        Some(Ok(millis)) => (name, Cow::Owned(format_time(millis))),
        _ => (name, Cow::Borrowed(value)),
    }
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
    let answer = parse_result(response).ok()?;
    let series = &answer.series;
    let mut output = String::new();
    for result in series {
        let _ = writeln!(output, "{}", colorize(color, "36", &result.key.to_string()));
        // Without a string for each point.
        let width = result
            .points
            .iter()
            .map(|point| width_of(point.timestamp))
            .max()
            .unwrap_or(0);
        let width = width.max("timestamp".len()) + 2;
        let _ = writeln!(output, "{:<width$}value", "timestamp");
        for Point { timestamp, value } in &result.points {
            let _ = writeln!(output, "{timestamp:<width$}{value}");
        }
        output.push('\n');
    }
    let points: usize = series.iter().map(|result| result.points.len()).sum();
    let total = format!("({} series, {points} points)", series.len());
    output.push_str(&colorize(color, "90", &total));
    if answer.is_incomplete() {
        output.push('\n');
        output.push_str(&colorize(
            color,
            "33",
            &describe_incomplete(&answer.incomplete),
        ));
    }
    Some(output)
}

/// Formats the record of administrative commands, with the command last, since it can be long.
fn format_audit(entries: &[AuditEntry], color: bool) -> String {
    let total = colorize(color, "90", &format!("({} entries)", entries.len()));
    if entries.is_empty() {
        return total;
    }
    let mut rows = vec![["time", "user", "address", "result", "command"].map(str::to_owned)];
    rows.extend(entries.iter().map(|entry| {
        let address = entry.address.map(|address| address.to_string());
        let command = match entry.count {
            1 => entry.command.clone(),
            count => format!("{} ({count} times)", entry.command),
        };
        [
            format_time(entry.timestamp),
            entry.user.clone().unwrap_or_else(|| "-".to_owned()),
            address.unwrap_or_else(|| "-".to_owned()),
            entry.result.clone(),
            command,
        ]
    }));
    let mut widths = [0; 4];
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = cell.chars().count().max(*width);
        }
    }
    let mut output = String::new();
    for row in &rows {
        for (cell, width) in row.iter().zip(widths) {
            let _ = write!(output, "{cell:<width$}  ");
        }
        let _ = writeln!(output, "{}", row[4]);
    }
    output + &total
}

/// Returns how many characters a timestamp takes, without writing it.
fn width_of(timestamp: i64) -> usize {
    let digits = timestamp
        .unsigned_abs()
        .checked_ilog10()
        .map_or(1, |power| power as usize + 1);
    digits + usize::from(timestamp < 0)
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

/// Formats names with how many series have them, and for labels also how many values there are.
fn format_top(names: &[(String, Vec<usize>)], color: bool) -> String {
    let name_width = names
        .iter()
        .map(|(name, _)| write_name(name).chars().count());
    let name_width = name_width.max().unwrap_or(0).max("name".len());
    let columns = names.first().map_or(0, |(_, numbers)| numbers.len());
    let mut output = String::new();
    if columns > 0 {
        let _ = write!(output, "{:<name_width$}", "name");
        for title in &TOP_NUMBERS[..columns] {
            let _ = write!(output, "{title:>12}");
        }
        output.push('\n');
    }
    for (name, numbers) in names {
        let _ = write!(output, "{:<name_width$}", write_name(name));
        for number in numbers {
            let _ = write!(output, "{number:>12}");
        }
        output.push('\n');
    }
    output + &colorize(color, "90", &format!("({} names)", names.len()))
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
    use nova_query::{Incomplete, TimeRange};

    use super::{Format, OutputMode, describe_incomplete, format_response, printable};

    fn plain_output() -> OutputMode {
        OutputMode::default()
    }

    #[test]
    fn control_characters_do_not_reach_a_terminal() {
        let hostile = "\x1b]0a\x07\r\x7f\u{9b}31m";
        for format in [Format::Table, Format::Raw] {
            let terminal = OutputMode {
                format,
                terminal: true,
                ..plain_output()
            };
            for answer in [
                hostile.to_owned(),
                format!("ERR {hostile}"),
                format!("POINTS 2 1 {hostile};{hostile} 2"),
                format!("SERIES {hostile}"),
                format!("SERIES 1 cpu{{a=\"{hostile}\"}} 1 1 2"),
                format!("RETENTION 1d 1 cpu{{a=\"{hostile}\"}} 1d"),
                format!("LIST 1 MORE {hostile}"),
                format!("TOP 1 {hostile} 1"),
                format!("MEMORY series={hostile}"),
                format!("BACKUPS last=a message={hostile}"),
                format!("INFO version={hostile} {hostile}=1"),
                format!("EXPLAIN metric={hostile}"),
            ] {
                let shown = format_response(&answer, terminal);
                let is_unsafe = |character: char| character.is_control() && character != '\n';
                assert!(!shown.contains(is_unsafe), "{shown:?}");
                assert!(shown.contains("\u{241b}]0a\u{2407}"), "{shown:?}");
            }
            assert_eq!(
                printable(hostile, terminal),
                "\u{241b}]0a\u{2407}\u{240d}\u{2421}\u{fffd}31m"
            );
        }
        assert_eq!(printable(hostile, plain_output()), hostile);
    }

    #[test]
    fn shows_backups_with_readable_times() {
        for (response, expected) in [
            (
                "BACKUP nightly 5 60 0 0",
                "name               nightly\npoints             5\nbytes              60\n\
                 damaged_blocks     0\nunusable_segments  0",
            ),
            (
                "BACKUPS running=none last=a last_ended=1765678500000 message=no disk  here",
                "running     none\nlast        a\nlast_ended  2025-12-14 02:15:00 UTC\nmessage     no disk  here",
            ),
            ("BACKUP nightly", "BACKUP nightly"),
        ] {
            assert_eq!(format_response(response, plain_output()), expected);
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
    fn lists_names_in_lines() {
        for (response, expected) in [
            ("LIST 0 END", "(0 names)"),
            (
                r#"LIST 2 END cpu cpu{a="b c"}"#,
                "cpu\ncpu{a=\"b c\"}\n(2 names)",
            ),
            (
                r#"LIST 2 MORE a "b c""#,
                "a\n\"b c\"\n(2 names, more with AFTER \"b c\")",
            ),
            ("LIST 3 END a", "LIST 3 END a"),
        ] {
            assert_eq!(format_response(response, plain_output()), expected);
        }
    }

    #[test]
    fn shows_the_largest_names_in_columns() {
        for (response, expected) in [
            ("TOP 0", "(0 names)"),
            (
                r#"TOP 2 cpu.usage 1200000 "a b" 3"#,
                "name           series\ncpu.usage     1200000\n\"a b\"               3\n(2 names)",
            ),
            (
                "TOP 1 host 12 3",
                "name      series      values\nhost          12           3\n(1 names)",
            ),
            ("TOP 1 host", "TOP 1 host"),
        ] {
            assert_eq!(format_response(response, plain_output()), expected);
        }
    }

    #[test]
    fn shows_the_record_of_commands_in_columns() {
        let response = "AUDIT 2 9 0 - - OK 1 \"REPLICA PROMOTE\" \
            8 60000 ops 192.0.2.7 READ_ONLY 3 \"DELETE cpu{host=\\\"a b\\\"} ALL\"";
        let shown = format_response(response, plain_output());
        let mut lines = shown.lines();
        let mut next = || lines.next().unwrap().split_whitespace().collect::<Vec<_>>();
        assert_eq!(next(), ["time", "user", "address", "result", "command"]);
        assert!(next().ends_with(&["-", "-", "OK", "REPLICA", "PROMOTE"]));
        let refused = "ops 192.0.2.7 READ_ONLY DELETE cpu{host=\"a b\"} ALL (3 times)";
        assert!(next().join(" ").ends_with(refused), "{shown}");
        assert_eq!(next(), ["(2", "entries)"]);
        // The commands begin below their title.
        let column = |text| shown.lines().find_map(|line| line.find(text));
        assert_eq!(column("REPLICA PROMOTE"), column("command"));
        assert_eq!(column("DELETE"), column("command"));

        assert_eq!(format_response("AUDIT 0", plain_output()), "(0 entries)");
        assert_eq!(format_response("AUDIT 1 9", plain_output()), "AUDIT 1 9");
    }

    #[test]
    fn formats_points_with_dynamic_columns() {
        assert_eq!(
            format_response("POINTS 2 1 2.5;100000 3.5", plain_output()),
            "timestamp  value\n1          2.5\n100000     3.5\n(2 points)"
        );
    }

    #[test]
    fn columns_of_series_fit_their_longest_timestamp() {
        assert_eq!(
            format_response("SERIES 1 cpu 3 -5 1 0 2 1700000000000 3", plain_output()),
            "cpu\ntimestamp      value\n-5             1\n0              2\n1700000000000  3\n\n\
             (1 series, 3 points)"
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
    fn says_which_points_an_answer_lacks() {
        let response = "SERIES 1 cpu 1 100 2.5 INCOMPLETE 2 cpu 1 9 3 mem 5 5 -";
        assert_eq!(
            format_response(response, plain_output()),
            "cpu\ntimestamp  value\n100        2.5\n\n(1 series, 1 points)\n\
             Incomplete: points can't be read in cpu from 1 to 9 (3 points), mem from 5 to 5"
        );
        let missing = |end| Incomplete {
            series: "cpu".parse().unwrap(),
            range: TimeRange::new(0, end).unwrap(),
            points: None,
        };
        let many: Vec<_> = (0..5).map(missing).collect();
        assert_eq!(
            describe_incomplete(&many),
            "Incomplete: points can't be read in cpu from 0 to 0, cpu from 0 to 1, cpu from 0 to 2, and 2 more"
        );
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
                    format: Format::Raw,
                    ..plain_output()
                },
            ),
            "POINTS 1 100 42"
        );
    }
}
