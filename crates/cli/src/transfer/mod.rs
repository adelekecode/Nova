//! The `IMPORT` and `EXPORT` commands, which move points between files and the server.

mod batch;
mod csv;
mod export;
mod import;
mod influx;
mod jsonl;
mod progress;

use std::path::Path;

use anyhow::{Context, bail, ensure};
use nova_types::{Selector, SeriesKey};
use serde_json::json;

use crate::{
    connection::Client,
    output::{Format, OutputMode},
    times::parse_timestamp,
};

/// The name that stands for the standard input or output instead of a file.
pub const STANDARD: &str = "-";

/// What a file contains.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileFormat {
    Csv,
    /// One JSON object for each point, on a line of its own.
    JsonLines,
    /// The line protocol of `InfluxDB`.
    Influx,
}

impl FileFormat {
    fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "csv" => Some(Self::Csv),
            "jsonl" => Some(Self::JsonLines),
            "influx" => Some(Self::Influx),
            _ => None,
        }
    }

    fn from_file_name(file: &str) -> Option<Self> {
        let extension = Path::new(file).extension()?.to_str()?;
        match extension.to_ascii_lowercase().as_str() {
            "ndjson" => Some(Self::JsonLines),
            "lp" | "line" => Some(Self::Influx),
            name => Self::from_name(name),
        }
    }
}

/// The unit of timestamps in the format of `InfluxDB`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Precision {
    Nanoseconds,
    Microseconds,
    Milliseconds,
    Seconds,
}

impl Precision {
    fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "ns" => Some(Self::Nanoseconds),
            "us" => Some(Self::Microseconds),
            "ms" => Some(Self::Milliseconds),
            "s" => Some(Self::Seconds),
            _ => None,
        }
    }
}

/// One point of a file.
#[derive(Clone, Debug, PartialEq)]
struct Row {
    series: SeriesKey,
    timestamp: i64,
    value: f64,
}

/// A command that moves points.
#[derive(Clone, Debug, PartialEq)]
pub enum Transfer {
    Import {
        file: String,
        content: Content,
    },
    Export {
        file: String,
        as_json: bool,
        selector: String,
        start: i64,
        end: i64,
    },
}

/// What an imported file contains.
#[derive(Clone, Debug, PartialEq)]
pub enum Content {
    Csv {
        /// The series of files that only have timestamps and values.
        series: Option<SeriesKey>,
    },
    JsonLines,
    Influx(Precision),
}

impl Transfer {
    /// Parses the words of a command. Returns `None` if it is another one.
    pub fn parse(words: &[&str], now: i64) -> Option<anyhow::Result<Self>> {
        let (name, arguments) = words.split_first()?;
        match name.to_ascii_uppercase().as_str() {
            "IMPORT" => Some(parse_import(arguments)),
            "EXPORT" => Some(parse_export(arguments, now)),
            _ => None,
        }
    }

    /// Whether the points come from the standard input.
    pub fn reads_standard_input(&self) -> bool {
        matches!(self, Self::Import { file, .. } if file == STANDARD)
    }

    /// Moves the points, and prints how many.
    pub async fn run(self, client: &mut Client, output: OutputMode) -> anyhow::Result<()> {
        match self {
            Self::Import { file, content } => {
                // The connections of the import can't ask for the password.
                client.log_in().await?;
                let imported = import::import(client.access(), &file, content).await?;
                if output.format == Format::Json {
                    let skipped = imported.skipped_fields;
                    println!(
                        "{}",
                        json!({"points": imported.points, "skipped_text_fields": skipped})
                    );
                } else {
                    println!("{imported}");
                }
            }
            Self::Export {
                file,
                as_json,
                selector,
                start,
                end,
            } => {
                let points =
                    export::export(client, &file, as_json, &selector, (start, end)).await?;
                if file == STANDARD {
                    eprintln!("{points} points exported");
                } else if output.format == Format::Json {
                    println!("{}", json!({"points": points}));
                } else {
                    println!("{points} points exported to {file}");
                }
            }
        }
        Ok(())
    }
}

fn parse_import(arguments: &[&str]) -> anyhow::Result<Transfer> {
    const USAGE: &str =
        "IMPORT <file> [INTO <series>] [PRECISION ns|us|ms|s] [AS csv|jsonl|influx]";
    let Some((file, mut options)) = arguments.split_first() else {
        bail!("usage: {USAGE}");
    };
    let (mut series, mut precision, mut format) = (None, None, None);
    while let [name, value, rest @ ..] = options {
        match name.to_ascii_uppercase().as_str() {
            "INTO" if series.is_none() => series = Some(value.parse::<SeriesKey>()?),
            "PRECISION" if precision.is_none() => {
                let parsed = Precision::from_name(value)
                    .with_context(|| format!("the precision is ns, us, ms, or s, and not {value}"));
                precision = Some(parsed?);
            }
            "AS" if format.is_none() => format = Some(parse_format(value)?),
            _ => bail!("usage: {USAGE}"),
        }
        options = rest;
    }
    ensure!(options.is_empty(), "usage: {USAGE}");

    let format = format_of(file, format)?;
    ensure!(
        series.is_none() || format == FileFormat::Csv,
        "INTO is only for CSV files, since the others name the series of each point"
    );
    ensure!(
        precision.is_none() || format == FileFormat::Influx,
        "PRECISION is only for the format of InfluxDB. Other files have milliseconds"
    );
    Ok(Transfer::Import {
        file: (*file).to_owned(),
        content: match format {
            FileFormat::Csv => Content::Csv { series },
            FileFormat::JsonLines => Content::JsonLines,
            FileFormat::Influx => Content::Influx(precision.unwrap_or(Precision::Nanoseconds)),
        },
    })
}

fn parse_export(arguments: &[&str], now: i64) -> anyhow::Result<Transfer> {
    const USAGE: &str = "EXPORT <file> <selector> [<start> <end>] [AS csv|jsonl]";
    let (arguments, format) = match arguments {
        [arguments @ .., name, format] if name.eq_ignore_ascii_case("AS") => {
            (arguments, Some(parse_format(format)?))
        }
        _ => (arguments, None),
    };
    let (file, selector, start, end) = match arguments {
        [file, selector] => (file, selector, i64::MIN, i64::MAX),
        [file, selector, start, end] => {
            let time = |word: &str| {
                parse_timestamp(word, now).with_context(|| {
                    format!("{word} is neither milliseconds nor a time such as now or -1h")
                })
            };
            (file, selector, time(start)?, time(end)?)
        }
        _ => bail!("usage: {USAGE}"),
    };
    ensure!(start <= end, "the start is after the end");
    Selector::from_client(selector)?;
    let as_json = match format_of(file, format)? {
        FileFormat::Csv => false,
        FileFormat::JsonLines => true,
        FileFormat::Influx => bail!("only csv and jsonl can be exported"),
    };
    Ok(Transfer::Export {
        file: (*file).to_owned(),
        as_json,
        selector: (*selector).to_owned(),
        start,
        end,
    })
}

fn parse_format(name: &str) -> anyhow::Result<FileFormat> {
    FileFormat::from_name(name)
        .with_context(|| format!("the format is csv, jsonl, or influx, and not {name}"))
}

fn format_of(file: &str, format: Option<FileFormat>) -> anyhow::Result<FileFormat> {
    format
        .or_else(|| FileFormat::from_file_name(file))
        .with_context(|| {
            format!("the name {file} doesn't say which format it has. Add AS csv, jsonl, or influx")
        })
}

#[cfg(test)]
mod tests {
    use super::{Content, Precision, Transfer};

    fn parse(command: &str) -> anyhow::Result<Transfer> {
        let words: Vec<&str> = command.split(' ').collect();
        Transfer::parse(&words, 1000).expect("a command that moves points")
    }

    fn content(command: &str) -> Content {
        match parse(command).unwrap() {
            Transfer::Import { content, .. } => content,
            export @ Transfer::Export { .. } => panic!("{export:?}"),
        }
    }

    #[test]
    fn the_name_or_a_word_gives_the_format() {
        for command in ["IMPORT a.csv", "import - as CSV", "IMPORT a.txt AS csv"] {
            assert_eq!(content(command), Content::Csv { series: None }, "{command}");
        }
        for command in [
            "IMPORT a.jsonl",
            "IMPORT b/a.NDJSON",
            "IMPORT a.csv AS jsonl",
        ] {
            assert_eq!(content(command), Content::JsonLines, "{command}");
        }
        assert_eq!(
            content("IMPORT a.lp"),
            Content::Influx(Precision::Nanoseconds)
        );
        assert_eq!(
            content("IMPORT - PRECISION s AS influx"),
            Content::Influx(Precision::Seconds)
        );
        assert_eq!(
            content("IMPORT a.csv INTO cpu{a=\"1\"}"),
            Content::Csv {
                series: Some("cpu{a=\"1\"}".parse().unwrap())
            }
        );
    }

    #[test]
    fn exports_everything_or_a_range() {
        let export = |start, end, as_json| Transfer::Export {
            file: "a.csv".to_owned(),
            as_json,
            selector: "cpu{a!=\"1\"}".to_owned(),
            start,
            end,
        };
        let all = export(i64::MIN, i64::MAX, false);
        assert_eq!(parse("EXPORT a.csv cpu{a!=\"1\"}").unwrap(), all);
        let some = export(0, 500, true);
        let command = "EXPORT a.csv cpu{a!=\"1\"} -1s now-500ms AS jsonl";
        assert_eq!(parse(command).unwrap(), some);
    }

    #[test]
    fn mistakes_are_explained() {
        for (command, expected) in [
            ("IMPORT", "usage"),
            ("IMPORT a.csv cpu", "usage"),
            ("IMPORT a.csv AS csv AS csv", "usage"),
            ("IMPORT a.csv FROM x", "usage"),
            ("IMPORT a", "which format"),
            ("IMPORT -", "which format"),
            ("IMPORT a AS xml", "and not xml"),
            ("IMPORT a.lp PRECISION m", "and not m"),
            (
                "IMPORT a.csv PRECISION ms",
                "only for the format of InfluxDB",
            ),
            ("IMPORT a.jsonl INTO cpu", "only for CSV"),
            ("IMPORT a.csv INTO cpu{a=1}", "labels must be"),
            ("EXPORT a.csv", "usage"),
            ("EXPORT a.csv cpu 1", "usage"),
            ("EXPORT a.csv cpu 1 x", "x is neither"),
            ("EXPORT a.csv cpu now -1h", "after the end"),
            ("EXPORT a.csv cpu{a=1}", "conditions must be"),
            ("EXPORT a.lp cpu", "only csv and jsonl"),
        ] {
            let error = parse(command).unwrap_err().to_string();
            assert!(error.contains(expected), "{command}: {error}");
        }
        assert!(Transfer::parse(&["PING"], 0).is_none());
        assert!(Transfer::parse(&[], 0).is_none());
    }
}
