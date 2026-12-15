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
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadHalf, WriteHalf},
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
        matches!(self, Self::TsAdd)
    }
}

/// How many points each series has that `range` reads.
pub const RANGE_POINTS: usize = 10_000;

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
    answer: Vec<u8>,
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
    pub fn push_write(&mut self, points: &[(&SeriesKey, Point)]) {
        let mut words = Vec::with_capacity(1 + 3 * points.len());
        words.push(match (self.command, points.len()) {
            (Command::TsAdd, _) => "TS.ADD".to_owned(),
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
        self.push(&["RANGE", &series, "0", &end], Answer::To(Command::Range));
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
            self.answer.clear();
            let read = self.reader.read_until(b'\n', &mut self.answer).await?;
            ensure!(read > 0, "the server closed the connection");
            let received = Instant::now();
            let answer = String::from_utf8_lossy(&self.answer);
            let answer = answer.trim_end();
            if !is_expected(expected, answer) {
                let start: String = answer.chars().take(200).collect();
                bail!("unexpected answer: {start}");
            }
            if expected != Answer::LoggedIn {
                answered(received);
            }
        }
        Ok(())
    }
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

/// Whether an answer says that a request was carried out. The answer of a query isn't checked further, since the
/// server checks the points that it holds at the end.
fn is_expected(expected: Answer, answer: &str) -> bool {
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
    }
}

#[cfg(test)]
mod tests {
    use nova_client::Point;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };

    use super::{Answer, Command, Connection, encode, is_expected};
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
        assert!(is_expected(Answer::To(Command::TsAdd), ":1"));
        assert!(!is_expected(Answer::To(Command::TsAdd), "-ERR no"));
        assert!(is_expected(
            Answer::To(Command::Latest),
            "SERIES 1 cpu 1 1 2.5"
        ));
        assert!(!is_expected(Answer::To(Command::Latest), "SERIES 0"));
        assert!(is_expected(Answer::LoggedIn, "+OK"));
    }
}
