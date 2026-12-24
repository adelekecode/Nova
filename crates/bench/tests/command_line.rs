//! Runs the real `nova-bench` binary against the temporary server it starts.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::Path,
    process::{Command, Output},
    sync::Arc,
    thread,
};

use nova_engine::Engine;
use nova_server::{Monitor, Password, ServerLimits, serve_monitored};
use serde_json::{Value, json};
use tempfile::tempdir;

const PASSWORD: &str = "correct-horse-battery";

fn nova_bench(directory: &Path, arguments: &[&str]) -> Output {
    nova_bench_with_password(directory, arguments, None)
}

fn nova_bench_with_password(
    directory: &Path,
    arguments: &[&str],
    password: Option<&str>,
) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nova-bench"))
        .current_dir(directory)
        .env_remove("NOVA_PASSWORD_FILE")
        .env_remove("NOVA_PASSWORD")
        .envs(password.map(|password| ("NOVA_PASSWORD", password)))
        .args(arguments)
        .output()
        .expect("run nova-bench")
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn measures_a_scheduled_load_with_reads_and_compares_results() {
    let directory = tempdir().unwrap();
    let result_path = directory.path().join("result.json");
    let output = nova_bench(
        directory.path(),
        &[
            "--data-dir=databases",
            "--clients=2",
            "--batch-sizes=5",
            "--seconds=1",
            "--warmup-seconds=0",
            "--dataset=infrastructure",
            "--order=out-of-order",
            "--rate=50",
            "--burst=10",
            "--readers=1",
            "--json=result.json",
            "--longest-waits=waits.csv",
        ],
    );
    assert!(output.status.success(), "{output:?}");
    let waits = fs::read_to_string(directory.path().join("waits.csv")).unwrap();
    let (header, rows) = waits.split_once('\n').unwrap();
    assert_eq!(header, "clients,batch_size,unix_seconds,longest_ms");
    assert!(
        rows.starts_with("2,5,") && rows.lines().count() == 1,
        "{waits}"
    );
    // Temporary databases are deleted.
    assert_eq!(
        fs::read_dir(directory.path().join("databases"))
            .unwrap()
            .count(),
        0
    );

    let mut report = read_json(&result_path);
    assert_eq!(report["workload"]["rate"], 50);
    assert_eq!(report["workload"]["order"], "out-of-order");
    let result = &report["results"][0];
    let usage = &result["server_usage"];
    for figure in [
        &result["requests"],
        &result["p50_ms"],
        &result["reads"]["requests"],
        &result["reads"]["points_per_second"],
        &usage["memory_bytes"],
        &usage["database_bytes"],
        &usage["restart_ms"],
    ] {
        assert!(figure.as_f64().unwrap() > 0.0, "{report}");
    }
    assert!(usage["cpu_seconds"].is_f64(), "{report}");

    let compare = |candidate: &str| {
        nova_bench(directory.path(), &["compare", "result.json", candidate])
            .status
            .code()
    };
    assert_eq!(compare("result.json"), Some(0));
    assert_eq!(compare("missing.json"), Some(1));

    report["results"][0]["points_per_second"] = json!(0.1);
    fs::write(
        directory.path().join("slower.json"),
        serde_json::to_vec(&report).unwrap(),
    )
    .unwrap();
    assert_eq!(compare("slower.json"), Some(2));
}

#[test]
fn back_to_back_load_remains_the_default() {
    let directory = tempdir().unwrap();
    let output = nova_bench(
        directory.path(),
        &[
            "--clients=1",
            "--batch-sizes=1",
            "--seconds=1",
            "--warmup-seconds=0",
            "--json=result.json",
        ],
    );
    assert!(output.status.success(), "{output:?}");

    let report = read_json(&directory.path().join("result.json"));
    assert_eq!(report["workload"]["dataset"], "constant");
    assert_eq!(report["workload"]["rate"], Value::Null);
    assert_eq!(report["results"][0]["unsent_requests"], 0);
    assert!(report["results"][0]["reads"].is_null());
}

#[test]
fn fast_durability_and_shards_are_recorded() {
    let directory = tempdir().unwrap();
    let output = nova_bench(
        directory.path(),
        &[
            "--clients=3",
            "--batch-sizes=1",
            "--seconds=1",
            "--warmup-seconds=0",
            "--durability=fast",
            "--max-unsynced-ms=50",
            "--shards=2",
            "--json=result.json",
        ],
    );
    assert!(output.status.success(), "{output:?}");
    let report = read_json(&directory.path().join("result.json"));
    assert_eq!(report["shards"], 2);
    let durability = report["durability"].as_str().unwrap();
    assert!(durability.starts_with("fast: acknowledged up to 50 ms"));
    let server = report["server"].as_str().unwrap();
    assert!(server.contains("durability=fast"), "{server}");
}

#[test]
fn bursts_need_a_rate() {
    let directory = tempdir().unwrap();
    let output = nova_bench(directory.path(), &["--burst=10"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--rate"));
}

#[test]
fn a_running_server_keeps_its_own_settings() {
    let directory = tempdir().unwrap();
    let arguments = ["--address=127.0.0.1:1", "--durability=fast"];
    let output = nova_bench(directory.path(), &arguments);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot be used with"));
}

#[tokio::test(flavor = "multi_thread")]
async fn logs_in_to_a_running_server_without_showing_the_password() {
    let directory = tempdir().unwrap();
    let engine = Arc::new(Engine::open(directory.path().join("database")).unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("--address={}", listener.local_addr().unwrap());
    let shared = Arc::clone(&engine);
    tokio::spawn(async move {
        let password = Password::new(PASSWORD.to_owned()).unwrap();
        let (limits, monitor) = (ServerLimits::default(), Arc::new(Monitor::default()));
        let forever = std::future::pending();
        serve_monitored(listener, shared, limits, Some(&password), monitor, forever).await
    });

    for (password, error) in [
        (Some(PASSWORD), None),
        (Some("staple-horse-battery"), Some("WRONGPASS")),
        (None, Some("NOAUTH")),
    ] {
        let (directory, address) = (directory.path().to_owned(), address.clone());
        let run = move || {
            let arguments = [
                &address,
                "--clients=2",
                "--batch-sizes=1,3",
                "--seconds=1",
                "--warmup-seconds=0",
                "--readers=1",
            ];
            nova_bench_with_password(&directory, &arguments, password)
        };
        let output = tokio::task::spawn_blocking(run).await.unwrap();
        assert_eq!(output.status.success(), error.is_none(), "{output:?}");
        let shown = String::from_utf8([output.stdout, output.stderr].concat()).unwrap();
        assert!(shown.contains(error.unwrap_or("reads")), "{shown}");
        assert!(!shown.contains("horse"), "{shown}");
    }
    assert!(engine.status().points > 0);
}

/// Someone can confuse the two variables.
#[test]
fn a_password_in_place_of_its_file_is_not_shown() {
    let output = Command::new(env!("CARGO_BIN_EXE_nova-bench"))
        .env_remove("NOVA_PASSWORD")
        .env("NOVA_PASSWORD_FILE", PASSWORD)
        .arg("--address=127.0.0.1:1")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let shown = String::from_utf8([output.stdout, output.stderr].concat()).unwrap();
    assert!(shown.contains("belongs in NOVA_PASSWORD"), "{shown}");
    assert!(!shown.contains(PASSWORD), "{shown}");
}

/// Connecting again or repeating the write would hide that the server failed.
#[test]
fn a_lost_connection_ends_the_measurement() {
    let directory = tempdir().unwrap();
    for lost_while_waiting in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("--address={}", listener.local_addr().unwrap());
        let connections = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut requests = BufReader::new(stream.try_clone().unwrap()).lines();
            // Before the writes, the client checks twice that it has a connection, and asks what the server can do.
            let unknown = "ERR UNKNOWN_COMMAND x\n";
            for answer in ["PONG\n", unknown, "PONG\n", "OK\n", "OK\n"] {
                requests.next().unwrap().unwrap();
                stream.write_all(answer.as_bytes()).unwrap();
            }
            if lost_while_waiting {
                // It was received, so nobody knows whether it was stored.
                requests.next().unwrap().unwrap();
            }
            drop((stream, requests));
            listener.set_nonblocking(true).unwrap();
            listener
        });
        let output = nova_bench(directory.path(), &[&address, "--clients=1", "--seconds=1"]);
        assert!(!output.status.success(), "{output:?}");
        let shown = String::from_utf8(output.stderr).unwrap();
        assert!(shown.contains("a write failed"), "{shown}");
        let listener = connections.join().unwrap();
        assert!(listener.accept().is_err(), "it connected again");
    }
}

/// Each request reads all 10,000 points, which the answers have to hold, and the server keeps them.
#[test]
fn redis_clients_read_many_points_at_once() {
    for command in ["ts-range", "ts-mrange"] {
        let directory = tempdir().unwrap();
        let output = nova_bench(
            directory.path(),
            &[
                "--clients=1",
                "--seconds=1",
                "--warmup-seconds=0",
                "--durability=fast",
                &format!("--command={command}"),
                "--json=result.json",
            ],
        );
        assert!(output.status.success(), "{command}: {output:?}");
        let report = read_json(&directory.path().join("result.json"));
        let result = &report["results"][0];
        let requests = result["requests_per_second"].as_f64().unwrap();
        let points = result["points_per_second"].as_f64().unwrap();
        assert!(requests > 0.0, "{command}: {result}");
        assert!(
            (points - requests * 10_000.0).abs() < 1.0,
            "{command}: {result}"
        );
    }
}
