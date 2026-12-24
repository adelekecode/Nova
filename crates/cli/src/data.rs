//! Answers as JSON and CSV, for other programs.
//!
//! Numbers keep every bit, so what is written here can be read back without loss. JSON has no numbers for
//! infinity and "not a number", so these are strings there.

use std::fmt::{self, Write as _};

use nova_protocol::{
    AuditEntry, NameList, QueryAnswer, RetentionList, parse_audit, parse_backup,
    parse_backup_status, parse_list, parse_result, parse_retention_list, parse_top_answer,
};
use nova_types::{Point, SeriesKey};
use serde::{Serialize, Serializer, ser::SerializeMap as _};
use serde_json::json;

/// What the numbers in an answer to `TOP` count. The second is only there for labels.
pub const TOP_NUMBERS: [&str; 2] = ["series", "values"];

/// What a server answered.
#[derive(Debug, PartialEq)]
pub enum Answer<'a> {
    /// The command was refused.
    Error { code: &'a str, message: &'a str },
    /// The points of one series.
    Points(Vec<Point>),
    /// The result of a query.
    Series(QueryAnswer),
    /// Names and values, such as those of `INFO`.
    Fields(Vec<(&'a str, &'a str)>),
    /// How long points are kept.
    Retention(RetentionList),
    /// What `LIST` found.
    Names(NameList),
    /// What `TOP` found, with one or two numbers each.
    Top(Vec<(String, Vec<usize>)>),
    /// Who carried out administrative commands.
    Audit(Vec<AuditEntry>),
    /// Anything else, such as `OK`.
    Text(&'a str),
}

impl<'a> Answer<'a> {
    pub fn parse(answer: &'a str) -> Self {
        let (kind, rest) = answer.split_once(' ').unwrap_or((answer, ""));
        let parsed = match kind {
            "ERR" => {
                let (code, message) = rest.split_once(' ').unwrap_or((rest, ""));
                Some(Self::Error { code, message })
            }
            "POINTS" => parse_points(rest).map(Self::Points),
            "SERIES" => parse_result(answer).ok().map(Self::Series),
            "HELLO" | "INFO" | "EXPLAIN" | "MEMORY" => rest
                .split_ascii_whitespace()
                .map(|field| field.split_once('='))
                .collect::<Option<_>>()
                .map(Self::Fields),
            "BACKUP" => backup_fields(answer).map(Self::Fields),
            "BACKUPS" => parse_backup_status(answer).map(Self::Fields),
            "RETENTION" => parse_retention_list(answer).ok().map(Self::Retention),
            "LIST" => parse_list(answer).ok().map(Self::Names),
            "TOP" => parse_top_answer(answer).ok().map(Self::Top),
            "AUDIT" => parse_audit(answer).ok().map(Self::Audit),
            _ => None,
        };
        parsed.unwrap_or(Self::Text(answer))
    }

    /// Formats as one line of JSON.
    pub fn to_json(&self) -> String {
        let json = match self {
            Self::Error { code, message } => {
                Ok(json!({"error": {"code": code, "message": message}}).to_string())
            }
            Self::Points(points) => serde_json::to_string(&json_points(points)),
            Self::Series(answer) => {
                let series: Vec<_> = answer
                    .series
                    .iter()
                    .map(|result| JsonSeries {
                        metric: result.key.metric.as_str(),
                        labels: Labels(&result.key),
                        points: json_points(&result.points),
                    })
                    .collect();
                serde_json::to_string(&series)
            }
            Self::Fields(fields) => serde_json::to_string(&Fields(fields)),
            Self::Retention(list) => {
                let rules: Vec<_> = list
                    .rules
                    .iter()
                    .map(|(selector, limit)| {
                        json!({"selector": selector.to_string(), "limit": limit.to_string()})
                    })
                    .collect();
                let default = list.default.to_string();
                Ok(json!({"default": default, "rules": rules}).to_string())
            }
            Self::Names(list) => {
                Ok(json!({"more": list.has_more, "names": list.names}).to_string())
            }
            Self::Top(names) => {
                let names = names.iter().map(|(name, numbers)| {
                    let mut entry = json!({"name": name});
                    for (title, number) in TOP_NUMBERS.iter().zip(numbers) {
                        entry[title] = json!(number);
                    }
                    entry
                });
                serde_json::to_string(&names.collect::<Vec<_>>())
            }
            Self::Audit(entries) => {
                let entries = entries.iter().map(|entry| {
                    json!({
                        "number": entry.number,
                        "time": entry.timestamp,
                        "user": entry.user,
                        "address": entry.address,
                        "command": entry.command,
                        "result": entry.result,
                        "count": entry.count,
                    })
                });
                serde_json::to_string(&entries.collect::<Vec<_>>())
            }
            Self::Text(text) => serde_json::to_string(text),
        };
        json.expect("text and numbers are always valid JSON")
    }

    /// Formats as lines of CSV with a header, without the last line break. Returns `None` for an error,
    /// which has no place between rows of data.
    pub fn to_csv(&self) -> Option<String> {
        let mut csv = String::new();
        match self {
            Self::Error { .. } => return None,
            Self::Points(points) => {
                csv.push_str("timestamp,value");
                for point in points {
                    write_to(
                        &mut csv,
                        format_args!("\n{},{}", point.timestamp, Value(point.value)),
                    );
                }
            }
            Self::Series(answer) => {
                csv.push_str("series,timestamp,value");
                for result in &answer.series {
                    let key = csv_field(&result.key.to_string());
                    for point in &result.points {
                        let value = Value(point.value);
                        write_to(
                            &mut csv,
                            format_args!("\n{key},{},{value}", point.timestamp),
                        );
                    }
                }
            }
            Self::Fields(fields) => {
                csv.push_str("name,value");
                for (name, value) in fields {
                    write_to(
                        &mut csv,
                        format_args!("\n{},{}", csv_field(name), csv_field(value)),
                    );
                }
            }
            Self::Retention(list) => {
                // The first row is for all series without a rule.
                write_to(&mut csv, format_args!("selector,limit\n,{}", list.default));
                for (selector, limit) in &list.rules {
                    let selector = csv_field(&selector.to_string());
                    write_to(&mut csv, format_args!("\n{selector},{limit}"));
                }
            }
            Self::Names(list) => {
                csv.push_str("name");
                for name in &list.names {
                    write_to(&mut csv, format_args!("\n{}", csv_field(name)));
                }
            }
            Self::Top(names) => {
                let columns = names.first().map_or(1, |(_, numbers)| numbers.len());
                csv.push_str("name");
                for title in &TOP_NUMBERS[..columns] {
                    write_to(&mut csv, format_args!(",{title}"));
                }
                for (name, numbers) in names {
                    write_to(&mut csv, format_args!("\n{}", csv_field(name)));
                    for number in numbers {
                        write_to(&mut csv, format_args!(",{number}"));
                    }
                }
            }
            Self::Audit(entries) => {
                csv.push_str("number,time,user,address,command,result,count");
                for entry in entries {
                    let address = entry.address.map(|address| address.to_string());
                    write_to(
                        &mut csv,
                        format_args!(
                            "\n{},{},{},{},{},{},{}",
                            entry.number,
                            entry.timestamp,
                            csv_field(entry.user.as_deref().unwrap_or_default()),
                            address.unwrap_or_default(),
                            csv_field(&entry.command),
                            csv_field(&entry.result),
                            entry.count
                        ),
                    );
                }
            }
            Self::Text(text) => csv = csv_field(text),
        }
        Some(csv)
    }
}

fn write_to(text: &mut String, arguments: fmt::Arguments<'_>) {
    text.write_fmt(arguments)
        .expect("writing to a string never fails");
}

/// The fields with text that can look like a number.
const TEXTS: [&str; 5] = ["git", "name", "running", "last", "newest"];

/// Names the words in the answer to `BACKUP START`.
pub fn backup_fields(answer: &str) -> Option<Vec<(&str, &str)>> {
    parse_backup(answer).ok()?;
    let names = [
        "name",
        "points",
        "bytes",
        "damaged_blocks",
        "unusable_segments",
        "left_out_segments",
    ];
    let words = answer.split_ascii_whitespace().skip(1);
    Some(names.into_iter().zip(words).collect())
}

fn parse_points(rest: &str) -> Option<Vec<Point>> {
    let (count, body) = rest.split_once(' ').unwrap_or((rest, ""));
    let points: Vec<Point> = body
        .split_terminator(';')
        .map(|point| {
            let (timestamp, value) = point.split_once(' ')?;
            Some(Point::new(timestamp.parse().ok()?, value.parse().ok()?))
        })
        .collect::<Option<_>>()?;
    (count.parse() == Ok(points.len())).then_some(points)
}

/// Writes a number so that it reads back as the same one, in JSON too if it is finite.
pub struct Value(pub f64);

impl fmt::Display for Value {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_infinite() {
            // Most languages know this name, unlike the shorter one that the server uses.
            let name = if self.0 > 0.0 {
                "Infinity"
            } else {
                "-Infinity"
            };
            return formatter.write_str(name);
        }
        // This form has an exponent if the number would otherwise be long. Without its fraction, a
        // negative zero would be read as the whole number 0 by some programs.
        let text = format!("{:?}", self.0);
        let short = text.strip_suffix(".0").filter(|short| *short != "-0");
        formatter.write_str(short.unwrap_or(&text))
    }
}

impl Serialize for Value {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.0.is_finite() {
            serializer.serialize_f64(self.0)
        } else {
            serializer.collect_str(self)
        }
    }
}

#[derive(Serialize)]
struct JsonPoint {
    timestamp: i64,
    value: Value,
}

fn json_points(points: &[Point]) -> Vec<JsonPoint> {
    let points = points.iter().map(|point| JsonPoint {
        timestamp: point.timestamp,
        value: Value(point.value),
    });
    points.collect()
}

#[derive(Serialize)]
struct JsonSeries<'a> {
    metric: &'a str,
    labels: Labels<'a>,
    points: Vec<JsonPoint>,
}

/// The labels of a series as a JSON object.
pub struct Labels<'a>(pub &'a SeriesKey);

impl Serialize for Labels<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.labels.iter())
    }
}

struct Fields<'a>(&'a [(&'a str, &'a str)]);

impl Serialize for Fields<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (name, value) in self.0 {
            match value.parse::<u64>() {
                // A commit or the name of a backup can consist of digits only, and still isn't a number.
                Ok(number) if !TEXTS.contains(name) => map.serialize_entry(name, &number)?,
                _ => map.serialize_entry(name, value)?,
            }
        }
        map.end()
    }
}

/// Quotes text for CSV if that is necessary.
pub fn csv_field(text: &str) -> String {
    if text.contains(['"', ',', '\n', '\r']) || text.trim() != text {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use nova_types::Point;

    use super::Answer;

    const NUMBERS: [f64; 13] = [
        0.0,
        -0.0,
        42.0,
        0.1,
        -1.5e-9,
        1e15,
        1e16,
        1e300,
        f64::MAX,
        f64::MIN_POSITIVE,
        5e-324,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ];

    fn points_answer() -> String {
        let points: Vec<_> = (i64::MAX - 20..)
            .zip(NUMBERS)
            .map(|(timestamp, value)| format!("{timestamp} {value}"))
            .collect();
        format!("POINTS {} {}", points.len(), points.join(";"))
    }

    fn assert_same_points(points: impl IntoIterator<Item = (i64, f64)>) {
        let bits: Vec<_> = points.into_iter().map(|(t, v)| (t, v.to_bits())).collect();
        let expected = (i64::MAX - 20..).zip(NUMBERS.map(f64::to_bits));
        assert_eq!(bits, expected.collect::<Vec<_>>());
    }

    #[test]
    fn points_in_json_read_back_bit_for_bit() {
        let json = Answer::parse(&points_answer()).to_json();
        let points: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap();
        assert_same_points(points.iter().map(|point| {
            let value = match &point["value"] {
                serde_json::Value::String(text) => text.parse().unwrap(),
                number => number.as_f64().unwrap(),
            };
            (point["timestamp"].as_i64().unwrap(), value)
        }));
    }

    #[test]
    fn points_in_csv_read_back_bit_for_bit() {
        let csv = Answer::parse(&points_answer()).to_csv().unwrap();
        let mut lines = csv.lines();
        assert_eq!(lines.next(), Some("timestamp,value"));
        assert_same_points(lines.map(|line| {
            let (timestamp, value) = line.split_once(',').unwrap();
            (timestamp.parse().unwrap(), value.parse().unwrap())
        }));
    }

    #[test]
    fn numbers_are_written_like_people_do() {
        let csv = Answer::Points(vec![Point::new(1, 42.0), Point::new(2, f64::NAN)]).to_csv();
        assert_eq!(csv.unwrap(), "timestamp,value\n1,42\n2,NaN");
    }

    #[test]
    fn queries_keep_their_labels() {
        let answer = Answer::parse(r#"SERIES 2 cpu 0 mem{host="a, \"b\" é",z="1"} 2 1 2.5 2 NaN"#);
        assert_eq!(
            answer.to_json(),
            concat!(
                r#"[{"metric":"cpu","labels":{},"points":[]},"#,
                r#"{"metric":"mem","labels":{"host":"a, \"b\" é","z":"1"},"#,
                r#""points":[{"timestamp":1,"value":2.5},{"timestamp":2,"value":"NaN"}]}]"#
            )
        );
        assert_eq!(
            answer.to_csv().unwrap(),
            "series,timestamp,value\n\
             \"mem{host=\"\"a, \\\"\"b\\\"\" é\"\",z=\"\"1\"\"}\",1,2.5\n\
             \"mem{host=\"\"a, \\\"\"b\\\"\" é\"\",z=\"\"1\"\"}\",2,NaN"
        );
    }

    #[test]
    fn other_answers_have_a_fixed_form() {
        for (answer, json, csv) in [
            ("OK", r#""OK""#, Some("OK")),
            ("POINTS 0 ", "[]", Some("timestamp,value")),
            ("SERIES 0", "[]", Some("series,timestamp,value")),
            (
                "INFO version=0.1.0 git=1234567 points=2",
                r#"{"version":"0.1.0","git":"1234567","points":2}"#,
                Some("name,value\nversion,0.1.0\ngit,1234567\npoints,2"),
            ),
            (
                "BACKUP 20261214 5 60 0 1",
                r#"{"name":"20261214","points":5,"bytes":60,"damaged_blocks":0,"unusable_segments":1}"#,
                Some(
                    "name,value\nname,20261214\npoints,5\nbytes,60\ndamaged_blocks,0\nunusable_segments,1",
                ),
            ),
            (
                "BACKUP 20261214 5 60 0 0 2",
                r#"{"name":"20261214","points":5,"bytes":60,"damaged_blocks":0,"unusable_segments":0,"left_out_segments":2}"#,
                Some(
                    "name,value\nname,20261214\npoints,5\nbytes,60\ndamaged_blocks,0\nunusable_segments,0\nleft_out_segments,2",
                ),
            ),
            (
                "BACKUPS running=none last=1 last_result=IO message=no disk, at all",
                r#"{"running":"none","last":"1","last_result":"IO","message":"no disk, at all"}"#,
                Some(
                    "name,value\nrunning,none\nlast,1\nlast_result,IO\nmessage,\"no disk, at all\"",
                ),
            ),
            (
                "ERR INVALID_NUMBER invalid number",
                r#"{"error":{"code":"INVALID_NUMBER","message":"invalid number"}}"#,
                None,
            ),
            (
                r#"RETENTION 30d 2 cpu{a="1"} 1d mem forever"#,
                r#"{"default":"30d","rules":[{"limit":"1d","selector":"cpu{a=\"1\"}"},{"limit":"forever","selector":"mem"}]}"#,
                Some("selector,limit\n,30d\n\"cpu{a=\"\"1\"\"}\",1d\nmem,forever"),
            ),
            (
                r#"LIST 2 MORE cpu "room 1, left""#,
                r#"{"more":true,"names":["cpu","room 1, left"]}"#,
                Some("name\ncpu\n\"room 1, left\""),
            ),
            ("LIST 0 END", r#"{"more":false,"names":[]}"#, Some("name")),
            (
                r#"TOP 2 host 12 3 "a b" 1 1"#,
                r#"[{"name":"host","series":12,"values":3},{"name":"a b","series":1,"values":1}]"#,
                Some("name,series,values\nhost,12,3\na b,1,1"),
            ),
            (
                r#"AUDIT 2 9 5 - - OK 1 "REPLICA PROMOTE" 8 4 ops 192.0.2.7 READ_ONLY 3 "DELETE a, ALL""#,
                r#"[{"address":null,"command":"REPLICA PROMOTE","count":1,"number":9,"result":"OK","time":5,"user":null},{"address":"192.0.2.7","command":"DELETE a, ALL","count":3,"number":8,"result":"READ_ONLY","time":4,"user":"ops"}]"#,
                Some(
                    "number,time,user,address,command,result,count\n9,5,,,REPLICA PROMOTE,OK,1\n\
                     8,4,ops,192.0.2.7,\"DELETE a, ALL\",READ_ONLY,3",
                ),
            ),
            (
                "AUDIT 0",
                "[]",
                Some("number,time,user,address,command,result,count"),
            ),
            (
                "TOP 1 cpu 5",
                r#"[{"name":"cpu","series":5}]"#,
                Some("name,series\ncpu,5"),
            ),
            ("TOP 0", "[]", Some("name,series")),
            (
                "MEMORY series=1",
                r#"{"series":1}"#,
                Some("name,value\nseries,1"),
            ),
            // What this version doesn't know is still passed on.
            ("POINTS 2 1 2", r#""POINTS 2 1 2""#, Some("POINTS 2 1 2")),
            ("INFO hello", r#""INFO hello""#, Some("INFO hello")),
        ] {
            let parsed = Answer::parse(answer);
            assert_eq!(parsed.to_json(), json, "{answer}");
            assert_eq!(parsed.to_csv().as_deref(), csv, "{answer}");
        }
    }
}
