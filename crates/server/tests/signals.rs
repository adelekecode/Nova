//! Runs the real server binary to check how it responds to operating-system signals.
#![cfg(unix)]

mod support;

use support::ServerProcess;
use tempfile::tempdir;

fn assert_clean_shutdown_on(signal: &str) {
    let directory = tempdir().unwrap();
    let mut server = ServerProcess::spawn(directory.path());
    server.wait_until_ready();

    server.signal(signal);
    let (status, output) = server.wait_for_exit();
    assert!(status.success(), "{output}");
    assert!(output.contains("Nova shutdown complete"), "{output}");
}

#[test]
fn sigterm_shuts_down_cleanly() {
    assert_clean_shutdown_on("-TERM");
}

#[test]
fn sigint_shuts_down_cleanly() {
    assert_clean_shutdown_on("-INT");
}
