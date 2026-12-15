//! Runs the real `nova-cli` binary against a server with a password.

mod support;

use std::{
    fmt::Write as _,
    fs,
    io::Write as _,
    process::{Command, Output, Stdio},
};

use nova_server::ServerLimits;
use support::{Server, nova_cli};
use tempfile::tempdir;

const RIGHT: &str = "correct-horse-battery";
const WRONG: &str = "wrong-horse-battery";

/// Runs the command with this input, and checks that the password doesn't show up.
fn run(command: &mut Command, input: &str) -> (i32, String, String) {
    let mut process = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // It can end without reading the input.
    let _ = process.stdin.take().unwrap().write_all(input.as_bytes());
    let Output {
        status,
        stdout,
        stderr,
    } = process.wait_with_output().unwrap();
    let (output, error) = (
        String::from_utf8(stdout).unwrap(),
        String::from_utf8(stderr).unwrap(),
    );
    for password in [RIGHT, WRONG] {
        assert!(!output.contains(password), "{output}");
        assert!(!error.contains(password), "{error}");
    }
    (status.code().unwrap(), output, error)
}

#[test]
fn gives_the_password_to_the_server() {
    let directory = tempdir().unwrap();
    let files = tempdir().unwrap();
    let file = files.path().join("password");
    fs::write(&file, format!("{RIGHT}\n")).unwrap();
    let server = Server::start_with(
        directory.path(),
        "127.0.0.1:0".parse().unwrap(),
        ServerLimits::default(),
        Some(RIGHT),
    );
    let cli = |words: &[&str]| {
        let mut command = nova_cli(server.address);
        command.arg("--raw").args(words);
        command
    };

    // Every way to give it. A file comes before the variable.
    let (status, output, _) = run(
        cli(&["WRITE", "cpu", "1", "2"]).env("NOVA_PASSWORD", RIGHT),
        "",
    );
    assert_eq!((status, output.as_str()), (0, "OK\n"));
    let expected = (0, "POINTS 1 1 2\n".to_owned(), String::new());
    let read = ["RANGE", "cpu", "0", "9"];
    let mut command = cli(&read);
    command
        .env("NOVA_PASSWORD_FILE", &file)
        .env("NOVA_PASSWORD", WRONG);
    assert_eq!(run(&mut command, ""), expected);
    let mut command = nova_cli(server.address);
    command
        .arg("--raw")
        .arg("--password-file")
        .arg(&file)
        .args(read);
    assert_eq!(run(&mut command, ""), expected);
    let user = |name: &str| {
        let mut command = cli(&["--user", name, "INFO"]);
        run(command.env("NOVA_PASSWORD", RIGHT), "")
    };
    assert_eq!(user("default").0, 0);
    assert!(user("ann").2.contains("WRONGPASS"));
    assert!(user("ann x").2.contains("the name of a user has"));
    let script = format!("AUTH {RIGHT}\nRANGE cpu 0 9\n");
    let (status, output, _) = run(&mut cli(&[]), &script);
    assert_eq!((status, output.as_str()), (0, "OK\nPOINTS 1 1 2\n"));

    // The connections of an import log in as well.
    let mut points = "series,timestamp,value\n".to_owned();
    for time in 0..2_000 {
        writeln!(points, "mem,{time},1").unwrap();
    }
    let mut command = cli(&["IMPORT", "-", "AS", "csv"]);
    let (status, output, error) = run(command.env("NOVA_PASSWORD", RIGHT), &points);
    assert_eq!(status, 0, "{error}");
    assert!(output.starts_with("2000 points imported"), "{output}");

    // Nobody can be asked here, so it says how to give the password. A long command is refused too.
    let long = format!("BATCH{}", " cpu 1 5".repeat(10_000));
    for (words, input) in [
        (&["WRITE", "cpu", "1", "3"][..], ""),
        (&["IMPORT", "-", "AS", "csv"], points.as_str()),
        (&["EXPORT", "-", "cpu", "AS", "csv"], ""),
        (&[], "WRITE cpu 1 4\nWRITE cpu 1 5\n"),
        (&[], long.as_str()),
        (&[], "AUTH\n"),
    ] {
        let (status, _, error) = run(&mut cli(words), input);
        assert_eq!(status, 1, "{words:?}");
        assert!(error.contains("NOVA_PASSWORD_FILE"), "{words:?}: {error}");
    }
    for words in [&["WRITE", "cpu", "1", "6"][..], &["DOCTOR"]] {
        let (status, output, error) = run(cli(words).env("NOVA_PASSWORD", WRONG), "");
        assert_eq!(status, 1);
        assert!(
            format!("{output}{error}").contains("ERR WRONGPASS"),
            "{error}"
        );
    }
    let mut command = cli(&read);
    assert_eq!(run(command.env("NOVA_PASSWORD", RIGHT), ""), expected);
    server.stop();
}

/// Someone can confuse the two variables. `run` checks that the password doesn't show up.
#[test]
fn a_password_in_place_of_its_file_is_not_shown() {
    let address = "127.0.0.1:1".parse().unwrap();
    for words in [&["PING"][..], &["DOCTOR"], &["--help"], &["--port", "x"]] {
        let mut command = nova_cli(address);
        command.args(words).env("NOVA_PASSWORD_FILE", RIGHT);
        let (status, output, error) = run(&mut command, "");
        let found = format!("{output}{error}");
        if words == ["--help"] {
            assert_eq!(status, 0);
            assert!(found.contains("[env: NOVA_PASSWORD_FILE]"), "{found}");
        } else {
            assert_ne!(status, 0, "{found}");
        }
        if words == ["PING"] {
            assert!(found.contains("belongs in NOVA_PASSWORD"), "{found}");
        }
    }
    let mut command = nova_cli(address);
    command.args(["--password-file", RIGHT, "PING"]);
    assert_eq!(run(&mut command, "").0, 1);
}

/// The health check of the container depends on the exit status.
#[test]
fn doctor_tells_a_missing_password_from_a_wrong_one() {
    let directory = tempdir().unwrap();
    for (password, given, status, expected) in [
        (
            Some(RIGHT),
            Some(RIGHT),
            0,
            "the password in NOVA_PASSWORD is right",
        ),
        (Some(RIGHT), None, 0, "the server needs a password"),
        (
            Some(RIGHT),
            Some(WRONG),
            1,
            "the password in NOVA_PASSWORD is wrong",
        ),
        (None, None, 0, "the server has no password"),
        (
            None,
            Some(RIGHT),
            0,
            "the server has no password, although one was given",
        ),
    ] {
        let limits = ServerLimits::default();
        let any_port = "127.0.0.1:0".parse().unwrap();
        let server = Server::start_with(directory.path(), any_port, limits, password);
        let mut command = nova_cli(server.address);
        command
            .arg("DOCTOR")
            .envs(given.map(|given| ("NOVA_PASSWORD", given)));
        let (actual, output, _) = run(&mut command, "");
        assert!(output.contains(expected), "{output}");
        assert_eq!(actual, status, "{output}");
        assert_eq!(
            output.contains("Nova is reachable"),
            status == 0,
            "{output}"
        );
        server.stop();
    }
}

/// None of these needs a server.
#[test]
fn explains_what_does_not_work() {
    let unused = "127.0.0.1:1".parse().unwrap();
    let script = format!("AUTH {RIGHT} and more\n");
    for words in [
        &["AUTH", RIGHT][..],
        &["auth", "default", RIGHT],
        &[&script],
    ] {
        let (status, _, error) = run(nova_cli(unused).args(words), "");
        assert_eq!(status, 1);
        assert!(
            error.contains("AUTH only works in an interactive session"),
            "{error}"
        );
    }
    for option in [
        vec!["--password", RIGHT],
        vec![&*format!("--password={RIGHT}")],
    ] {
        assert_ne!(run(nova_cli(unused).args(option), "").0, 0);
    }
    let (status, _, error) = run(
        nova_cli(unused).arg("PING").env("NOVA_PASSWORD", "short"),
        "",
    );
    assert_eq!(status, 1);
    assert!(error.contains("NOVA_PASSWORD is invalid"), "{error}");
    let (status, output, _) = run(
        nova_cli(unused).arg("HELP").env("NOVA_PASSWORD", "short"),
        "",
    );
    assert_eq!(status, 0);
    assert!(output.contains("--password-file"), "{output}");
}
