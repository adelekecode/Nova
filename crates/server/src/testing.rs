//! A server for tests whose clients are connected through pipes.

use std::{sync::Arc, time::Duration};

use nova_engine::Engine;
use tempfile::{TempDir, tempdir};
use tokio::{
    io::{AsyncRead, AsyncReadExt, DuplexStream, duplex, split},
    sync::watch,
    task::JoinSet,
    time::timeout,
};

use crate::{ServerLimits, Services, connection::serve, monitor::Monitor, slots::Slots};

pub struct TestServer {
    pub services: Services,
    pub monitor: Arc<Monitor>,
    limits: ServerLimits,
    slots: Arc<Slots>,
    shutdown: watch::Sender<bool>,
    connections: JoinSet<anyhow::Result<()>>,
    _directory: TempDir,
}

impl TestServer {
    pub fn start(limits: ServerLimits) -> Self {
        let directory = tempdir().unwrap();
        let engine = Arc::new(Engine::open(directory.path()).unwrap());
        let monitor = Arc::new(Monitor::default());
        let (services, _) = Services::start(&engine, limits, None, &monitor, None);
        monitor.start(&engine, limits, None, None);
        Self {
            services,
            monitor,
            limits,
            slots: Slots::new(1000, limits.client_idle_timeout, false),
            shutdown: watch::channel(false).0,
            connections: JoinSet::new(),
            _directory: directory,
        }
    }

    /// Connects a client. What one side sends waits in a pipe of some bytes until the other reads it.
    pub fn connect(&mut self, pipe: usize) -> DuplexStream {
        let slot = self.slots.enter([127, 0, 0, 1].into()).unwrap();
        let (client, stream) = duplex(pipe);
        let (services, limits) = (self.services.clone(), self.limits);
        let receiver = self.shutdown.subscribe();
        self.connections.spawn(async move {
            let (reader, writer) = split(stream);
            serve(reader, writer, &services, receiver, limits, &slot).await
        });
        client
    }

    /// Does what the server does first when it stops.
    pub fn stop(&self) {
        let _ = self.shutdown.send(true);
        self.services.changes.stop();
    }
}

/// Returns the next line that the server sends.
pub async fn line(client: &mut (impl AsyncRead + Unpin)) -> String {
    let mut answer = Vec::new();
    while !answer.ends_with(b"\n") {
        let read = timeout(Duration::from_secs(20), client.read_u8());
        answer.push(read.await.expect("an answer").expect("a whole line"));
    }
    String::from_utf8(answer).unwrap()
}

/// Waits until something is so.
pub async fn until(what: &str, mut is_so: impl FnMut() -> bool) {
    let waiting = async {
        while !is_so() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let is_reached = timeout(Duration::from_secs(20), waiting).await.is_ok();
    assert!(is_reached, "{what}");
}
