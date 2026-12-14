//! Connections that are kept for the next request.

use std::{
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use tokio::{
    sync::{Semaphore, SemaphorePermit},
    time::timeout,
};

use crate::{Error, Options, connection::Connection};

/// How long a connection can be unused before it is closed. Some networks forget about a connection after
/// a few minutes without telling either side, and a request over it would wait for the whole time limit.
const MAX_IDLE: Duration = Duration::from_secs(60);

pub struct Pool {
    /// One permit for each connection that can be in use.
    places: Semaphore,
    /// The connections that aren't in use. The one that was used last is at the end.
    idle: Mutex<Vec<(Connection, Instant)>>,
}

impl Pool {
    pub fn new(max_connections: u16) -> Self {
        Self {
            places: Semaphore::new(max_connections.into()),
            idle: Mutex::default(),
        }
    }

    /// Waits for a place, and returns a connection that was open a moment ago.
    pub async fn take(&self, options: &Options) -> Result<Lease<'_>, Error> {
        let place = timeout(options.pool_timeout, self.places.acquire())
            .await
            .map_err(|_| Error::Busy)?
            .map_err(|_| Error::Closed)?;
        let connection = match self.take_idle() {
            Some(connection) => connection,
            None => timeout(options.connect_timeout, Connection::open(&options.address))
                .await
                .unwrap_or_else(|elapsed| Err(elapsed.into()))
                .map_err(|source| Error::Connect {
                    address: options.address.clone(),
                    source: Arc::new(source),
                })?,
        };
        Ok(Lease {
            pool: self,
            connection,
            _place: place,
        })
    }

    /// The most recently used connection comes first, so that those that aren't needed grow old.
    fn take_idle(&self) -> Option<Connection> {
        let mut idle = self.lock();
        idle.retain(|(_, since)| since.elapsed() < MAX_IDLE);
        while let Some((connection, _)) = idle.pop() {
            if connection.is_open() {
                return Some(connection);
            }
        }
        None
    }

    /// Waits until no connection is in use, and closes all. Later requests fail with [`Error::Closed`].
    pub async fn close(&self, max_connections: u16) {
        // Places are given out in order, so this waits for requests that came before and for no other.
        let everything = self.places.acquire_many(max_connections.into()).await;
        self.places.close();
        drop(everything);
        self.lock().clear();
    }

    fn lock(&self) -> MutexGuard<'_, Vec<(Connection, Instant)>> {
        self.idle.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A connection that is in use.
///
/// It is closed if this is dropped, for example because the caller stopped waiting. Otherwise, the next
/// request would get the answer to this one.
pub struct Lease<'a> {
    pool: &'a Pool,
    pub connection: Connection,
    _place: SemaphorePermit<'a>,
}

impl Lease<'_> {
    /// Keeps the connection for another request.
    pub fn give_back(self) {
        let mut idle = self.pool.lock();
        idle.retain(|(_, since)| since.elapsed() < MAX_IDLE);
        idle.push((self.connection, Instant::now()));
    }
}
