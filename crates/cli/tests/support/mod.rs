//! A server in the process of the test, and the real `nova-cli` binary.

use std::{
    io::ErrorKind,
    net::SocketAddr,
    path::Path,
    process::Command,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use nova_engine::Engine;
use nova_server::{Monitor, Password, ServerLimits, serve_monitored};
use tokio::{net::TcpListener, runtime::Runtime, sync::oneshot, task::JoinHandle};

pub struct Server {
    runtime: Runtime,
    pub address: SocketAddr,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl Server {
    /// Starts a server without a password. Port 0 stands for any that is unused.
    #[allow(dead_code, reason = "not every test uses it")]
    pub fn start(data_directory: &Path, address: SocketAddr) -> Self {
        Self::start_with(data_directory, address, ServerLimits::default(), None)
    }

    pub fn start_with(
        data_directory: &Path,
        address: SocketAddr,
        limits: ServerLimits,
        password: Option<&str>,
    ) -> Self {
        let password = password.map(|password| Password::new(password.to_owned()).unwrap());
        let runtime = Runtime::new().unwrap();
        let started = Instant::now();
        let listener = loop {
            match runtime.block_on(TcpListener::bind(address)) {
                // Another test can have got the port of a server that was stopped.
                Err(error)
                    if error.kind() == ErrorKind::AddrInUse
                        && started.elapsed() < Duration::from_secs(20) =>
                {
                    thread::sleep(Duration::from_millis(20));
                }
                result => break result.unwrap(),
            }
        };
        let address = listener.local_addr().unwrap();
        let engine = Arc::new(Engine::open(data_directory).unwrap());
        let (shutdown, receiver) = oneshot::channel();
        let task = runtime.spawn(async move {
            let monitor = Arc::new(Monitor::default());
            let stopped = async {
                let _ = receiver.await;
                Ok(())
            };
            serve_monitored(
                listener,
                engine,
                limits,
                password.as_ref(),
                monitor,
                stopped,
            )
            .await
            .unwrap();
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
