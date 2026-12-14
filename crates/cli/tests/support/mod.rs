//! A server in the process of the test, and the real `nova-cli` binary.

use std::{net::SocketAddr, path::Path, process::Command, sync::Arc};

use nova_engine::Engine;
use nova_server::{ServerLimits, serve_with_limits_until_shutdown};
use tokio::{net::TcpListener, runtime::Runtime, sync::oneshot, task::JoinHandle};

pub struct Server {
    runtime: Runtime,
    pub address: SocketAddr,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl Server {
    /// Starts a server. Port 0 stands for any that is unused.
    pub fn start(data_directory: &Path, address: SocketAddr) -> Self {
        Self::start_with_limits(data_directory, address, ServerLimits::default())
    }

    pub fn start_with_limits(
        data_directory: &Path,
        address: SocketAddr,
        limits: ServerLimits,
    ) -> Self {
        let runtime = Runtime::new().unwrap();
        let listener = runtime.block_on(TcpListener::bind(address)).unwrap();
        let address = listener.local_addr().unwrap();
        let engine = Arc::new(Engine::open(data_directory).unwrap());
        let (shutdown, receiver) = oneshot::channel();
        let task = runtime.spawn(async move {
            let stopped = serve_with_limits_until_shutdown(listener, engine, limits, async {
                let _ = receiver.await;
                Ok(())
            });
            stopped.await.unwrap();
        });
        Self {
            runtime,
            address,
            shutdown,
            task,
        }
    }

    /// Stops the server like a signal does, and returns when its port and files are free.
    pub fn stop(self) {
        self.shutdown.send(()).unwrap();
        self.runtime.block_on(self.task).unwrap();
    }
}

pub fn nova_cli(address: SocketAddr) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nova-cli"));
    command
        .env_clear()
        .args(["--address", &address.to_string()]);
    // Says where the results of a coverage report go. They end up in the current directory without it.
    if let Some(file) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", file);
    }
    command
}
