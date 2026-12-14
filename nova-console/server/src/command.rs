//! Runs commands that people type or build by clicking, and turns the answers into JSON.
//!
//! Nova's own parser reads every command before it is sent. So what is allowed is decided by what a command
//! means, not by how it is written.

use std::time::Instant;

use nova_protocol::{Command, RetentionCommand};
use nova_types::{LabelSet, MetricName, Point, SeriesKey};
use serde::{Deserialize, Serialize};

use crate::{
    error::{ApiError, ApiResult},
    instances::Instance,
    limits::LIMITS,
    time::{self, DAY},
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
                "How long points are kept can't be changed yet. Databases here keep them for {} days.",
                LIMITS.retention_ms / DAY
            )));
        }
        Command::Delete(_) => {
            return Err(ApiError::invalid("Points can't be deleted here yet."));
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
            let value = condition.value.replace('\\', "\\\\").replace('"', "\\\"");
            conditions.push(format!("{}{}\"{value}\"", condition.label, condition.is));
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
            let width = time::parse_length(every)
                .filter(|width| *width > 0)
                .ok_or_else(|| {
                    ApiError::invalid("\"every\" is a length such as \"30s\" or \"5m\".")
                })?;
            command = format!("{command} EVERY {width}");
        }
        match self.by.as_deref() {
            None => {}
            Some([]) => command.push_str(" COMBINED"),
            Some(labels) => {
                labels.iter().try_for_each(|label| check_label(label))?;
                command = format!("{command} BY {}", labels.join(","));
            }
        }
        Ok(command)
    }
}

/// Labels become part of a command, so they can't contain anything else.
pub fn check_label(name: &str) -> ApiResult<()> {
    if nova_types::is_valid_label_name(name) {
        Ok(())
    } else {
        Err(ApiError::invalid("The name of a label isn't valid."))
    }
}

/// A point as programs send it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewPoint {
    metric: String,
    #[serde(default)]
    labels: std::collections::BTreeMap<String, String>,
    /// The time of arrival if it is left out.
    time: Option<TimeInput>,
    value: f64,
}

impl NewPoint {
    pub fn read(self, now: i64) -> ApiResult<(SeriesKey, Point)> {
        let metric = MetricName::new(self.metric.as_str()).map_err(|error| {
            ApiError::refused(
                "INVALID_METRIC",
                &format!("{error}: use letters, digits, and _ - . :"),
            )
        })?;
        let labels = LabelSet::new(self.labels)
            .map_err(|error| ApiError::refused("INVALID_LABELS", &error.to_string()))?;
        labels
            .check_writable()
            .map_err(|error| ApiError::refused("INVALID_LABELS", &error.to_string()))?;
        let time = self.time.map_or(Ok(now), |time| time.resolve(now))?;
        Ok((SeriesKey { metric, labels }, Point::new(time, self.value)))
    }
}

/// Stores points after checking what Nova itself doesn't know: the space that a database can use, and mistakes
/// that would make points disappear at once.
pub async fn write(instance: &Instance, points: Vec<(SeriesKey, Point)>) -> ApiResult<usize> {
    if instance.disk_bytes().await >= LIMITS.disk_bytes {
        return Err(ApiError::new(
            axum::http::StatusCode::INSUFFICIENT_STORAGE,
            "DATABASE_FULL",
            "The database has used all of its disk space. Old points make room when they expire.",
        ));
    }
    let now = time::now();
    let oldest = now - LIMITS.retention_ms;
    for (_, point) in &points {
        if !point.value.is_finite() {
            return Err(ApiError::invalid("A value has to be a finite number."));
        }
        if point.timestamp < oldest {
            return Err(ApiError::new(
                axum::http::StatusCode::BAD_REQUEST,
                "TIME_TOO_OLD",
                format!(
                    "The time {} is more than {} days ago, so the point would expire at once. Times are in \
                     milliseconds, not seconds.",
                    point.timestamp,
                    LIMITS.retention_ms / DAY
                ),
            ));
        }
        if point.timestamp > now + DAY {
            return Err(ApiError::new(
                axum::http::StatusCode::BAD_REQUEST,
                "TIME_IN_FUTURE",
                format!(
                    "The time {} is more than a day in the future.",
                    point.timestamp
                ),
            ));
        }
    }
    let (count, copy) = (points.len(), instance.live.copy(&points));
    instance.client.write_many(points).await?;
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
        assert_eq!(
            command(r#"{"metric":"cpu","from":1,"to":2,"show":"max","by":[]}"#).unwrap(),
            "QUERY cpu 1 2 MAX COMBINED"
        );
        assert_eq!(
            command(r#"{"metric":"cpu","from":1,"to":2,"show":"last"}"#).unwrap(),
            "QUERY cpu 1 2 LAST 1"
        );
        for json in [
            r#"{"metric":"cpu 1 2"}"#,
            r#"{"metric":"cpu","where":[{"label":"a b","value":"c"}]}"#,
            r#"{"metric":"cpu","where":[{"label":"a","is":"=\"","value":"c"}]}"#,
            r#"{"metric":"cpu","show":"avg","by":["a b"]}"#,
            r#"{"metric":"cpu","show":"avg","every":"0s"}"#,
            r#"{"metric":"cpu","from":"yesterday"}"#,
        ] {
            assert!(command(json).is_err(), "{json}");
        }
    }
}
