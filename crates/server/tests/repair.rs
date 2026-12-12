//! Runs the real server binary's `repair` command against damaged databases.

mod support;

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use nova_engine::Engine;
use nova_types::{Point, SeriesKey};
use support::ServerProcess;
use tempfile::{TempDir, tempdir};

fn run(data_directory: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nova-server"))
        .env_clear()
        .env("NO_COLOR", "1")
        .args(arguments)
        .arg("--data-dir")
        .arg(data_directory)
        .output()
        .unwrap()
}

/// Creates a database of three writes whose second write is damaged.
fn damaged_database() -> TempDir {
    let directory = tempdir().unwrap();
    let series = "cpu".parse::<SeriesKey>().unwrap();
    let engine = Engine::open(directory.path()).unwrap();
    let mut lengths = Vec::new();
    for timestamp in [100, 200, 300] {
        engine
            .write(series.clone(), &Point::new(timestamp, 1.5))
            .unwrap();
        lengths.push(fs::read(engine.wal_path()).unwrap().len());
    }
    let wal_path = engine.wal_path().to_owned();
    drop(engine);

    let mut log = fs::read(&wal_path).unwrap();
    log[lengths[1] - 1] ^= 1;
    fs::write(wal_path, log).unwrap();
    directory
}

#[test]
fn damaged_database_can_be_checked_repaired_and_started() {
    let directory = damaged_database();
    let wal_path = directory.path().join("nova.wal");
    let damaged = fs::read(&wal_path).unwrap();

    let refused = run(directory.path(), &["--listen", "127.0.0.1:0"]);
    assert_eq!(refused.status.code(), Some(1));
    let message = String::from_utf8(refused.stderr).unwrap();
    assert!(message.contains("nova-server repair"), "{message}");

    let check = run(directory.path(), &["repair"]);
    let output = String::from_utf8(check.stdout).unwrap();
    assert_eq!(check.status.code(), Some(2), "{output}");
    assert!(output.contains("2 points in 2 writes"), "{output}");
    assert!(output.contains("checksum mismatch"), "{output}");
    assert_eq!(fs::read(&wal_path).unwrap(), damaged);

    let repair = run(directory.path(), &["repair", "--apply"]);
    assert_eq!(repair.status.code(), Some(0));
    let backup = directory.path().join("nova.wal.damaged-1");
    assert_eq!(fs::read(backup).unwrap(), damaged);
    assert_eq!(run(directory.path(), &["repair"]).status.code(), Some(0));

    let mut server = ServerProcess::spawn(directory.path());
    server.wait_until_ready();
    assert_eq!(run(directory.path(), &["repair"]).status.code(), Some(1));
    server.kill();
    let engine = Engine::open(directory.path()).unwrap();
    assert_eq!(
        engine
            .range(&"cpu".parse::<SeriesKey>().unwrap(), 0, 400)
            .unwrap(),
        vec![Point::new(100, 1.5), Point::new(300, 1.5)]
    );
}
