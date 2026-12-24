//! Settings of a client.

use std::{fmt, time::Duration};

use crate::{Client, Error};

/// The password of a server. It is never shown.
#[derive(Clone)]
pub struct Password(String);

impl Password {
    /// Returns the password itself. Take care where it goes.
    pub fn reveal(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Password {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("[hidden]")
    }
}

/// How a [`Client`] connects and sends.
///
/// ```
/// use std::time::Duration;
///
/// let options = nova_client::Options::new("127.0.0.1:7422")
///     .max_connections(4)
///     .answer_timeout(Duration::from_secs(5));
/// ```
#[derive(Clone, Debug)]
pub struct Options {
    pub(crate) address: String,
    pub(crate) user: Option<String>,
    pub(crate) password: Option<Password>,
    #[cfg(feature = "tls")]
    pub(crate) encryption: Option<crate::Encryption>,
    pub(crate) max_connections: u16,
    pub(crate) max_request_bytes: usize,
    pub(crate) connect_timeout: Duration,
    pub(crate) pool_timeout: Duration,
    pub(crate) answer_timeout: Duration,
    pub(crate) batch_delay: Duration,
    pub(crate) retries: u32,
    pub(crate) repeat_writes: bool,
    pub(crate) reconnect: bool,
}

impl Options {
    /// Creates options with default settings for a server at `host:port`.
    #[must_use]
    pub fn new(address: impl Into<String>) -> Self {
        Self {
            address: address.into(),
            user: None,
            password: None,
            #[cfg(feature = "tls")]
            encryption: None,
            max_connections: 8,
            max_request_bytes: 96 * 1024,
            connect_timeout: Duration::from_secs(5),
            pool_timeout: Duration::from_secs(5),
            answer_timeout: Duration::from_secs(60),
            batch_delay: Duration::from_millis(100),
            retries: 3,
            repeat_writes: false,
            reconnect: true,
        }
    }

    /// The password of the server, if it has one. Every connection logs in with it when it is opened.
    ///
    /// **It is sent without encryption**, so use it only in a network that you trust, or encrypt the connection with
    /// the feature `tls` and `Options::encryption`. `Debug` doesn't show it, and neither does any error.
    ///
    /// If the server refuses it, or has no password, requests fail with [`Error::Refused`] and aren't
    /// repeated.
    #[must_use]
    pub fn password(mut self, password: impl Into<String>) -> Self {
        self.password = Some(Password(password.into()));
        self
    }

    /// The user whose [password](Self::password) it is, if the server has several users. Otherwise, it belongs to
    /// `default`.
    ///
    /// A request that needs another right than the user has fails with [`Error::Refused`] and the code `NOPERM`.
    #[must_use]
    pub fn user(mut self, name: impl Into<String>) -> Self {
        self.user = Some(name.into());
        self
    }

    /// Encrypts every connection. The address must be the one in the server's setting `tls_listen`, and its certificate
    /// must be for the name or the number in it.
    #[cfg(feature = "tls")]
    #[must_use]
    pub fn encryption(mut self, encryption: crate::Encryption) -> Self {
        self.encryption = Some(encryption);
        self
    }

    /// The most connections that are open at the same time, which is 8 by default and at least one.
    /// Each request has a connection for itself, so this is also how many can be on their way.
    #[must_use]
    pub const fn max_connections(mut self, connections: u16) -> Self {
        self.max_connections = if connections == 0 { 1 } else { connections };
        self
    }

    /// The longest request that the server accepts, 96 KiB by default.
    ///
    /// This must not be more than the server's `max_request_bytes`, which is 256 KiB by default. A batch takes at
    /// most 16 KiB in the server's log, which is at most 96 KiB as text, also if every character of its names is an
    /// escape. So a larger limit puts no more points into a batch.
    #[must_use]
    pub const fn max_request_bytes(mut self, bytes: usize) -> Self {
        self.max_request_bytes = bytes;
        self
    }

    /// How long opening a connection can take, 5 seconds by default. This includes the answer to a first
    /// `PING`, which shows that the server has a place for the connection.
    #[must_use]
    pub const fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// How long a request waits for a connection if all are in use, 5 seconds by default. It then fails
    /// with [`Error::Busy`].
    #[must_use]
    pub const fn pool_timeout(mut self, timeout: Duration) -> Self {
        self.pool_timeout = timeout;
        self
    }

    /// How long to wait without any progress after sending a request, 60 seconds by default. It then
    /// fails with [`Error::Timeout`].
    ///
    /// The time starts again whenever a part of the answer arrives, so long answers are not cut off.
    /// With default settings, the server can need 60 seconds for a query: 30 to wait for others and 30
    /// to run.
    #[must_use]
    pub const fn answer_timeout(mut self, timeout: Duration) -> Self {
        self.answer_timeout = timeout;
        self
    }

    /// How long a [`Writer`](crate::Writer) waits for more points before it sends a batch that isn't
    /// full, 100 milliseconds by default.
    #[must_use]
    pub const fn batch_delay(mut self, delay: Duration) -> Self {
        self.batch_delay = delay;
        self
    }

    /// How often a request is repeated after a failed or lost connection, 3 times by default. There is a
    /// pause before each, of 100 milliseconds at first and then twice as long as the last one. Writes that
    /// a server refuses because it isn't the primary are repeated for up to 10 seconds instead, unless this is 0.
    ///
    /// [The documentation of this crate](crate#failures) says what is repeated.
    #[must_use]
    pub const fn retries(mut self, retries: u32) -> Self {
        self.retries = retries;
        self
    }

    /// Whether writes are also repeated if they may have been stored already, which they aren't by
    /// default. They then fail with [`Error::Lost`], or with [`Error::Refused`] and the code `NO_MAJORITY`.
    ///
    /// Writing the same point again changes nothing, **unless something else wrote or removed a point of
    /// the same series with the same timestamp in between**. The repeated write would undo that. So turn
    /// this on if every point has one source, as with most measurements.
    ///
    /// If a repeated write is refused, for example because memory is full, the first one may still have
    /// been stored.
    #[must_use]
    pub const fn repeat_writes(mut self, repeat: bool) -> Self {
        self.repeat_writes = repeat;
        self
    }

    /// Whether the client opens another connection after it has lost one, which it does by default.
    ///
    /// Without this, an interruption can't go unnoticed: nothing is repeated, whatever
    /// [`retries`](Self::retries) says, and once a connection was lost, every later request fails
    /// with [`Error::Connect`]. Giving up a request also loses its connection. Connections are kept
    /// for as long as the server does, however long they aren't used.
    ///
    /// This is for programs that measure a server, where the time for connecting again would look like a
    /// slow answer.
    #[must_use]
    pub const fn reconnect(mut self, reconnect: bool) -> Self {
        self.reconnect = reconnect;
        self
    }

    /// Opens one connection, logs in, sends `request`, which has to be one line, and hands over the connection with the
    /// answer, so that the caller speaks another protocol on it. Replication does this with `REPLICATE`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Connect`] if the server can't be reached, [`Error::Refused`] if it needs another password, and
    /// [`Error::Lost`] or [`Error::Timeout`] if the answer doesn't arrive.
    pub async fn switch_protocol(&self, request: &str) -> Result<crate::Switched, Error> {
        let connection = crate::pool::open(self).await?;
        connection
            .switch(request, self.answer_timeout)
            .await
            .map_err(|interrupted| match interrupted {
                crate::connection::Interrupted::Timeout => Error::Timeout,
                crate::connection::Interrupted::Unread => Error::Lost(std::sync::Arc::new(
                    std::io::ErrorKind::ConnectionAborted.into(),
                )),
                crate::connection::Interrupted::Lost(error) => {
                    Error::Lost(std::sync::Arc::new(error))
                }
            })
    }

    /// Connects to the server.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Connect`] if the server can't be reached, has no place for another connection, or
    /// is not Nova, and [`Error::Refused`] if it needs another [password](Self::password).
    pub async fn connect(self) -> Result<Client, Error> {
        // Anything else would be another command.
        let is_word = |text: &str| {
            let is_space = |letter: char| letter.is_whitespace() || letter.is_control();
            !text.is_empty() && !text.contains(is_space)
        };
        if !self.user.as_deref().is_none_or(is_word) {
            return Err(Error::Invalid(
                "the name of a user can't be empty or contain spaces, line breaks, or control characters",
            ));
        }
        if self.user.is_some() && self.password.is_none() {
            return Err(Error::Invalid("a user also needs a password"));
        }
        let password = self.password.as_ref().map(Password::reveal);
        if !password.is_none_or(is_word) {
            return Err(Error::Invalid(
                "a password can't be empty or contain spaces, line breaks, or control characters",
            ));
        }
        Client::with_options(self).await
    }
}
