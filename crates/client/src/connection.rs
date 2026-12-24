//! One connection to a server.

use std::{
    io::{self, ErrorKind},
    time::Duration,
};

use nova_protocol::{Hello, NEWEST_PROTOCOL};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};

use crate::{Error, options::Options};

/// How much is read at once.
const READ_BYTES: usize = 16 * 1024;

/// How servers from before `HELLO` answer it. They speak version 1 of the protocol.
pub const UNKNOWN_COMMAND: &str = "ERR UNKNOWN_COMMAND ";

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

/// A connection that the server switched to another protocol after one request, as replication does.
pub struct Switched {
    /// The server's answer to that request, without the end of the line.
    pub answer: String,
    /// Reads what the server sends from now on.
    pub reader: Box<dyn AsyncRead + Send + Unpin>,
    /// Writes to the server.
    pub writer: Box<dyn AsyncWrite + Send + Unpin>,
    /// What arrived after the answer, which comes before anything that `reader` reads.
    pub input: Vec<u8>,
}

/// The bytes to and from a server.
enum Stream {
    Plain(TcpStream),
    #[cfg(feature = "tls")]
    Encrypted(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl Stream {
    async fn open(options: &Options) -> io::Result<Self> {
        let stream = TcpStream::connect(&options.address).await?;
        // Requests are written in one piece, so waiting for more would only delay them.
        stream.set_nodelay(true)?;
        #[cfg(feature = "tls")]
        if let Some(encryption) = &options.encryption {
            let stream = encryption.connect(&options.address, stream).await?;
            return Ok(Self::Encrypted(Box::new(stream)));
        }
        Ok(Self::Plain(stream))
    }

    /// Whether the server has neither sent anything nor closed the connection.
    fn is_silent(&mut self) -> bool {
        match self {
            Self::Plain(stream) => {
                let read = stream.try_read(&mut [0]);
                matches!(read, Err(error) if error.kind() == ErrorKind::WouldBlock)
            }
            // This also reads what only the encryption needs, which isn't an answer.
            #[cfg(feature = "tls")]
            Self::Encrypted(stream) => {
                use std::{
                    pin::Pin,
                    task::{Context, Waker},
                };
                use tokio::io::{AsyncRead, ReadBuf};

                let mut context = Context::from_waker(Waker::noop());
                let mut byte = [0];
                let read = Pin::new(stream).poll_read(&mut context, &mut ReadBuf::new(&mut byte));
                read.is_pending()
            }
        }
    }
}

pub struct Connection {
    stream: Stream,
    /// What the server said that it can do, or `None` if it doesn't know `HELLO`.
    pub hello: Option<Hello>,
    /// What has arrived, but doesn't belong to a complete answer yet.
    input: Vec<u8>,
}

impl Connection {
    /// Connects, logs in if there is a password, makes sure that the server has a place for the connection, and asks
    /// what it can do.
    ///
    /// A server without one accepts the connection, says so, and closes it. Without this check, the first
    /// request could get lost that way, and nobody would know whether it was carried out.
    pub async fn open(options: &Options) -> Result<Self, NotOpened> {
        let (user, password) = (options.user.as_deref(), options.password.as_ref());
        let mut connection = Self {
            stream: Stream::open(options).await?,
            hello: None,
            input: Vec::new(),
        };
        let (requests, expected): (_, &[_]) = match password {
            Some(password) => {
                let user = user.unwrap_or("default");
                let requests = format!("AUTH {user} {}\n", password.reveal());
                (requests, &["OK", "PONG"])
            }
            None => (String::new(), &["PONG"]),
        };
        let requests = format!("{requests}PING\nHELLO {NEWEST_PROTOCOL}\n");
        let mut answers = Vec::new();
        let result = connection
            .exchange(&requests, expected.len() + 1, Duration::MAX, &mut answers)
            .await;
        // Only here, because a server without a place says so in the first line.
        if let Some(first) = answers.first_mut() {
            nova_protocol::read_first_line(first);
        }
        // Something else than Nova could send back what it was sent, and that must not end up in an error.
        answers
            .retain(|answer| password.is_none_or(|password| !answer.contains(password.reveal())));
        // Only an answer to `HELLO` can come after these.
        if result.is_ok()
            && let Some((hello, others)) = answers.split_last()
            && others == expected
        {
            connection.hello = Hello::parse(hello);
            if connection.hello.is_some() || hello.starts_with(UNKNOWN_COMMAND) {
                return Ok(connection);
            }
        }
        let refusal = answers.iter().find(|answer| answer.starts_with("ERR "));
        match (result, refusal) {
            (_, Some(answer)) => Err(match Error::from_answer(answer) {
                Some(error @ Error::Refused { .. }) if is_final(&error) => {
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
    pub fn is_open(&mut self) -> bool {
        self.input.is_empty() && self.stream.is_silent()
    }

    /// Sends one request, waits for its answer, and hands over the connection, so that the caller speaks another
    /// protocol on it from now on.
    pub async fn switch(mut self, request: &str, limit: Duration) -> Result<Switched, Interrupted> {
        let mut answers = Vec::new();
        self.exchange(request, 1, limit, &mut answers).await?;
        let answer = answers.pop().unwrap_or_default();
        let (reader, writer): (
            Box<dyn AsyncRead + Send + Unpin>,
            Box<dyn AsyncWrite + Send + Unpin>,
        ) = match self.stream {
            Stream::Plain(stream) => {
                let (reader, writer) = stream.into_split();
                (Box::new(reader), Box::new(writer))
            }
            #[cfg(feature = "tls")]
            Stream::Encrypted(stream) => {
                let (reader, writer) = tokio::io::split(*stream);
                (Box::new(reader), Box::new(writer))
            }
        };
        Ok(Switched {
            answer,
            reader,
            writer,
            input: self.input,
        })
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
        let input = &mut self.input;
        match &mut self.stream {
            Stream::Plain(stream) => {
                let halves = stream.split();
                exchange(halves, input, requests, count, limit, answers).await
            }
            #[cfg(feature = "tls")]
            Stream::Encrypted(stream) => {
                let halves = tokio::io::split(stream);
                exchange(halves, input, requests, count, limit, answers).await
            }
        }
    }
}

async fn exchange(
    (mut reader, mut writer): (impl AsyncRead + Unpin, impl AsyncWrite + Unpin),
    input: &mut Vec<u8>,
    requests: &str,
    count: usize,
    limit: Duration,
    answers: &mut Vec<String>,
) -> Result<(), Interrupted> {
    let mut unsent = requests.as_bytes();
    // Some of it can still be in a buffer once everything was written.
    let mut is_sent = false;
    let mut failure = None;
    // How much of the input has no end of a line.
    let mut searched = 0;
    while answers.len() < count {
        input.reserve(READ_BYTES);
        let send = async {
            if unsent.is_empty() {
                Step::Flushed(writer.flush().await)
            } else {
                Step::Sent(writer.write(unsent).await)
            }
        };
        let step = async {
            tokio::select! {
                step = send, if !is_sent => step,
                read = reader.read_buf(input) => Step::Received(read),
            }
        };
        match timeout(limit, step).await {
            Err(_) => return Err(Interrupted::Timeout),
            Ok(Step::Sent(Ok(written))) if written > 0 => unsent = &unsent[written..],
            Ok(Step::Sent(result)) => {
                // The server may have said why it closed the connection, so go on reading.
                failure = Some(result.err().unwrap_or_else(|| ErrorKind::WriteZero.into()));
                unsent = &[];
                is_sent = true;
            }
            Ok(Step::Flushed(result)) => {
                failure = result.err();
                is_sent = true;
            }
            Ok(Step::Received(Ok(read))) if read > 0 => {
                while answers.len() < count
                    && let Some(end) = find_end(input, searched)
                {
                    let line: Vec<_> = input.drain(..=end).collect();
                    searched = 0;
                    let mut answer = String::from_utf8(line)
                        .map_err(|_| Interrupted::Lost(io::Error::from(ErrorKind::InvalidData)))?;
                    if answer.starts_with("ERR IDLE_TIMEOUT ") {
                        return Err(Interrupted::Unread);
                    }
                    // Without copying a long answer once more.
                    answer.truncate(answer.trim_ascii_end().len());
                    answers.push(answer);
                }
                searched = input.len();
            }
            Ok(Step::Received(result)) => {
                let error = failure.or_else(|| result.err());
                let error = error.unwrap_or_else(|| ErrorKind::UnexpectedEof.into());
                return Err(Interrupted::Lost(error));
            }
        }
    }
    // After a long answer, the memory isn't needed while the connection waits for its next use.
    input.shrink_to(READ_BYTES);
    Ok(())
}

/// Whether trying the same again can't help: the password is wrong, or this library is too old for the server.
fn is_final(error: &Error) -> bool {
    const CODES: [&str; 5] = [
        "PROTOCOL_VERSION",
        "NOAUTH",
        "WRONGPASS",
        "TOO_MANY_ATTEMPTS",
        "NO_PASSWORD_SET",
    ];
    matches!(error, Error::Refused { code, .. } if CODES.contains(&code.as_str()))
}

enum Step {
    Sent(io::Result<usize>),
    Flushed(io::Result<()>),
    Received(io::Result<usize>),
}

fn find_end(input: &[u8], start: usize) -> Option<usize> {
    let end = input[start..].iter().position(|&byte| byte == b'\n')?;
    Some(start + end)
}
