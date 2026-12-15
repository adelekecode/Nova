//! How the real program gets its password, when it refuses to start, and that it never shows the password.

mod support;

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    path::Path,
    process::{Command, Output, Stdio},
    time::Duration,
};

use support::ServerProcess;
use tempfile::tempdir;

const PASSWORD: &str = "correct-horse-battery";

/// Runs the program with settings that should keep it from starting.
fn run(data: &Path, variables: &[(&str, &str)], arguments: &[&str]) -> Output {
    let output = Command::new(env!("CARGO_BIN_EXE_nova-server"))
        .env_clear()
        .env("NO_COLOR", "1")
        .envs(variables.iter().copied())
        .arg("--data-dir")
        .arg(data)
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!data.exists(), "the database must stay untouched");
    output
}

fn fail(data: &Path, variables: &[(&str, &str)], arguments: &[&str]) -> String {
    let output = run(data, variables, arguments);
    assert_eq!(output.status.code(), Some(1));
    let text = [output.stdout, output.stderr].concat();
    String::from_utf8(text).unwrap()
}

#[test]
fn refuses_to_start_where_others_can_connect_without_a_password() {
    let directory = tempdir().unwrap();
    let data = directory.path().join("data");
    for address in ["0.0.0.0:0", "[::]:0"] {
        let error = fail(&data, &[], &["--listen", address]);
        assert!(error.contains("but has no password"), "{error}");
        assert!(
            error.contains("NOVA_ALLOW_WITHOUT_PASSWORD=true"),
            "{error}"
        );
        let refused = [("NOVA_ALLOW_WITHOUT_PASSWORD", "false")];
        fail(&data, &refused, &["--listen", address]);
    }
}

/// Only on Linux, because macOS can ask the user whether a new program may do this.
#[cfg(target_os = "linux")]
#[test]
fn starts_where_others_can_connect_if_it_is_meant_to() {
    let directory = tempdir().unwrap();
    let data = tempdir().unwrap();
    let file = directory.path().join("password");
    fs::write(&file, PASSWORD).unwrap();
    let file = file.to_str().unwrap();
    for arguments in [
        &["--password-file", file][..],
        &["--allow-without-password"],
    ] {
        let listen = ["--listen", "0.0.0.0:0"];
        let arguments = [arguments, &listen].concat();
        let mut server = ServerProcess::spawn_with(data.path(), &arguments);
        server.wait_until_ready();
    }
}

#[test]
fn never_starts_without_a_password_that_was_meant_to_be_there() {
    let directory = tempdir().unwrap();
    let data = directory.path().join("data");
    let missing = directory.path().join("missing");
    let missing = missing.to_str().unwrap();
    let error = fail(&data, &[], &["--password-file", missing]);
    assert!(error.contains("password file"), "{error}");
    fail(&data, &[("NOVA_PASSWORD_FILE", missing)], &[]);
    for password in ["", "hunter2", "hunter2 hunter2 hunter2"] {
        let error = fail(&data, &[("NOVA_PASSWORD", password)], &[]);
        assert!(error.contains("NOVA_PASSWORD is invalid"), "{error}");
        assert!(!error.contains("hunter2"), "{error}");
    }
    let file = directory.path().join("password");
    fs::write(&file, PASSWORD).unwrap();
    let both = [
        ("NOVA_PASSWORD", PASSWORD),
        ("NOVA_PASSWORD_FILE", file.to_str().unwrap()),
    ];
    let error = fail(&data, &both, &[]);
    assert!(error.contains("two passwords"), "{error}");
    assert!(!error.contains(PASSWORD), "{error}");
}

#[test]
fn makes_a_password_that_it_accepts() {
    let directory = tempdir().unwrap();
    let data = directory.path().join("data");
    let output = run(&data, &[], &["password"]);
    assert!(output.status.success());
    let password = String::from_utf8(output.stdout).unwrap();
    let file = directory.path().join("password");
    fs::write(&file, &password).unwrap();
    let data = tempdir().unwrap();
    let arguments = ["--password-file", file.to_str().unwrap()];
    let mut server = ServerProcess::spawn_with(data.path(), &arguments);
    let mut client = Client::connect(server.wait_until_ready());
    assert_eq!(client.ask(&format!("AUTH {password}")), "OK\n");
}

/// What the program prints for users can be put into the file as it is.
#[test]
fn makes_users_that_it_accepts() {
    let directory = tempdir().unwrap();
    let data = directory.path().join("data");
    let mut passwords = Vec::new();
    let mut entries = String::new();
    for (user, rights) in [("sensor.1", "write"), ("grafana", "read,admin")] {
        let output = run(
            &data,
            &[],
            &["password", "--user", user, "--rights", rights],
        );
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        let password = text.lines().nth(1).unwrap().strip_prefix("# ").unwrap();
        passwords.push(password.to_owned());
        entries += &text;
    }
    let file = directory.path().join("users.toml");
    fs::write(&file, entries).unwrap();
    for wrong in [
        &["password", "--user", "a b", "--rights", "read"][..],
        &["password", "--user", "ann", "--rights", "all"],
        &["password", "--user", "ann"],
        &["password", "--rights", "read"],
    ] {
        assert!(!run(&data, &[], wrong).status.success(), "{wrong:?}");
    }

    let data = tempdir().unwrap();
    let arguments = ["--users-file", file.to_str().unwrap()];
    let mut server = ServerProcess::spawn_with(data.path(), &arguments);
    let address = server.wait_until_ready();
    let mut sensor = Client::connect(address);
    assert_eq!(
        sensor.ask(&format!("AUTH sensor.1 {}\n", passwords[0])),
        "OK\n"
    );
    assert_eq!(sensor.ask("WRITE cpu 1 2\n"), "OK\n");
    assert!(sensor.ask("RANGE cpu 0 9\n").starts_with("ERR NOPERM "));
    let mut grafana = Client::connect(address);
    assert_eq!(
        grafana.ask(&format!("AUTH grafana {}\n", passwords[1])),
        "OK\n"
    );
    assert_eq!(grafana.ask("RANGE cpu 0 9\n"), "POINTS 1 1 2\n");
    assert_eq!(grafana.ask("DELETE cpu ALL\n"), "OK\n");
}

/// With a mistake in its file, the server doesn't start, and doesn't show what is in the file.
#[test]
fn refuses_a_file_of_users_with_a_mistake() {
    let directory = tempdir().unwrap();
    let data = directory.path().join("data");
    let file = directory.path().join("users.toml");
    let arguments = ["--users-file", file.to_str().unwrap()];
    let error = fail(&data, &[], &arguments);
    assert!(error.contains("users_file can't be used"), "{error}");
    fs::write(
        &file,
        format!("[users.ann]\nrights = [\"read\"]\npassword_sha256 = [\"{PASSWORD}\"]\n"),
    )
    .unwrap();
    let error = fail(&data, &[], &arguments);
    assert!(error.contains("line 3 must be"), "{error}");
    assert!(!error.contains(PASSWORD), "{error}");

    // Both would be the same user.
    let hash = "0".repeat(64);
    fs::write(
        &file,
        format!("[users.default]\nrights = [\"read\"]\npassword_sha256 = [\"{hash}\"]\n"),
    )
    .unwrap();
    let error = fail(&data, &[("NOVA_PASSWORD", PASSWORD)], &arguments);
    assert!(error.contains("Remove one of them"), "{error}");
}

/// With the most detailed log, mistakes of every kind, and everything that the server can be asked for.
#[test]
fn never_shows_a_password() {
    let directory = tempdir().unwrap();
    let file = directory.path().join("password");
    fs::write(&file, PASSWORD).unwrap();
    let data = tempdir().unwrap();
    let log = directory.path().join("log");
    let mut server = Command::new(env!("CARGO_BIN_EXE_nova-server"))
        .env_clear()
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "trace")
        .args(["--listen", "127.0.0.1:0", "--status-listen", "127.0.0.1:0"])
        .args(["--no-banner", "--password-file", file.to_str().unwrap()])
        .arg("--data-dir")
        .arg(data.path())
        .stdout(fs::File::create(&log).unwrap())
        .stderr(fs::File::create(directory.path().join("errors")).unwrap())
        .spawn()
        .unwrap();
    let address = wait_for_address(&log, " address=");
    let status = wait_for_address(&log, "status_address=");

    let mut answers = String::new();
    let wrong = "staple-battery-horse";
    let mut client = Client::connect(address);
    for line in [
        format!("AUTH {wrong}"),
        format!("AUTH {wrong} x"),
        format!("AUTH {PASSWORD} {PASSWORD} {PASSWORD}"),
        format!("AUHT {PASSWORD}"),
        format!("AUTH {PASSWORD}"),
        format!("AUHT {PASSWORD}"),
        PASSWORD.to_owned(),
        "INFO".to_owned(),
        "EXPLAIN QUERY cpu 0 1".to_owned(),
    ] {
        answers += &client.ask(&line);
    }
    let mut client = Client::connect(address);
    for words in [
        &["HELLO", "3", "AUTH", wrong, wrong][..],
        &["HELLO", "3", "AUTH", "default", PASSWORD, PASSWORD],
        &["AUTH", "default", PASSWORD],
        &["HELLO", "3", PASSWORD],
        &["CLIENT", "SETNAME", "x", PASSWORD],
        &["AUTH", PASSWORD, PASSWORD, PASSWORD],
        &["SELECT", PASSWORD],
    ] {
        let words = words
            .iter()
            .map(|word| format!("${}\r\n{word}\r\n", word.len()));
        let request = format!("*{}\r\n{}", words.len(), words.collect::<String>());
        answers += &client.ask(request.trim_end());
    }
    for path in ["/status", "/metrics", "/health"] {
        let mut stream = TcpStream::connect(status).unwrap();
        write!(stream, "GET {path} HTTP/1.1\r\n\r\n").unwrap();
        stream.read_to_string(&mut answers).unwrap();
    }
    server.kill().unwrap();
    server.wait().unwrap();

    assert!(answers.contains("WRONGPASS"), "{answers}");
    assert!(
        answers.contains("password: needed\nusers: 1\n"),
        "{answers}"
    );
    assert!(
        answers.contains("nova_errors_total{command=\"auth\",code=\"WRONGPASS\"} 3"),
        "{answers}"
    );
    let log = fs::read_to_string(log).unwrap();
    assert!(log.contains("wrong password origin=127.0.0.1"), "{log}");
    let errors = fs::read_to_string(directory.path().join("errors")).unwrap();
    for text in [answers, log, errors] {
        assert!(!text.contains(PASSWORD), "{text}");
        assert!(!text.contains(wrong), "{text}");
    }
}

fn wait_for_address(log: &Path, field: &str) -> SocketAddr {
    for _ in 0..600 {
        let text = fs::read_to_string(log).unwrap();
        if let Some((_, rest)) = text.split_once(field)
            && let Some((address, _)) = rest.split_once([' ', '\n'])
        {
            return address.parse().unwrap();
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("the server doesn't start");
}

struct Client(BufReader<TcpStream>);

impl Client {
    fn connect(address: SocketAddr) -> Self {
        let stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        Self(BufReader::new(stream))
    }

    /// Returns the first line of the answer, and the others if they are here already.
    fn ask(&mut self, request: &str) -> String {
        let request = format!("{}\r\n", request.trim_end());
        self.0.get_mut().write_all(request.as_bytes()).unwrap();
        let mut answer = String::new();
        self.0.read_line(&mut answer).unwrap();
        let more = self.0.buffer().to_vec();
        self.0.consume(more.len());
        answer + &String::from_utf8(more).unwrap()
    }
}
