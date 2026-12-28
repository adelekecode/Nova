//! Runs the real server binary for tests that need a separate process.

use std::{
    io::{BufRead, BufReader},
    net::SocketAddr,
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc::{Receiver, RecvTimeoutError, channel},
    thread,
    time::{Duration, Instant},
};

/// How long a server may take to start, to stop, or to write what a test waits for. Far more than any needs, also with a
/// sanitizer, so that a server that hangs fails its test and shows what it wrote.
const PATIENCE: Duration = Duration::from_secs(5 * 60);

/// A running server process, killed when dropped so a failed test leaves nothing behind.
pub struct ServerProcess {
    child: Child,
    /// The lines that it writes. A thread takes them as they come, so that the server never waits for a test to read.
    lines: Receiver<String>,
    /// What tests have read of them.
    read: String,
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

    /// Starts another build's server, such as that of an earlier release, like [`ServerProcess::spawn_with`].
    #[allow(
        dead_code,
        reason = "each test binary uses a different subset of this module"
    )]
    pub fn spawn_program(program: &Path, data_directory: &Path, arguments: &[&str]) -> Self {
        Self::start(Command::new(program), data_directory, arguments)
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
        let mut output = BufReader::new(child.stdout.take().expect("server output"));
        let (sender, lines) = channel();
        thread::spawn(move || {
            loop {
                let mut line = String::new();
                let read = output.read_line(&mut line).expect("read output");
                if read == 0 || sender.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            lines,
            read: String::new(),
        }
    }

    /// Returns the next line that the server writes, or `None` once it has exited. Fails the test if it does neither
    /// until `deadline`.
    fn next_line(&mut self, deadline: Instant) -> Option<String> {
        let left = deadline.saturating_duration_since(Instant::now());
        match self.lines.recv_timeout(left) {
            Ok(line) => {
                self.read.push_str(&line);
                Some(line)
            }
            Err(RecvTimeoutError::Disconnected) => None,
            Err(RecvTimeoutError::Timeout) => {
                self.kill();
                panic!(
                    "the server didn't do what the test waits for within {PATIENCE:?}. It wrote:\n{}",
                    self.read
                );
            }
        }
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

    /// Waits until the server accepts connections like [`ServerProcess::wait_until_ready`], and returns its address
    /// with what it wrote until then. If it exits first, returns everything that it wrote.
    #[allow(
        dead_code,
        reason = "each test binary uses a different subset of this module"
    )]
    pub fn ready_or_output(&mut self) -> Result<(SocketAddr, String), String> {
        let (_, written) = self.read_until(&["Nova is ready"])?;
        Ok((ready_address(&written), written))
    }

    /// Reads what the server writes until a line has one of `texts`, and returns which one with all that it read. If
    /// the server exits first, returns everything that it wrote.
    #[allow(
        dead_code,
        reason = "each test binary uses a different subset of this module"
    )]
    pub fn read_until(&mut self, texts: &[&str]) -> Result<(usize, String), String> {
        let deadline = Instant::now() + PATIENCE;
        let mut written = String::new();
        while let Some(line) = self.next_line(deadline) {
            written.push_str(&line);
            if let Some(found) = texts.iter().position(|text| line.contains(text)) {
                return Ok((found, written));
            }
        }
        Err(written)
    }

    fn wait_for_address(&mut self, message: &str, field: &str) -> SocketAddr {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let line = self.next_line(deadline);
            let line = line.expect("server exited before it was ready");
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
    #[allow(
        dead_code,
        reason = "each test binary uses a different subset of this module"
    )]
    pub fn wait_for_exit(&mut self) -> (ExitStatus, String) {
        let deadline = Instant::now() + PATIENCE;
        let mut output = String::new();
        while let Some(line) = self.next_line(deadline) {
            output.push_str(&line);
        }
        (self.child.wait().expect("wait for server"), output)
    }
}

/// The address in the last message that the server is ready, in what it wrote.
#[allow(
    dead_code,
    reason = "each test binary uses a different subset of this module"
)]
pub fn ready_address(written: &str) -> SocketAddr {
    let line = written
        .lines()
        .rfind(|line| line.contains("Nova is ready"))
        .expect("a message that the server is ready");
    line.split_whitespace()
        .find_map(|word| word.strip_prefix("address="))
        .expect("address in ready message")
        .parse()
        .expect("valid address")
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        self.kill();
    }
}
