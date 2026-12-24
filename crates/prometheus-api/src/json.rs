//! Writes answers as JSON, in the same way as Prometheus.

use std::fmt::{Display, Write};

use nova_promql::{Answer, Labels, Steps};
use nova_query::Incomplete;

/// Begins an answer. What follows is its data, and then [`finish`].
pub const START: &str = r#"{"status":"success","data":"#;
const TRUNCATED: &str = "results truncated due to limit";
const LACKS_SERIES: &str = "a segment can't be read, so series that only it has are missing, and nothing says which ones they are";
/// How many times with points that can't be read are named. A count stands for the others.
const MAX_INCOMPLETE: usize = 10;

/// Ends an answer, and says if something is missing in it: because of a limit, or because points that it needs can't
/// be read. Other `warnings` come first. `lacks_series` says that nobody knows which series some of those points were
/// of.
pub fn finish(
    text: &mut String,
    is_truncated: bool,
    mut warnings: Vec<String>,
    incomplete: &[Incomplete],
    lacks_series: bool,
) {
    if is_truncated {
        warnings.push(TRUNCATED.to_owned());
    }
    for missing in incomplete.iter().take(MAX_INCOMPLETE) {
        let (mut start, mut end) = (String::new(), String::new());
        write_seconds(&mut start, missing.range.start());
        write_seconds(&mut end, missing.range.end());
        warnings.push(format!(
            "points of {} from {start} to {end} can't be read, so values that need them are missing or wrong",
            missing.series
        ));
    }
    if let Some(others) = incomplete
        .len()
        .checked_sub(MAX_INCOMPLETE)
        .filter(|&others| others > 0)
    {
        warnings.push(format!(
            "points of {others} more series or times can't be read"
        ));
    }
    if lacks_series {
        warnings.push(LACKS_SERIES.to_owned());
    }
    if !warnings.is_empty() {
        text.push_str(r#","warnings":"#);
        write_list(text, &warnings, |text, warning| write_text(text, warning));
    }
    text.push_str("}\n");
}

/// Writes the result of a query with one value for each series.
pub fn write_instant(text: &mut String, answer: &Answer, limit: usize, time: i64) {
    match answer {
        Answer::Numbers(numbers) => {
            text.push_str(r#"{"resultType":"scalar","result":"#);
            write_value(text, time, numbers[0]);
        }
        Answer::Series(series) => {
            text.push_str(r#"{"resultType":"vector","result":"#);
            write_list(text, series.iter().take(limit), |text, series| {
                write_start(text, &series.labels);
                text.push_str(r#","value":"#);
                let (_, value) = series.values().next().expect("each series has a value");
                write_value(text, time, value);
                text.push('}');
            });
        }
    }
    text.push('}');
}

/// Writes the result of a query with values for several steps.
pub fn write_range(text: &mut String, answer: &Answer, limit: usize, steps: &Steps) {
    text.push_str(r#"{"resultType":"matrix","result":"#);
    match answer {
        Answer::Numbers(numbers) => {
            text.push('[');
            write_start(text, &Labels::default());
            text.push_str(r#","values":"#);
            write_list(text, steps.times().zip(numbers), |text, (time, value)| {
                write_value(text, time, *value);
            });
            text.push_str("}]");
        }
        Answer::Series(series) => {
            write_list(text, series.iter().take(limit), |text, series| {
                write_start(text, &series.labels);
                text.push_str(r#","values":"#);
                write_list(text, series.values(), |text, (step, value)| {
                    write_value(text, steps.time(step), value);
                });
                text.push('}');
            });
        }
    }
    text.push('}');
}

/// Begins an object for a series, which still has to be closed.
fn write_start(text: &mut String, labels: &Labels) {
    text.push_str(r#"{"metric":"#);
    write_labels(text, labels);
}

pub fn write_labels(text: &mut String, labels: &Labels) {
    text.push('{');
    write_separated(text, labels.iter(), |text, (name, value)| {
        write_text(text, name);
        text.push(':');
        write_text(text, value);
    });
    text.push('}');
}

pub fn write_list<T>(
    text: &mut String,
    items: impl IntoIterator<Item = T>,
    write: impl FnMut(&mut String, T),
) {
    text.push('[');
    write_separated(text, items, write);
    text.push(']');
}

fn write_separated<T>(
    text: &mut String,
    items: impl IntoIterator<Item = T>,
    mut write: impl FnMut(&mut String, T),
) {
    for (index, item) in items.into_iter().enumerate() {
        if index > 0 {
            text.push(',');
        }
        write(text, item);
    }
}

/// Writes a time in seconds, and the value as a text.
fn write_value(text: &mut String, time: i64, value: f64) {
    text.push('[');
    write_seconds(text, time);
    text.push_str(",\"");
    write_number(text, value);
    text.push_str("\"]");
}

/// Writes a time in milliseconds as seconds, with as many decimals as it needs.
fn write_seconds(text: &mut String, time: i64) {
    let sign = if time < 0 { "-" } else { "" };
    let (seconds, milliseconds) = (time.unsigned_abs() / 1000, time.unsigned_abs() % 1000);
    append(text, format_args!("{sign}{seconds}"));
    if milliseconds != 0 {
        append(text, format_args!(".{milliseconds:03}"));
    }
}

/// Writes a number as Go does, so that programs that compare texts see no difference.
fn write_number(text: &mut String, value: f64) {
    let size = value.abs();
    if value.is_nan() {
        text.push_str("NaN");
    } else if value.is_infinite() {
        text.push_str(if value > 0.0 { "+Inf" } else { "-Inf" });
    } else if size != 0.0 && size < 1e-6 {
        append(text, format_args!("{value:e}"));
    } else if size >= 1e21 {
        // Rust leaves out the sign of the exponent.
        let start = text.len();
        append(text, format_args!("{value:e}"));
        let written = text.split_off(start);
        text.push_str(&written.replace('e', "e+"));
    } else {
        append(text, value);
    }
}

pub fn write_text(output: &mut String, text: &str) {
    output.push('"');
    for letter in text.chars() {
        match letter {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            letter if letter.is_control() => {
                append(output, format_args!("\\u{:04x}", u32::from(letter)));
            }
            letter => output.push(letter),
        }
    }
    output.push('"');
}

fn append(text: &mut String, value: impl Display) {
    write!(text, "{value}").expect("writing to a string never fails");
}

#[cfg(test)]
mod tests {
    use super::{write_number, write_text, write_value};

    #[test]
    fn numbers_look_like_those_of_prometheus() {
        for (value, expected) in [
            (0.0, "0"),
            (-0.0, "-0"),
            (1.0, "1"),
            (0.1 + 0.2, "0.30000000000000004"),
            (1e-6, "0.000001"),
            (9.5e-7, "9.5e-7"),
            (-1.25e-9, "-1.25e-9"),
            (5e-324, "5e-324"),
            (123_456_789_012_345_680_000.0, "123456789012345680000"),
            (1e21, "1e+21"),
            (-1.5e300, "-1.5e+300"),
            (f64::MAX, "1.7976931348623157e+308"),
            (f64::NAN, "NaN"),
            (f64::INFINITY, "+Inf"),
            (f64::NEG_INFINITY, "-Inf"),
        ] {
            let mut text = String::from("e");
            write_number(&mut text, value);
            assert_eq!(text, format!("e{expected}"));
        }
    }

    #[test]
    fn times_are_seconds() {
        for (time, expected) in [
            (0, "0"),
            (4_000, "4"),
            (1_700_000_000_050, "1700000000.050"),
            (1_001, "1.001"),
            (-1, "-0.001"),
            (-61_500, "-61.500"),
            (i64::MIN, "-9223372036854775.808"),
        ] {
            let mut text = String::new();
            write_value(&mut text, time, 1.0);
            assert_eq!(text, format!("[{expected},\"1\"]"));
        }
    }

    #[test]
    fn any_text_can_be_read_again() {
        for text in ["", "a \"b\"\\\n\t\r\u{1}\u{85}é😀", "</script>"] {
            let mut written = String::new();
            write_text(&mut written, text);
            let read: String = serde_json::from_str(&written).unwrap();
            assert_eq!(read, text);
        }
    }
}
