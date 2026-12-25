//! Runs commands that people type or build by clicking, and turns the answers into JSON.
//!
//! Nova's own parser reads every command before it is sent. So what is allowed is decided by what a command
//! means, not by how it is written.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet},
    time::Instant,
};

use axum::http::StatusCode;
use nova_protocol::{Command, PreviewCommand, RetentionCommand};
use nova_types::{
    LabelSet, MetricName, Point, SeriesKey, escape, is_valid_label_name, label_name,
    write_label_names,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::{
    error::{ApiError, ApiResult},
    instances::Instance,
    limits::Limits,
    time::{self, DAY, HOUR, MINUTE, SECOND},
};

#[derive(Serialize)]
pub struct Answer {
    /// What was sent to Nova, with all times as numbers.
    command: String,
    took_us: u64,
    #[serde(flatten)]
    result: Outcome,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Outcome {
    Series {
        series: Vec<Series>,
    },
    Names {
        names: Vec<String>,
        has_more: bool,
    },
    Counts {
        columns: Vec<&'static str>,
        rows: Vec<(String, Vec<usize>)>,
    },
    Facts {
        facts: Vec<(String, String)>,
    },
    Text {
        text: String,
    },
}

/// A name as it is, or in quotes if it would otherwise be several lines and could look like something else.
fn one_line(name: &str) -> Cow<'_, str> {
    if name
        .contains(|letter: char| letter.is_control() || matches!(letter, '\u{2028}' | '\u{2029}'))
    {
        Cow::Owned(format!("\"{}\"", escape(name)))
    } else {
        Cow::Borrowed(name)
    }
}

impl Answer {
    /// A short text of what it found, for Claude to read. A long answer is cut, and says so.
    pub fn summary(&self) -> String {
        use std::fmt::Write;
        const SERIES: usize = 40;
        const MOST: usize = 6000;
        let mut text = format!("Command: {}\n", self.command);
        match &self.result {
            Outcome::Series { series } => {
                let _ = writeln!(
                    text,
                    "{} series, {} points. Times are milliseconds since 1970.",
                    series.len(),
                    self.points()
                );
                for one in series.iter().take(SERIES) {
                    let values: Vec<f64> = one
                        .points
                        .iter()
                        .map(|(_, value)| *value)
                        .filter(|value| value.is_finite())
                        .collect();
                    let Some(((first_time, _), (last_time, last))) =
                        one.points.first().zip(one.points.last())
                    else {
                        let _ = writeln!(text, "{}: no points", one.key);
                        continue;
                    };
                    if one.points.len() <= 12 {
                        let points: Vec<String> = one
                            .points
                            .iter()
                            .map(|(time, value)| format!("{time}={value}"))
                            .collect();
                        let _ = writeln!(text, "{}: {}", one.key, points.join(" "));
                    } else {
                        let lowest = values.iter().copied().fold(f64::INFINITY, f64::min);
                        let highest = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                        #[allow(clippy::cast_precision_loss)]
                        let average = values.iter().sum::<f64>() / values.len().max(1) as f64;
                        let _ = writeln!(
                            text,
                            "{}: {} points from {first_time} to {last_time}, lowest {lowest}, highest {highest}, average {average:.4}, latest {last}",
                            one.key,
                            one.points.len(),
                        );
                    }
                }
                if series.len() > SERIES {
                    let _ = writeln!(text, "And {} more series.", series.len() - SERIES);
                }
            }
            Outcome::Names { names, has_more } => {
                let more = if *has_more { ", and more" } else { "" };
                let names: Vec<_> = names.iter().map(|name| one_line(name)).collect();
                let _ = writeln!(text, "{}{more}", names.join(", "));
            }
            Outcome::Counts { columns, rows } => {
                let _ = writeln!(text, "{}", columns.join(", "));
                for (name, numbers) in rows.iter().take(60) {
                    let numbers: Vec<String> = numbers.iter().map(ToString::to_string).collect();
                    let _ = writeln!(text, "{}: {}", one_line(name), numbers.join(", "));
                }
            }
            Outcome::Facts { facts } => {
                for (name, value) in facts {
                    let _ = writeln!(text, "{name}: {value}");
                }
            }
            Outcome::Text { text: said } => text.push_str(said),
        }
        if text.len() > MOST {
            let mut end = MOST;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
            text.push_str("\n(cut here, as it is long)");
        }
        text
    }

    /// How many points it has, in all series together.
    pub fn points(&self) -> usize {
        match &self.result {
            Outcome::Series { series } => series.iter().map(|series| series.points.len()).sum(),
            _ => 0,
        }
    }

    /// The answer as a list of rows. Points have the same three columns in every answer, whatever it is about, and
    /// the labels of their series.
    pub fn into_table(self) -> Vec<Map<String, Value>> {
        match self.result {
            Outcome::Series { series } => {
                let names = short_names(&series);
                let mut points: Vec<(i64, f64, usize)> = Vec::new();
                for (index, one) in series.iter().enumerate() {
                    points.extend(
                        one.points
                            .iter()
                            .map(|(time, value)| (*time, *value, index)),
                    );
                }
                // Grafana needs the times in order, and this keeps the order of the series at each time.
                points.sort_by_key(|(time, _, index)| (*time, *index));
                let rows = points.into_iter().map(|(time, value, index)| {
                    let labels = series[index].labels.iter();
                    let mut row: Map<String, Value> = labels
                        .map(|(name, value)| (name.clone(), json!(value)))
                        .collect();
                    // Last, as a label can have the name of a column.
                    row.insert("series".to_owned(), json!(names[index]));
                    row.insert("time".to_owned(), json!(time));
                    row.insert("value".to_owned(), json!(value));
                    row
                });
                rows.collect()
            }
            Outcome::Names { names, .. } => {
                let rows = names.into_iter().map(|name| row([("name", json!(name))]));
                rows.collect()
            }
            Outcome::Counts { columns, rows } => {
                let rows = rows.into_iter().map(|(name, numbers)| {
                    let cells = std::iter::once(json!(name))
                        .chain(numbers.into_iter().map(|number| json!(number)));
                    row(columns.iter().copied().zip(cells))
                });
                rows.collect()
            }
            Outcome::Facts { facts } => {
                let rows = facts
                    .into_iter()
                    .map(|(name, value)| row([("name", json!(name)), ("value", json!(value))]));
                rows.collect()
            }
            Outcome::Text { text } => vec![row([("text", json!(text))])],
        }
    }
}

fn row<'a>(cells: impl IntoIterator<Item = (&'a str, Value)>) -> Map<String, Value> {
    let cells = cells.into_iter();
    cells
        .map(|(name, value)| (name.to_owned(), value))
        .collect()
}

/// Short names for the series of one answer: the values of their labels, unless that isn't clear.
fn short_names(series: &[Series]) -> Vec<String> {
    let short: Vec<String> = series
        .iter()
        .map(|series| {
            let values: Vec<_> = series.labels.iter().map(|(_, value)| &**value).collect();
            if values.is_empty() {
                series.metric.clone()
            } else {
                values.join(" ")
            }
        })
        .collect();
    let mut seen = HashSet::new();
    let is_clear = short.iter().all(|name| seen.insert(name));
    if is_clear {
        short
    } else {
        series.iter().map(|series| series.key.clone()).collect()
    }
}

#[derive(Serialize)]
pub struct Series {
    pub key: String,
    pub metric: String,
    pub labels: Vec<(String, String)>,
    /// Times in milliseconds with their values. A value that JSON can't express is null.
    pub points: Vec<(i64, f64)>,
}

impl Series {
    pub fn new(key: &SeriesKey, points: &[Point]) -> Self {
        let labels = key
            .labels
            .iter()
            .map(|(name, value)| (name.to_owned(), value.to_owned()));
        Self {
            key: key.to_string(),
            metric: key.metric.to_string(),
            labels: labels.collect(),
            points: points
                .iter()
                .map(|point| (point.timestamp, point.value))
                .collect(),
        }
    }
}

/// Who sent a command.
#[derive(Clone, Copy, PartialEq)]
pub enum Access {
    Read,
    Full,
}

/// Reads a command, and returns it with all times as numbers.
fn read(text: &str) -> ApiResult<(String, Command)> {
    if text.len() > 16 * 1024 || text.chars().any(char::is_control) {
        return Err(ApiError::invalid(
            "A command is one line of at most 16 KiB.",
        ));
    }
    let text = with_absolute_times(text, time::now());
    let command = nova_protocol::parse(&text)?;
    Ok((text, command))
}

/// The answers to commands that only read, but show what nobody can do here.
const NO_PREVIEW: &str = "Points can't be deleted here yet, and how long they are kept can't be changed, so there is \
    nothing to preview. EXPLAIN shows what a query costs, as in EXPLAIN QUERY cpu -1h now.";
const NO_MERGE_PREVIEW: &str = "EXPLAIN MERGE only works on a server of your own. There, it shows which work on its \
    files still waits.";
const NO_AUDIT: &str = "AUDIT only works on a server of your own. There, it shows who deleted points or changed \
    rules.";

fn no_preview(command: &PreviewCommand) -> ApiError {
    ApiError::invalid(match command {
        PreviewCommand::Merge => NO_MERGE_PREVIEW,
        _ => NO_PREVIEW,
    })
}

/// Says what is wrong with a command, without running it. Those that change something count as wrong.
pub fn check_reading(text: &str) -> ApiResult<()> {
    match read(text)?.1 {
        Command::Query(_)
        | Command::Range { .. }
        | Command::List(_)
        | Command::Top(_)
        | Command::Info
        | Command::Memory(_)
        | Command::Explain(_)
        | Command::Ping
        | Command::Retention(RetentionCommand::List) => Ok(()),
        Command::Preview(command) => Err(no_preview(&command)),
        Command::Audit(_) => Err(ApiError::invalid(NO_AUDIT)),
        _ => Err(ApiError::invalid("Only commands that read are allowed.")),
    }
}

pub async fn run(instance: &Instance, text: &str, access: Access) -> ApiResult<Answer> {
    let (text, command) = read(text)?;
    let started = Instant::now();
    let result = match command {
        Command::Query(query) => {
            let range = query.start..=query.end;
            let results = instance
                .client
                .query(&query.selector, range, query.operation)
                .await?;
            let series = results
                .series
                .iter()
                .map(|result| Series::new(&result.key, &result.points));
            Outcome::Series {
                series: series.collect(),
            }
        }
        Command::Range { series, start, end } => {
            let points = instance.client.range(&series, start..=end).await?;
            Outcome::Series {
                series: vec![Series::new(&series, &points)],
            }
        }
        Command::List(_) => {
            let answer = instance.ask(&text).await?;
            let list = nova_protocol::parse_list(&answer).map_err(|_| unexpected(&answer))?;
            Outcome::Names {
                names: list.names,
                has_more: list.has_more,
            }
        }
        Command::Top(_) => {
            let answer = instance.ask(&text).await?;
            let rows = nova_protocol::parse_top_answer(&answer).map_err(|_| unexpected(&answer))?;
            let has_values = rows.first().is_some_and(|(_, numbers)| numbers.len() == 2);
            let columns = if has_values {
                vec!["Name", "Series", "Values"]
            } else {
                vec!["Name", "Series"]
            };
            Outcome::Counts { columns, rows }
        }
        Command::Info | Command::Memory(_) | Command::Explain(_) => {
            let answer = instance.ask(&text).await?;
            let facts = answer
                .split(' ')
                .skip(1)
                .filter_map(|fact| fact.split_once('='));
            let facts = facts.map(|(name, value)| (name.to_owned(), value.to_owned()));
            Outcome::Facts {
                facts: facts.collect(),
            }
        }
        Command::Ping | Command::Retention(RetentionCommand::List) => Outcome::Text {
            text: instance.ask(&text).await?,
        },
        Command::Write {
            series,
            timestamp,
            value,
        } if access == Access::Full => {
            write(instance, vec![(series, Point::new(timestamp, value))]).await?;
            Outcome::Text {
                text: "OK".to_owned(),
            }
        }
        Command::Batch { writes } if access == Access::Full => {
            let points = writes.into_iter();
            let points =
                points.map(|write| (write.series, Point::new(write.timestamp, write.value)));
            write(instance, points.collect()).await?;
            Outcome::Text {
                text: "OK".to_owned(),
            }
        }
        Command::Write { .. } | Command::Batch { .. } => {
            return Err(ApiError::invalid("Write points with /v1/write instead."));
        }
        Command::Retention(_) => {
            return Err(ApiError::invalid(format!(
                "How long points are kept can't be changed yet. This database keeps them for {} days.",
                instance.limits.retention_ms / DAY
            )));
        }
        Command::Delete(_) => {
            return Err(ApiError::invalid("Points can't be deleted here yet."));
        }
        Command::Backup(_) => {
            return Err(ApiError::invalid("Backups can't be made here."));
        }
        Command::Preview(command) => {
            return Err(no_preview(&command));
        }
        Command::Audit(_) => {
            return Err(ApiError::invalid(NO_AUDIT));
        }
        Command::Rollup(_) => {
            return Err(ApiError::invalid("Rollups can't be used here yet."));
        }
    };
    let took_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    instance.count_query(took_us);
    Ok(Answer {
        command: text,
        took_us,
        result,
    })
}

fn unexpected(answer: &str) -> ApiError {
    let answer: String = answer.chars().take(100).collect();
    anyhow::anyhow!("Nova answered in an unknown form: {answer}").into()
}

/// Replaces times such as `now` and `-1h`, and lengths such as `5m`, where a command has a number for them.
fn with_absolute_times(text: &str, now: i64) -> String {
    let mut words = split_words(text);
    let is = |word: &str, name: &str| word.eq_ignore_ascii_case(name);
    let first = words
        .iter()
        .position(|word| !is(word, "EXPLAIN"))
        .unwrap_or(0);
    let times = match words.get(first) {
        Some(word) if is(word, "QUERY") || is(word, "RANGE") => vec![first + 2, first + 3],
        Some(word) if is(word, "WRITE") => vec![first + 2],
        Some(word) if is(word, "BATCH") => (first + 2..words.len()).step_by(3).collect(),
        _ => Vec::new(),
    };
    for index in times {
        if let Some(instant) = words
            .get(index)
            .and_then(|word| time::parse_instant(word, now))
        {
            words[index] = instant.to_string();
        }
    }
    let width = words
        .iter()
        .position(|word| is(word, "EVERY"))
        .map(|index| index + 1);
    if let Some((index, length)) =
        width.and_then(|index| Some((index, time::parse_length(words.get(index)?)?)))
    {
        words[index] = length.to_string();
    }
    words.join(" ")
}

/// The same question about the last `length` milliseconds. Steps that don't fit that are replaced. Commands that
/// aren't about a period stay as they are.
pub fn with_period(text: &str, length: i64) -> String {
    const BEFORE_OPERATION: usize = 4;
    let mut words = split_words(text);
    let is = |word: &str, name: &str| word.eq_ignore_ascii_case(name);
    let has_period = words
        .first()
        .is_some_and(|word| is(word, "QUERY") || is(word, "RANGE"));
    if !has_period || words.len() < BEFORE_OPERATION {
        return text.to_owned();
    }
    words[2] = format!("-{length}ms");
    "now".clone_into(&mut words[3]);
    let is_rate = words
        .get(BEFORE_OPERATION)
        .is_some_and(|word| is(word, "RATE"));
    let every = words
        .iter()
        .skip(BEFORE_OPERATION)
        .position(|word| is(word, "EVERY"));
    if let Some(step) = every.and_then(|index| words.get_mut(BEFORE_OPERATION + index + 1)) {
        let width = time::parse_length(step).or_else(|| step.parse().ok());
        let fits = width.is_some_and(|width| width > 0 && (20..=400).contains(&(length / width)));
        if !fits {
            *step = format!("{}ms", fitting_step(length, is_rate));
        }
    }
    words.join(" ")
}

/// A distance between points that fills a period without crowding it. A rate needs several points in each step.
fn fitting_step(length: i64, is_rate: bool) -> i64 {
    const STEPS: [i64; 14] = [
        SECOND,
        2 * SECOND,
        5 * SECOND,
        10 * SECOND,
        30 * SECOND,
        MINUTE,
        2 * MINUTE,
        5 * MINUTE,
        10 * MINUTE,
        15 * MINUTE,
        30 * MINUTE,
        HOUR,
        4 * HOUR,
        DAY,
    ];
    let least = if is_rate {
        (length / 60).max(10 * SECOND)
    } else {
        length / 180
    };
    let fitting = STEPS.into_iter().find(|step| *step >= least);
    fitting.unwrap_or(DAY)
}

/// Splits at spaces, but not at those between braces or quotes, as Nova does.
fn split_words(text: &str) -> Vec<String> {
    let (mut words, mut word) = (Vec::new(), String::new());
    let (mut in_braces, mut in_quotes, mut is_escaped) = (false, false, false);
    for character in text.chars() {
        if character.is_ascii_whitespace() && !in_braces && !in_quotes {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
            continue;
        }
        word.push(character);
        match character {
            _ if is_escaped => is_escaped = false,
            '\\' if in_quotes => is_escaped = true,
            '"' => in_quotes = !in_quotes,
            '{' if !in_quotes => in_braces = true,
            '}' if !in_quotes => in_braces = false,
            _ => {}
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

/// A question in parts, as the website and programs send it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Question {
    metric: String,
    #[serde(default, rename = "where")]
    conditions: Vec<Condition>,
    #[serde(default = "an_hour_ago")]
    from: TimeInput,
    #[serde(default = "just_now")]
    to: TimeInput,
    /// `points`, `first`, `last`, `avg`, `min`, `max`, `sum`, `count`, or `rate`.
    #[serde(default = "points")]
    show: String,
    /// With `first` and `last`, how many points of each series.
    #[serde(default)]
    count: Option<u32>,
    /// A length, or `auto` for one that fits the period.
    every: Option<String>,
    /// Labels to combine series by. An empty list combines all of them.
    by: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Condition {
    label: String,
    #[serde(default = "equals")]
    is: String,
    value: String,
}

#[derive(Deserialize)]
#[serde(
    untagged,
    expecting = "a time is a whole number of milliseconds since 1970, \"now\", or a length such as \"-15m\""
)]
pub enum TimeInput {
    Milliseconds(i64),
    Text(String),
}

impl TimeInput {
    fn resolve(&self, now: i64) -> ApiResult<i64> {
        match self {
            Self::Milliseconds(time) => Ok(*time),
            Self::Text(text) => time::parse_instant(text, now).ok_or_else(|| {
                ApiError::invalid(
                    "A time is milliseconds since 1970, \"now\", or a length such as \"-15m\".",
                )
            }),
        }
    }
}

fn an_hour_ago() -> TimeInput {
    TimeInput::Text("-1h".to_owned())
}

fn just_now() -> TimeInput {
    TimeInput::Text("now".to_owned())
}

fn points() -> String {
    "points".to_owned()
}

fn equals() -> String {
    "=".to_owned()
}

impl Question {
    /// Writes the question as a command. [`run`] checks it like any other.
    pub fn to_command(&self) -> ApiResult<String> {
        let now = time::now();
        MetricName::new(self.metric.as_str())
            .map_err(|_| ApiError::invalid("The name of the metric isn't valid."))?;
        let mut conditions = Vec::new();
        for condition in &self.conditions {
            if !matches!(condition.is.as_str(), "=" | "!=" | "=~" | "!~") {
                return Err(ApiError::invalid("A condition is =, !=, =~, or !~."));
            }
            check_label(&condition.label)?;
            // Quotes keep any other text in its place, so that it can't become a part of the command.
            let (label, value) = (label_name(&condition.label), escape(&condition.value));
            conditions.push(format!("{label}{}\"{value}\"", condition.is));
        }
        let selector = match &conditions[..] {
            [] => self.metric.clone(),
            _ => format!("{}{{{}}}", self.metric, conditions.join(",")),
        };
        let (from, to) = (self.from.resolve(now)?, self.to.resolve(now)?);
        let mut command = format!("QUERY {selector} {from} {to}");
        if matches!(self.show.as_str(), "points" | "first" | "last")
            && (self.every.is_some() || self.by.is_some())
        {
            return Err(ApiError::invalid(
                "\"every\" and \"by\" need a \"show\" that combines points, such as avg.",
            ));
        }
        match self.show.as_str() {
            "points" => return Ok(command),
            "first" | "last" => {
                let count = self.count.unwrap_or(1);
                return Ok(format!("{command} {} {count}", self.show.to_uppercase()));
            }
            "avg" | "min" | "max" | "sum" | "count" | "rate" => {
                command = format!("{command} {}", self.show.to_uppercase());
            }
            _ => {
                return Err(ApiError::invalid(
                    "\"show\" is points, first, last, avg, min, max, sum, count, or rate.",
                ));
            }
        }
        if let Some(every) = &self.every {
            let width = match every.as_str() {
                "auto" => Some(fitting_step(to.saturating_sub(from), self.show == "rate")),
                every => time::parse_length(every).filter(|width| *width > 0),
            };
            let width = width.ok_or_else(|| {
                ApiError::invalid("\"every\" is a length such as \"30s\" or \"5m\", or \"auto\".")
            })?;
            command = format!("{command} EVERY {width}");
        }
        match self.by.as_deref() {
            None => {}
            Some([]) => command.push_str(" COMBINED"),
            Some(labels) => {
                labels.iter().try_for_each(|label| check_label(label))?;
                let labels = write_label_names(labels.iter().map(String::as_str));
                command = format!("{command} BY {labels}");
            }
        }
        Ok(command)
    }
}

/// Any other text can name a label.
fn check_label(name: &str) -> ApiResult<()> {
    if is_valid_label_name(name) {
        Ok(())
    } else {
        Err(ApiError::invalid("The name of a label can't be empty."))
    }
}

/// A point as programs send it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewPoint {
    metric: String,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    /// The time of arrival if it is left out.
    time: Option<TimeInput>,
    value: f64,
}

impl NewPoint {
    pub fn read(self, now: i64) -> ApiResult<(SeriesKey, Point)> {
        let series = read_series(&self.metric, self.labels)?;
        let time = self.time.map_or(Ok(now), |time| time.resolve(now))?;
        Ok((series, Point::new(time, self.value)))
    }
}

fn read_series(metric: &str, labels: BTreeMap<String, String>) -> ApiResult<SeriesKey> {
    let metric = MetricName::new(metric).map_err(|error| {
        ApiError::refused(
            "INVALID_METRIC",
            &format!("{error}: use letters, digits, and _ - . :"),
        )
    })?;
    let labels = LabelSet::new(labels)
        .map_err(|error| ApiError::refused("INVALID_LABELS", &error.to_string()))?;
    labels
        .check_writable()
        .map_err(|error| ApiError::refused("INVALID_LABELS", &error.to_string()))?;
    Ok(SeriesKey { metric, labels })
}

/// Points of a file. Each series is only there once, because large files have few series with many points.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Import {
    series: Vec<ImportedSeries>,
    /// The place of the series in that list, the time in milliseconds, and the value.
    points: Vec<(usize, i64, f64)>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportedSeries {
    metric: String,
    labels: BTreeMap<String, String>,
}

impl Import {
    pub fn read(self, limits: &Limits) -> ApiResult<Vec<(SeriesKey, Point)>> {
        if self.points.len() > limits.points_per_import {
            return Err(too_many_points(limits.points_per_import));
        }
        let series = self
            .series
            .into_iter()
            .map(|series| read_series(&series.metric, series.labels))
            .collect::<ApiResult<Vec<_>>>()?;
        let points = self.points.into_iter().map(|(place, time, value)| {
            let series = series
                .get(place)
                .ok_or_else(|| ApiError::invalid(format!("There is no series {place}.")))?;
            Ok((series.clone(), Point::new(time, value)))
        });
        points.collect()
    }
}

fn too_many_points(limit: usize) -> ApiError {
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        "TOO_MANY_POINTS",
        format!("Send at most {limit} points in a request."),
    )
}

/// Reads one point, a list of them, or an object with the list in `points`.
pub fn read_points(body: Value, limits: &Limits) -> ApiResult<Vec<(SeriesKey, Point)>> {
    let points = match body {
        Value::Object(mut body) if body.contains_key("points") => {
            body.remove("points").unwrap_or_default()
        }
        Value::Array(points) => Value::Array(points),
        point => Value::Array(vec![point]),
    };
    let points: Vec<NewPoint> = serde_json::from_value(points).map_err(|error| {
        ApiError::invalid(format!(
            "{error}. A point looks like {{\"metric\": \"temperature\", \"labels\": {{\"room\": \
             \"kitchen\"}}, \"value\": 21.5}}."
        ))
    })?;
    if points.len() > limits.points_per_request {
        return Err(too_many_points(limits.points_per_request));
    }
    let now = time::now();
    points.into_iter().map(|point| point.read(now)).collect()
}

/// Stores points after checking what Nova itself doesn't know: the space that a database can use, and mistakes
/// that would make points disappear at once.
pub async fn write(instance: &Instance, points: Vec<(SeriesKey, Point)>) -> ApiResult<usize> {
    let limits = instance.limits;
    if instance.disk_bytes().await >= limits.disk_bytes {
        return Err(ApiError::new(
            StatusCode::INSUFFICIENT_STORAGE,
            "DATABASE_FULL",
            "The database has used all of its disk space. Old points make room when they expire.",
        ));
    }
    let now = time::now();
    let oldest = now - limits.retention_ms;
    for (_, point) in &points {
        if !point.value.is_finite() {
            return Err(ApiError::invalid("A value has to be a finite number."));
        }
        if point.timestamp < oldest {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "TIME_TOO_OLD",
                format!(
                    "The time {} is more than {} days ago, so the point would expire at once. Times are in \
                     milliseconds, not seconds.",
                    point.timestamp,
                    limits.retention_ms / DAY
                ),
            ));
        }
        if point.timestamp > now + DAY {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "TIME_IN_FUTURE",
                format!(
                    "The time {} is more than a day in the future.",
                    point.timestamp
                ),
            ));
        }
    }
    let (count, copy) = (points.len(), instance.live.copy(&points));
    let written = instance.client.write_many(points).await;
    written.map_err(ApiError::refused_write)?;
    instance.live.send(copy);
    instance
        .points_written
        .fetch_add(count as u64, std::sync::atomic::Ordering::Relaxed);
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 10_000_000;

    #[test]
    fn times_are_replaced_only_where_they_belong() {
        for (typed, sent) in [
            (
                "query now -1h now avg every 5m",
                "query now 6400000 10000000 avg every 300000",
            ),
            (
                "EXPLAIN QUERY a -1m now",
                "EXPLAIN QUERY a 9940000 10000000",
            ),
            (
                r#"RANGE a{b="-1h  now"} 0 now"#,
                r#"RANGE a{b="-1h  now"} 0 10000000"#,
            ),
            ("WRITE now now 5", "WRITE now 10000000 5"),
            ("BATCH a now 1 b -1s 2", "BATCH a 10000000 1 b 9999000 2"),
            ("LIST METRICS  AFTER now", "LIST METRICS AFTER now"),
            (r#"QUERY a{b="\"} x"} 1 2"#, r#"QUERY a{b="\"} x"} 1 2"#),
        ] {
            assert_eq!(with_absolute_times(typed, NOW), sent);
        }
    }

    #[test]
    fn commands_for_a_server_of_your_own_are_explained() {
        for (command, expected) in [
            ("EXPLAIN DELETE cpu ALL", "nothing to preview"),
            ("EXPLAIN RETENTION SET cpu 1d", "nothing to preview"),
            ("EXPLAIN MERGE", "on a server of your own"),
            ("AUDIT", "on a server of your own"),
        ] {
            let refusal = check_reading(command).unwrap_err();
            assert!(refusal.message.contains(expected), "{}", refusal.message);
            assert!(!refusal.message.contains("  "), "{}", refusal.message);
        }
        assert!(check_reading("EXPLAIN QUERY cpu -1h now").is_ok());
    }

    #[test]
    fn a_question_can_be_about_another_period() {
        for (saved, asked) in [
            (
                "QUERY cpu -1h now AVG EVERY 5m",
                "QUERY cpu -86400000ms now AVG EVERY 5m",
            ),
            (
                "query cpu -1h now avg every 2s by host",
                "query cpu -86400000ms now avg every 600000ms by host",
            ),
            (
                "QUERY hits_total -1h now RATE EVERY 10s",
                "QUERY hits_total -86400000ms now RATE EVERY 1800000ms",
            ),
            (
                r#"QUERY every{a="every 1s"} 1 2 LAST 1"#,
                r#"QUERY every{a="every 1s"} -86400000ms now LAST 1"#,
            ),
            ("TOP METRICS", "TOP METRICS"),
        ] {
            assert_eq!(with_period(saved, DAY), asked);
        }
    }

    #[test]
    fn an_answer_becomes_a_table() {
        let series = |key: &str, points: &[(i64, f64)]| {
            let points = points.iter().map(|(time, value)| Point::new(*time, *value));
            Series::new(&key.parse().unwrap(), &points.collect::<Vec<_>>())
        };
        let table = |series: Vec<Series>| {
            let answer = Answer {
                command: String::new(),
                took_us: 1,
                result: Outcome::Series { series },
            };
            json!(answer.into_table())
        };
        assert_eq!(
            table(vec![
                series(r#"t{room="hall"}"#, &[(0, 1.0), (1000, 2.0)]),
                series(r#"t{room="bar"}"#, &[(1000, 3.0)]),
            ]),
            json!([
                { "time": 0, "series": "hall", "value": 1.0, "room": "hall" },
                { "time": 1000, "series": "hall", "value": 2.0, "room": "hall" },
                { "time": 1000, "series": "bar", "value": 3.0, "room": "bar" },
            ])
        );
        // Two series with the same values in different labels need their whole names, and a label can be called
        // like a column.
        assert_eq!(
            table(vec![
                series(r#"t{time="a"}"#, &[(0, 1.0)]),
                series(r#"t{room="a"}"#, &[(0, 2.0)]),
            ]),
            json!([
                { "time": 0, "series": "t{time=\"a\"}", "value": 1.0 },
                { "time": 0, "series": "t{room=\"a\"}", "value": 2.0, "room": "a" },
            ])
        );
        assert_eq!(table(Vec::new()), json!([]));
    }

    #[test]
    fn questions_become_commands() {
        let command = |json: &str| {
            let question: Question = serde_json::from_str(json).unwrap();
            question.to_command().map_err(|error| error.message)
        };
        assert_eq!(
            command(
                r#"{"metric":"cpu","where":[{"label":"host","value":"a\" b\\"}],"from":1,"to":2,
                    "show":"avg","every":"1m","by":["host","zone"]}"#
            )
            .unwrap(),
            r#"QUERY cpu{host="a\" b\\"} 1 2 AVG EVERY 60000 BY host,zone"#
        );
        // Any text can name a label, and none of it becomes another part of the command.
        assert_eq!(
            command(
                r#"{"metric":"cpu","where":[{"label":"http route","is":"!=","value":"a\nb"},
                    {"label":"x=\"1\"} 5 6","value":"c"}],"from":1,"to":2,"show":"sum",
                    "by":["http route","a,b","k8s.pod"]}"#
            )
            .unwrap(),
            r#"QUERY cpu{"http route"!="a\nb","x=\"1\"} 5 6"="c"} 1 2 SUM BY "http route","a,b",k8s.pod"#
        );
        assert_eq!(
            command(r#"{"metric":"cpu","from":1,"to":2,"show":"max","by":[]}"#).unwrap(),
            "QUERY cpu 1 2 MAX COMBINED"
        );
        assert_eq!(
            command(r#"{"metric":"cpu","from":1,"to":2,"show":"last"}"#).unwrap(),
            "QUERY cpu 1 2 LAST 1"
        );
        assert_eq!(
            command(r#"{"metric":"cpu","from":0,"to":3600000,"show":"avg","every":"auto"}"#)
                .unwrap(),
            "QUERY cpu 0 3600000 AVG EVERY 30000"
        );
        for json in [
            r#"{"metric":"cpu 1 2"}"#,
            r#"{"metric":"cpu","where":[{"label":"","value":"c"}]}"#,
            r#"{"metric":"cpu","where":[{"label":"a","is":"=\"","value":"c"}]}"#,
            r#"{"metric":"cpu","show":"avg","by":[""]}"#,
            r#"{"metric":"cpu","show":"avg","every":"0s"}"#,
            r#"{"metric":"cpu","from":"yesterday"}"#,
        ] {
            assert!(command(json).is_err(), "{json}");
        }
    }
}
