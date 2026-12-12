//! A temporary Nova server for benchmarks that don't target a running one.

use std::{
    fs,
    net::SocketAddr,
    path::Path,
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
};

use anyhow::{Context, anyhow};
use nova_engine::Engine;
use nova_server::serve_until_shutdown;
use tempfile::TempDir;
use tokio::{
    net::TcpListener,
    runtime::Runtime,
    sync::{Mutex, oneshot},
};

/// A server with its own runtime and an empty database, which is deleted afterwards.
///
/// The separate runtime keeps load generation and request handling from sharing worker threads.
pub struct LocalServer {
    address: SocketAddr,
    shutdown: oneshot::Sender<()>,
    thread: JoinHandle<anyhow::Result<()>>,
    _directory: TempDir,
}

impl LocalServer {
    pub fn start(parent: &Path) -> anyhow::Result<Self> {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
        let directory = tempfile::tempdir_in(parent)?;
        let engine = Arc::new(Mutex::new(Engine::open(directory.path())?));
        let (shutdown, shutdown_requested) = oneshot::channel();
        let (address_sender, address_receiver) = mpsc::channel();

        let thread = thread::spawn(move || {
            Runtime::new()?.block_on(async {
                let listener = TcpListener::bind("127.0.0.1:0").await?;
                let _ = address_sender.send(listener.local_addr()?);
                serve_until_shutdown(listener, engine, async {
                    let _ = shutdown_requested.await;
                    Ok(())
                })
                .await
            })
        });
        let address = address_receiver
            .recv()
            .context("benchmark server failed to start")?;
        Ok(Self {
            address,
            shutdown,
            thread,
            _directory: directory,
        })
    }

    pub const fn address(&self) -> SocketAddr {
        self.address
    }

    pub fn stop(self) -> anyhow::Result<()> {
        let _ = self.shutdown.send(());
        self.thread
            .join()
            .map_err(|_| anyhow!("benchmark server panicked"))?
    }
}
