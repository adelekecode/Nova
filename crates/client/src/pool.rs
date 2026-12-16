//! Connections that are kept for the next request.

use std::{
    io::{self, ErrorKind},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use tokio::{
    sync::{Semaphore, SemaphorePermit},
    time::timeout,
};

use crate::{
    Error, Options,
    connection::{Connection, NotOpened},
};

/// How long a connection can be unused before it is closed. Some networks forget about a connection after
/// a few minutes without telling either side, and a request over it would wait for the whole time limit.
const MAX_IDLE: Duration = Duration::from_secs(60);

pub struct Pool {
    /// One permit for each connection that can be in use.
    places: Semaphore,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The connections that aren't in use. The one that was used last is at the end.
    idle: Vec<(Connection, Instant)>,
    /// Whether a connection ended that the pool didn't close itself.
    has_lost_one: bool,
}

impl Pool {
    pub fn new(max_connections: u16) -> Self {
        Self {
            places: Semaphore::new(max_connections.into()),
            state: Mutex::default(),
        }
    }

    /// Waits for a place, and returns a connection that was open a moment ago.
    pub async fn take(&self, options: &Options) -> Result<Lease<'_>, Error> {
        let place = timeout(options.pool_timeout, self.places.acquire())
            .await
            .map_err(|_| Error::Busy)?
            .map_err(|_| Error::Closed)?;
        let connection = match self.take_idle(options)? {
            Some(connection) => connection,
            None => open(options).await?,
        };
        Ok(Lease {
            pool: self,
            connection: Some(connection),
            _place: place,
        })
    }

    /// Returns a connection that was open a moment ago, or `None` if a new one can be opened.
    ///
    /// The most recently used connection comes first, so that those that aren't needed grow old.
    fn take_idle(&self, options: &Options) -> Result<Option<Connection>, Error> {
        let mut state = self.lock();
        if options.reconnect {
            state.close_old();
        }
        let connection = loop {
            match state.idle.pop() {
                Some((mut connection, _)) => {
                    if connection.is_open() {
                        break Some(connection);
                    }
                    state.has_lost_one = true;
                }
                None => break None,
            }
        };
        if state.has_lost_one && !options.reconnect {
            let reason = "a connection was lost, and the options don't allow another one";
            let source = io::Error::new(ErrorKind::NotConnected, reason);
            return Err(not_connected(options, source));
        }
        Ok(connection)
    }

    /// Waits until no connection is in use, and closes all. Later requests fail with [`Error::Closed`].
    pub async fn close(&self, max_connections: u16) {
        // Places are given out in order, so this waits for requests that came before and for no other.
        let everything = self.places.acquire_many(max_connections.into()).await;
        self.places.close();
        drop(everything);
        self.lock().idle.clear();
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub(crate) async fn open(options: &Options) -> Result<Connection, Error> {
    let opening = Connection::open(options);
    match timeout(options.connect_timeout, opening).await {
        Ok(Ok(connection)) => Ok(connection),
        Ok(Err(NotOpened::Refused(error))) => Err(error),
        Ok(Err(NotOpened::Failed(source))) => Err(not_connected(options, source)),
        Err(elapsed) => Err(not_connected(options, elapsed.into())),
    }
}

fn not_connected(options: &Options, source: io::Error) -> Error {
    Error::Connect {
        address: options.address.clone(),
        source: Arc::new(source),
    }
}

impl State {
    fn close_old(&mut self) {
        self.idle.retain(|(_, since)| since.elapsed() < MAX_IDLE);
    }
}

/// A connection that is in use.
///
/// It is closed if this is dropped, for example because the caller stopped waiting. Otherwise, the next
/// request would get the answer to this one.
pub struct Lease<'a> {
    pool: &'a Pool,
    /// Always there, until it is given back.
    connection: Option<Connection>,
    _place: SemaphorePermit<'a>,
}

impl Lease<'_> {
    pub const fn connection(&mut self) -> &mut Connection {
        self.connection.as_mut().expect("it was not given back")
    }

    /// Keeps the connection for another request.
    pub fn give_back(mut self, options: &Options) {
        let mut state = self.pool.lock();
        if options.reconnect {
            state.close_old();
        }
        let connection = self.connection.take();
        state
            .idle
            .extend(connection.map(|connection| (connection, Instant::now())));
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if self.connection.is_some() {
            self.pool.lock().has_lost_one = true;
        }
    }
}
