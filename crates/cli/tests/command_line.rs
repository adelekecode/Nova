//! Runs the real `nova-cli` binary against a server in this process.

mod support;

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::Stdio,
};

use support::{Server, nova_cli};
use tempfile::tempdir;

#[test]
fn commands_work_after_the_server_was_restarted() {
    let directory = tempdir().unwrap();
    let server = Server::start(directory.path(), "127.0.0.1:0".parse().unwrap());
    let address = server.address;
    let mut cli = nova_cli(address)
        .arg("--raw")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = cli.stdin.take().unwrap();
    let mut answers = BufReader::new(cli.stdout.take().unwrap()).lines();
    let mut run = |command: &str| {
        writeln!(input, "{command}").unwrap();
        answers.next().unwrap().unwrap()
    };

    assert_eq!(run("WRITE cpu 1 2.5"), "OK");
    server.stop();
    let server = Server::start(directory.path(), address);
    assert_eq!(run("WRITE cpu 2 3.5"), "OK");
    assert_eq!(run("RANGE cpu 0 9"), "POINTS 2 1 2.5;2 3.5");
    server.stop();

    // Without a server, commands from a pipe stop at the first that can't be sent.
    writeln!(input, "\nPING").unwrap();
    drop(input);
    let result = cli.wait_with_output().unwrap();
    assert_eq!(result.status.code(), Some(1));
    let error = String::from_utf8(result.stderr).unwrap();
    assert!(error.contains("stopped at line 5 of the input"), "{error}");
    assert!(error.contains("could not connect to Nova"), "{error}");
}

#[test]
fn says_how_to_start_a_server_if_there_is_none() {
    // Bound but not listening: connections are refused, and no server of another test gets the port meanwhile.
    let reserved = tokio::net::TcpSocket::new_v4().unwrap();
    reserved.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let unused = reserved.local_addr().unwrap();
    let result = nova_cli(unused).arg("PING").output().unwrap();
    assert_eq!(result.status.code(), Some(1));
    let error = String::from_utf8(result.stderr).unwrap();
    assert!(error.contains("Start the server"), "{error}");
}

#[test]
fn other_programs_can_read_the_output() {
    let directory = tempdir().unwrap();
    let server = Server::start(directory.path(), "127.0.0.1:0".parse().unwrap());
    let run = |flag: &str, command: &str| {
        let words = command.split(' ');
        let result = nova_cli(server.address)
            .arg(flag)
            .args(words)
            .output()
            .unwrap();
        (
            result.status.code().unwrap(),
            String::from_utf8(result.stdout).unwrap(),
            String::from_utf8(result.stderr).unwrap(),
        )
    };

    assert_eq!(run("--json", "WRITE cpu{a=\"1\"} -1h 2.5").1, "\"OK\"\n");
    let (status, json, _) = run("--json", "QUERY cpu -2h now LAST 1");
    assert_eq!(status, 0);
    let json: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(json[0]["labels"]["a"], "1");
    assert_eq!(json[0]["points"][0]["value"], 2.5);
    assert!(json[0]["points"][0]["timestamp"].as_i64() > Some(1_700_000_000_000));

    let (_, csv, _) = run("--csv", "QUERY cpu -2h now COUNT");
    let lines: Vec<_> = csv.lines().collect();
    assert_eq!(lines[0], "series,timestamp,value");
    assert!(lines[1].starts_with(r#""cpu{a=""1""}","#), "{csv}");
    assert!(lines[1].ends_with(",1"), "{csv}");

    // Errors can be told apart from data, also by the exit status.
    let refused = "WRITE cpu yesterday 1";
    let (status, json, _) = run("--json", refused);
    assert_eq!(status, 1);
    let json: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(json["error"]["code"], "INVALID_NUMBER");
    let (status, csv, error) = run("--csv", refused);
    assert_eq!((status, csv.as_str()), (1, ""));
    assert!(error.starts_with("ERR INVALID_NUMBER "), "{error}");

    for command in ["CLEAR", "HELP", "DOCTOR", "INFO", refused] {
        for flag in ["--no-history", "--json", "--csv", "--raw"] {
            let (_, output, error) = run(flag, command);
            let is_text = |text: &str| text.chars().all(|c| c == '\n' || !c.is_control());
            assert!(is_text(&output) && is_text(&error), "{flag} {command}");
        }
    }
    server.stop();
}

#[test]
fn charts_and_measurements_work_without_a_terminal() {
    let directory = tempdir().unwrap();
    let server = Server::start(directory.path(), "127.0.0.1:0".parse().unwrap());
    let run = |arguments: &[&str]| {
        let result = nova_cli(server.address).args(arguments).output().unwrap();
        let output = String::from_utf8(result.stdout).unwrap();
        assert!(!output.contains(|c: char| c.is_control() && c != '\n'));
        let error = String::from_utf8(result.stderr).unwrap();
        (result.status.code(), output, error)
    };
    run(&[
        "BATCH", "cpu", "0", "1", "cpu", "500", "90", "cpu", "999", "2.5",
    ]);

    let (status, chart, _) = run(&["CHART", "cpu", "0", "1000"]);
    assert_eq!(status, Some(0));
    assert!(
        chart.starts_with("cpu  last 2.5, lowest 1, highest 90\n"),
        "{chart}"
    );
    assert!(chart.contains("1970-01-01 00:00:01 UTC\n"), "{chart}");
    let (status, chart, _) = run(&["CHART", "cpu", "0", "1000", "COUNT", "EVERY", "1s"]);
    assert_eq!(status, Some(0));
    assert!(chart.contains("last 3, lowest 3, highest 3\n"), "{chart}");
    let (status, _, error) = run(&["CHART", "cpu", "0", "1000", "MEDIAN"]);
    assert_eq!(status, Some(1));
    assert!(error.contains("INVALID_OPERATION"), "{error}");

    for view in ["LIVE cpu", "TOP"] {
        let (status, output, error) = run(&view.split(' ').collect::<Vec<_>>());
        assert_eq!((status, output.as_str()), (Some(1), ""), "{view}");
        assert!(error.contains("needs a terminal"), "{error}");
    }

    let (status, latency, _) = run(&["--json", "LATENCY", "100ms"]);
    assert_eq!(status, Some(0));
    let latency: serde_json::Value = serde_json::from_str(&latency).unwrap();
    assert!(latency["answers"].as_u64() > Some(0), "{latency}");
    assert!(
        latency["max_us"].as_u64() >= latency["min_us"].as_u64(),
        "{latency}"
    );
    server.stop();
}

/// `cron` and scripts have nothing else to go by.
#[test]
fn the_exit_status_says_how_a_backup_ended() {
    let (directory, backups) = (tempdir().unwrap(), tempdir().unwrap());
    let server = Server::start_with_backups(directory.path(), backups.path());
    let run = |address, arguments: &[&str]| {
        let result = nova_cli(address).args(arguments).output().unwrap();
        let output = String::from_utf8(result.stdout).unwrap();
        let error = String::from_utf8(result.stderr).unwrap();
        (result.status.code(), output, error)
    };
    run(server.address, &["WRITE", "cpu", "1", "2"]);
    let (status, output, error) = run(server.address, &["--raw", "BACKUP", "START", "a"]);
    assert_eq!((status, error.as_str()), (Some(0), ""));
    assert!(output.starts_with("BACKUP a 1 "), "{output}");
    let (status, output, _) = run(server.address, &["BACKUP", "START", "a"]);
    assert_eq!(status, Some(1));
    assert!(output.contains("BACKUP_EXISTS"), "{output}");

    damage_first_block(&directory.path().join("segments"));
    for arguments in [
        &["--json", "BACKUP", "START"][..],
        &["BACKUP", "START", "b"],
    ] {
        let (status, output, error) = run(server.address, arguments);
        assert_eq!(status, Some(3), "{output}");
        assert!(!output.contains("WARNING"), "{output}");
        assert!(error.contains("Keep your older backups"), "{error}");
    }
    let address = server.address;
    server.stop();
    assert_eq!(run(address, &["BACKUP", "START"]).0, Some(1));
}

/// The script that deletes old backups must stop at one that lacks points, since only older ones may have them.
#[test]
fn a_backup_that_lacks_a_segment_ends_with_3() {
    let (directory, backups) = (tempdir().unwrap(), tempdir().unwrap());
    let server = Server::start_with_backups(directory.path(), backups.path());
    let run = |address, arguments: &[&str]| {
        let result = nova_cli(address).args(arguments).output().unwrap();
        let error = String::from_utf8(result.stderr).unwrap();
        (result.status.code(), error)
    };
    run(server.address, &["WRITE", "cpu", "1", "2"]);
    // It waits until the point is in a segment.
    assert_eq!(run(server.address, &["BACKUP", "START", "a"]).0, Some(0));
    server.stop();
    fs::remove_file(first_segment(&directory.path().join("segments"))).unwrap();

    let server = Server::start_with_backups(directory.path(), backups.path());
    let (status, error) = run(server.address, &["BACKUP", "START", "b"]);
    assert_eq!(status, Some(3), "{error}");
    for expected in [
        "lacks the points of 1 segment ",
        "couldn't read",
        "Keep your older backups",
    ] {
        assert!(error.contains(expected), "{error}");
    }
    server.stop();
}

/// Programs that read the output depend on its form, and a person who redirects it doesn't see it.
#[test]
fn notes_are_only_for_a_person_at_a_terminal() {
    let directory = tempdir().unwrap();
    let server = Server::start(directory.path(), "127.0.0.1:0".parse().unwrap());
    for (command, expected) in [
        ("WRITE cpu 1700000000 1", "OK\n"),
        ("QUERY cpuu 0 9", "(0 series, 0 points)\n"),
    ] {
        let words = command.split(' ');
        let result = nova_cli(server.address).args(words).output().unwrap();
        assert_eq!(String::from_utf8(result.stdout).unwrap(), expected);
        assert_eq!(String::from_utf8(result.stderr).unwrap(), "");
    }
    server.stop();
}

#[test]
fn says_what_is_wrong_with_the_command_line() {
    let run = |arguments: &[&str]| {
        let address = "127.0.0.1:1".parse().unwrap();
        let result = nova_cli(address).args(arguments).output().unwrap();
        let error = String::from_utf8(result.stderr).unwrap();
        (result.status.code(), error)
    };
    let (status, error) = run(&["-a", "hunter2", "PING"]);
    assert_eq!(status, Some(2));
    assert!(error.contains("--password-file"), "{error}");
    assert!(!error.contains("hunter2"), "{error}");
}

/// Changes a byte in the first block of the first segment in a directory, so that the block fails its checksum. In
/// version 2 of the format, the first block starts right after the header of 88 bytes.
fn damage_first_block(segments: &Path) {
    const FIRST_BLOCK: usize = 88;
    let path = first_segment(segments);
    let mut contents = fs::read(&path).unwrap();
    contents[FIRST_BLOCK] ^= 1;
    fs::write(&path, contents).unwrap();
}

/// Returns the path of a segment in a directory.
fn first_segment(segments: &Path) -> PathBuf {
    fs::read_dir(segments)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|extension| extension == "seg"))
        .unwrap()
}
