//! Answers as JSON.

use std::fmt::Write;

use nova_protocol::{MAX_INCOMPLETE, estimated_bytes, write_value};
use nova_query::{Incomplete, SeriesResult};
use nova_types::{Point, SeriesKey};

use crate::commands::Refusal;

/// Writes the result of a query. If points can't be read, `incomplete` lists at most [`MAX_INCOMPLETE`] of the times
/// in which they are missing.
pub fn write_result(series: &[SeriesResult], incomplete: &[Incomplete]) -> String {
    // JSON adds about a dozen bytes to each point.
    let points: usize = series.iter().map(|series| series.points.len()).sum();
    let mut text = String::with_capacity(estimated_bytes(series) + 12 * points);
    text.push_str(r#"{"series":["#);
    for (index, SeriesResult { key, points }) in series.iter().enumerate() {
        if index > 0 {
            text.push(',');
        }
        write_key(&mut text, key);
        text.push_str(r#","points":["#);
        for (index, Point { timestamp, value }) in points.iter().enumerate() {
            if index > 0 {
                text.push(',');
            }
            let _ = write!(text, "[{timestamp},");
            if value.is_finite() {
                write_value(&mut text, *value);
            } else {
                // JSON has no word for these.
                let _ = write!(text, "\"{value}\"");
            }
            text.push(']');
        }
        text.push_str("]}");
    }
    text.push(']');
    if !incomplete.is_empty() {
        text.push_str(r#","incomplete":["#);
        let listed = &incomplete[..incomplete.len().min(MAX_INCOMPLETE)];
        for (
            index,
            Incomplete {
                series,
                range,
                points,
            },
        ) in listed.iter().enumerate()
        {
            if index > 0 {
                text.push(',');
            }
            write_key(&mut text, series);
            let _ = write!(
                text,
                r#","start":{},"end":{},"points":"#,
                range.start(),
                range.end()
            );
            let _ = match points {
                Some(points) => write!(text, "{points}}}"),
                None => write!(text, "null}}"),
            };
        }
        text.push(']');
    }
    text.push_str("}\n");
    text
}

/// Writes the start of an object with a series' metric and labels.
fn write_key(text: &mut String, key: &SeriesKey) {
    text.push_str(r#"{"metric":"#);
    write_text(text, key.metric.as_str());
    text.push_str(r#","labels":{"#);
    for (index, (name, value)) in key.labels.iter().enumerate() {
        if index > 0 {
            text.push(',');
        }
        write_text(text, name);
        text.push(':');
        write_text(text, value);
    }
    text.push('}');
}

/// Writes how many points were stored.
pub fn write_stored(points: usize) -> String {
    format!("{{\"points\":{points}}}\n")
}

/// Writes why a request failed. This can also say in which line, and how many points were stored anyway.
pub fn write_error(refusal: &Refusal, line: Option<usize>, points: Option<usize>) -> String {
    let mut text = format!(r#"{{"error":{{"code":"{}","message":"#, refusal.code);
    write_text(&mut text, &refusal.message);
    if let Some(line) = line {
        let _ = write!(text, r#","line":{line}"#);
    }
    text.push('}');
    if let Some(points) = points {
        let _ = write!(text, r#","points":{points}"#);
    }
    text.push_str("}\n");
    text
}

fn write_text(output: &mut String, text: &str) {
    output.push('"');
    for letter in text.chars() {
        match letter {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            letter if letter.is_control() => {
                let _ = write!(output, "\\u{:04x}", u32::from(letter));
            }
            letter => output.push(letter),
        }
    }
    output.push('"');
}

#[cfg(test)]
mod tests {
    use nova_protocol::MAX_INCOMPLETE;
    use nova_query::{Incomplete, SeriesResult, TimeRange};
    use nova_types::Point;

    use super::{write_error, write_result};
    use crate::commands::Refusal;

    #[test]
    fn writes_every_number_exactly() {
        let values = [
            0.1 + 0.2,
            -0.0,
            5e-324,
            f64::MAX,
            1e17,
            123_456_789_012_345_680.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ];
        let points = values.iter().map(|&value| Point::new(i64::MIN, value));
        let key = r#"cpu{a="x\"\\ü"}"#.parse().unwrap();
        let points = points.collect();
        let text = write_result(&[SeriesResult { key, points }], &[]);
        let answer: serde_json::Value = serde_json::from_str(&text).unwrap();
        let series = &answer["series"][0];
        assert_eq!(series["metric"], "cpu");
        assert_eq!(series["labels"]["a"], "x\"\\ü");
        let found = series["points"].as_array().unwrap();
        assert_eq!(found.len(), values.len());
        for (point, value) in found.iter().zip(values) {
            assert_eq!(point[0].as_i64(), Some(i64::MIN));
            let found = match point[1].as_str() {
                Some(text) => text.parse().unwrap(),
                None => point[1].as_f64().unwrap(),
            };
            assert!(found.to_bits() == value.to_bits() || (found.is_nan() && value.is_nan()));
        }
        assert_eq!(write_result(&[], &[]), "{\"series\":[]}\n");
        let series = [SeriesResult {
            key: r#"cpu{host="a"}"#.parse().unwrap(),
            points: vec![Point::new(-5, 1.5), Point::new(7, f64::NAN)],
        }];
        assert_eq!(
            write_result(&series, &[]),
            "{\"series\":[{\"metric\":\"cpu\",\"labels\":{\"host\":\"a\"},\"points\":[[-5,1.5],[7,\"NaN\"]]}]}\n"
        );
    }

    #[test]
    fn missing_points_are_listed_next_to_the_series() {
        let missing = |points| Incomplete {
            series: r#"cpu{host="a"}"#.parse().unwrap(),
            range: TimeRange::new(-1, 5).unwrap(),
            points,
        };
        let all = vec![missing(Some(3)); MAX_INCOMPLETE + 1];
        let text = write_result(&[], &[missing(None), missing(Some(3))]);
        assert_eq!(
            text,
            "{\"series\":[],\"incomplete\":[{\"metric\":\"cpu\",\"labels\":{\"host\":\"a\"},\"start\":-1,\"end\":5,\
             \"points\":null},{\"metric\":\"cpu\",\"labels\":{\"host\":\"a\"},\"start\":-1,\"end\":5,\"points\":3}]}\n"
        );
        let answer: serde_json::Value = serde_json::from_str(&write_result(&[], &all)).unwrap();
        assert_eq!(
            answer["incomplete"].as_array().unwrap().len(),
            MAX_INCOMPLETE
        );
    }

    #[test]
    fn errors_can_contain_any_text() {
        let refusal = Refusal::new("INVALID_NUMBER", "a \"b\"\n\u{1}\u{85}é");
        let text = write_error(&refusal, Some(3), Some(4));
        let answer: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(answer["error"]["code"], "INVALID_NUMBER");
        assert_eq!(answer["error"]["message"], refusal.message);
        assert_eq!(
            (&answer["error"]["line"], &answer["points"]),
            (&3.into(), &4.into())
        );
        let answer: serde_json::Value =
            serde_json::from_str(&write_error(&refusal, None, None)).unwrap();
        assert_eq!(answer.as_object().unwrap().len(), 1);
    }
}
