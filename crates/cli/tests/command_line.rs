//! Runs the real `nova-cli` binary against a server in this process.

use std::{
    io::{BufRead, BufReader, Write},
    net::SocketAddr,
    path::Path,
    process::{Command, Stdio},
    sync::Arc,
};

use nova_engine::Engine;
use nova_server::serve_until_shutdown;
use tempfile::tempdir;
use tokio::{net::TcpListener, runtime::Runtime, sync::oneshot, task::JoinHandle};

struct Server {
    runtime: Runtime,
    address: SocketAddr,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl Server {
    /// Starts a server. Port 0 stands for any that is unused.
    fn start(data_directory: &Path, address: SocketAddr) -> Self {
        let runtime = Runtime::new().unwrap();
        let listener = runtime.block_on(TcpListener::bind(address)).unwrap();
        let address = listener.local_addr().unwrap();
        let engine = Arc::new(Engine::open(data_directory).unwrap());
        let (shutdown, receiver) = oneshot::channel();
        let task = runtime.spawn(async move {
            let stopped = serve_until_shutdown(listener, engine, async {
                let _ = receiver.await;
                Ok(())
            });
            stopped.await.unwrap();
        });
        Self {
            runtime,
            address,
            shutdown,
            task,
        }
    }

    /// Stops the server like a signal does, and returns when its port and files are free.
    fn stop(self) {
        self.shutdown.send(()).unwrap();
        self.runtime.block_on(self.task).unwrap();
    }
}

fn nova_cli(address: SocketAddr) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nova-cli"));
    command
        .env_clear()
        .args(["--address", &address.to_string()]);
    command
}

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
    let unused = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .unwrap();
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
