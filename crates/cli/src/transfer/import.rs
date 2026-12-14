//! Reading points from a file and writing them to the server.
//!
//! The server confirms a batch when it is on the disk, and writes that arrive together share that. So
//! several batches are on their way at once, over a connection each.

use std::{
    fmt,
    fs::File,
    io::{self, BufRead, BufReader, Read as _},
    ops::RangeInclusive,
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use tokio::task::JoinSet;

use super::{
    Content, Row, STANDARD,
    batch::{Batch, BatchBuilder, InFlight},
    csv::Columns,
    influx, jsonl,
    progress::Progress,
};
use crate::{
    connection::{Client, SendError, connection_hint},
    output::{is_refused, without_controls},
    times::now,
};

const MAX_CONNECTIONS: usize = 16;
/// No valid line is longer, so this only keeps other files from filling the memory.
const MAX_LINE_BYTES: u64 = 1024 * 1024;

/// What an import did.
#[derive(Debug)]
pub struct Imported {
    pub points: u64,
    /// Fields with text in the format of `InfluxDB`.
    pub skipped_fields: u64,
    duration: Duration,
}

impl fmt::Display for Imported {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let seconds = self.duration.as_secs_f64();
        write!(
            formatter,
            "{} points imported in {seconds:.1} s",
            self.points
        )?;
        if self.skipped_fields > 0 {
            write!(
                formatter,
                ". {} fields with text were left out, since Nova stores only numbers",
                self.skipped_fields
            )?;
        }
        Ok(())
    }
}

/// Imports a file, up to the first line that is wrong or that the server refuses.
pub async fn import(address: &str, file: &str, content: Content) -> anyhow::Result<Imported> {
    let input: Box<dyn BufRead> = if file == STANDARD {
        Box::new(io::stdin().lock())
    } else {
        let opened = File::open(file).with_context(|| format!("could not open {file}"))?;
        Box::new(BufReader::with_capacity(64 * 1024, opened))
    };
    let started = Instant::now();
    let mut lines = Lines::new(input);
    let mut parser = Parser::new(content);
    let mut sender = Sender::new(address);

    let result = send_all(&mut lines, &mut parser, &mut sender).await;
    // Whatever happened, what was sent already counts.
    let finished = sender.finish().await;
    let points = sender.points;
    // Batches arrive in any order, so the problem that was noticed last can be the first in the file.
    let problem = match (result.err(), finished.err()) {
        (Some(first), Some(second)) => Some(if first.line() <= second.line() {
            first
        } else {
            second
        }),
        (first, second) => first.or(second),
    };
    if let Some(problem) = problem {
        return Err(anyhow::Error::new(problem).context(format!(
            "the import of {file} stopped, and {points} of its points are stored. Importing it again \
             is safe: points that are stored already are replaced with themselves"
        )));
    }
    Ok(Imported {
        points,
        skipped_fields: parser.skipped_fields,
        duration: started.elapsed(),
    })
}

async fn send_all(
    lines: &mut Lines,
    parser: &mut Parser,
    sender: &mut Sender<'_>,
) -> Result<(), Problem> {
    let mut batches = BatchBuilder::new();
    let mut rows = Vec::new();
    let mut progress = Progress::new();
    let result = loop {
        let (number, line) = match lines.next() {
            Ok(Some(next)) => next,
            Ok(None) => break parser.finish().map_err(|error| Problem::Line(1, error)),
            Err(problem) => break Err(problem),
        };
        rows.clear();
        if let Err(error) = parser.read(line, &mut rows) {
            break Err(Problem::Line(number, error));
        }
        for row in &rows {
            match batches.push(row, number) {
                Ok(None) => {}
                Ok(Some(batch)) => sender.send(batch).await?,
                Err(_) => {
                    let error = "the name and labels of the series are too long for a request";
                    sender.send_rest(&mut batches).await?;
                    return Err(Problem::Line(number, error.to_owned()));
                }
            }
        }
        progress.show(sender.points);
    };
    // Every line before a wrong one is imported.
    sender.send_rest(&mut batches).await?;
    result
}

/// Why an import stopped.
#[derive(Debug, thiserror::Error)]
enum Problem {
    #[error("line {0}: {1}")]
    Line(u64, String),
    #[error("line {0}")]
    Read(u64, #[source] io::Error),
    #[error("lines {first} to {last}: the server answered {answer}", first = .0.start(), last = .0.end(), answer = without_controls(.1))]
    Refused(RangeInclusive<u64>, String),
    #[error("lines {first} to {last}", first = .0.start(), last = .0.end())]
    Lost(RangeInclusive<u64>, #[source] SendError),
    #[error("{0}")]
    NoConnection(String),
}

impl Problem {
    /// The first line that is affected.
    fn line(&self) -> u64 {
        match self {
            Self::Line(line, _) | Self::Read(line, _) => *line,
            Self::Refused(lines, _) | Self::Lost(lines, _) => *lines.start(),
            Self::NoConnection(_) => 0,
        }
    }
}

/// Reads lines with a limited length, and counts them.
struct Lines {
    input: Box<dyn BufRead>,
    buffer: Vec<u8>,
    number: u64,
}

impl Lines {
    fn new(input: Box<dyn BufRead>) -> Self {
        Self {
            input,
            buffer: Vec::new(),
            number: 0,
        }
    }

    /// Returns the next line and its number, without its line break.
    fn next(&mut self) -> Result<Option<(u64, &str)>, Problem> {
        self.buffer.clear();
        self.number += 1;
        let number = self.number;
        let mut limited = self.input.by_ref().take(MAX_LINE_BYTES);
        limited
            .read_until(b'\n', &mut self.buffer)
            .map_err(|error| Problem::Read(number, error))?;
        if self.buffer.is_empty() {
            return Ok(None);
        }
        if self.buffer.ends_with(b"\n") {
            self.buffer.pop();
            if self.buffer.ends_with(b"\r") {
                self.buffer.pop();
            }
        } else if self.buffer.len() as u64 == MAX_LINE_BYTES {
            let error = format!("it is longer than {MAX_LINE_BYTES} bytes");
            return Err(Problem::Line(number, error));
        }
        match str::from_utf8(&self.buffer) {
            Ok(line) => Ok(Some((number, line))),
            Err(_) => Err(Problem::Line(number, "it is not valid UTF-8".to_owned())),
        }
    }
}

struct Parser {
    content: Content,
    /// The columns of a CSV file, after its first line.
    columns: Option<Columns>,
    skipped_fields: u64,
    /// The time for points without one.
    now: i64,
}

impl Parser {
    fn new(content: Content) -> Self {
        Self {
            content,
            columns: None,
            skipped_fields: 0,
            now: now(),
        }
    }

    fn read(&mut self, line: &str, rows: &mut Vec<Row>) -> Result<(), String> {
        match &self.content {
            Content::Csv { series } => match &self.columns {
                None => self.columns = Some(Columns::parse(line, series.as_ref())?),
                Some(_) if line.is_empty() => {}
                Some(columns) => rows.push(columns.row(line)?),
            },
            Content::JsonLines if line.trim().is_empty() => {}
            Content::JsonLines => rows.push(jsonl::read(line)?),
            Content::Influx(precision) => {
                self.skipped_fields += influx::read(line, *precision, self.now, rows)?;
            }
        }
        Ok(())
    }

    fn finish(&self) -> Result<(), String> {
        if matches!(self.content, Content::Csv { .. }) && self.columns.is_none() {
            return Err("the file is empty, without names of columns".to_owned());
        }
        Ok(())
    }
}

/// Sends batches over several connections.
struct Sender<'a> {
    address: &'a str,
    idle: Vec<Client>,
    tasks: JoinSet<Sent>,
    in_flight: InFlight,
    /// How many connections there are.
    connections: usize,
    /// How many there can be. This is lowered if the server doesn't accept more.
    max_connections: usize,
    /// How many points were stored.
    points: u64,
}

struct Sent {
    client: Client,
    points: u64,
    lines: RangeInclusive<u64>,
    hashes: Vec<u64>,
    result: Result<String, SendError>,
}

impl<'a> Sender<'a> {
    fn new(address: &'a str) -> Self {
        Self {
            address,
            idle: Vec::new(),
            tasks: JoinSet::new(),
            in_flight: InFlight::default(),
            connections: 0,
            max_connections: MAX_CONNECTIONS,
            points: 0,
        }
    }

    /// Sends a batch without waiting until it is stored.
    async fn send(&mut self, batch: Batch) -> Result<(), Problem> {
        while let Some(sent) = self.tasks.try_join_next() {
            self.complete(sent.expect("sending never panics"))?;
        }
        while self.in_flight.conflicts(&batch) {
            self.wait().await?;
        }
        let mut client = self.client().await?;
        self.in_flight.insert(&batch);
        self.tasks.spawn(async move {
            let result = client.send(&batch.command).await;
            Sent {
                client,
                points: batch.points,
                lines: batch.lines,
                hashes: batch.hashes,
                result,
            }
        });
        Ok(())
    }

    async fn send_rest(&mut self, batches: &mut BatchBuilder) -> Result<(), Problem> {
        match batches.take() {
            Some(batch) => self.send(batch).await,
            None => Ok(()),
        }
    }

    /// Waits for every batch that was sent, and returns the first problem in the file.
    async fn finish(&mut self) -> Result<(), Problem> {
        let mut first: Option<Problem> = None;
        while !self.tasks.is_empty() {
            if let Err(problem) = self.wait().await
                && first
                    .as_ref()
                    .is_none_or(|first| problem.line() < first.line())
            {
                first = Some(problem);
            }
        }
        first.map_or(Ok(()), Err)
    }

    async fn client(&mut self) -> Result<Client, Problem> {
        loop {
            if let Some(client) = self.idle.pop() {
                return Ok(client);
            }
            if self.connections < self.max_connections {
                match self.connect().await {
                    Ok(client) => {
                        self.connections += 1;
                        return Ok(client);
                    }
                    // The server can have a lower limit. Go on with the connections there are.
                    Err(_) if self.connections > 0 => self.max_connections = self.connections,
                    Err(error) => return Err(Problem::NoConnection(format!("{error:#}"))),
                }
            }
            self.wait().await?;
        }
    }

    async fn connect(&self) -> anyhow::Result<Client> {
        let mut client = Client::connect(self.address)
            .await
            .with_context(|| connection_hint(self.address))?;
        // A server with too many connections only says so after accepting one.
        let answer = client.send("PING").await?;
        if is_refused(&answer) {
            bail!("the server answered {}", without_controls(&answer));
        }
        Ok(client)
    }

    /// Waits until one batch is done. There must be one.
    async fn wait(&mut self) -> Result<(), Problem> {
        let sent = self.tasks.join_next().await.expect("a batch was sent");
        self.complete(sent.expect("sending never panics"))
    }

    fn complete(&mut self, sent: Sent) -> Result<(), Problem> {
        self.in_flight.remove(&sent.hashes);
        self.idle.push(sent.client);
        match sent.result {
            Ok(answer) if is_refused(&answer) => Err(Problem::Refused(sent.lines, answer)),
            Ok(_) => {
                self.points += sent.points;
                Ok(())
            }
            Err(error) => Err(Problem::Lost(sent.lines, error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, repeat};

    use super::{Content, Lines, MAX_LINE_BYTES, Parser};

    fn all_lines(text: &[u8]) -> Result<Vec<String>, String> {
        let mut lines = Lines::new(Box::new(Cursor::new(text.to_vec())));
        let mut all = Vec::new();
        while let Some((number, line)) = lines.next().map_err(|problem| problem.to_string())? {
            all.push(format!("{number} {line}"));
        }
        Ok(all)
    }

    #[test]
    fn lines_are_counted() {
        assert_eq!(all_lines(b"").unwrap(), Vec::<String>::new());
        assert_eq!(all_lines(b"a\r\n\nb").unwrap(), ["1 a", "2 ", "3 b"]);
        assert_eq!(
            all_lines(b"a\n\xff\n").unwrap_err(),
            "line 2: it is not valid UTF-8"
        );
    }

    #[test]
    fn a_file_without_line_breaks_does_not_fill_the_memory() {
        let mut lines = Lines::new(Box::new(std::io::BufReader::new(repeat(b'x'))));
        let error = lines.next().unwrap_err().to_string();
        assert!(error.contains("longer than"), "{error}");
        assert!(lines.buffer.len() as u64 <= MAX_LINE_BYTES);
    }

    #[test]
    fn empty_lines_are_left_out() {
        for (content, text, points) in [
            (
                Content::Csv { series: None },
                "series,timestamp,value\n\ncpu,1,2\n\n",
                1,
            ),
            (
                Content::JsonLines,
                "\n \n{\"metric\":\"cpu\",\"timestamp\":1,\"value\":2}\n",
                1,
            ),
        ] {
            let mut parser = Parser::new(content);
            let mut rows = Vec::new();
            for line in text.lines() {
                parser.read(line, &mut rows).unwrap();
            }
            parser.finish().unwrap();
            assert_eq!(rows.len(), points);
        }
        assert!(Parser::new(Content::Csv { series: None }).finish().is_err());
    }
}
