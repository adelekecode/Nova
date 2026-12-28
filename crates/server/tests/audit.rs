//! Runs the real server binary with a file for the record of administrative commands.
#![cfg(unix)]

mod support;

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::{SocketAddr, TcpStream},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output},
    thread,
};

use serde_json::Value;
use support::ServerProcess;
use tempfile::tempdir;

fn ask(address: SocketAddr, request: &str) -> String {
    let mut stream = TcpStream::connect(address).unwrap();
    writeln!(stream, "{request}").unwrap();
    let mut answer = String::new();
    BufReader::new(stream).read_line(&mut answer).unwrap();
    answer.trim_end().to_owned()
}

/// Returns the command and the result of each entry in the file.
fn entries(file: &Path) -> Vec<(String, String)> {
    let text = fs::read_to_string(file).unwrap();
    let entries = text.lines().map(|line| {
        let entry: Value = serde_json::from_str(line).unwrap();
        let text = |name: &str| entry[name].as_str().unwrap().to_owned();
        (text("command"), text("result"))
    });
    entries.collect()
}

fn run(arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nova-server"))
        .env_clear()
        .env("NO_COLOR", "1")
        .args(arguments)
        .output()
        .unwrap()
}

#[test]
fn a_command_is_in_the_file_once_it_is_answered() {
    let directory = tempdir().unwrap();
    let data = directory.path().join("data");
    let file = directory.path().join("audit.json");
    let path = file.to_str().unwrap();
    let expected = [
        ("DELETE cpu 1 5", "OK"),
        ("RETENTION REMOVE cpu", "UNKNOWN_RULE"),
    ]
    .map(|(command, result)| (command.to_owned(), result.to_owned()));
    let mut server = ServerProcess::spawn_with(&data, &["--audit-file", path]);
    let address = server.wait_until_ready();
    assert_eq!(ask(address, "WRITE cpu 1 48.25"), "OK");
    assert_eq!(ask(address, "DELETE cpu 1 5"), "OK");
    assert_eq!(entries(&file), expected[..1]);
    assert!(ask(address, "RETENTION REMOVE cpu").starts_with("ERR UNKNOWN_RULE"));
    // Nothing that was answered is lost with the process.
    server.kill();
    assert_eq!(entries(&file), expected);
    let mode = fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);

    let repaired = run(&[
        "--audit-file",
        path,
        "repair",
        "--apply",
        "--data-dir",
        data.to_str().unwrap(),
    ]);
    let shown = String::from_utf8_lossy(&repaired.stdout).into_owned()
        + &String::from_utf8_lossy(&repaired.stderr);
    assert!(repaired.status.success(), "{shown}");
    let last = entries(&file).pop().unwrap();
    assert_eq!(last, ("repair --apply".to_owned(), "OK".to_owned()));
}

/// Lines of several clients are written together, but each is still there before its own client has the answer.
#[test]
fn commands_of_many_clients_are_in_the_file_once_they_are_answered() {
    const CLIENTS: usize = 12;
    const EACH: usize = 15;
    let directory = tempdir().unwrap();
    let file = directory.path().join("audit.json");
    let data = directory.path().join("data");
    let mut server = ServerProcess::spawn_with(&data, &["--audit-file", file.to_str().unwrap()]);
    let address = server.wait_until_ready();
    assert_eq!(ask(address, "WRITE cpu 1 48.25"), "OK");
    thread::scope(|scope| {
        for client in 0..CLIENTS {
            let file = &file;
            scope.spawn(move || {
                for number in 0..EACH {
                    let command = format!("DELETE cpu {client} {}", 100 + number);
                    assert_eq!(ask(address, &command), "OK");
                    // The end of the file may be a line that is being written.
                    let text = fs::read_to_string(file).unwrap();
                    let entry = format!(r#""command":"{command}","result":"OK"}}"#);
                    assert!(text.contains(&(entry + "\n")), "{command}");
                }
            });
        }
    });
    server.kill();
    let text = fs::read_to_string(&file).unwrap();
    let numbers = text.lines().map(|line| {
        let entry: Value = serde_json::from_str(line).unwrap();
        usize::try_from(entry["number"].as_u64().unwrap()).unwrap()
    });
    // Once each, and in the order of the record.
    assert!(numbers.eq(1..=CLIENTS * EACH));
}

#[test]
fn a_server_starts_without_the_file_and_not_with_one_among_its_data() {
    let directory = tempdir().unwrap();
    let data = directory.path().join("data");
    let missing = directory.path().join("missing/audit.json");
    let mut server = ServerProcess::spawn_with(&data, &["--audit-file", missing.to_str().unwrap()]);
    let address = server.wait_until_ready();
    assert_eq!(ask(address, "DELETE cpu ALL"), "OK");
    assert!(ask(address, "AUDIT").ends_with("OK 1 \"DELETE cpu ALL\""));
    server.kill();

    let data = data.to_str().unwrap();
    let file = format!("{data}/new/../audit.json");
    let refused = run(&["check-config", "--data-dir", data, "--audit-file", &file]);
    assert!(!refused.status.success());
    let message = String::from_utf8_lossy(&refused.stderr);
    assert!(message.contains("audit_file can't be used"), "{message}");
}
