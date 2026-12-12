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

    /// Starts a server like [`ServerProcess::spawn`], with additional arguments.
    pub fn spawn_with(data_directory: &Path, arguments: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_nova-server"))
            .env_clear()
            .env("NO_COLOR", "1")
            .args(["--no-banner", "--listen", "127.0.0.1:0", "--data-dir"])
            .arg(data_directory)
            .args(arguments)
            .stdout(Stdio::piped())
            .spawn()
            .expect("start server");
        let output = BufReader::new(child.stdout.take().expect("server output"));
        Self { child, output }
    }

    /// Waits until the server accepts connections and returns its address.
    pub fn wait_until_ready(&mut self) -> SocketAddr {
        let mut line = String::new();
        loop {
            line.clear();
            let read = self.output.read_line(&mut line).expect("read output");
            assert_ne!(read, 0, "server exited before it was ready");
            if line.contains("Nova is ready") {
                return line
                    .split_whitespace()
                    .find_map(|field| field.strip_prefix("address="))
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
