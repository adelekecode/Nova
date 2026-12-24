//! The connection to a server, which is opened again when the server or the network closed it.

use std::{
    future::poll_fn,
    io::{self, ErrorKind},
    mem,
    net::{Ipv6Addr, SocketAddr},
    pin::Pin,
    sync::atomic::{AtomicBool, Ordering},
    task::Poll,
    time::Duration,
};

use nova_protocol::{
    BackupCommand, Command, Hello, RetentionCommand, RollupCommand, parse, parse_hello,
    read_first_line, shown,
};
use rustix::net::sockopt;
use thiserror::Error;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    net::TcpStream,
    time::timeout,
};

#[cfg(feature = "tls")]
pub use nova_client::Encryption;

use crate::{login::Login, output::without_controls};

/// How long opening a connection can take. An answer can take as long as it needs, because a query can
/// be long.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a connection is silent until the system asks whether the server is still there.
const KEEPALIVE: Duration = Duration::from_secs(60);
/// How often a person can type the password before a command is given up.
const MAX_QUESTIONS: usize = 3;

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
    /// A backup was started, and the server makes it without anybody who waits for it.
    #[error(
        "the connection was lost before the backup was complete. If the server still runs, it goes on. Run \
         BACKUP STATUS to see how far it is or how it ended"
    )]
    UnknownBackup(#[source] io::Error),
    /// `REPLICA PROMOTE` or `REPLICA OF` was sent once, without an answer.
    #[error(
        "the connection was lost before the server answered. It may have changed its role or not, so the command \
         was not sent again. REPLICA shows its role now"
    )]
    UnknownRole(#[source] io::Error),
    /// The server carried out nothing.
    #[error(
        "the server needs a password. Put it into a file and give its name with --password-file or \
         NOVA_PASSWORD_FILE, or set NOVA_PASSWORD"
    )]
    PasswordNeeded,
    /// No command was sent.
    #[error("the password {origin} is wrong. The server answered {answer}")]
    WrongPassword { origin: String, answer: String },
    /// No command was sent.
    #[error("{0}")]
    InvalidPassword(String),
    /// No command was sent.
    #[error("the login failed. The server answered {0}")]
    LoginFailed(String),
    /// No command was sent.
    #[error("could not ask for the password")]
    Question(#[source] io::Error),
}

impl SendError {
    /// Whether the server was away, so that the same command can work a moment later.
    pub fn is_temporary(&self) -> bool {
        matches!(
            self,
            Self::Connect { .. } | Self::Unanswered(_) | Self::UnknownOutcome(_)
        )
    }
}

/// This was built without encryption, so there is none.
#[cfg(not(feature = "tls"))]
#[derive(Clone, Debug)]
pub enum Encryption {}

/// How to reach a server, and the password if it has one.
#[derive(Clone, Debug)]
pub struct Access {
    pub address: String,
    /// Who logs in, if it isn't the user `default`.
    pub user: Option<String>,
    pub login: Option<Login>,
    /// How to encrypt the connection, if that is wanted.
    pub encryption: Option<Encryption>,
}

impl Access {
    /// Warns, but only once, before a password can be read by others on its way.
    fn warn_if_readable(&self, connection: &Connection) {
        static HAS_WARNED: AtomicBool = AtomicBool::new(false);
        if self.encryption.is_none()
            && connection.is_remote
            && !HAS_WARNED.swap(true, Ordering::Relaxed)
        {
            eprintln!(
                "Warning: the connection isn't encrypted, so others on the network can read the password and the \
                 data. If the server has an address for encrypted connections, use that with --tls or --tls-ca"
            );
        }
    }

    /// Opens a connection and logs in.
    async fn open(&self) -> Result<Connection, SendError> {
        let connect_error = |source| SendError::Connect {
            address: self.address.clone(),
            source,
        };
        let mut connection = Connection::open(self).await.map_err(connect_error)?;
        let Some(login) = &self.login else {
            return Ok(connection);
        };
        self.warn_if_readable(&connection);
        let answer = connection
            .exchange(&login.command())
            .await
            .map_err(connect_error)?;
        match answer.split(' ').nth(1) {
            None if answer == "OK" => Ok(connection),
            Some("NO_PASSWORD_SET") => {
                connection.needs_no_password = true;
                Ok(connection)
            }
            Some("WRONGPASS") => Err(SendError::WrongPassword {
                origin: login.origin().to_owned(),
                answer: without_controls(&answer).into_owned(),
            }),
            _ => Err(SendError::LoginFailed(
                without_controls(&answer).into_owned(),
            )),
        }
    }
}

/// Asks a person a question, and returns `None` if they don't want to answer.
pub type Ask = fn(&str) -> io::Result<Option<String>>;

/// Sends commands to a server, and connects whenever that is necessary.
pub struct Client {
    access: Access,
    /// Where to get the password from if it is missing.
    ask: Option<Ask>,
    connection: Option<Connection>,
}

impl Client {
    pub async fn connect(access: Access, ask: Option<Ask>) -> Result<Self, SendError> {
        Ok(Self {
            connection: Some(access.open().await?),
            access,
            ask,
        })
    }

    pub fn address(&self) -> &str {
        &self.access.address
    }

    /// What other clients need to do the same as this one.
    pub fn access(&self) -> &Access {
        &self.access
    }

    /// Whether the server said that it has no password, when it was given one.
    pub fn needs_no_password(&self) -> bool {
        let connection = self.connection.as_ref();
        connection.is_some_and(|connection| connection.needs_no_password)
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
    /// If the server wants a password that isn't known, this asks for it, if there is someone to ask.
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
                // Nothing was carried out. The connection isn't kept, since the server only waits for a few
                // seconds, and the answer can also be a notice that this time is over.
                Ok(answer) if !is_repeated && answer.starts_with("ERR NOAUTH ") => {
                    drop(connection);
                    if self.access.login.is_none() {
                        self.ask().await?;
                    }
                }
                Ok(answer) => {
                    self.connection = Some(connection);
                    return Ok(answer);
                }
                Err(error) => {
                    if starts_backup(command) {
                        return Err(SendError::UnknownBackup(error));
                    }
                    if changes_role(command) {
                        return Err(SendError::UnknownRole(error));
                    }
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

    /// Asks what the server can do. Servers from before `HELLO` can't say it.
    pub async fn hello(&mut self) -> Result<Option<Hello>, SendError> {
        Ok(Hello::parse(&self.send("HELLO").await?))
    }

    async fn open(&mut self) -> Result<Connection, SendError> {
        let opened = self.access.open().await;
        if let Err(SendError::WrongPassword { .. }) = opened {
            // It isn't tried again without being told to.
            self.access.login = None;
        }
        opened
    }

    /// Makes sure that commands are accepted, and asks for the password if that is necessary.
    pub async fn log_in(&mut self) -> Result<(), SendError> {
        self.send("PING").await.map(drop)
    }

    /// Logs in with another password, which is used from now on if it is right. Returns `false` if the
    /// server has none.
    pub async fn log_in_with(&mut self, login: Login) -> Result<bool, SendError> {
        let access = Access {
            address: self.access.address.clone(),
            user: self.access.user.clone(),
            login: Some(login),
            encryption: self.access.encryption.clone(),
        };
        let connection = access.open().await?;
        let needs_password = !connection.needs_no_password;
        if needs_password {
            self.access = access;
        }
        self.connection = Some(connection);
        Ok(needs_password)
    }

    /// Asks for the password until it is right, but not forever. Returns `false` if the server has none.
    pub async fn ask(&mut self) -> Result<bool, SendError> {
        let ask = self.ask.ok_or(SendError::PasswordNeeded)?;
        let question = format!("Password for {}: ", self.address());
        let mut questions = 0;
        loop {
            questions += 1;
            let Some(password) = ask(&question).map_err(SendError::Question)? else {
                return Err(SendError::PasswordNeeded);
            };
            let result = match Login::typed(self.access.user.as_deref(), &password) {
                Ok(login) => self.log_in_with(login).await,
                Err(error) => Err(SendError::InvalidPassword(error)),
            };
            match result {
                Err(error @ (SendError::WrongPassword { .. } | SendError::InvalidPassword(_)))
                    if questions < MAX_QUESTIONS =>
                {
                    eprintln!("{error}");
                }
                result => return result,
            }
        }
    }
}

/// Whether a command can be sent twice without any effect on data.
fn only_reads(command: &str) -> bool {
    parse_hello(command).is_some_and(|hello| hello.is_ok())
        || matches!(
            parse(command),
            Ok(Command::Ping
                | Command::Range { .. }
                | Command::Query(_)
                | Command::Explain(_)
                | Command::Preview(_)
                | Command::Audit(_)
                | Command::Retention(RetentionCommand::List)
                | Command::Rollup(RollupCommand::List)
                | Command::List(_)
                | Command::Top(_)
                | Command::Memory(_)
                | Command::Backup(BackupCommand::Status)
                | Command::Info)
        )
}

/// Whether the command is `REPLICA PROMOTE` or `REPLICA OF`, which the server knows but `parse` doesn't.
fn changes_role(command: &str) -> bool {
    let mut words = command.split_ascii_whitespace();
    let is = |word: Option<&str>, expected: &str| {
        word.is_some_and(|word| word.eq_ignore_ascii_case(expected))
    };
    is(words.next(), "REPLICA") && {
        let action = words.next();
        is(action, "PROMOTE") || is(action, "OF")
    }
}

fn starts_backup(command: &str) -> bool {
    matches!(
        parse(command),
        Ok(Command::Backup(BackupCommand::Start { .. }))
    )
}

/// A client that doesn't ask for the password as long as this exists, because a question would get in the
/// way of what is on the terminal.
pub struct Unattended<'a> {
    pub client: &'a mut Client,
    ask: Option<Ask>,
}

impl<'a> Unattended<'a> {
    pub fn new(client: &'a mut Client) -> Self {
        let ask = client.ask.take();
        Self { client, ask }
    }
}

impl Drop for Unattended<'_> {
    fn drop(&mut self) {
        self.client.ask = self.ask;
    }
}

struct Connection {
    reader: BufReader<Box<dyn AsyncRead + Send + Unpin>>,
    writer: Box<dyn AsyncWrite + Send + Unpin>,
    /// Whether the server is on another machine.
    is_remote: bool,
    /// The server said so when it was given one.
    needs_no_password: bool,
    /// Whether a line arrived. Only the first one can say that the server has no place for the connection.
    has_answered: bool,
}

impl Connection {
    async fn open(access: &Access) -> io::Result<Self> {
        let opened = timeout(CONNECT_TIMEOUT, Self::open_slowly(access)).await;
        opened.map_err(|_| {
            let seconds = CONNECT_TIMEOUT.as_secs();
            io::Error::new(
                ErrorKind::TimedOut,
                format!("no connection within {seconds} seconds"),
            )
        })?
    }

    async fn open_slowly(access: &Access) -> io::Result<Self> {
        let stream = TcpStream::connect(&access.address).await?;
        // An answer can take hours. Without this, a firewall could forget the connection meanwhile, and a server that
        // is gone wouldn't be noticed. Where the system doesn't know it, everything else still works.
        let _ = sockopt::set_socket_keepalive(&stream, true)
            .and_then(|()| sockopt::set_tcp_keepidle(&stream, KEEPALIVE));
        let is_remote = !stream.peer_addr()?.ip().to_canonical().is_loopback();
        let (reader, writer): (
            Box<dyn AsyncRead + Send + Unpin>,
            Box<dyn AsyncWrite + Send + Unpin>,
        ) = match &access.encryption {
            #[cfg(feature = "tls")]
            Some(encryption) => {
                let stream = encryption.connect(&access.address, stream).await?;
                let (reader, writer) = tokio::io::split(stream);
                (Box::new(reader), Box::new(writer))
            }
            #[cfg(not(feature = "tls"))]
            Some(encryption) => match *encryption {},
            None => {
                let (reader, writer) = stream.into_split();
                (Box::new(reader), Box::new(writer))
            }
        };
        Ok(Self {
            reader: BufReader::new(reader),
            writer,
            is_remote,
            needs_no_password: false,
            has_answered: false,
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
        let line = format!("{command}\n");
        let sent = async {
            self.writer.write_all(line.as_bytes()).await?;
            self.writer.flush().await
        };
        let sent = sent.await;

        // Even if sending fails, the server may have said why it closed the connection.
        let mut answer = String::new();
        self.reader.read_line(&mut answer).await?;
        if answer.ends_with('\n') {
            answer.truncate(answer.trim_end().len());
            if !mem::replace(&mut self.has_answered, true) {
                read_first_line(&mut answer);
            }
            return Ok(answer);
        }
        sent?;
        Err(ErrorKind::UnexpectedEof.into())
    }
}

/// Adds what to do when there is no server.
pub fn explain(error: SendError) -> anyhow::Error {
    match error {
        SendError::Connect { address, source } => match address_mistake(&address) {
            Some(mistake) => anyhow::Error::msg(mistake),
            // There is a server, but it isn't the right one, or doesn't encrypt anything.
            None if source.kind() == ErrorKind::InvalidData => anyhow::Error::new(source)
                .context(format!("could not connect to Nova at {address}")),
            None => anyhow::Error::new(source).context(connection_hint(&address)),
        },
        error => error.into(),
    }
}

/// Adds what to do when there is no server to an error that ends the program. The server can also go away after the
/// first connection.
pub fn explain_any(error: anyhow::Error) -> anyhow::Error {
    let hint = match error.downcast_ref::<SendError>() {
        Some(SendError::Connect { address, .. }) => {
            address_mistake(address).unwrap_or_else(|| connection_hint(address))
        }
        _ => return error,
    };
    error.context(hint)
}

/// Says what is wrong with an address that can't work, whether there is a server or not.
fn address_mistake(address: &str) -> Option<String> {
    if address.parse::<SocketAddr>().is_ok() {
        return None;
    }
    // There can be a password in it, so it isn't repeated.
    if address.contains("://") {
        return Some(
            "the address must be a host and a port, such as 127.0.0.1:7422, and not a URL"
                .to_owned(),
        );
    }
    let shown = shown(address);
    let without_port = |example: String| {
        Some(format!(
            "the address {shown} has no port. Write both, such as {example}"
        ))
    };
    // Such an address with a port, but without brackets, is one itself. It works, though.
    let is_whole = |(host, _): (&str, &str)| host.parse::<Ipv6Addr>().is_ok();
    if address.parse::<Ipv6Addr>().is_ok() && !address.rsplit_once(':').is_some_and(is_whole) {
        return without_port(format!("[{address}]:7422"));
    }
    let Some((host, port)) = address.rsplit_once(':') else {
        let is_port = address.parse::<u16>().is_ok();
        return if is_port {
            Some(format!(
                "the address {shown} has no host. Write both, such as 127.0.0.1:{shown}"
            ))
        } else {
            without_port(format!("{shown}:7422"))
        };
    };
    if port.parse::<u16>().is_err() {
        return Some(format!(
            "the address {shown} must end with a port, such as 127.0.0.1:7422"
        ));
    }
    // This is what `--host localhost:7422` leads to.
    let has_port_twice = host
        .rsplit_once(':')
        .is_some_and(|(_, port)| port.parse::<u16>().is_ok())
        && host.parse::<Ipv6Addr>().is_err();
    has_port_twice.then(|| {
        format!(
            "the address {shown} has two ports. Give --host only the host, or the whole address with --address"
        )
    })
}

/// What to do when there is no server.
pub fn connection_hint(address: &str) -> String {
    if let Some(mistake) = address_mistake(address) {
        return mistake;
    }
    format!(
        "could not connect to Nova at {address}\n\n\
         Start the server in another terminal:\n  \
         cargo run --release -p nova-server\n\n\
         Or point the CLI at a running server:\n  \
         nova-cli --address <host:port>"
    )
}

#[cfg(test)]
pub mod tests {
    use std::{cell::RefCell, error::Error as _};

    use nova_protocol::NO_PLACE;
    use tokio::{net::TcpListener, sync::mpsc, time::sleep};

    use super::{
        Access, AsyncBufReadExt, AsyncWriteExt, BufReader, Client, Duration, SendError, Unattended,
        address_mistake, io, only_reads, timeout,
    };
    use crate::login::Login;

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
                let sender = sender.clone();
                // A client can open another connection without closing this one.
                tokio::spawn(async move {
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
                });
            }
        });
        let access = Access {
            address,
            user: None,
            login: None,
            encryption: None,
        };
        (Client::connect(access, None).await.unwrap(), commands)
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

    /// The server can go away after the first connection, and a command connects again.
    #[test]
    fn a_later_failure_to_connect_is_explained_too() {
        let error = SendError::Connect {
            address: "127.0.0.1:1".to_owned(),
            source: std::io::ErrorKind::ConnectionRefused.into(),
        };
        let error = anyhow::Error::new(error).context("stopped at line 5 of the input");
        let shown = format!("{:?}", super::explain_any(error));
        for part in [
            "Start the server",
            "stopped at line 5",
            "could not connect to Nova at 127.0.0.1:1",
        ] {
            assert!(shown.contains(part), "{shown}");
        }
        let other = super::explain_any(anyhow::anyhow!("something else"));
        assert_eq!(format!("{other:?}"), "something else");
    }

    #[test]
    fn addresses_that_cannot_work_are_explained() {
        for (address, expected) in [
            (
                "localhost",
                "has no port. Write both, such as localhost:7422",
            ),
            ("::1", "has no port. Write both, such as [::1]:7422"),
            ("7422", "has no host. Write both, such as 127.0.0.1:7422"),
            ("localhost:redis", "must end with a port"),
            ("localhost:", "must end with a port"),
            ("127.0.0.1:7422:7422", "has two ports"),
            ("redis://:hunter2@localhost:7422", "and not a URL"),
        ] {
            let mistake = address_mistake(address).expect(address);
            assert!(mistake.contains(expected), "{mistake}");
            assert!(!mistake.contains("hunter2"), "{mistake}");
        }
        for address in [
            "127.0.0.1:7422",
            "localhost:1",
            "[::1]:7422",
            "::1:7422",
            "[fe80::1%en0]:7422",
        ] {
            assert_eq!(address_mistake(address), None);
        }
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

    /// A promotion that may have happened must not be asked for again: `FORCE` could make a second primary.
    #[tokio::test]
    async fn a_lost_promotion_is_not_sent_again() {
        for command in [
            "REPLICA PROMOTE",
            "replica promote force",
            "REPLICA OF 10.0.0.5:7422",
        ] {
            let (mut client, commands) = client_of(&[&[""], &["PONG\n"]]).await;
            let error = client.send(command).await.unwrap_err();
            assert!(
                matches!(error, SendError::UnknownRole(_)),
                "{command}: {error}"
            );
            assert_eq!(client.send("PING").await.unwrap(), "PONG");
            assert_eq!(received(commands), [command, "PING"]);
        }
        // Showing the role changes nothing, but only commands that the client knows are sent again.
        let (mut client, commands) = client_of(&[&[""], &["PONG\n"]]).await;
        let error = client.send("REPLICA").await.unwrap_err();
        assert!(matches!(error, SendError::UnknownOutcome(_)), "{error}");
        assert_eq!(received(commands), ["REPLICA"]);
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

    /// Only the first line of a connection can mean that, whether it answers a command or the login.
    #[tokio::test]
    async fn a_full_server_is_named_by_its_code() {
        const MEANING: &str = "ERR TOO_MANY_CONNECTIONS maximum connection limit reached";
        let (mut client, _commands) = client_of(&[&[NO_PLACE]]).await;
        assert_eq!(client.send(WRITE).await.unwrap(), MEANING);

        let (mut client, _commands) = client_of(&[&["PONG\n", NO_PLACE]]).await;
        assert_eq!(client.send("PING").await.unwrap(), "PONG");
        assert_eq!(client.send("PING").await.unwrap(), NO_PLACE.trim_end());

        let (mut client, _commands) = client_of(&[&["PONG\n"], &[NO_PLACE]]).await;
        assert_eq!(client.send("PING").await.unwrap(), "PONG");
        let login = Login::typed(None, RIGHT).unwrap();
        let error = client.log_in_with(login).await.unwrap_err();
        assert!(matches!(&error, SendError::LoginFailed(answer) if answer == MEANING));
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

    const NOAUTH: &str = "ERR NOAUTH Authentication required\n";
    const WRONGPASS: &str = "ERR WRONGPASS the user or the password is wrong\n";
    const RIGHT: &str = "correct-horse-battery";
    const WRONG: &str = "wrong-horse-battery";

    thread_local! {
        static TYPED: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
    }

    /// Types one password after the other, and nothing in the end.
    #[expect(clippy::unnecessary_wraps, reason = "asking a person can fail")]
    fn type_password(_: &str) -> io::Result<Option<String>> {
        Ok(TYPED.with_borrow_mut(|typed| typed.pop().map(str::to_owned)))
    }

    fn will_type(client: &mut Client, passwords: &[&'static str]) {
        client.ask = Some(type_password);
        TYPED.set(passwords.iter().rev().copied().collect());
    }

    fn auth(password: &str) -> String {
        format!("AUTH {password}")
    }

    fn knows(client: &mut Client, password: &str) {
        client.access.login = Some(Login::typed(None, password).unwrap());
    }

    /// Also a write, because the server carries out nothing before the login.
    #[tokio::test]
    async fn asks_for_the_password_and_sends_the_command_again() {
        let (mut client, commands) = client_of(&[
            &[NOAUTH],
            &[WRONGPASS],
            &["OK\n", "OK\n", ""],
            &["OK\n", "PONG\n"],
        ])
        .await;
        will_type(&mut client, &["too short", WRONG, RIGHT]);
        assert_eq!(client.send(WRITE).await.unwrap(), "OK");
        // The password is known from now on.
        assert_eq!(client.send("PING").await.unwrap(), "PONG");
        let (wrong, right) = (auth(WRONG), auth(RIGHT));
        assert_eq!(
            received(commands),
            [WRITE, &wrong, &right, WRITE, "PING", &right, "PING"]
        );
    }

    #[tokio::test]
    async fn gives_up_without_a_password() {
        let (mut client, commands) = client_of(&[&[NOAUTH], &[NOAUTH], &[WRONGPASS]]).await;
        let error = client.send(WRITE).await.unwrap_err();
        assert!(matches!(error, SendError::PasswordNeeded), "{error}");
        assert!(error.to_string().contains("NOVA_PASSWORD_FILE"), "{error}");

        will_type(&mut client, &["too short", WRONG, "too short", RIGHT]);
        let error = client.send(WRITE).await.unwrap_err();
        assert!(matches!(error, SendError::InvalidPassword(_)), "{error}");
        assert_eq!(received(commands), [WRITE, WRITE, &auth(WRONG)]);
    }

    /// For example, the server was restarted with another password.
    #[tokio::test]
    async fn a_refused_password_is_not_sent_again() {
        let (mut client, commands) =
            client_of(&[&["PONG\n"], &[WRONGPASS], &[NOAUTH], &["OK\n", "OK\n"]]).await;
        assert_eq!(client.send("PING").await.unwrap(), "PONG");
        knows(&mut client, WRONG);
        wait_until_closed(&mut client).await;
        let error = client.send(WRITE).await.unwrap_err();
        assert!(matches!(error, SendError::WrongPassword { .. }), "{error}");
        assert!(error.to_string().contains("WRONGPASS"), "{error}");
        assert!(!error.to_string().contains(WRONG), "{error}");
        let error = client.send(WRITE).await.unwrap_err();
        assert!(matches!(error, SendError::PasswordNeeded), "{error}");
        assert!(
            client
                .log_in_with(Login::typed(None, RIGHT).unwrap())
                .await
                .unwrap()
        );
        assert_eq!(client.send(WRITE).await.unwrap(), "OK");
        assert_eq!(
            received(commands),
            ["PING", &auth(WRONG), WRITE, &auth(RIGHT), WRITE]
        );
    }

    /// Mistyping it must not end what works.
    #[tokio::test]
    async fn a_failed_login_changes_nothing() {
        let (mut client, commands) = client_of(&[
            &["PONG\n", "PONG\n"],
            &[WRONGPASS],
            &["ERR TOO_MANY_ATTEMPTS x\n"],
        ])
        .await;
        knows(&mut client, RIGHT);
        assert_eq!(client.send("PING").await.unwrap(), "PONG");
        for _ in 0..2 {
            let login = Login::typed(Some("me"), WRONG).unwrap();
            let result = timeout(Duration::from_secs(10), client.log_in_with(login)).await;
            result.expect("an answer").unwrap_err();
        }
        assert!(client.is_connected());
        assert_eq!(client.send("PING").await.unwrap(), "PONG");
        assert_eq!(client.access.login.unwrap().command(), auth(RIGHT));
        let wrong = format!("AUTH me {WRONG}");
        assert_eq!(received(commands), ["PING", &wrong, &wrong, "PING"]);
    }

    /// Otherwise, the question would appear in the middle of a live view.
    #[tokio::test]
    async fn an_unattended_client_does_not_ask() {
        let (mut client, _commands) = client_of(&[&[NOAUTH], &[NOAUTH], &["OK\n", "PONG\n"]]).await;
        will_type(&mut client, &[RIGHT]);
        let error = Unattended::new(&mut client)
            .client
            .send("PING")
            .await
            .unwrap_err();
        assert!(matches!(error, SendError::PasswordNeeded), "{error}");
        assert!(!error.is_temporary());
        assert_eq!(client.send("PING").await.unwrap(), "PONG");
    }

    #[tokio::test]
    async fn works_if_the_server_has_no_password() {
        const ANSWER: &str = "ERR NO_PASSWORD_SET AUTH was sent\n";
        let (mut client, _commands) = client_of(&[&["PONG\n"], &[ANSWER, "OK\n"]]).await;
        assert_eq!(client.send("PING").await.unwrap(), "PONG");
        knows(&mut client, RIGHT);
        wait_until_closed(&mut client).await;
        assert!(!client.needs_no_password());
        assert_eq!(client.send(WRITE).await.unwrap(), "OK");
        assert!(client.needs_no_password());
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
            "ROLLUP",
            "LIST METRICS",
            "TOP METRICS",
            "MEMORY",
            "BACKUP STATUS",
        ] {
            assert!(only_reads(command), "{command}");
        }
        for command in [
            WRITE,
            "BATCH cpu 1 2",
            "RETENTION SET cpu 1d",
            "RETENTION REMOVE cpu",
            "ROLLUP SET cpu EVERY 5m",
            "ROLLUP REMOVE cpu:5m",
            "DELETE cpu ALL",
            "BACKUP START",
            "RANGE cpu",
            "",
        ] {
            assert!(!only_reads(command), "{command}");
        }
    }
}
