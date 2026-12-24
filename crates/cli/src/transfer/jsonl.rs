//! JSON Lines: an object for each point, on a line of its own.

use std::{borrow::Cow, collections::BTreeMap};

use nova_types::{LabelSet, MetricName, Point, SeriesKey};
use serde::{Deserialize, Serialize};

use super::Row;
use crate::data::{Labels, Value};

#[derive(Serialize)]
struct Written<'a> {
    metric: &'a str,
    labels: Labels<'a>,
    timestamp: i64,
    value: Value,
}

/// Formats a point without a line break.
pub fn write(series: &SeriesKey, point: &Point) -> String {
    let line = Written {
        metric: series.metric.as_str(),
        labels: Labels(series),
        timestamp: point.timestamp,
        value: Value(point.value),
    };
    serde_json::to_string(&line).expect("text and numbers are always valid JSON")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read<'a> {
    #[serde(borrow)]
    metric: Cow<'a, str>,
    #[serde(borrow, default)]
    labels: BTreeMap<Cow<'a, str>, Cow<'a, str>>,
    timestamp: i64,
    #[serde(borrow)]
    value: ReadValue<'a>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ReadValue<'a> {
    Number(f64),
    /// JSON has no numbers for infinity and "not a number".
    Text(Cow<'a, str>),
}

/// Parses a point.
pub fn read(line: &str) -> Result<Row, String> {
    let read: Read<'_> = serde_json::from_str(line).map_err(|error| error.to_string())?;
    let metric = MetricName::new(read.metric.as_ref())
        .map_err(|error| format!("{:?}: {error}", read.metric))?;
    let labels = LabelSet::new(read.labels).map_err(|error| error.to_string())?;
    let value = match read.value {
        ReadValue::Number(value) => value,
        ReadValue::Text(text) => text
            .parse()
            .map_err(|_| format!("the value {text:?} is not a number"))?,
    };
    Ok(Row {
        series: SeriesKey::new(metric, labels),
        timestamp: read.timestamp,
        value,
    })
}

#[cfg(test)]
mod tests {
    use nova_types::Point;

    use super::{read, write};

    #[test]
    fn points_read_back_bit_for_bit() {
        let series = r#"cpu{a="say \"hi\", \\ é",b="1"}"#.parse().unwrap();
        // The last ones are easy to get wrong by one bit.
        let values = [
            1.0,
            -0.0,
            0.1,
            1e300,
            5e-324,
            f64::MAX,
            f64::INFINITY,
            f64::NEG_INFINITY,
            9_007_199_254_740_993.0,
            1.448_997_445_238_699,
            0.000_000_123_456_789_012_345_67,
        ];
        for (timestamp, value) in (i64::MIN..).zip(values) {
            let line = write(&series, &Point::new(timestamp, value));
            let row = read(&line).unwrap();
            assert_eq!((&row.series, row.timestamp), (&series, timestamp), "{line}");
            assert_eq!(row.value.to_bits(), value.to_bits(), "{line}");
        }
        let line = write(&series, &Point::new(0, f64::NAN));
        assert!(read(&line).unwrap().value.is_nan(), "{line}");
    }

    #[test]
    fn labels_can_be_left_out() {
        let row = read(r#"{ "value": 2, "timestamp": 1, "metric": "c\u0070u" }"#).unwrap();
        assert_eq!((row.series.to_string(), row.value), ("cpu".to_owned(), 2.0));
    }

    #[test]
    fn mistakes_are_explained() {
        let too_long = format!(
            r#"{{"metric":"cpu","labels":{{"a":"{}"}},"timestamp":1,"value":2}}"#,
            "x".repeat(12_800)
        );
        for (line, expected) in [
            ("{", "EOF"),
            ("[]", "invalid"),
            (r#"{"metric":"cpu","timestamp":1}"#, "value"),
            (r#"{"metric":"cpu","timestamp":1.5,"value":2}"#, "1.5"),
            (r#"{"metric":"cpu","timestamp":1,"value":"two"}"#, "two"),
            (r#"{"metric":"c/u","timestamp":1,"value":2}"#, "c/u"),
            (r#"{"metric":"cpu","time":1,"value":2}"#, "time"),
            (&too_long, "at most 12,288 are allowed"),
            (r#"{"metric":"cpu","timestamp":1,"value":2} x"#, "trailing"),
        ] {
            let error = read(line).unwrap_err();
            assert!(error.contains(expected), "{line}: {error}");
        }
    }
}
