//! Requests that this program writes itself, so that a client can keep many of them in flight, and send commands
//! that the client library doesn't have.
//!
//! The client library also costs some time for each request. Without it, more of what is measured is the server.

use std::{collections::VecDeque, fmt::Write as _, time::Instant};

use anyhow::{Context, bail, ensure};
use clap::ValueEnum;
use nova_client::{Point, SeriesKey};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{
        AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadHalf,
        WriteHalf,
    },
    net::TcpStream,
};

use crate::client::Server;

/// What every request does.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Command {
    /// Writes points with `WRITE`, or with `BATCH` if there are several.
    #[default]
    Write,
    /// Writes a point with `TS.ADD`, as clients of Redis do.
    TsAdd,
    /// Only asks for an answer, which shows what a request costs without any data.
    Ping,
    /// Reads the newest point of a series, with `QUERY ... LAST 1`.
    Latest,
    /// Reads all 10,000 points of a series, with `RANGE`.
    Range,
    /// Reads all 10,000 points of a series with `TS.RANGE`, as clients of Redis do.
    TsRange,
    /// Reads 10,000 points of 10 series with `TS.MRANGE` and a `FILTER` on a label, as clients of Redis do.
    TsMrange,
    /// Opens a new connection, logs in if there is a password, and sends `PING`. This shows what a handshake costs.
    Connect,
}

impl Command {
    /// Whether the client library can send it, one request at a time.
    pub const fn has_client(self) -> bool {
        matches!(self, Self::Write)
    }

    /// Whether it speaks the protocol of Redis.
    const fn is_resp(self) -> bool {
        matches!(self, Self::TsAdd | Self::TsRange | Self::TsMrange)
    }
}

/// How many points each request of `range`, `ts-range`, and `ts-mrange` reads.
pub const RANGE_POINTS: usize = 10_000;

/// How many series `ts-mrange` reads at once.
pub const MRANGE_SERIES: usize = 10;

/// The label that only the series of `ts-mrange` have.
pub const MRANGE_LABEL: (&str, &str) = ("nova_bench", "mrange");

/// A connection, encrypted or not.
trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}

impl<S: AsyncRead + AsyncWrite + Send + Unpin> Stream for S {}

/// A connection that sends requests as they are written here.
pub struct Connection {
    reader: BufReader<ReadHalf<Box<dyn Stream>>>,
    writer: WriteHalf<Box<dyn Stream>>,
    command: Command,
    /// The requests that are sent next.
    requests: String,
    /// What the answer to each of them has to be.
    expected: VecDeque<Answer>,
    /// The line that is read. With the protocol of Redis, what has arrived and isn't read yet.
    answer: Vec<u8>,
}

/// What was read of an answer.
#[derive(Debug, Default, Eq, PartialEq)]
struct Skimmed {
    /// Its first line, without the line break. With Nova's own protocol, that is the whole answer.
    first: String,
    /// The whole numbers in it, such as the timestamps of points. Only the protocol of Redis has them.
    integers: usize,
    /// The errors in it, at any depth. Only the protocol of Redis has them.
    errors: usize,
}

/// What an answer has to be.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Answer {
    /// To a login, which isn't counted as a request.
    LoggedIn,
    /// To a request of the command.
    To(Command),
    /// To a write, in Nova's own protocol.
    Written,
    /// To a `TS.MADD` of so many points.
    AddedMany(usize),
}

impl Connection {
    /// Connects, encrypts the connection if the server is described so, and logs in if it needs a password.
    pub async fn open(server: &Server, command: Command) -> anyhow::Result<Self> {
        let stream = TcpStream::connect(server.address).await?;
        // Requests are written in one piece, so waiting for more would only delay them.
        stream.set_nodelay(true)?;
        if command == Command::Connect {
            // Otherwise, each closed connection keeps its port for a while, and there soon is none left.
            stream.set_zero_linger()?;
        }
        let stream: Box<dyn Stream> = match &server.encryption {
            Some(encryption) => {
                let address = server.address.to_string();
                Box::new(encryption.connect(&address, stream).await?)
            }
            None => Box::new(stream),
        };
        let (reader, writer) = tokio::io::split(stream);
        let mut connection = Self {
            reader: BufReader::new(reader),
            writer,
            command,
            requests: String::new(),
            expected: VecDeque::new(),
            answer: Vec::new(),
        };
        if let Some(password) = &server.password {
            connection.push(&["AUTH", "default", password.reveal()], Answer::LoggedIn);
            connection.send(|_| {}).await.context("failed to log in")?;
        }
        Ok(connection)
    }

    /// Adds a request that writes points. Several are written with one request. With `TS.ADD`, there must be one.
    /// The other commands of Redis write with `TS.MADD`.
    pub fn push_write(&mut self, points: &[(&SeriesKey, Point)]) {
        let mut words = Vec::with_capacity(1 + 3 * points.len());
        words.push(match (self.command, points.len()) {
            (Command::TsAdd, _) => "TS.ADD".to_owned(),
            (command, _) if command.is_resp() => "TS.MADD".to_owned(),
            (_, 1) => "WRITE".to_owned(),
            _ => "BATCH".to_owned(),
        });
        for (series, point) in points {
            words.push(series.to_string());
            words.push(point.timestamp.to_string());
            words.push(point.value.to_string());
        }
        let words: Vec<_> = words.iter().map(String::as_str).collect();
        let expected = match self.command {
            Command::TsAdd => Answer::To(Command::TsAdd),
            command if command.is_resp() => Answer::AddedMany(points.len()),
            _ => Answer::Written,
        };
        self.push(&words, expected);
    }

    /// Adds a request that reads the newest point of a series.
    pub fn push_latest(&mut self, series: &SeriesKey) {
        let series = series.to_string();
        let end = i64::MAX.to_string();
        self.push(
            &["QUERY", &series, "0", &end, "LAST", "1"],
            Answer::To(Command::Latest),
        );
    }

    /// Adds a request that reads all points of a series.
    pub fn push_range(&mut self, series: &SeriesKey) {
        let series = series.to_string();
        let end = i64::MAX.to_string();
        let (command, expected) = match self.command {
            Command::TsRange => ("TS.RANGE", Answer::To(Command::TsRange)),
            _ => ("RANGE", Answer::To(Command::Range)),
        };
        self.push(&[command, &series, "0", &end], expected);
    }

    /// Adds a request that reads the points of all series of `ts-mrange`.
    pub fn push_mrange(&mut self) {
        let (name, value) = MRANGE_LABEL;
        let filter = format!("{name}={value}");
        self.push(
            &["TS.MRANGE", "-", "+", "FILTER", &filter],
            Answer::To(Command::TsMrange),
        );
    }

    /// Adds a request that only asks for an answer.
    pub fn push_ping(&mut self) {
        self.push(&["PING"], Answer::To(self.command));
    }

    fn push(&mut self, words: &[&str], expected: Answer) {
        encode(words, self.command.is_resp(), &mut self.requests);
        self.expected.push_back(expected);
    }

    /// Sends the requests that were added, and calls `answered` with the time at which the answer to each arrived.
    /// Fails if one isn't what it should be.
    pub async fn send(&mut self, mut answered: impl FnMut(Instant)) -> anyhow::Result<()> {
        self.writer.write_all(self.requests.as_bytes()).await?;
        self.requests.clear();
        while let Some(expected) = self.expected.pop_front() {
            let answer = if self.command.is_resp() {
                self.skim_resp().await?
            } else {
                Skimmed {
                    first: self.read_line().await?,
                    ..Skimmed::default()
                }
            };
            let received = Instant::now();
            if !is_expected(expected, &answer) {
                let start: String = answer.first.chars().take(200).collect();
                bail!("unexpected answer: {start}");
            }
            if expected != Answer::LoggedIn {
                answered(received);
            }
        }
        Ok(())
    }

    /// Sends one request in Nova's own protocol, and returns its answer as it is, also if the request was refused.
    pub async fn ask(&mut self, words: &[&str]) -> anyhow::Result<String> {
        ensure!(
            self.expected.is_empty(),
            "other requests wait for their answers"
        );
        encode(words, false, &mut self.requests);
        self.writer.write_all(self.requests.as_bytes()).await?;
        self.requests.clear();
        self.read_line().await
    }

    /// Reads a line, and returns it without the line break.
    async fn read_line(&mut self) -> anyhow::Result<String> {
        self.answer.clear();
        let read = self.reader.read_until(b'\n', &mut self.answer).await?;
        ensure!(read > 0, "the server closed the connection");
        Ok(String::from_utf8_lossy(&self.answer).trim_end().to_owned())
    }

    /// Reads a whole answer in the protocol of Redis, and counts what is in it. A large answer has tens of thousands
    /// of lines, so they are looked at where they arrived, without a string for each.
    async fn skim_resp(&mut self) -> anyhow::Result<Skimmed> {
        loop {
            if let Some((skimmed, length)) = skim(&self.answer)? {
                self.answer.drain(..length);
                return Ok(skimmed);
            }
            self.answer.reserve(64 * 1024);
            let read = self.reader.read_buf(&mut self.answer).await?;
            ensure!(read > 0, "the server closed the connection");
        }
    }
}

/// Counts what is in the answer of Redis at the start of `input`, and returns how long it is. Returns `None` if it
/// hasn't all arrived yet.
fn skim(input: &[u8]) -> anyhow::Result<Option<(Skimmed, usize)>> {
    let mut skimmed = Skimmed::default();
    let mut position = 0;
    // The replies still to read. Lists and maps add those in them.
    let mut left = 1_usize;
    while left > 0 {
        left -= 1;
        let Some(end) = input[position..].iter().position(|&byte| byte == b'\n') else {
            return Ok(None);
        };
        let line = input[position..position + end].trim_ascii_end();
        position += end + 1;
        if skimmed.first.is_empty() {
            skimmed.first = String::from_utf8_lossy(line).into_owned();
        }
        let (&kind, rest) = line.split_first().context("an empty line is no answer")?;
        let number = || {
            let number = std::str::from_utf8(rest)
                .ok()
                .and_then(|text| text.parse::<i64>().ok());
            number.with_context(|| format!("not a length: {}", String::from_utf8_lossy(line)))
        };
        match kind {
            // A list of -1 is missing.
            b'*' | b'~' | b'>' => left += usize::try_from(number()?).unwrap_or(0),
            b'%' => left += 2 * usize::try_from(number()?).unwrap_or(0),
            b'$' | b'=' | b'!' => {
                if let Ok(length) = usize::try_from(number()?) {
                    position += length + 2;
                    if position > input.len() {
                        return Ok(None);
                    }
                }
                if kind == b'!' {
                    skimmed.errors += 1;
                }
            }
            b':' => skimmed.integers += 1,
            b'-' => skimmed.errors += 1,
            b'+' | b',' | b'_' | b'#' | b'(' => {}
            _ => bail!("not an answer of Redis: {}", String::from_utf8_lossy(line)),
        }
    }
    Ok(Some((skimmed, position)))
}

/// Adds a request to `requests`, as a line, or in the protocol of Redis.
fn encode(words: &[&str], is_resp: bool, requests: &mut String) {
    if is_resp {
        // Writing to a string cannot fail.
        let _ = write!(requests, "*{}\r\n", words.len());
        for word in words {
            let _ = write!(requests, "${}\r\n{word}\r\n", word.len());
        }
    } else {
        requests.push_str(&words.join(" "));
        requests.push('\n');
    }
}

/// Whether an answer says that a request was carried out. Of an answer with points, only their number is checked,
/// since the server checks the points that it holds at the end.
fn is_expected(expected: Answer, skimmed: &Skimmed) -> bool {
    let answer = skimmed.first.as_str();
    if skimmed.errors > 0 {
        return false;
    }
    match expected {
        Answer::LoggedIn => answer == "OK" || answer == "+OK",
        Answer::Written | Answer::To(Command::Write) => answer == "OK",
        // The timestamp of the point.
        Answer::To(Command::TsAdd) => answer.starts_with(':'),
        Answer::To(Command::Ping | Command::Connect) => answer == "PONG",
        Answer::To(Command::Range) => answer
            .strip_prefix("POINTS ")
            .and_then(|rest| rest.split(' ').next())
            .is_some_and(|count| count == RANGE_POINTS.to_string()),
        Answer::To(Command::Latest) => answer.starts_with("SERIES 1 "),
        Answer::AddedMany(points) => skimmed.integers == points,
        // Each point has its timestamp as a whole number.
        Answer::To(Command::TsRange) => skimmed.integers == RANGE_POINTS,
        Answer::To(Command::TsMrange) => {
            answer == format!("*{MRANGE_SERIES}") && skimmed.integers == RANGE_POINTS
        }
    }
}

#[cfg(test)]
mod tests {
    use nova_client::Point;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };

    use super::{Answer, Command, Connection, Skimmed, encode, is_expected};
    use crate::client::Server;

    /// Answers each line with `answer`, and returns what it received once the connection ends.
    async fn server(answer: &'static str) -> (Server, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let received = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut reader = BufReader::new(reader);
            let mut received = String::new();
            let mut line = String::new();
            while reader.read_line(&mut line).await.unwrap() > 0 {
                received.push_str(&line);
                line.clear();
                writer.write_all(answer.as_bytes()).await.unwrap();
            }
            received
        });
        let server = Server {
            address,
            password: None,
            encryption: None,
        };
        (server, received)
    }

    #[tokio::test]
    async fn requests_in_flight_are_sent_together_and_answered_in_order() {
        let (server, received) = server("OK\n").await;
        let mut connection = Connection::open(&server, Command::Write).await.unwrap();
        let cpu = "cpu".parse().unwrap();
        let mem = "mem{host=\"a\"}".parse().unwrap();
        connection.push_write(&[(&cpu, Point::new(1, 2.5))]);
        connection.push_write(&[(&cpu, Point::new(2, 3.0)), (&mem, Point::new(2, 4.0))]);
        let mut answers = 0;
        connection.send(|_| answers += 1).await.unwrap();
        assert_eq!(answers, 2);
        drop(connection);
        assert_eq!(
            received.await.unwrap(),
            "WRITE cpu 1 2.5\nBATCH cpu 2 3 mem{host=\"a\"} 2 4\n"
        );
    }

    #[tokio::test]
    async fn a_refusal_is_an_error() {
        let (server, _received) = server("ERR INVALID_METRIC invalid metric name\n").await;
        let mut connection = Connection::open(&server, Command::Ping).await.unwrap();
        connection.push_ping();
        let error = connection.send(|_| {}).await.unwrap_err().to_string();
        assert_eq!(
            error,
            "unexpected answer: ERR INVALID_METRIC invalid metric name"
        );
    }

    #[test]
    fn requests_of_redis_clients_are_arrays_of_words() {
        let mut requests = String::new();
        encode(&["TS.ADD", "cpu", "1", "2.5"], true, &mut requests);
        assert_eq!(
            requests,
            "*4\r\n$6\r\nTS.ADD\r\n$3\r\ncpu\r\n$1\r\n1\r\n$3\r\n2.5\r\n"
        );
        let line = |first: &str| Skimmed {
            first: first.to_owned(),
            ..Skimmed::default()
        };
        assert!(is_expected(Answer::To(Command::TsAdd), &line(":1")));
        assert!(!is_expected(Answer::To(Command::TsAdd), &line("-ERR no")));
        assert!(is_expected(
            Answer::To(Command::Latest),
            &line("SERIES 1 cpu 1 1 2.5")
        ));
        assert!(!is_expected(Answer::To(Command::Latest), &line("SERIES 0")));
        assert!(is_expected(Answer::LoggedIn, &line("+OK")));
    }

    /// Answers each request of Redis with `answer`, once all its lines have arrived.
    async fn redis_server(answer: &'static str) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let words: usize = line.strip_prefix('*').unwrap().parse().unwrap();
                for _ in 0..2 * words {
                    lines.next_line().await.unwrap();
                }
                writer.write_all(answer.as_bytes()).await.unwrap();
            }
        });
        Server {
            address,
            password: None,
            encryption: None,
        }
    }

    /// Lists, maps, and bulk strings with line breaks in them are read whole, so that the next answer is found.
    #[tokio::test]
    async fn answers_of_redis_are_read_whole() {
        let answer = "%2\r\n$4\r\na\r\nb\r\n*2\r\n*0\r\n*-1\r\n$-1\r\n*2\r\n:1\r\n,2.5\r\n";
        let mut connection = Connection::open(&redis_server(answer).await, Command::TsAdd)
            .await
            .unwrap();
        // Two answers, each read whole.
        connection.push_ping();
        connection.push_ping();
        let requests = std::mem::take(&mut connection.requests);
        connection
            .writer
            .write_all(requests.as_bytes())
            .await
            .unwrap();
        for _ in 0..2 {
            let skimmed = connection.skim_resp().await.unwrap();
            let expected = Skimmed {
                first: "%2".to_owned(),
                integers: 1,
                errors: 0,
            };
            assert_eq!(skimmed, expected);
        }
        let error = "*2\r\n:1\r\n-ERR no\r\n";
        let mut connection = Connection::open(&redis_server(error).await, Command::TsRange)
            .await
            .unwrap();
        connection.push_mrange();
        let error = connection.send(|_| {}).await.unwrap_err().to_string();
        assert_eq!(error, "unexpected answer: *2");
    }
}
