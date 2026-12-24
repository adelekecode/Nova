//! The line protocol of `InfluxDB`:
//!
//! ```text
//! <measurement>[,<tag>=<value>...] <field>=<value>[,<field>=<value>...] [<timestamp>]
//! ```
//!
//! Each field becomes a series `<measurement>.<field>` with the tags as labels. A field called `value`
//! becomes `<measurement>`.

use nova_types::{LabelSet, MetricName, SeriesKey};

use super::{Precision, Row};

/// What else there is to say about a line.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct Read {
    /// How many fields contain text, which Nova can't store.
    pub skipped_fields: u64,
    /// Whether there are points that had no timestamp.
    pub added_time: bool,
}

/// Parses a line, and adds its points.
pub fn read(
    line: &str,
    precision: Precision,
    now: i64,
    rows: &mut Vec<Row>,
) -> Result<Read, String> {
    // Exports made by InfluxDB's own tools also contain such a command.
    if line.is_empty() || line.starts_with('#') || line.starts_with("CREATE DATABASE ") {
        return Ok(Read::default());
    }

    let (measurement, mut rest) = take_name(line, &[',', ' ']);
    let mut tags = Vec::new();
    while let Some(tag) = rest.strip_prefix(',') {
        let (name, after) = take_name(tag, &['=', ',', ' ']);
        let value = after
            .strip_prefix('=')
            .ok_or_else(|| format!("the tag {name:?} has no value"))?;
        let (value, after) = take_name(value, &[',', ' ']);
        tags.push((name, value));
        rest = after;
    }
    let labels = LabelSet::new(tags).map_err(|error| format!("{error} in the tags"))?;

    let first_row = rows.len();
    let mut skipped_fields = 0;
    rest = rest.trim_start_matches(' ');
    if rest.is_empty() {
        return Err("there are no fields".to_owned());
    }
    loop {
        let (field, after) = take_name(rest, &['=', ',', ' ']);
        let value = after
            .strip_prefix('=')
            .ok_or_else(|| format!("the field {field:?} has no value"))?;
        let (value, after) = take_value(value)?;
        match value {
            Some(value) => {
                let metric = if field == "value" {
                    measurement.clone()
                } else {
                    format!("{measurement}.{field}")
                };
                let name = MetricName::new(metric.as_str())
                    .map_err(|error| format!("{metric:?}: {error}"))?;
                rows.push(Row {
                    series: SeriesKey::new(name, labels.clone()),
                    timestamp: now,
                    value,
                });
            }
            None => skipped_fields += 1,
        }
        let Some(next) = after.strip_prefix(',') else {
            rest = after.trim_matches(' ');
            break;
        };
        rest = next;
    }

    let has_time = !rest.is_empty();
    if has_time {
        let timestamp = read_timestamp(rest, precision)
            .ok_or_else(|| format!("{rest:?} is not a timestamp"))?;
        for row in &mut rows[first_row..] {
            row.timestamp = timestamp;
        }
    }
    Ok(Read {
        skipped_fields,
        added_time: !has_time && rows.len() > first_row,
    })
}

/// Converts to milliseconds, and rounds down what is more exact.
fn read_timestamp(text: &str, precision: Precision) -> Option<i64> {
    let timestamp: i64 = text.parse().ok()?;
    match precision {
        Precision::Nanoseconds => Some(timestamp.div_euclid(1_000_000)),
        Precision::Microseconds => Some(timestamp.div_euclid(1000)),
        Precision::Milliseconds => Some(timestamp),
        Precision::Seconds => timestamp.checked_mul(1000),
    }
}

/// Splits off a name that ends before one of these characters. A backslash before a separator makes it
/// part of the name, and anywhere else it stands for itself.
fn take_name<'a>(text: &'a str, ends: &[char]) -> (String, &'a str) {
    let mut name = String::new();
    let mut characters = text.char_indices().peekable();
    while let Some((position, character)) = characters.next() {
        if ends.contains(&character) {
            return (name, &text[position..]);
        }
        match characters.peek() {
            Some(&(_, escaped @ (',' | '=' | ' ' | '\\'))) if character == '\\' => {
                name.push(escaped);
                characters.next();
            }
            _ => name.push(character),
        }
    }
    (name, "")
}

/// Splits off the value of a field, which is `None` if it is text.
fn take_value(text: &str) -> Result<(Option<f64>, &str), String> {
    if let Some(quoted) = text.strip_prefix('"') {
        let mut escaped = false;
        for (position, byte) in quoted.bytes().enumerate() {
            match byte {
                b'"' if !escaped => return Ok((None, &quoted[position + 1..])),
                _ => escaped = byte == b'\\' && !escaped,
            }
        }
        return Err("a quote is not closed".to_owned());
    }

    let end = text.find([',', ' ']).unwrap_or(text.len());
    let (value, rest) = text.split_at(end);
    let number = match value {
        "t" | "T" | "true" | "True" | "TRUE" => Ok(1.0),
        "f" | "F" | "false" | "False" | "FALSE" => Ok(0.0),
        // The letters mark signed and unsigned integers.
        _ => value.strip_suffix(['i', 'u']).unwrap_or(value).parse(),
    };
    let number = number.map_err(|_| format!("{value:?} is not a number"))?;
    Ok((Some(number), rest))
}

#[cfg(test)]
mod tests {
    use super::{Precision, read};

    fn read_all(line: &str) -> Result<(Vec<String>, u64), String> {
        let mut rows = Vec::new();
        let skipped = read(line, Precision::Nanoseconds, 42, &mut rows)?.skipped_fields;
        let rows = rows
            .iter()
            .map(|row| format!("{} {} {}", row.series, row.timestamp, row.value));
        Ok((rows.collect(), skipped))
    }

    #[test]
    fn each_field_becomes_a_series() {
        for (line, expected, skipped) in [
            ("", &[][..], 0),
            ("# comment", &[], 0),
            ("CREATE DATABASE x WITH NAME autogen", &[], 0),
            ("cpu value=1", &["cpu 42 1"], 0),
            (
                "cpu,host=web-01,az=a usage=0.5,idle=99i 1700000000123456789",
                &[
                    r#"cpu.usage{az="a",host="web-01"} 1700000000123 0.5"#,
                    r#"cpu.idle{az="a",host="web-01"} 1700000000123 99"#,
                ],
                0,
            ),
            (
                r#"system text="a, \"b\" = c\\",up=t,down=False,n=7u -1"#,
                &["system.up -1 1", "system.down -1 0", "system.n -1 7"],
                1,
            ),
            (
                r"disk,path=/my\ disk\,1,x=a\=b,y=C:\dir free=1e3  5000000 ",
                &[r#"disk.free{path="/my disk,1",x="a=b",y="C:\\dir"} 5 1000"#],
                0,
            ),
        ] {
            let expected: Vec<String> = expected.iter().map(|&row| row.to_owned()).collect();
            assert_eq!(read_all(line), Ok((expected, skipped)), "{line}");
        }
    }

    #[test]
    fn timestamps_become_milliseconds() {
        for (precision, timestamp, expected) in [
            (Precision::Nanoseconds, "1999999", 1),
            (Precision::Nanoseconds, "-1", -1),
            (Precision::Microseconds, "1999", 1),
            (Precision::Milliseconds, "1999", 1999),
            (Precision::Seconds, "1999", 1_999_000),
        ] {
            let mut rows = Vec::new();
            read(&format!("cpu value=1 {timestamp}"), precision, 0, &mut rows).unwrap();
            assert_eq!(rows[0].timestamp, expected, "{timestamp} {precision:?}");
        }
        let too_large = format!("cpu value=1 {}", i64::MAX);
        assert!(read(&too_large, Precision::Seconds, 0, &mut Vec::new()).is_err());
    }

    #[test]
    fn mistakes_are_explained() {
        let too_long = format!("cpu,host={} value=1", "x".repeat(12_800));
        for (line, expected) in [
            ("cpu", "no fields"),
            ("cpu ", "no fields"),
            ("cpu,host value=1", "tag \"host\""),
            ("cpu,host= value=1", "label value"),
            (&too_long, "at most 12,288 are allowed"),
            ("cpu usage", "field \"usage\""),
            ("cpu usage=", "\"\" is not a number"),
            ("cpu usage=one", "\"one\" is not a number"),
            ("cpu usage=\"one", "not closed"),
            ("cpu usage=1 2 3", "\"2 3\" is not a timestamp"),
            ("cpu usage=1 2.5", "\"2.5\" is not a timestamp"),
            (r"my\ cpu usage=1", "my cpu.usage"),
            (",a=b value=1", "\"\""),
        ] {
            let error = read_all(line).unwrap_err();
            assert!(error.contains(expected), "{line}: {error}");
        }
    }
}
