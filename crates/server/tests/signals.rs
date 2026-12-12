//! Runs the real server binary to check how it responds to operating-system signals.
#![cfg(unix)]

use std::{
    io::{BufRead, BufReader, Read},
    process::{Child, Command, Stdio},
};

use tempfile::tempdir;

/// Kills the server if a test fails before it exits.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn assert_clean_shutdown_on(signal: &str) {
    let directory = tempdir().unwrap();
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_nova-server"))
            .env_clear()
            .args(["--no-banner", "--listen", "127.0.0.1:0", "--data-dir"])
            .arg(directory.path())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut output = BufReader::new(server.0.stdout.take().unwrap());
    let mut line = String::new();
    while !line.contains("Nova is ready") {
        line.clear();
        assert_ne!(output.read_line(&mut line).unwrap(), 0, "server exited");
    }

    let sent = Command::new("kill")
        .args([signal, &server.0.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());

    let mut rest = String::new();
    output.read_to_string(&mut rest).unwrap();
    assert!(server.0.wait().unwrap().success());
    assert!(rest.contains("Nova shutdown complete"), "{rest}");
}

#[test]
fn sigterm_shuts_down_cleanly() {
    assert_clean_shutdown_on("-TERM");
}

#[test]
fn sigint_shuts_down_cleanly() {
    assert_clean_shutdown_on("-INT");
}
