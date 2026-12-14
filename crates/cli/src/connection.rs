//! The connection to a server, which is opened again when the server or the network closed it.

use std::{
    future::poll_fn,
    io::{self, ErrorKind},
    pin::Pin,
    task::Poll,
    time::Duration,
};

use nova_protocol::{Command, RetentionCommand, parse};
use thiserror::Error;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{
        TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    time::timeout,
};

/// How long opening a connection can take. An answer can take as long as it needs, because a query can
/// be long.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Why there is no answer to a command.
#[derive(Debug, Error)]
pub enum SendError {
    /// Nothing was sent. The server would take each line for a command of its own.
    #[error("a command can't contain a line break. Nothing was sent")]
    LineBreak,
    /// Nothing was sent.
    #[error("could not connect to Nova at {address}")]
    Connect {
        address: String,
        #[source]
        source: io::Error,
    },
    /// A command that only reads was sent twice without an answer.
    #[error("the connection was lost twice before the server answered")]
    Unanswered(#[source] io::Error),
    /// A command that may change data was sent once, without an answer.
    #[error(
        "the connection was lost before the server answered. The command may have been carried out \
         or not, so it was not sent again"
    )]
    UnknownOutcome(#[source] io::Error),
}

/// Sends commands to a server, and connects whenever that is necessary.
pub struct Client {
    address: String,
    connection: Option<Connection>,
}

impl Client {
    pub async fn connect(address: &str) -> io::Result<Self> {
        Ok(Self {
            address: address.to_owned(),
            connection: Some(Connection::open(address).await?),
        })
    }

    pub fn address(&self) -> &str {
        &self.address
    }

    /// Whether there was a connection after the last command. The server may have closed it since.
    pub fn is_connected(&self) -> bool {
        self.connection.is_some()
    }

    /// Sends a command and returns the answer.
    ///
    /// If the connection was closed in the meantime, for example because the server was restarted, the
    /// command is sent over a new one. If it is lost after sending, only commands that can't change
    /// anything are sent again.
    ///
    /// Dropping the future stops waiting. That closes the connection, so that an answer that arrives
    /// later isn't taken for that of the next command.
    pub async fn send(&mut self, command: &str) -> Result<String, SendError> {
        if command.contains('\n') {
            return Err(SendError::LineBreak);
        }
        if let Some(connection) = &mut self.connection
            && connection.was_closed().await
        {
            self.connection = None;
        }

        let mut is_repeated = false;
        loop {
            // It is only put back after its answer has arrived.
            let mut connection = match self.connection.take() {
                Some(connection) => connection,
                None => self.open().await?,
            };
            match connection.exchange(command).await {
                // The server closed the connection because nothing arrived for a while, and the command
                // was too late to be read.
                Ok(answer) if !is_repeated && answer.starts_with("ERR IDLE_TIMEOUT ") => {}
                Ok(answer) => {
                    self.connection = Some(connection);
                    return Ok(answer);
                }
                Err(error) => {
                    if !only_reads(command) {
                        return Err(SendError::UnknownOutcome(error));
                    }
                    if is_repeated {
                        return Err(SendError::Unanswered(error));
                    }
                }
            }
            is_repeated = true;
        }
    }

    async fn open(&self) -> Result<Connection, SendError> {
        Connection::open(&self.address)
            .await
            .map_err(|source| SendError::Connect {
                address: self.address.clone(),
                source,
            })
    }
}

/// Whether a command can be sent twice without any effect on data.
fn only_reads(command: &str) -> bool {
    matches!(
        parse(command),
        Ok(Command::Ping
            | Command::Range { .. }
            | Command::Query(_)
            | Command::Explain(_)
            | Command::Retention(RetentionCommand::List)
            | Command::Info)
    )
}

struct Connection {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

impl Connection {
    async fn open(address: &str) -> io::Result<Self> {
        let stream = timeout(CONNECT_TIMEOUT, TcpStream::connect(address))
            .await
            .map_err(|_| {
                let seconds = CONNECT_TIMEOUT.as_secs();
                io::Error::new(
                    ErrorKind::TimedOut,
                    format!("no connection within {seconds} seconds"),
                )
            })??;
        let (reader, writer) = stream.into_split();
        Ok(Self {
            reader: BufReader::new(reader),
            writer,
        })
    }

    /// Whether the connection can't be used any more. The server only sends something without being
    /// asked before it closes a connection.
    async fn was_closed(&mut self) -> bool {
        poll_fn(|context| {
            let poll = Pin::new(&mut self.reader).poll_fill_buf(context);
            Poll::Ready(poll.is_ready())
        })
        .await
    }

    async fn exchange(&mut self, command: &str) -> io::Result<String> {
        // A command is sent in one piece, because the server also carries out a last line that was cut
        // off by the end of the connection.
        let sent = self
            .writer
            .write_all(format!("{command}\n").as_bytes())
            .await;

        // Even if sending fails, the server may have said why it closed the connection.
        let mut answer = String::new();
        self.reader.read_line(&mut answer).await?;
        if answer.ends_with('\n') {
            answer.truncate(answer.trim_end().len());
            return Ok(answer);
        }
        sent?;
        Err(ErrorKind::UnexpectedEof.into())
    }
}

/// What to do when there is no server.
pub fn connection_hint(address: &str) -> String {
    format!(
        "could not connect to Nova at {address}\n\n\
         Start the server in another terminal:\n  \
         cargo run -p nova-server\n\n\
         Or point the CLI at a running server:\n  \
         nova-cli --address <host:port>"
    )
}

#[cfg(test)]
pub mod tests {
    use std::error::Error as _;

    use tokio::{net::TcpListener, sync::mpsc, time::sleep};

    use super::{
        AsyncBufReadExt, AsyncWriteExt, BufReader, Client, Duration, SendError, only_reads, timeout,
    };

    const WRITE: &str = "WRITE cpu 1 2";

    /// What the server does with each command on one connection. It closes the connection after the
    /// last one, and the client sees only these bytes.
    pub type Answers = &'static [&'static str];

    /// Starts a server that treats each new connection as told, and then doesn't accept any more.
    /// Returns a client, and the commands that arrive.
    pub async fn client_of(
        connections: &'static [Answers],
    ) -> (Client, mpsc::UnboundedReceiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let (sender, commands) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            for answers in connections {
                let (stream, _) = listener.accept().await.unwrap();
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                for answer in *answers {
                    if !answer.starts_with("ERR IDLE_TIMEOUT early") {
                        // The client can also close the connection.
                        let Some(command) = lines.next_line().await.unwrap() else {
                            break;
                        };
                        sender.send(command).unwrap();
                    }
                    writer.write_all(answer.as_bytes()).await.unwrap();
                }
            }
        });
        (Client::connect(&address).await.unwrap(), commands)
    }

    /// Waits until the client has noticed that the server closed the connection.
    async fn wait_until_closed(client: &mut Client) {
        while !client.connection.as_mut().unwrap().was_closed().await {
            sleep(Duration::from_millis(1)).await;
        }
    }

    pub fn received(mut commands: mpsc::UnboundedReceiver<String>) -> Vec<String> {
        std::iter::from_fn(|| commands.try_recv().ok()).collect()
    }

    #[tokio::test]
    async fn connects_again_after_the_server_closed_the_connection() {
        let (mut client, commands) = client_of(&[&["PONG\n"], &["OK\n"]]).await;
        assert_eq!(client.send("PING").await.unwrap(), "PONG");
        wait_until_closed(&mut client).await;
        assert_eq!(client.send(WRITE).await.unwrap(), "OK");
        assert_eq!(received(commands), ["PING", WRITE]);
    }

    #[tokio::test]
    async fn a_notice_is_not_taken_for_an_answer() {
        let (mut client, commands) = client_of(&[&["ERR IDLE_TIMEOUT early\n"], &["PONG\n"]]).await;
        wait_until_closed(&mut client).await;
        assert_eq!(client.send("PING").await.unwrap(), "PONG");
        assert_eq!(received(commands), ["PING"]);
    }

    /// The notice and the command can also cross, and the server doesn't read the command then.
    #[tokio::test]
    async fn a_command_that_came_too_late_is_sent_again() {
        let (mut client, commands) =
            client_of(&[&["ERR IDLE_TIMEOUT connection idle\n"], &["OK\n"]]).await;
        assert_eq!(client.send(WRITE).await.unwrap(), "OK");
        assert_eq!(received(commands), [WRITE, WRITE]);
    }

    #[tokio::test]
    async fn a_write_without_an_answer_is_not_sent_again() {
        let (mut client, commands) = client_of(&[&[""], &["PONG\n"]]).await;
        let error = client.send(WRITE).await.unwrap_err();
        assert!(matches!(error, SendError::UnknownOutcome(_)), "{error}");
        assert!(!client.is_connected());
        assert_eq!(client.send("PING").await.unwrap(), "PONG");
        assert!(client.is_connected());
        assert_eq!(received(commands), [WRITE, "PING"]);
    }

    /// An answer that was cut off must not look complete.
    #[tokio::test]
    async fn a_read_without_an_answer_is_sent_again_once() {
        let (mut client, commands) = client_of(&[&["POINTS 2 1 2"], &["POINTS 1 1 2\n"]]).await;
        assert_eq!(client.send("RANGE cpu 0 9").await.unwrap(), "POINTS 1 1 2");
        assert_eq!(received(commands), ["RANGE cpu 0 9"; 2]);

        let (mut client, commands) = client_of(&[&[""], &[""], &["PONG\n"]]).await;
        let error = client.send("PING").await.unwrap_err();
        assert!(matches!(error, SendError::Unanswered(_)), "{error}");
        assert_eq!(received(commands), ["PING"; 2]);
    }

    /// The server would read several commands, and only the first answer would be seen. Labels can
    /// contain line breaks, so one command can look like a single query here.
    #[tokio::test]
    async fn refuses_several_lines() {
        let (mut client, commands) = client_of(&[&["PONG\n"]]).await;
        for command in [
            "WRITE cpu 1 2\nBAD",
            "QUERY cpu{a=\"x\nWRITE cpu 1 2\n\"} 0 9",
            "PING\n",
        ] {
            let error = client.send(command).await.unwrap_err();
            assert!(matches!(error, SendError::LineBreak), "{error}");
        }
        assert_eq!(client.send("PING").await.unwrap(), "PONG");
        assert_eq!(received(commands), ["PING"]);
    }

    #[tokio::test]
    async fn a_late_answer_is_not_taken_for_the_next() {
        let (mut client, commands) = client_of(&[&["", "PONG\n"], &["OK\n"]]).await;
        let wait = timeout(Duration::from_millis(50), client.send("PING")).await;
        assert!(wait.is_err(), "there is no answer yet");
        assert!(!client.is_connected());
        assert_eq!(client.send(WRITE).await.unwrap(), "OK");
        assert_eq!(received(commands), ["PING", WRITE]);
    }

    #[tokio::test]
    async fn says_that_there_is_no_server() {
        let (mut client, _commands) = client_of(&[&["PONG\n"]]).await;
        assert_eq!(client.send("PING").await.unwrap(), "PONG");
        wait_until_closed(&mut client).await;
        for _ in 0..2 {
            let error = client.send(WRITE).await.unwrap_err();
            assert!(matches!(error, SendError::Connect { .. }), "{error}");
            assert!(error.to_string().contains(client.address()), "{error}");
            assert!(error.source().is_some());
            assert!(!client.is_connected());
        }
    }

    #[test]
    fn only_known_reads_are_repeated() {
        for command in [
            "ping",
            "INFO",
            "RANGE cpu 0 9",
            "QUERY cpu 0 9",
            "EXPLAIN QUERY cpu 0 9",
            "RETENTION",
        ] {
            assert!(only_reads(command), "{command}");
        }
        for command in [
            WRITE,
            "BATCH cpu 1 2",
            "RETENTION SET cpu 1d",
            "RETENTION REMOVE cpu",
            "RANGE cpu",
            "",
        ] {
            assert!(!only_reads(command), "{command}");
        }
    }
}
