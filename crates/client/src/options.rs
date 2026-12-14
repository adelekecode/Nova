//! Settings of a client.

use std::time::Duration;

use crate::{Client, Error};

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
    pub(crate) max_connections: u16,
    pub(crate) max_request_bytes: usize,
    pub(crate) connect_timeout: Duration,
    pub(crate) pool_timeout: Duration,
    pub(crate) answer_timeout: Duration,
    pub(crate) batch_delay: Duration,
    pub(crate) retries: u32,
    pub(crate) repeat_writes: bool,
}

impl Options {
    /// Creates options with default settings for a server at `host:port`.
    #[must_use]
    pub fn new(address: impl Into<String>) -> Self {
        Self {
            address: address.into(),
            max_connections: 8,
            max_request_bytes: 8 * 1024,
            connect_timeout: Duration::from_secs(5),
            pool_timeout: Duration::from_secs(5),
            answer_timeout: Duration::from_secs(60),
            batch_delay: Duration::from_millis(100),
            retries: 3,
            repeat_writes: false,
        }
    }

    /// The most connections that are open at the same time, which is 8 by default and at least one.
    /// Each request has a connection for itself, so this is also how many can be on their way.
    #[must_use]
    pub const fn max_connections(mut self, connections: u16) -> Self {
        self.max_connections = if connections == 0 { 1 } else { connections };
        self
    }

    /// The longest request that the server accepts, 8192 bytes by default.
    ///
    /// This must not be more than the server's `max_request_bytes`. With a larger limit in both places,
    /// more points fit in one batch, up to the 16 KiB that a batch can take in the server's log.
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
    /// pause before each, of 100 milliseconds at first and then twice as long as the last one.
    ///
    /// [The documentation of this crate](crate#failures) says what is repeated.
    #[must_use]
    pub const fn retries(mut self, retries: u32) -> Self {
        self.retries = retries;
        self
    }

    /// Whether writes are also repeated if they may have been stored already, which they aren't by
    /// default. They then fail with [`Error::Lost`].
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

    /// Connects to the server.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Connect`] if the server can't be reached, has no place for another connection, or
    /// is not Nova.
    pub async fn connect(self) -> Result<Client, Error> {
        Client::with_options(self).await
    }
}
