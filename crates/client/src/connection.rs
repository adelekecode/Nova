//! One connection to a server.

use std::{
    io::{self, ErrorKind},
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};

use crate::{Error, options::Password};

/// How much is read at once.
const READ_BYTES: usize = 16 * 1024;

/// Why not all requests have an answer. The connection can't be used after this.
#[derive(Debug)]
pub enum Interrupted {
    /// The server closed the connection before it looked at the next request.
    Unread,
    /// The connection was lost.
    Lost(io::Error),
    /// Nothing arrived or could be sent for too long.
    Timeout,
}

/// Why there is no connection.
pub enum NotOpened {
    /// It may work later.
    Failed(io::Error),
    /// The server needs a password, or another one. Trying the same again only uses up attempts.
    Refused(Error),
}

impl From<io::Error> for NotOpened {
    fn from(error: io::Error) -> Self {
        Self::Failed(error)
    }
}

pub struct Connection {
    stream: TcpStream,
    /// What has arrived, but doesn't belong to a complete answer yet.
    input: Vec<u8>,
}

impl Connection {
    /// Connects, logs in if there is a password, and makes sure that the server has a place for the connection.
    ///
    /// A server without one accepts the connection, says so, and closes it. Without this check, the first
    /// request could get lost that way, and nobody would know whether it was carried out.
    pub async fn open(address: &str, password: Option<&Password>) -> Result<Self, NotOpened> {
        let stream = TcpStream::connect(address).await?;
        // Requests are written in one piece, so waiting for more would only delay them.
        stream.set_nodelay(true)?;
        let mut connection = Self {
            stream,
            input: Vec::new(),
        };
        let (requests, expected): (_, &[_]) = match password {
            Some(password) => (
                format!("AUTH {}\nPING\n", password.reveal()),
                &["OK", "PONG"],
            ),
            None => ("PING\n".to_owned(), &["PONG"]),
        };
        let mut answers = Vec::new();
        let result = connection
            .exchange(&requests, expected.len(), Duration::MAX, &mut answers)
            .await;
        // Something else than Nova could send back what it was sent, and that must not end up in an error.
        answers
            .retain(|answer| password.is_none_or(|password| !answer.contains(password.reveal())));
        let refusal = answers.iter().find(|answer| answer.starts_with("ERR "));
        match (result, refusal) {
            (Ok(()), None) if answers == expected => Ok(connection),
            (_, Some(answer)) => Err(match Error::from_answer(answer) {
                Some(error @ Error::Refused { .. }) if is_about_login(&error) => {
                    NotOpened::Refused(error)
                }
                _ => io::Error::new(ErrorKind::ConnectionRefused, answer.clone()).into(),
            }),
            (Err(Interrupted::Lost(error)), None) => Err(error.into()),
            _ => Err(io::Error::new(
                ErrorKind::InvalidData,
                "the server does not speak Nova's protocol",
            )
            .into()),
        }
    }

    /// Whether another request can be sent.
    ///
    /// The server only sends something without being asked before it closes a connection, so anything
    /// that has arrived means that it can't.
    pub fn is_open(&self) -> bool {
        let read = self.stream.try_read(&mut [0]);
        self.input.is_empty() && matches!(read, Err(error) if error.kind() == ErrorKind::WouldBlock)
    }

    /// Sends some requests and adds the answer to each to `answers`, until it has `count`.
    ///
    /// Answers are read while requests are sent. Otherwise, both sides could wait for each other to read.
    pub async fn exchange(
        &mut self,
        requests: &str,
        count: usize,
        limit: Duration,
        answers: &mut Vec<String>,
    ) -> Result<(), Interrupted> {
        let (mut reader, mut writer) = self.stream.split();
        let mut unsent = requests.as_bytes();
        let mut failure = None;
        // How much of the input has no end of a line.
        let mut searched = 0;
        while answers.len() < count {
            self.input.reserve(READ_BYTES);
            let step = async {
                tokio::select! {
                    written = writer.write(unsent), if !unsent.is_empty() => Step::Sent(written),
                    read = reader.read_buf(&mut self.input) => Step::Received(read),
                }
            };
            match timeout(limit, step).await {
                Err(_) => return Err(Interrupted::Timeout),
                Ok(Step::Sent(Ok(written))) if written > 0 => unsent = &unsent[written..],
                Ok(Step::Sent(result)) => {
                    // The server may have said why it closed the connection, so go on reading.
                    failure = Some(result.err().unwrap_or_else(|| ErrorKind::WriteZero.into()));
                    unsent = &[];
                }
                Ok(Step::Received(Ok(read))) if read > 0 => {
                    while answers.len() < count
                        && let Some(end) = find_end(&self.input, searched)
                    {
                        let line: Vec<_> = self.input.drain(..=end).collect();
                        searched = 0;
                        let answer = String::from_utf8(line).map_err(|_| {
                            Interrupted::Lost(io::Error::from(ErrorKind::InvalidData))
                        })?;
                        if answer.starts_with("ERR IDLE_TIMEOUT ") {
                            return Err(Interrupted::Unread);
                        }
                        answers.push(answer.trim_ascii_end().to_owned());
                    }
                    searched = self.input.len();
                }
                Ok(Step::Received(result)) => {
                    let error = failure.or_else(|| result.err());
                    let error = error.unwrap_or_else(|| ErrorKind::UnexpectedEof.into());
                    return Err(Interrupted::Lost(error));
                }
            }
        }
        // After a long answer, the memory isn't needed while the connection waits for its next use.
        self.input.shrink_to(READ_BYTES);
        Ok(())
    }
}

fn is_about_login(error: &Error) -> bool {
    const CODES: [&str; 4] = [
        "NOAUTH",
        "WRONGPASS",
        "TOO_MANY_ATTEMPTS",
        "NO_PASSWORD_SET",
    ];
    matches!(error, Error::Refused { code, .. } if CODES.contains(&code.as_str()))
}

enum Step {
    Sent(io::Result<usize>),
    Received(io::Result<usize>),
}

fn find_end(input: &[u8], start: usize) -> Option<usize> {
    let end = input[start..].iter().position(|&byte| byte == b'\n')?;
    Some(start + end)
}
