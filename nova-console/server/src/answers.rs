//! Answers of a database, and how they become JSON.
//!
//! An answer is written in small parts while it is sent, from the points as they came from Nova. So it needs little
//! memory, even where the text repeats a long name in every row.

use std::{
    borrow::Cow,
    collections::HashSet,
    io::{self, Write as _},
    mem,
    time::Duration,
};

use axum::{
    body::{Body, Bytes},
    http::header,
    response::{IntoResponse, Response},
};
use futures_util::{StreamExt, stream};
use nova_client::SeriesResult;
use nova_types::{Point, SeriesKey, escape};
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio::{
    sync::{OwnedSemaphorePermit, mpsc},
    time::{Instant, timeout_at},
};

use crate::{
    error::ApiResult,
    limits::MOST,
    room::{Held, too_large},
};

/// What is written before it is sent on.
const PART_BYTES: usize = 64 * 1024;
/// An answer up to this is sent as a whole, and larger ones in parts.
const WHOLE_BYTES: usize = 64 * 1024;
/// Whoever isn't done after so long doesn't get the rest, because it keeps its memory until then.
const LONGEST: Duration = Duration::from_secs(300);
/// A time and a value with everything around them have at most so many characters, also in a row of a table.
const POINT_BYTES: usize = 72;
/// One character can need this many in JSON, such as `\u0001`.
const ESCAPED: usize = 6;

pub struct Answer {
    /// What was sent to Nova, with all times as numbers.
    pub command: String,
    pub took_us: u64,
    pub result: Outcome,
    /// The memory that it uses.
    pub held: Held,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Outcome {
    /// Written by [`Answer::write`], as it can be long.
    #[serde(skip)]
    Series {
        series: Vec<SeriesResult>,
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
                        .map(|point| point.value)
                        .filter(|value| value.is_finite())
                        .collect();
                    let Some((first, last)) = one.points.first().zip(one.points.last()) else {
                        let _ = writeln!(text, "{}: no points", one.key);
                        continue;
                    };
                    if one.points.len() <= 12 {
                        let points: Vec<String> = one
                            .points
                            .iter()
                            .map(|point| format!("{}={}", point.timestamp, point.value))
                            .collect();
                        let _ = writeln!(text, "{}: {}", one.key, points.join(" "));
                    } else {
                        let lowest = values.iter().copied().fold(f64::INFINITY, f64::min);
                        let highest = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                        #[allow(clippy::cast_precision_loss)]
                        let average = values.iter().sum::<f64>() / values.len().max(1) as f64;
                        let _ = writeln!(
                            text,
                            "{}: {} points from {} to {}, lowest {lowest}, highest {highest}, average {average:.4}, latest {}",
                            one.key,
                            one.points.len(),
                            first.timestamp,
                            last.timestamp,
                            last.value,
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

    /// At least as many bytes as its text has.
    fn estimate(&self) -> usize {
        let text = |text: &str| text.len() * ESCAPED + 16;
        let result = match &self.result {
            Outcome::Series { series } => {
                let series = series.iter();
                series
                    .map(|one| {
                        // The name is there twice, once in parts, and quotes in it are escaped twice.
                        name_bytes(&one.key) * 3 * ESCAPED + 128 + one.points.len() * POINT_BYTES
                    })
                    .sum()
            }
            Outcome::Names { names, .. } => names.iter().map(|name| text(name)).sum(),
            Outcome::Counts { rows, .. } => {
                let rows = rows.iter();
                rows.map(|(name, numbers)| text(name) + numbers.len() * 24)
                    .sum()
            }
            Outcome::Facts { facts } => {
                let facts = facts.iter();
                facts.map(|(name, value)| text(name) + text(value)).sum()
            }
            Outcome::Text { text: said } => text(said),
        };
        result + text(&self.command) + 256
    }

    async fn write(&self, out: &mut Out) -> io::Result<()> {
        out.write_all(b"{\"command\":")?;
        json_to(out, &self.command)?;
        write!(out, ",\"took_us\":{}", self.took_us)?;
        let Outcome::Series { series } = &self.result else {
            let result = serde_json::to_vec(&self.result)?;
            out.write_all(b",")?;
            // Without its opening brace, as it goes on in this object.
            for part in result[1..].chunks(PART_BYTES) {
                out.write_all(part)?;
                out.pass_on().await?;
            }
            return Ok(());
        };
        out.write_all(b",\"kind\":\"series\",\"series\":[")?;
        for (index, one) in series.iter().enumerate() {
            out.write_all(if index > 0 {
                b",{\"key\":"
            } else {
                b"{\"key\":"
            })?;
            json_to(out, one.key.to_string())?;
            out.write_all(b",\"metric\":")?;
            json_to(out, one.key.metric.as_str())?;
            out.write_all(b",\"labels\":")?;
            json_to(out, one.key.labels.iter().collect::<Vec<_>>())?;
            out.write_all(b",\"points\":[")?;
            for (index, point) in one.points.iter().enumerate() {
                let start = if index > 0 { "," } else { "" };
                write!(out, "{start}[{},", point.timestamp)?;
                json_to(out, point.value)?;
                out.write_all(b"]")?;
                out.pass_on().await?;
            }
            out.write_all(b"]}")?;
            out.pass_on().await?;
        }
        out.write_all(b"]}")
    }

    /// The answer as a list of rows. Points have the same three columns in every answer, whatever it is about, and
    /// the labels of their series.
    pub async fn into_table(mut self) -> ApiResult<Page> {
        let Outcome::Series { series } = &self.result else {
            let rows = rows_of(self.result);
            let text = serde_json::to_string(&rows).map_err(anyhow::Error::from)?;
            return Ok(Page::Text(text, self.held));
        };
        // The short names can be whole ones, and take as much once more until it is clear which they are.
        let names: usize = series.iter().map(|one| name_bytes(&one.key)).sum();
        let mut bytes =
            memory_of(series) + self.points() * mem::size_of::<(u32, u32)>() + names * 2;
        self.held.hold(bytes).await?;
        let names = short_names(series);
        let mut starts = Vec::with_capacity(series.len());
        for (one, name) in series.iter().zip(names) {
            let start = start_of_row(&one.key, &name).map_err(anyhow::Error::from)?;
            bytes += start.capacity() + mem::size_of::<Vec<u8>>();
            starts.push(start);
            self.held.hold(bytes).await?;
        }
        let mut order: Vec<(u32, u32)> = Vec::with_capacity(self.points());
        for (index, one) in (0_u32..).zip(series) {
            order.extend((0_u32..).zip(&one.points).map(|(point, _)| (index, point)));
        }
        // Grafana needs the times in order, and this keeps the order of the series at each time.
        order.sort_by_key(|(index, point)| {
            (
                series[*index as usize].points[*point as usize].timestamp,
                *index,
            )
        });
        Ok(Page::Table(Table {
            answer: self,
            starts,
            order,
        }))
    }
}

/// Everything of a row but its time and value.
fn start_of_row(key: &SeriesKey, name: &str) -> io::Result<Vec<u8>> {
    let mut start = b"{".to_vec();
    // A label can have the name of a column, which is then the column.
    let labels = key.labels.iter();
    for (label, value) in labels.filter(|(label, _)| !matches!(*label, "series" | "time" | "value"))
    {
        json_to(&mut start, label)?;
        start.push(b':');
        json_to(&mut start, value)?;
        start.push(b',');
    }
    start.extend(b"\"series\":");
    json_to(&mut start, name)?;
    start.shrink_to_fit();
    Ok(start)
}

fn json_to(out: &mut impl io::Write, value: impl Serialize) -> io::Result<()> {
    serde_json::to_writer(out, &value).map_err(io::Error::from)
}

/// The length of its names and values, without what is written around them.
pub fn name_bytes(key: &SeriesKey) -> usize {
    let labels = key.labels.iter();
    let labels: usize = labels
        .map(|(name, value)| name.len() + value.len() + 8)
        .sum();
    key.metric.as_str().len() + labels
}

/// The rows of everything but series.
fn rows_of(result: Outcome) -> Vec<Map<String, Value>> {
    match result {
        Outcome::Series { .. } => Vec::new(),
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

fn row<'a>(cells: impl IntoIterator<Item = (&'a str, Value)>) -> Map<String, Value> {
    let cells = cells.into_iter();
    cells
        .map(|(name, value)| (name.to_owned(), value))
        .collect()
}

/// Short names for the series of one answer: the values of their labels, unless that isn't clear.
fn short_names(series: &[SeriesResult]) -> Vec<String> {
    let short: Vec<String> = series
        .iter()
        .map(|series| {
            let values: Vec<_> = series.key.labels.iter().map(|(_, value)| value).collect();
            if values.is_empty() {
                series.key.metric.to_string()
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
        series.iter().map(|series| series.key.to_string()).collect()
    }
}

/// The memory that these use.
pub fn memory_of(series: &[SeriesResult]) -> usize {
    let bytes = series.iter().map(|series| {
        mem::size_of::<SeriesResult>()
            + name_bytes(&series.key)
            + series.points.capacity() * mem::size_of::<Point>()
    });
    bytes.sum()
}

/// What a chart shows: its command with the answers to that and to those it is compared with, or why there is nothing.
pub struct Shown {
    pub command: String,
    pub found: Result<Vec<Answer>, String>,
}

impl Shown {
    async fn write(&self, out: &mut Out) -> io::Result<()> {
        out.write_all(b"{\"command\":")?;
        json_to(out, &self.command)?;
        match &self.found {
            Err(problem) => {
                out.write_all(b",\"error\":")?;
                json_to(out, problem)?;
            }
            Ok(answers) => {
                out.write_all(b",\"answer\":")?;
                for (index, answer) in answers.iter().enumerate() {
                    match index {
                        0 => {}
                        1 => out.write_all(b",\"also\":[")?,
                        _ => out.write_all(b",")?,
                    }
                    answer.write(out).await?;
                }
                out.write_all(if answers.len() > 1 {
                    b"]"
                } else {
                    b",\"also\":[]"
                })?;
            }
        }
        out.write_all(b"}")
    }

    /// The text of it, for what is kept for later.
    pub async fn to_json(&self) -> ApiResult<String> {
        let mut out = Out::Kept(Vec::new());
        self.write(&mut out).await?;
        Ok(String::from_utf8(out.into_kept()).map_err(anyhow::Error::from)?)
    }

    async fn bytes(&self) -> usize {
        let estimate = match &self.found {
            Err(problem) => problem.len(),
            Ok(answers) => answers.iter().map(Answer::estimate).sum(),
        };
        if estimate <= WHOLE_BYTES {
            return estimate;
        }
        let mut out = Out::Counted {
            bytes: 0,
            most: usize::MAX,
        };
        let _ = self.write(&mut out).await;
        match out {
            Out::Counted { bytes, .. } => bytes,
            _ => estimate,
        }
    }
}

/// Leaves out charts that don't fit into so many bytes together, and says so in their place.
pub async fn limit_charts(charts: &mut [Shown], most: usize) {
    let mut left = most;
    for chart in charts {
        let bytes = chart.bytes().await;
        match left.checked_sub(bytes) {
            Some(rest) => left = rest,
            None => {
                chart.found = Err(
                    "These are too many points or too long names for all charts together. Add steps to the query, \
                     such as AVG EVERY 5m, or combine series."
                        .to_owned(),
                );
            }
        }
    }
}

/// The body of a response.
pub enum Page {
    Answer(Answer),
    Table(Table),
    Charts(Vec<Shown>),
    Text(String, Held),
}

/// Every point is a row, the oldest first.
pub struct Table {
    answer: Answer,
    /// The text of each series that all of its rows begin with.
    starts: Vec<Vec<u8>>,
    /// The places of the series and of the point in it.
    order: Vec<(u32, u32)>,
}

impl Table {
    fn estimate(&self) -> usize {
        let Outcome::Series { series } = &self.answer.result else {
            return 0;
        };
        let rows = series.iter().zip(&self.starts);
        rows.map(|(one, start)| one.points.len() * (start.len() + POINT_BYTES))
            .sum::<usize>()
            + 2
    }

    async fn write(&self, out: &mut Out) -> io::Result<()> {
        let Outcome::Series { series } = &self.answer.result else {
            return Ok(());
        };
        out.write_all(b"[")?;
        for (row, (index, point)) in self.order.iter().enumerate() {
            if row > 0 {
                out.write_all(b",")?;
            }
            let point = &series[*index as usize].points[*point as usize];
            out.write_all(&self.starts[*index as usize])?;
            write!(out, ",\"time\":{},\"value\":", point.timestamp)?;
            json_to(out, point.value)?;
            out.write_all(b"}")?;
            out.pass_on().await?;
        }
        out.write_all(b"]")
    }
}

impl Page {
    fn estimate(&self) -> usize {
        match self {
            Self::Answer(answer) => answer.estimate(),
            Self::Table(table) => table.estimate(),
            // Those that don't fit were left out.
            Self::Charts(_) => WHOLE_BYTES + 1,
            Self::Text(text, _) => text.len(),
        }
    }

    async fn write(&self, out: &mut Out) -> io::Result<()> {
        match self {
            Self::Answer(answer) => answer.write(out).await,
            Self::Table(table) => table.write(out).await,
            Self::Charts(charts) => {
                out.write_all(b"[")?;
                for (index, chart) in charts.iter().enumerate() {
                    if index > 0 {
                        out.write_all(b",")?;
                    }
                    chart.write(out).await?;
                }
                out.write_all(b"]")
            }
            Self::Text(text, _) => {
                for part in text.as_bytes().chunks(PART_BYTES) {
                    out.write_all(part)?;
                    out.pass_on().await?;
                }
                Ok(())
            }
        }
    }

    /// Sends it, unless it is too large. That is known before anything of it is written.
    pub async fn send(self) -> ApiResult<Response> {
        self.send_within(MOST.answer_bytes).await
    }

    async fn send_within(self, most: usize) -> ApiResult<Response> {
        let estimate = self.estimate();
        if estimate > most && !matches!(self, Self::Charts(_)) {
            let mut out = Out::Counted { bytes: 0, most };
            if self.write(&mut out).await.is_err() {
                return Err(too_large());
            }
        }
        let body = if estimate <= WHOLE_BYTES {
            let mut out = Out::Kept(Vec::with_capacity(PART_BYTES.min(estimate)));
            self.write(&mut out).await?;
            Body::from(out.into_kept())
        } else {
            let place = match self.held() {
                Some(held) => Some(held.place().await?),
                None => None,
            };
            self.in_parts(place)
        };
        Ok(([(header::CONTENT_TYPE, "application/json")], body).into_response())
    }

    fn held(&self) -> Option<&Held> {
        match self {
            Self::Answer(answer) => Some(&answer.held),
            Self::Table(table) => Some(&table.answer.held),
            Self::Text(_, held) => Some(held),
            // All are of the same database.
            Self::Charts(charts) => {
                let answers = charts.iter().filter_map(|chart| chart.found.as_ref().ok());
                answers.flatten().map(|answer| &answer.held).next()
            }
        }
    }

    fn in_parts(self, place: Option<OwnedSemaphorePermit>) -> Body {
        let (to, parts) = mpsc::channel(1);
        tokio::spawn(async move {
            let mut out = Out::Sent {
                part: Vec::with_capacity(PART_BYTES + PART_BYTES / 4),
                to,
                end: Instant::now() + LONGEST,
            };
            // It fails if whoever asked has left or is too slow.
            if self.write(&mut out).await.is_ok() {
                let _ = out.finish().await;
            }
            drop(place);
        });
        body_of(parts)
    }
}

/// Without the end, the connection breaks off. Half an answer must never look like a whole one.
fn body_of(parts: mpsc::Receiver<Option<Bytes>>) -> Body {
    let parts = stream::unfold(parts, async |mut parts| match parts.recv().await {
        Some(Some(part)) => Some((Ok(part), parts)),
        Some(None) => None,
        None => Some((Err(io::Error::from(io::ErrorKind::TimedOut)), parts)),
    });
    // Compression asks once more after the end.
    Body::from_stream(parts.fuse())
}

/// Where the text of an answer goes.
enum Out {
    /// Nowhere, to learn how long it is.
    Counted {
        bytes: usize,
        most: usize,
    },
    Kept(Vec<u8>),
    Sent {
        part: Vec<u8>,
        /// Nothing stands for the end.
        to: mpsc::Sender<Option<Bytes>>,
        end: Instant,
    },
}

impl io::Write for Out {
    fn write(&mut self, text: &[u8]) -> io::Result<usize> {
        match self {
            Self::Counted { bytes, most } => {
                *bytes += text.len();
                if *bytes > *most {
                    return Err(io::ErrorKind::FileTooLarge.into());
                }
            }
            Self::Kept(kept) => kept.extend(text),
            Self::Sent { part, .. } => part.extend(text),
        }
        Ok(text.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Out {
    /// Sends what was written, once that is enough. Waits until the part before it was taken.
    async fn pass_on(&mut self) -> io::Result<()> {
        match self {
            Self::Sent { part, .. } if part.len() >= PART_BYTES => self.send().await,
            _ => Ok(()),
        }
    }

    async fn send(&mut self) -> io::Result<()> {
        let Self::Sent { part, to, end } = self else {
            return Ok(());
        };
        let next = Vec::with_capacity(PART_BYTES + PART_BYTES / 4);
        let part = Bytes::from(mem::replace(part, next));
        match timeout_at(*end, to.send(Some(part))).await {
            Ok(Ok(())) => Ok(()),
            _ => Err(io::ErrorKind::TimedOut.into()),
        }
    }

    async fn finish(mut self) -> io::Result<()> {
        self.send().await?;
        match self {
            Self::Sent { to, end, .. } => match timeout_at(end, to.send(None)).await {
                Ok(Ok(())) => Ok(()),
                _ => Err(io::ErrorKind::TimedOut.into()),
            },
            _ => Ok(()),
        }
    }

    fn into_kept(self) -> Vec<u8> {
        match self {
            Self::Kept(kept) => kept,
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::body::to_bytes;

    use super::*;
    use crate::room::Share;

    fn series(key: &str, points: impl IntoIterator<Item = (i64, f64)>) -> SeriesResult {
        let points = points.into_iter();
        SeriesResult {
            key: key.parse().unwrap(),
            points: points
                .map(|(time, value)| Point::new(time, value))
                .collect(),
        }
    }

    fn answer(series: Vec<SeriesResult>) -> Answer {
        Answer {
            command: r#"QUERY t{room!="a"} 0 9"#.to_owned(),
            took_us: 7,
            result: Outcome::Series { series },
            held: Share::default().begin(),
        }
    }

    async fn text(page: &Page) -> String {
        let mut out = Out::Kept(Vec::new());
        page.write(&mut out).await.unwrap();
        String::from_utf8(out.into_kept()).unwrap()
    }

    async fn received(response: Response) -> String {
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn an_answer_has_its_known_form() {
        let found = vec![
            series(r#"t{room="a \"b\"\\"}"#, [(-5, 1.0), (1000, f64::NAN)]),
            series("t", [(0, 0.1), (1, 1e300)]),
            series("empty", []),
        ];
        assert_eq!(
            text(&Page::Answer(answer(found))).await,
            concat!(
                r#"{"command":"QUERY t{room!=\"a\"} 0 9","took_us":7,"kind":"series","series":["#,
                r#"{"key":"t{room=\"a \\\"b\\\"\\\\\"}","metric":"t","labels":[["room","a \"b\"\\"]],"#,
                r#""points":[[-5,1.0],[1000,null]]},"#,
                r#"{"key":"t","metric":"t","labels":[],"points":[[0,0.1],[1,1e+300]]},"#,
                r#"{"key":"empty","metric":"empty","labels":[],"points":[]}]}"#
            )
        );
        for (result, expected) in [
            (
                Outcome::Names {
                    names: vec!["a\"".to_owned()],
                    has_more: true,
                },
                r#""kind":"names","names":["a\""],"has_more":true}"#,
            ),
            (
                Outcome::Text {
                    text: "PONG".to_owned(),
                },
                r#""kind":"text","text":"PONG"}"#,
            ),
        ] {
            let mut answer = answer(Vec::new());
            answer.result = result;
            let text = text(&Page::Answer(answer)).await;
            assert!(
                text.ends_with(&format!(",\"took_us\":7,{expected}")),
                "{text}"
            );
        }
    }

    #[tokio::test]
    async fn an_answer_becomes_a_table() {
        let table = async |series| {
            let page = answer(series).into_table().await.unwrap();
            serde_json::from_str::<Value>(&text(&page).await).unwrap()
        };
        assert_eq!(
            table(vec![
                series(r#"t{room="hall"}"#, [(0, 1.0), (1000, 2.0)]),
                series(r#"t{room="bar"}"#, [(1000, 3.0)]),
            ])
            .await,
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
                series(r#"t{time="a"}"#, [(0, 1.0)]),
                series(r#"t{room="a"}"#, [(0, 2.0)]),
            ])
            .await,
            json!([
                { "time": 0, "series": "t{time=\"a\"}", "value": 1.0 },
                { "time": 0, "series": "t{room=\"a\"}", "value": 2.0, "room": "a" },
            ])
        );
        assert_eq!(table(Vec::new()).await, json!([]));
    }

    /// It decides whether the length is looked at more closely, so it can be too high but never too low.
    #[tokio::test]
    async fn the_estimate_is_never_too_low() {
        let longest = [
            (i64::MIN, -f64::MIN_POSITIVE),
            (i64::MAX, -1.234_567_890_123_456_7e-300),
        ];
        for key in [
            "t",
            r#"t{a="\"\"\"\"\\\\\\"}"#,
            "t{a=\"\u{1}\u{2}\u{3}\u{4}\u{5}\u{6}\"}",
        ] {
            for count in [0, 1, 50] {
                let points = longest.into_iter().cycle().take(count);
                let one = || answer(vec![series(key, points.clone()), series(key, [])]);
                for page in [Page::Answer(one()), one().into_table().await.unwrap()] {
                    let length = text(&page).await.len();
                    assert!(page.estimate() >= length, "{key} {count}: {length}");
                }
            }
        }
    }

    #[tokio::test]
    async fn an_answer_is_sent_whole_or_refused() {
        let name = "a".repeat(4000);
        let long = |points| {
            answer(vec![series(
                &format!("t{{room=\"{name}\"}}"),
                (0..points).map(|time| (time, 0.5)),
            )])
        };
        // In parts, and each arrives.
        let page = long(200).into_table().await.unwrap();
        let expected = text(&page).await;
        assert!(expected.len() > 1_600_000);
        let most = expected.len();
        assert!(received(page.send_within(most).await.unwrap()).await == expected);
        // As a table, the name is there twice in each row. As series, it is there twice in all.
        let table = long(200).into_table().await.unwrap();
        let refused = table.send_within(most - 1).await.unwrap_err();
        assert_eq!(
            (refused.status.as_u16(), &*refused.code),
            (422, "RESULT_LIMIT")
        );
        let series = Page::Answer(long(9000)).send_within(most - 1).await;
        let text = received(series.unwrap()).await;
        let sent: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(sent["series"][0]["points"].as_array().unwrap().len(), 9000);
    }

    #[tokio::test]
    async fn charts_beyond_the_limit_say_so() {
        let chart = |points| Shown {
            command: "QUERY t 0 9".to_owned(),
            found: Ok(vec![
                answer(vec![series("t", (0..points).map(|time| (time, 0.5)))]),
                answer(vec![series("u", [(1, 2.0)])]),
            ]),
        };
        let failed = Shown {
            command: "QUERY".to_owned(),
            found: Err("no".to_owned()),
        };
        let mut charts = vec![chart(20_000), failed, chart(20_000), chart(1)];
        limit_charts(&mut charts, 400_000).await;
        let sent: Value =
            serde_json::from_str(&received(Page::Charts(charts).send().await.unwrap()).await)
                .unwrap();
        assert_eq!(sent[0]["also"][0]["series"][0]["key"], "u");
        assert_eq!(sent[1], json!({ "command": "QUERY", "error": "no" }));
        assert!(sent[2]["error"].as_str().unwrap().contains("all charts"));
        assert_eq!(sent[2].get("answer"), None);
        assert_eq!(sent[3]["answer"]["series"][0]["points"], json!([[0, 0.5]]));
    }

    /// Whoever gets a part must see that it is one.
    #[tokio::test]
    async fn an_answer_without_its_end_is_an_error() {
        let (to, parts) = mpsc::channel(1);
        let body = body_of(parts);
        tokio::spawn(async move {
            let mut out = Out::Sent {
                part: Vec::new(),
                to,
                end: Instant::now() + Duration::from_millis(50),
            };
            let page = Page::Answer(answer(vec![series("t", (0..50_000).map(|i| (i, 0.5)))]));
            tokio::time::sleep(Duration::from_millis(60)).await;
            assert!(page.write(&mut out).await.is_err());
        });
        assert!(to_bytes(body, usize::MAX).await.is_err());
    }
}
