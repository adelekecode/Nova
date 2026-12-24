//! CSV files. Every record is one line, since a series is written with escapes for line breaks.

use std::borrow::Cow;

use nova_types::{LabelSet, MetricName, SeriesKey};

use super::Row;

/// Where the parts of a point are in each record.
#[derive(Debug)]
pub struct Columns {
    count: usize,
    timestamp: usize,
    value: usize,
    series: SeriesColumns,
}

#[derive(Debug)]
enum SeriesColumns {
    /// The same for the whole file.
    Fixed(SeriesKey),
    /// A column with the metric and its labels.
    Text(usize),
    /// A column with the metric, and one for each label.
    Parts {
        metric: usize,
        labels: Vec<(String, usize)>,
    },
}

impl Columns {
    /// Parses the first line of a file, which names the columns.
    pub fn parse(header: &str, series: Option<&SeriesKey>) -> Result<Self, String> {
        // Some programs mark files as UTF-8 with an invisible character.
        let header = split(header.strip_prefix('\u{feff}').unwrap_or(header))?;
        let find = |name: &str| header.iter().position(|column| column.trim() == name);
        let need = |name: &str| {
            find(name).ok_or_else(|| {
                format!("the first line has to name the columns, and there is none called {name}")
            })
        };
        let (timestamp, value) = (need("timestamp")?, need("value")?);
        let others = |known: &[usize]| -> Vec<(String, usize)> {
            let columns = header.iter().map(|name| name.trim().to_owned()).zip(0..);
            columns
                .filter(|(_, index)| !known.contains(index))
                .collect()
        };

        let (series, unknown) = match (series, find("series"), find("metric")) {
            (Some(_), Some(_), _) | (Some(_), _, Some(_)) => {
                return Err("the file names the series itself, so leave out INTO".to_owned());
            }
            (Some(series), None, None) => {
                let unknown = others(&[timestamp, value]);
                (SeriesColumns::Fixed(series.clone()), unknown)
            }
            (None, Some(series), _) => (
                SeriesColumns::Text(series),
                others(&[timestamp, value, series]),
            ),
            (None, None, Some(metric)) => {
                let labels = others(&[timestamp, value, metric]);
                (SeriesColumns::Parts { metric, labels }, Vec::new())
            }
            (None, None, None) => {
                return Err(
                    "there is no column called series or metric. Add INTO <series> if all points \
                     belong to one"
                        .to_owned(),
                );
            }
        };
        if let Some((name, _)) = unknown.first() {
            return Err(format!(
                "the column {name:?} is unknown. Labels need a column called metric"
            ));
        }
        Ok(Self {
            count: header.len(),
            timestamp,
            value,
            series,
        })
    }

    /// Parses a record.
    pub fn row(&self, line: &str) -> Result<Row, String> {
        let fields = split(line)?;
        if fields.len() != self.count {
            return Err(format!("{} fields instead of {}", fields.len(), self.count));
        }
        let timestamp = fields[self.timestamp].trim();
        let value = fields[self.value].trim();
        Ok(Row {
            series: self.series.read(&fields)?,
            timestamp: timestamp
                .parse()
                .map_err(|_| format!("{timestamp:?} is not a timestamp in milliseconds"))?,
            value: value
                .parse()
                .map_err(|_| format!("{value:?} is not a number"))?,
        })
    }
}

impl SeriesColumns {
    fn read(&self, fields: &[Cow<'_, str>]) -> Result<SeriesKey, String> {
        match self {
            Self::Fixed(series) => Ok(series.clone()),
            Self::Text(column) => {
                let text = fields[*column].trim();
                text.parse().map_err(|error| format!("{text:?}: {error}"))
            }
            Self::Parts { metric, labels } => {
                let metric = fields[*metric].trim();
                let metric =
                    MetricName::new(metric).map_err(|error| format!("{metric:?}: {error}"))?;
                // A series without a label has nothing in that column.
                let labels = labels
                    .iter()
                    .map(|(name, column)| (name.as_str(), fields[*column].as_ref()))
                    .filter(|(_, value)| !value.is_empty());
                let labels = LabelSet::new(labels).map_err(|error| error.to_string())?;
                Ok(SeriesKey::new(metric, labels))
            }
        }
    }
}

/// Splits a record into fields.
fn split(line: &str) -> Result<Vec<Cow<'_, str>>, String> {
    let mut fields = Vec::new();
    let mut rest = line;
    loop {
        let (field, after) = if let Some(quoted) = rest.strip_prefix('"') {
            split_quoted(quoted)?
        } else {
            let end = rest.find(',').unwrap_or(rest.len());
            (Cow::Borrowed(&rest[..end]), &rest[end..])
        };
        fields.push(field);
        if after.is_empty() {
            return Ok(fields);
        }
        rest = after
            .strip_prefix(',')
            .ok_or("there is text after a closing quote")?;
    }
}

/// Splits after the closing quote. Two quotes stand for one that belongs to the text.
fn split_quoted(text: &str) -> Result<(Cow<'_, str>, &str), String> {
    let mut start = 0;
    while let Some(quote) = text[start..].find('"') {
        let quote = start + quote;
        if !text[quote + 1..].starts_with('"') {
            let field = &text[..quote];
            let field = if start == 0 {
                Cow::Borrowed(field)
            } else {
                Cow::Owned(field.replace("\"\"", "\""))
            };
            return Ok((field, &text[quote + 1..]));
        }
        start = quote + 2;
    }
    Err("a quote is not closed".to_owned())
}

#[cfg(test)]
mod tests {
    use nova_types::SeriesKey;

    use super::{Columns, split};
    use crate::data::csv_field;

    fn read(header: &str, line: &str) -> Result<(String, i64, f64), String> {
        let row = Columns::parse(header, None)?.row(line)?;
        Ok((row.series.to_string(), row.timestamp, row.value))
    }

    fn point(series: &str, timestamp: i64, value: f64) -> (String, i64, f64) {
        (series.to_owned(), timestamp, value)
    }

    #[test]
    fn splits_records() {
        for (line, fields) in [
            ("", &[""][..]),
            ("a,b", &["a", "b"]),
            (",", &["", ""]),
            (r#""a,b",c,"""#, &["a,b", "c", ""]),
            (r#""say ""hi""","""""#, &[r#"say "hi""#, r#"""#]),
            (r#"a"b,c"#, &[r#"a"b"#, "c"]),
        ] {
            assert_eq!(split(line).unwrap(), fields, "{line}");
        }
        for line in [
            r#"""#,
            r#""a"#,
            r#""a""#.trim_end_matches('"'),
            r#""a"b"#,
            r#""a"""#,
        ] {
            assert!(split(line).is_err(), "{line}");
        }
        let fields = ["plain", "a,b", r#"""#, " é ", ""];
        let line = fields.map(csv_field).join(",");
        assert_eq!(split(&line).unwrap(), fields);
    }

    #[test]
    fn columns_can_have_any_order() {
        assert_eq!(
            read(
                "\u{feff}value, series ,timestamp",
                r#"2.5,"cpu{b=""x, y"",a=""1""}", -7"#
            ),
            Ok(point(r#"cpu{a="1",b="x, y"}"#, -7, 2.5))
        );
        let labels = "metric,host,timestamp,az,value";
        assert_eq!(
            read(labels, r#"cpu,"web ""1""",5,,Infinity"#),
            Ok(point(r#"cpu{host="web \"1\""}"#, 5, f64::INFINITY))
        );
        assert_eq!(read(labels, "cpu,,5,,1e3"), Ok(point("cpu", 5, 1000.0)));
    }

    #[test]
    fn one_series_can_be_given_for_the_whole_file() {
        let series: SeriesKey = r#"cpu{a="1"}"#.parse().unwrap();
        let columns = Columns::parse("timestamp,value", Some(&series)).unwrap();
        assert_eq!(columns.row("5,6").unwrap().series, series);
        for header in ["series,timestamp,value", "metric,timestamp,value"] {
            let error = Columns::parse(header, Some(&series)).unwrap_err();
            assert!(error.contains("leave out INTO"), "{error}");
        }
    }

    #[test]
    fn mistakes_are_explained() {
        let header = "series,timestamp,value";
        let too_long = format!("cpu,{},1,2", "x".repeat(12_800));
        for (header, line, expected) in [
            ("cpu,1,2", "", "none called timestamp"),
            ("timestamp,series", "", "none called value"),
            ("timestamp,value", "", "INTO"),
            ("timestamp,value,series,host", "", "\"host\" is unknown"),
            (header, "cpu,1", "2 fields instead of 3"),
            (header, "cpu,1,2,3", "4 fields instead of 3"),
            (header, "cpu,1.5,2", "\"1.5\" is not a timestamp"),
            (header, "cpu,,2", "is not a timestamp"),
            (header, "cpu,1,two", "\"two\" is not a number"),
            (header, "c/u,1,2", "c/u"),
            ("metric,timestamp,value", "c/u,1,2", "c/u"),
            (
                "metric,host,timestamp,value",
                &too_long,
                "at most 12,288 are allowed",
            ),
            (header, "\"cpu,1,2", "not closed"),
        ] {
            let error = read(header, line).unwrap_err();
            assert!(error.contains(expected), "{line}: {error}");
        }
    }
}
