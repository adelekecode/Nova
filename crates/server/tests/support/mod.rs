//! Runs the real server binary for tests that need a separate process.

use std::{
    io::{BufRead, BufReader},
    net::SocketAddr,
    path::Path,
    process::{Child, ChildStdout, Command, Stdio},
};

#[cfg(unix)]
use std::{io::Read, process::ExitStatus};

/// A running server process, killed when dropped so a failed test leaves nothing behind.
pub struct ServerProcess {
    child: Child,
    output: BufReader<ChildStdout>,
}

impl ServerProcess {
    /// Starts a server on an unused port without waiting for it to be ready.
    #[allow(
        dead_code,
        reason = "each test binary uses a different subset of this module"
    )]
    pub fn spawn(data_directory: &Path) -> Self {
        Self::spawn_with(data_directory, &[])
    }

    /// Starts a server like [`ServerProcess::spawn`], with additional arguments. They can have another address.
    pub fn spawn_with(data_directory: &Path, arguments: &[&str]) -> Self {
        Self::start(
            Command::new(env!("CARGO_BIN_EXE_nova-server")),
            data_directory,
            arguments,
        )
    }

    /// Starts a server like [`ServerProcess::spawn_with`], after shell commands that limit what the
    /// operating system lets it do.
    #[cfg(unix)]
    #[allow(
        dead_code,
        reason = "each test binary uses a different subset of this module"
    )]
    pub fn spawn_limited(limits: &str, data_directory: &Path, arguments: &[&str]) -> Self {
        let mut shell = Command::new("/bin/sh");
        let script = format!(r#"{limits}; exec "$0" "$@""#);
        shell.args(["-c", &script, env!("CARGO_BIN_EXE_nova-server")]);
        Self::start(shell, data_directory, arguments)
    }

    fn start(mut command: Command, data_directory: &Path, arguments: &[&str]) -> Self {
        if !arguments.contains(&"--listen") {
            command.args(["--listen", "127.0.0.1:0"]);
        }
        // Only Nova's own settings would change what is tested. Others stay, such as the options of a sanitizer, and the
        // path where it finds the program that names functions in its reports.
        for (name, _) in std::env::vars_os() {
            if name.to_str().is_none_or(|name| name.starts_with("NOVA_")) {
                command.env_remove(name);
            }
        }
        let mut child = command
            .env("NO_COLOR", "1")
            .args(["--no-banner", "--data-dir"])
            .arg(data_directory)
            .args(arguments)
            .stdout(Stdio::piped())
            .spawn()
            .expect("start server");
        let output = BufReader::new(child.stdout.take().expect("server output"));
        Self { child, output }
    }

    /// Waits until the server accepts connections and returns its address.
    #[allow(
        dead_code,
        reason = "each test binary uses a different subset of this module"
    )]
    pub fn wait_until_ready(&mut self) -> SocketAddr {
        self.wait_for_address("Nova is ready", "address=")
    }

    /// Waits until the server answers status requests and returns the address for them.
    #[allow(
        dead_code,
        reason = "each test binary uses a different subset of this module"
    )]
    pub fn wait_for_status_address(&mut self) -> SocketAddr {
        self.wait_for_address("Nova answers status requests", "status_address=")
    }

    /// Waits until the server accepts requests over HTTP and returns the address for them. This comes before
    /// [`ServerProcess::wait_until_ready`].
    #[allow(
        dead_code,
        reason = "each test binary uses a different subset of this module"
    )]
    pub fn wait_for_http_address(&mut self) -> SocketAddr {
        self.wait_for_address("Nova accepts requests over HTTP", "http_address=")
    }

    /// Waits until the server accepts encrypted connections and returns the address for them. This comes before
    /// [`ServerProcess::wait_until_ready`].
    #[allow(
        dead_code,
        reason = "each test binary uses a different subset of this module"
    )]
    pub fn wait_for_tls_address(&mut self) -> SocketAddr {
        self.wait_for_address("Nova accepts encrypted connections", "tls_address=")
    }

    fn wait_for_address(&mut self, message: &str, field: &str) -> SocketAddr {
        let mut line = String::new();
        loop {
            line.clear();
            let read = self.output.read_line(&mut line).expect("read output");
            assert_ne!(read, 0, "server exited before it was ready");
            if line.contains(message) {
                return line
                    .split_whitespace()
                    .find_map(|word| word.strip_prefix(field))
                    .expect("address in ready message")
                    .parse()
                    .expect("valid address");
            }
        }
    }

    /// Sends a signal such as `-TERM`.
    #[cfg(unix)]
    #[allow(
        dead_code,
        reason = "each test binary uses a different subset of this module"
    )]
    pub fn signal(&self, signal: &str) {
        let sent = Command::new("kill")
            .args([signal, &self.child.id().to_string()])
            .status()
            .expect("run kill");
        assert!(sent.success());
    }

    /// Ends the process with `SIGKILL`, which it cannot observe or clean up after.
    pub fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// Waits for the server to exit and returns its status and remaining output.
    #[cfg(unix)]
    #[allow(
        dead_code,
        reason = "each test binary uses a different subset of this module"
    )]
    pub fn wait_for_exit(&mut self) -> (ExitStatus, String) {
        let mut output = String::new();
        self.output
            .read_to_string(&mut output)
            .expect("read output");
        (self.child.wait().expect("wait for server"), output)
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        self.kill();
    }
}
