//! A server in the process of the test, and the real `nova-cli` binary.

use std::{
    fmt::Debug,
    io::ErrorKind,
    net::SocketAddr,
    path::Path,
    process::Command,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use nova_engine::{Engine, EngineError};
use nova_server::{Monitor, Password, ServerLimits, serve_monitored};
use tokio::{net::TcpListener, runtime::Runtime, sync::oneshot, task::JoinHandle};

#[allow(dead_code, reason = "not every test uses it")]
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

    /// Starts a server that can make backups.
    #[allow(dead_code, reason = "not every test uses it")]
    pub fn start_with_backups(data_directory: &Path, backups: &Path) -> Self {
        let address = "127.0.0.1:0".parse().unwrap();
        let limits = ServerLimits::default();
        Self::open(data_directory, address, limits, None, Some(backups))
    }

    pub fn start_with(
        data_directory: &Path,
        address: SocketAddr,
        limits: ServerLimits,
        password: Option<&str>,
    ) -> Self {
        Self::open(data_directory, address, limits, password, None)
    }

    fn open(
        data_directory: &Path,
        address: SocketAddr,
        limits: ServerLimits,
        password: Option<&str>,
        backups: Option<&Path>,
    ) -> Self {
        let password = password.map(|password| Password::new(password.to_owned()).unwrap());
        let runtime = Runtime::new().unwrap();
        // Another test can have got the port of a server that was stopped.
        let listener = retry(
            || runtime.block_on(TcpListener::bind(address)),
            |error| error.kind() == ErrorKind::AddrInUse,
        );
        let address = listener.local_addr().unwrap();
        // A process that another test is just starting has copies of all open files for a moment. One of them can
        // be the lock of a server that was stopped.
        let engine = retry(
            || Engine::open(data_directory),
            |error| matches!(error, EngineError::DataDirectoryLocked(_)),
        );
        if let Some(backups) = backups {
            engine.set_backup_directory(backups.to_owned());
        }
        let engine = Arc::new(engine);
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
    #[allow(dead_code, reason = "not every test uses it")]
    pub fn stop(self) {
        self.shutdown.send(()).unwrap();
        self.runtime.block_on(self.task).unwrap();
    }
}

/// Tries something again for a while, as long as it fails for a reason that goes away.
fn retry<T, E: Debug>(
    mut attempt: impl FnMut() -> Result<T, E>,
    is_temporary: impl Fn(&E) -> bool,
) -> T {
    let started = Instant::now();
    loop {
        match attempt() {
            Err(error) if is_temporary(&error) && started.elapsed() < Duration::from_secs(20) => {
                thread::sleep(Duration::from_millis(20));
            }
            result => return result.unwrap(),
        }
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
