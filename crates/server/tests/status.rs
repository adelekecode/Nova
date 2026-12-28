//! Asks a server for its health, state, and metrics over HTTP.

mod support;

use std::{
    collections::{BTreeSet, HashSet},
    fs,
    net::SocketAddr,
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime},
};

use nova_engine::Engine;
use nova_server::{
    Access, Monitor, Password, Right, ServerLimits, StatusAddress, Users, describe_user,
    serve_monitored, serve_status,
};
use tempfile::{TempDir, tempdir};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::JoinHandle,
    time::{sleep, timeout},
};

const PATIENCE: Duration = Duration::from_secs(10);

/// Sends a request as it is and returns the whole response.
async fn exchange(address: SocketAddr, request: &str) -> String {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    let read = timeout(PATIENCE, stream.read_to_string(&mut response)).await;
    read.unwrap().unwrap();
    response
}

/// Returns the status code and the body for a path.
async fn get(address: SocketAddr, path: &str) -> (u16, String) {
    let request = format!("GET {path} HTTP/1.1\r\nHost: {address}\r\n\r\n");
    let response = exchange(address, &request).await;
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    let length = format!("Content-Length: {}", body.len());
    assert!(head.lines().any(|line| line == length), "{head}");
    let code = head.split(' ').nth(1).unwrap().parse().unwrap();
    (code, body.to_owned())
}

async fn metric(address: SocketAddr, name: &str) -> f64 {
    let (code, text) = get(address, "/metrics").await;
    assert_eq!(code, 200);
    let value = text.lines().find_map(|line| {
        let (found, value) = line.rsplit_once(' ')?;
        (found == name).then(|| value.parse().unwrap())
    });
    value.unwrap_or_else(|| panic!("{name} is not in {text}"))
}

/// Waits until `is_reached` accepts the value of a metric, and fails if that takes too long.
async fn wait_for_metric(address: SocketAddr, name: &str, is_reached: impl Fn(f64) -> bool) {
    let reached = async {
        while !is_reached(metric(address, name).await) {
            sleep(Duration::from_millis(5)).await;
        }
    };
    let waited = timeout(PATIENCE, reached).await;
    waited.unwrap_or_else(|_| panic!("{name} kept its value"));
}

#[track_caller]
fn assert_number(found: f64, expected: f64) {
    assert!((found - expected).abs() < 1e-9, "{found} is not {expected}");
}

struct Server {
    directory: TempDir,
    monitor: Arc<Monitor>,
    /// Where it answers HTTP requests.
    status: SocketAddr,
    running: Option<(SocketAddr, oneshot::Sender<()>, JoinHandle<()>)>,
}

impl Server {
    /// Only answers HTTP requests, like a server that still opens its database.
    async fn prepare() -> Self {
        let monitor = Arc::new(Monitor::default());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let status = listener.local_addr().unwrap();
        tokio::spawn(serve_status(listener.into(), Arc::clone(&monitor)));
        Self {
            directory: tempdir().unwrap(),
            monitor,
            status,
            running: None,
        }
    }

    async fn start(limits: ServerLimits) -> Self {
        let mut server = Self::prepare().await;
        server.run(limits).await;
        server
    }

    async fn run(&mut self, limits: ServerLimits) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let engine = Arc::new(Engine::open(self.directory.path()).unwrap());
        let (stop, stopped) = oneshot::channel();
        let monitor = Arc::clone(&self.monitor);
        let task = tokio::spawn(async move {
            let shutdown = async {
                let _ = stopped.await;
                Ok(())
            };
            serve_monitored(listener, engine, limits, None, monitor, shutdown)
                .await
                .unwrap();
        });
        self.running = Some((address, stop, task));
    }

    async fn connect(&self) -> Client {
        Client::open(self.running.as_ref().unwrap().0).await
    }
}

struct Client(BufReader<TcpStream>);

impl Client {
    async fn open(address: SocketAddr) -> Self {
        Self(BufReader::new(TcpStream::connect(address).await.unwrap()))
    }

    async fn send(&mut self, command: &str) -> String {
        let command = format!("{command}\n");
        self.0.write_all(command.as_bytes()).await.unwrap();
        let mut response = String::new();
        let read = timeout(PATIENCE, self.0.read_line(&mut response)).await;
        read.unwrap().unwrap();
        response.trim_end().to_owned()
    }
}

#[tokio::test]
async fn health_and_readiness_follow_the_life_of_a_server() {
    let mut server = Server::prepare().await;
    let status = server.status;
    assert_eq!(get(status, "/health").await, (200, "ok\n".to_owned()));
    assert_eq!(get(status, "/ready").await, (503, "starting\n".to_owned()));
    assert_number(metric(status, "nova_ready").await, 0.0);
    assert!(get(status, "/status").await.1.contains("state: starting"));

    server.run(ServerLimits::default()).await;
    assert_eq!(server.connect().await.send("PING").await, "PONG");
    assert_eq!(get(status, "/health").await, (200, "ok\n".to_owned()));
    assert_eq!(get(status, "/ready").await, (200, "ready\n".to_owned()));
    assert_number(metric(status, "nova_ready").await, 1.0);

    let (_, stop, task) = server.running.take().unwrap();
    stop.send(()).unwrap();
    task.await.unwrap();
    assert_eq!(get(status, "/health").await, (200, "ok\n".to_owned()));
    assert_eq!(get(status, "/ready").await, (503, "stopping\n".to_owned()));
}

/// An answer can have an error for each point of a batch.
#[tokio::test]
async fn errors_that_are_a_part_of_an_answer_are_counted() {
    let server = Server::start(ServerLimits::default()).await;
    let mut redis = server.connect().await;
    let request = "*7\r\n$7\r\nTS.MADD\r\n$1\r\nx\r\n$1\r\n1\r\n$3\r\nbad\r\n$1\r\nx\r\n$3\r\nbad\r\n$1\r\n1\r";
    assert_eq!(redis.send(request).await, "*2");
    let errors = r#"nova_errors_total{command="batch",code="ERR"}"#;
    assert_number(metric(server.status, errors).await, 2.0);
}

#[tokio::test]
async fn metrics_count_what_clients_do() {
    let limits = ServerLimits {
        max_connections: 2,
        max_request_bytes: 200,
        ..ServerLimits::default()
    };
    let server = Server::start(limits).await;
    let mut client = server.connect().await;
    assert_eq!(client.send("WRITE cpu 1 1").await, "OK");
    assert_eq!(client.send("BATCH cpu 2 2 mem 1 1").await, "OK");
    assert_eq!(client.send("QUERY cpu 0 9 SUM").await, "SERIES 1 cpu 1 0 3");
    for bad in ["NOPE", "RANGE cpu 2 1", "RANGE cpu 2 1", "QUERY cpu 2 1"] {
        assert!(client.send(bad).await.starts_with("ERR"));
    }
    let mut other = server.connect().await;
    assert_eq!(other.send("PING").await, "PONG");
    let refused = Client::open(server.running.as_ref().unwrap().0).await;
    let mut answer = String::new();
    let mut refused = refused.0;
    refused.read_line(&mut answer).await.unwrap();
    assert_eq!(answer, "-ERR max number of clients reached\r\n");
    let too_long = other.send(&"x".repeat(300)).await;
    assert!(too_long.starts_with("ERR REQUEST_TOO_LARGE"));
    wait_for_metric(server.status, "nova_connections", |found| found < 1.5).await;

    for (name, expected) in [
        ("nova_connections", 1.0),
        ("nova_connections_accepted_total", 2.0),
        (
            r#"nova_command_duration_seconds_count{command="write"}"#,
            1.0,
        ),
        (
            r#"nova_command_duration_seconds_count{command="batch"}"#,
            1.0,
        ),
        (
            r#"nova_command_duration_seconds_count{command="range"}"#,
            2.0,
        ),
        (
            r#"nova_command_duration_seconds_count{command="query"}"#,
            2.0,
        ),
        (
            r#"nova_command_duration_seconds_count{command="info"}"#,
            0.0,
        ),
        (r#"nova_commands_in_progress{command="write"}"#, 0.0),
        (
            r#"nova_errors_total{command="invalid",code="UNKNOWN_COMMAND"}"#,
            1.0,
        ),
        (
            r#"nova_errors_total{command="range",code="INVALID_RANGE"}"#,
            2.0,
        ),
        (
            r#"nova_errors_total{command="query",code="INVALID_RANGE"}"#,
            1.0,
        ),
        (
            r#"nova_errors_total{command="none",code="TOO_MANY_CONNECTIONS"}"#,
            1.0,
        ),
        (
            r#"nova_errors_total{command="none",code="REQUEST_TOO_LARGE"}"#,
            1.0,
        ),
        ("nova_queries_running", 0.0),
        ("nova_query_wait_seconds_count", 1.0),
        ("nova_query_points_scanned_total", 2.0),
        ("nova_points_written_total", 3.0),
        ("nova_log_append_duration_seconds_count", 2.0),
        ("nova_log_append_writes_sum", 2.0),
        ("nova_log_append_failures_total", 0.0),
        ("nova_metric_names", 2.0),
        ("nova_series", 2.0),
        ("nova_points", 3.0),
        ("nova_segments", 0.0),
        ("nova_merges_waiting", 0.0),
        ("nova_merge_waiting_bytes", 0.0),
        (r#"nova_failing{task="log"}"#, 0.0),
    ] {
        let found = metric(server.status, name).await;
        assert!(
            (found - expected).abs() < 1e-9,
            "{name} is {found}, not {expected}"
        );
    }
    assert!(metric(server.status, "nova_memory_bytes").await > 0.0);
    let (_, summary) = get(server.status, "/status").await;
    for line in [
        "state: ready",
        "connections: 1 of 2",
        "durability: group",
        "points: 3",
    ] {
        assert!(summary.lines().any(|found| found == line), "{summary}");
    }
    assert!(summary.contains("\nmemory_allocator: "), "{summary}");
}

#[tokio::test]
async fn refused_connections_are_counted() {
    let limits = ServerLimits {
        max_connections: 1,
        ..ServerLimits::default()
    };
    let server = Server::start(limits).await;
    let mut client = server.connect().await;
    assert_eq!(client.send("PING").await, "PONG");
    let mut answer = String::new();
    let mut refused = server.connect().await.0;
    refused.read_line(&mut answer).await.unwrap();
    assert_eq!(answer, "-ERR max number of clients reached\r\n");
    for (name, expected) in [
        ("nova_connections", 1.0),
        ("nova_max_connections", 1.0),
        ("nova_connections_refused_total", 1.0),
        (
            r#"nova_connections_evicted_total{limit="max_connections"}"#,
            0.0,
        ),
        (
            r#"nova_connections_evicted_total{limit="before_login"}"#,
            0.0,
        ),
    ] {
        assert_number(metric(server.status, name).await, expected);
    }
    let (_, summary) = get(server.status, "/status").await;
    let line =
        "\nconnections_over_limit: 1 refused, 0 closed to make room, 0 closed before login\n";
    assert!(summary.contains(line), "{summary}");
}

#[tokio::test]
async fn idle_clients_are_counted() {
    let limits = ServerLimits {
        client_idle_timeout: Duration::from_millis(20),
        max_connections: 1,
        ..ServerLimits::default()
    };
    let server = Server::start(limits).await;
    let mut answer = String::new();
    let mut idle = server.connect().await.0;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let _new = server.connect().await;
    idle.read_line(&mut answer).await.unwrap();
    assert!(answer.starts_with("ERR IDLE_TIMEOUT"));
    let errors = r#"nova_errors_total{command="none",code="IDLE_TIMEOUT"}"#;
    assert_number(metric(server.status, errors).await, 1.0);
    let evicted = r#"nova_connections_evicted_total{limit="max_connections"}"#;
    assert_number(metric(server.status, evicted).await, 1.0);
    let refused = metric(server.status, "nova_connections_refused_total").await;
    assert_number(refused, 0.0);
}

/// They are shown as they are now, but the tests run where memory may be short.
#[tokio::test]
async fn limits_are_shown_next_to_what_they_limit() {
    let mut limits = ServerLimits {
        max_concurrent_queries: Some(1),
        ..ServerLimits::default()
    };
    limits.query.max_memory_bytes = 8 << 20;
    let server = Server::start(limits).await;
    let of = async |name| metric(server.status, name).await;
    assert_number(of("nova_max_concurrent_queries").await, 1.0);
    let memory = of("nova_max_query_memory_bytes").await;
    assert!((2_097_152.0..=8_388_608.0).contains(&memory), "{memory}");
    assert_number(of("nova_max_series").await, 1_000_000.0);
    let (_, metrics) = get(server.status, "/metrics").await;
    // This server synchronizes before it answers, and has no replicas.
    for name in ["nova_max_unsynced_seconds", "nova_max_replica_lag_seconds"] {
        assert!(!metrics.contains(name), "{name}: {metrics}");
    }
}

/// Only one client is there, so its answer goes on without room.
#[tokio::test]
async fn answers_without_room_are_counted() {
    let limits = ServerLimits {
        max_waiting_bytes: 1000,
        ..ServerLimits::default()
    };
    let server = Server::start(limits).await;
    let mut client = server.connect().await;
    for batch in 0..10 {
        let points = (0..1000).map(|number| {
            let time = 1_700_000_000_000_u64 + batch * 1000 + number;
            format!(" cpu {time} {number}.5")
        });
        let command = format!("BATCH{}", points.collect::<String>());
        assert_eq!(client.send(&command).await, "OK");
    }
    let without_room = "nova_answers_without_room_total";
    assert_number(metric(server.status, without_room).await, 0.0);
    let answer = client.send("RANGE cpu 0 9999999999999").await;
    assert!(answer.starts_with("POINTS 10000 "));
    assert!(answer.len() > 100_000, "{}", answer.len());
    assert_number(metric(server.status, without_room).await, 1.0);
    for (name, expected) in [
        ("nova_max_waiting_bytes", 1000.0),
        ("nova_answers_refused_total", 0.0),
    ] {
        assert_number(metric(server.status, name).await, expected);
    }
    wait_for_metric(server.status, "nova_waiting_bytes", |bytes| bytes < 0.5).await;
    let (_, summary) = get(server.status, "/status").await;
    let line = "\nanswers_waiting: 0 bytes of 1000, 1 found no room, 0 given up\n";
    assert!(summary.contains(line), "{summary}");
}

/// Checks the rules of the `OpenMetrics` format that Nova's metrics could break.
#[tokio::test]
async fn metrics_follow_the_format() {
    let server = Server::start(ServerLimits::default()).await;
    server.connect().await.send("NOPE").await;
    let request = "GET /metrics HTTP/1.1\r\n\r\n";
    let response = exchange(server.status, request).await;
    assert!(response.contains("\r\nContent-Type: application/openmetrics-text; version=1.0.0"));
    let text = response.split_once("\r\n\r\n").unwrap().1;
    let lines = text.strip_suffix("# EOF\n").unwrap().lines();

    let (mut families, mut samples) = (HashSet::new(), HashSet::new());
    let (mut family, mut kind) = ("", "");
    for line in lines {
        if let Some(description) = line.strip_prefix("# TYPE ") {
            (family, kind) = description.split_once(' ').unwrap();
            assert!(families.insert(family), "{family} occurs twice");
            assert!(family.starts_with("nova_") && !family.ends_with("_total"));
            continue;
        }
        if let Some(description) = line.strip_prefix("# HELP ") {
            assert_eq!(description.split_once(' ').unwrap().0, family);
            continue;
        }
        let (sample, value) = line.rsplit_once(' ').unwrap();
        assert!(samples.insert(sample), "{sample} occurs twice");
        assert!(value.parse::<f64>().unwrap() >= 0.0, "{line}");
        let name = sample.split('{').next().unwrap();
        let suffixes: &[&str] = match kind {
            "counter" => &["_total"],
            "gauge" => &[""],
            "info" => &["_info"],
            "histogram" => &["_bucket", "_count", "_sum"],
            other => panic!("unexpected type {other}"),
        };
        let suffix = name.strip_prefix(family).unwrap();
        assert!(suffixes.contains(&suffix), "{line} is not a {kind}");
    }
    assert!(families.len() > 30);
}

/// People choose what to alert on from the list in METRICS.md, which says that it has every metric.
#[tokio::test]
async fn every_metric_is_documented() {
    let server = Server::start(ServerLimits::default()).await;
    let (_, metrics) = get(server.status, "/metrics").await;
    let documentation = include_str!("../../../docs/METRICS.md");

    let mut names: BTreeSet<_> = metrics
        .lines()
        .filter_map(|line| line.strip_prefix("# TYPE "))
        .filter_map(|line| line.split(' ').next())
        .map(str::to_owned)
        .collect();
    assert!(names.len() > 50, "{names:?}");
    // This server lacks some, such as those of replication, so the code says which others there are.
    names_in_code(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut names,
    );
    assert!(names.contains("nova_failover_term"), "{names:?}");
    for name in names {
        let is_listed = ["`", "_info`", "_total`", "{", "_total{"]
            .iter()
            .any(|end| documentation.contains(&format!("`{name}{end}")));
        assert!(is_listed, "{name} isn't in METRICS.md");
    }
}

/// A rule about a metric that doesn't exist never fires, and nobody notices.
#[test]
fn every_alert_is_about_metrics_that_exist_and_is_documented() {
    let mut names = BTreeSet::new();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    names_in_code(&source, &mut names);
    let documentation = include_str!("../../../deploy/grafana/README.md");
    let mut used = BTreeSet::new();
    let mut alerts = 0;
    for line in include_str!("../../../deploy/grafana/alerts.yml").lines() {
        let line = line.trim_start();
        if let Some(alert) = line.strip_prefix("- alert: ") {
            assert!(documentation.contains(&format!("`{alert}`")), "{alert}");
            alerts += 1;
        }
        if line.starts_with('#') || line.starts_with("summary:") {
            continue;
        }
        let is_name = |character: char| character.is_ascii_alphanumeric() || character == '_';
        let words = line.split(|character| !is_name(character));
        used.extend(words.filter(|word| word.starts_with("nova_")));
    }
    assert!(alerts > 20 && used.len() > 20, "{alerts} {used:?}");
    for name in used {
        // Counters get their ending when they are written.
        let written = name.strip_suffix("_total").unwrap_or(name);
        assert!(names.contains(written) || names.contains(name), "{name}");
    }
}

/// Adds the names of the metrics that the files in a directory write: the first argument of a call like
/// `text.gauge("nova_ready", …)`.
fn names_in_code(directory: &Path, names: &mut BTreeSet<String>) {
    for entry in fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            names_in_code(&path, names);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            let code = fs::read_to_string(&path).unwrap();
            for kind in [
                "counter",
                "counters",
                "gauge",
                "gauges",
                "histogram",
                "histograms",
                "info",
            ] {
                for call in code.split(&format!(".{kind}(")).skip(1) {
                    let name = call
                        .trim_start()
                        .strip_prefix('"')
                        .and_then(|call| call.split('"').next());
                    names.extend(
                        name.filter(|name| name.starts_with("nova_"))
                            .map(str::to_owned),
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn other_requests_are_refused() {
    let status = Server::prepare().await.status;
    assert_eq!(get(status, "/ready?verbose=1").await.0, 503);
    assert_eq!(get(status, "/").await.0, 404);
    let long = format!("GET /{} HTTP/1.1\r\n\r\n", "x".repeat(9_000));
    for (request, expected) in [
        ("POST /health HTTP/1.1\r\n\r\n", "HTTP/1.1 405 "),
        ("PING\r\n\r\n", "HTTP/1.1 400 "),
        ("GET /health HTTP/1.1 x\r\n\r\n", "HTTP/1.1 400 "),
        ("GET /health HTTP/2\r\n\r\n", "HTTP/1.1 400 "),
        ("\r\n\r\n", "HTTP/1.1 400 "),
        (&long[..8_192], "HTTP/1.1 400 "),
    ] {
        let response = exchange(status, request).await;
        assert!(response.starts_with(expected), "{request}: {response}");
    }
    let head = exchange(status, "HEAD /health HTTP/1.0\r\n\r\n").await;
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n") && head.contains("Content-Length: 3\r\n"));
    assert!(head.ends_with("\r\n\r\n"), "{head}");
}

#[tokio::test]
async fn unfinished_requests_do_not_block_others() {
    let status = Server::prepare().await.status;
    let mut unfinished = Vec::new();
    for _ in 0..20 {
        let mut stream = TcpStream::connect(status).await.unwrap();
        stream.write_all(b"GET /health").await.unwrap();
        unfinished.push(stream);
    }
    assert_eq!(get(status, "/health").await.0, 200);
}

#[tokio::test]
async fn fast_durability_is_visible_everywhere() {
    let directory = tempdir().unwrap();
    let mut process = support::ServerProcess::spawn_with(
        directory.path(),
        &[
            "--status-listen=127.0.0.1:0",
            "--durability=fast",
            "--max-unsynced-ms=600000",
            // The disk that runs this test may be almost full.
            "--warn-free-disk-bytes=0",
            "--min-free-disk-bytes=0",
        ],
    );
    let status = process.wait_for_status_address();
    let mut client = Client::open(process.wait_until_ready()).await;
    assert!(client.send("INFO").await.contains(" durability=fast "));
    assert_number(metric(status, "nova_unsynced_seconds").await, 0.0);

    assert_eq!(client.send("WRITE cpu 1 1").await, "OK");
    assert!(metric(status, "nova_unsynced_seconds").await > 0.0);
    assert_number(metric(status, "nova_max_unsynced_seconds").await, 600.0);
    let syncs = "nova_log_sync_duration_seconds_count";
    assert_number(metric(status, syncs).await, 0.0);
    assert_number(metric(status, "nova_log_sync_failures_total").await, 0.0);
    assert_number(metric(status, r#"nova_failing{task="sync"}"#).await, 0.0);
    let (_, summary) = get(status, "/status").await;
    assert!(summary.contains("\ndurability: fast\n"), "{summary}");
    assert!(summary.contains(" of 600000\n"), "{summary}");
    assert!(!summary.contains("problem"), "{summary}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_disk_with_little_space_is_reported() {
    let directory = tempdir().unwrap();
    let start = |limits: [&str; 2]| {
        let arguments = [&["--status-listen=127.0.0.1:0"], &limits[..]].concat();
        support::ServerProcess::spawn_with(directory.path(), &arguments)
    };
    let warn = "--warn-free-disk-bytes=1000000000000000000";
    let mut process = start([warn, "--min-free-disk-bytes=0"]);
    let status = process.wait_for_status_address();
    let mut client = Client::open(process.wait_until_ready()).await;
    assert_eq!(client.send("WRITE cpu 1 1").await, "OK");
    let free = metric(status, "nova_disk_free_bytes").await;
    let size = metric(status, "nova_disk_size_bytes").await;
    assert!(free > 0.0 && free < size, "{free} of {size}");
    let low = |limit| format!(r#"nova_disk_low{{limit="{limit}"}}"#);
    assert_number(metric(status, &low("warning")).await, 1.0);
    assert_number(metric(status, &low("minimum")).await, 0.0);
    let limit = metric(status, r#"nova_disk_limit_bytes{limit="warning"}"#).await;
    assert_number(limit, 1e18);
    let (_, summary) = get(status, "/status").await;
    let problem = "problem: the disk is filling up: ";
    assert!(summary.contains(problem), "{summary}");
    assert!(summary.contains("\ndisk_free_bytes: "), "{summary}");
    assert_eq!(get(status, "/ready").await.0, 200);
    drop(process);

    // The more urgent problem is the only one that is named.
    let mut process = start([warn, "--min-free-disk-bytes=1000000000000000000"]);
    let status = process.wait_for_status_address();
    let mut client = Client::open(process.wait_until_ready()).await;
    let refused = client.send("WRITE cpu 2 2").await;
    assert!(refused.starts_with("ERR DISK_FULL "), "{refused}");
    let errors = r#"nova_errors_total{command="write",code="DISK_FULL"}"#;
    assert_number(metric(status, errors).await, 1.0);
    let points = client.send("RANGE cpu 0 10").await;
    assert_eq!(points, "POINTS 1 1 1");
    assert!(metric(status, "nova_log_file_bytes").await > 0.0);
    assert_number(metric(status, &low("minimum")).await, 1.0);
    let (_, summary) = get(status, "/status").await;
    assert!(
        summary.contains("problem: writes are refused because the disk is almost full: "),
        "{summary}"
    );
    assert!(!summary.contains(problem), "{summary}");
    assert_eq!(get(status, "/ready").await.0, 200);
}

/// Runs a real server with its own clock, and restarts it with a limit that makes some of its points expire.
#[tokio::test]
async fn expired_points_leave_the_disk() {
    let directory = tempdir().unwrap();
    let mut arguments = vec![
        "--status-listen=127.0.0.1:0",
        "--expiry-delay-ms=0",
        "--max-segment-points=2",
    ];
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    let now = now.unwrap().as_millis();
    // Without a limit, nothing expires before the restart. With one, the server could remove the old points as soon
    // as it first looks for expired ones, which can be before or after they reach the disk.
    let mut process = support::ServerProcess::spawn_with(directory.path(), &arguments);
    let status = process.wait_for_status_address();
    let mut client = Client::open(process.wait_until_ready()).await;
    assert_eq!(client.send("RETENTION SET keep forever").await, "OK");
    // A batch that fills a segment is answered before the segment is sealed. A batch that comes before that joins the
    // same segment, so each one waits for the segment of the one before to reach the disk.
    let batches = [
        "BATCH keep 1 1 keep 2 2".to_owned(),
        "BATCH drop 1 1 drop 2 2".to_owned(),
        format!("BATCH drop {now} 3 drop {} 4", now - 1),
    ];
    for (segments, batch) in [1.0, 2.0, 3.0].into_iter().zip(batches) {
        assert_eq!(client.send(&batch).await, "OK");
        wait_for_metric(status, "nova_segments", |found| found > segments - 0.5).await;
    }
    // Once the third segment is part of the database, the log that had its points is removed.
    let last_log = directory.path().join("nova-00000000000000000002.wal");
    let moved = async {
        while last_log.exists() {
            sleep(Duration::from_millis(5)).await;
        }
    };
    timeout(PATIENCE, moved).await.unwrap();

    // It looks for expired points when it starts.
    drop(client);
    process.kill();
    arguments.push("--retention=1d");
    let mut process = support::ServerProcess::spawn_with(directory.path(), &arguments);
    let status = process.wait_for_status_address();
    let mut client = Client::open(process.wait_until_ready()).await;
    let (_, summary) = get(status, "/status").await;
    for line in ["retention: 1d", "retention_rules: 1"] {
        assert!(summary.lines().any(|found| found == line), "{summary}");
    }
    assert!(client.send("RANGE drop 0 9").await.starts_with("POINTS 0"));
    wait_for_metric(status, "nova_points_expired_total", |found| found > 1.5).await;
    assert_number(metric(status, "nova_segments").await, 2.0);
    assert_number(metric(status, "nova_points").await, 4.0);
    assert_number(metric(status, "nova_series_expired_total").await, 0.0);
    assert_eq!(client.send("RANGE keep 0 9").await, "POINTS 2 1 1;2 2");
    let drop = client.send(&format!("RANGE drop 0 {now}")).await;
    assert_eq!(drop, format!("POINTS 2 {} 4;{now} 3", now - 1));
}

/// A deletion is durable when it was answered, even if writes are not.
#[tokio::test]
async fn deleted_points_stay_away_when_the_server_is_killed() {
    let directory = tempdir().unwrap();
    let arguments = ["--status-listen=127.0.0.1:0", "--durability=fast"];
    let mut process = support::ServerProcess::spawn_with(directory.path(), &arguments);
    let status = process.wait_for_status_address();
    let mut client = Client::open(process.wait_until_ready()).await;
    // Points can reach the disk before they are deleted. A segment is then only written again at once if that removes at
    // least as much as it keeps.
    let dropped: Vec<_> = (1..=100).map(|n| format!("drop {n} {n}.5")).collect();
    let batch = format!("BATCH keep 1 1 keep 2 2 {}", dropped.join(" "));
    for command in [batch.as_str(), "DELETE keep 1 1", "DELETE drop ALL"] {
        assert_eq!(client.send(command).await, "OK");
    }
    assert_number(metric(status, "nova_deletions_total").await, 2.0);
    assert!(metric(status, "nova_deletions_waiting").await <= 2.0);
    drop(client);
    process.kill();

    let mut process = support::ServerProcess::spawn_with(directory.path(), &arguments);
    process.wait_for_status_address();
    let mut client = Client::open(process.wait_until_ready()).await;
    assert_eq!(client.send("RANGE keep 0 9").await, "POINTS 1 2 2");
    assert_eq!(client.send("RANGE drop 0 999").await, "POINTS 0");
    // Once the points have left the first log, the next start finds that nothing has the deleted ones anymore.
    let moved = async {
        // Without its points, the first log still exists as a marker.
        let log = directory.path().join("nova.wal");
        while fs::read(&log)
            .unwrap()
            .windows(4)
            .any(|name| name == b"keep")
        {
            sleep(Duration::from_millis(5)).await;
        }
    };
    timeout(PATIENCE, moved).await.unwrap();
    drop(client);
    process.kill();

    let mut process = support::ServerProcess::spawn_with(directory.path(), &arguments);
    let status = process.wait_for_status_address();
    let mut client = Client::open(process.wait_until_ready()).await;
    wait_for_metric(status, "nova_deletions_waiting", |found| found < 0.5).await;
    assert_number(metric(status, "nova_points").await, 1.0);
    assert_number(metric(status, "nova_series").await, 1.0);
    let (_, summary) = get(status, "/status").await;
    assert!(summary.contains("\ndeletions_waiting: 0\n"), "{summary}");
    assert_eq!(client.send("RANGE keep 0 9").await, "POINTS 1 2 2");
}

#[cfg(unix)]
#[tokio::test]
async fn a_log_that_cannot_grow_is_reported_and_reads_go_on() {
    let directory = tempdir().unwrap();
    // Writing past 8 KiB fails, as it would on a full disk. The start of a log takes about 4 KiB of that.
    let mut process = support::ServerProcess::spawn_limited(
        "trap '' XFSZ; ulimit -f 16",
        directory.path(),
        &["--status-listen", "127.0.0.1:0"],
    );
    let status = process.wait_for_status_address();
    let mut client = Client::open(process.wait_until_ready()).await;
    let mut written = 0;
    let refused = loop {
        let response = client.send(&format!("WRITE cpu {written} 1")).await;
        if response != "OK" {
            break response;
        }
        written += 1;
        assert!(written < 1_000);
    };
    assert!(refused.starts_with("ERR IO "), "{refused}");

    assert_number(metric(status, "nova_log_append_failures_total").await, 1.0);
    assert_number(metric(status, r#"nova_failing{task="log"}"#).await, 1.0);
    let errors = r#"nova_errors_total{command="write",code="IO"}"#;
    assert_number(metric(status, errors).await, 1.0);
    assert_number(metric(status, "nova_points").await, f64::from(written));
    let (_, summary) = get(status, "/status").await;
    assert!(
        summary.contains("problem: the last write failed: "),
        "{summary}"
    );
    assert_eq!(get(status, "/ready").await.0, 200);
    let count = client.send("QUERY cpu 0 9999 COUNT").await;
    assert_eq!(count, format!("SERIES 1 cpu 1 0 {written}"));
}

/// Undoing the failed write may have failed for earlier ones too, so they are stored again.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_write_replaces_a_log_with_unsynchronized_writes() {
    let directory = tempdir().unwrap();
    // As above: about 4 KiB for the writes in each log.
    let mut process = support::ServerProcess::spawn_limited(
        "trap '' XFSZ; ulimit -f 16",
        directory.path(),
        &["--durability=fast", "--max-unsynced-ms=600000"],
    );
    let mut client = Client::open(process.wait_until_ready()).await;
    let mut stored = 0;
    let mut stored_in_first_log = None;
    loop {
        match client.send(&format!("WRITE cpu {stored} 1")).await.as_str() {
            "OK" => stored += 1,
            error => {
                assert!(error.starts_with("ERR IO "), "{error}");
                if stored_in_first_log.is_some() {
                    break;
                }
                stored_in_first_log = Some(stored);
            }
        }
        assert!(stored < 1_000);
    }
    // The second log took about as many writes as the first.
    let first = stored_in_first_log.unwrap();
    assert!(
        stored > first + first / 2,
        "{first}, then {stored} in total"
    );
    process.kill();

    let mut process = support::ServerProcess::spawn(directory.path());
    let mut client = Client::open(process.wait_until_ready()).await;
    let count = client.send("QUERY cpu 0 9999 COUNT").await;
    assert_eq!(count, format!("SERIES 1 cpu 1 0 {stored}"));
}

/// Each connection needs a file handle. With 388, Nova keeps 256 for its own files and 68 for four queries at once. It
/// allows 64 connections, so the others are refused instead of running out of handles.
#[cfg(unix)]
#[tokio::test]
async fn a_low_limit_for_open_files_lowers_the_number_of_connections() {
    let directory = tempdir().unwrap();
    let arguments = ["--status-listen=127.0.0.1:0", "--max-concurrent-queries=4"];
    let mut process =
        support::ServerProcess::spawn_limited("ulimit -n 388", directory.path(), &arguments);
    let status = process.wait_for_status_address();
    let address = process.wait_until_ready();
    let connections = async |expected: &str| {
        let expected = format!("\nconnections: {expected}\n");
        let shown = async {
            while !get(status, "/status").await.1.contains(&expected) {
                sleep(Duration::from_millis(20)).await;
            }
        };
        timeout(PATIENCE, shown).await.expect(&expected);
    };
    let mut first = Client::open(address).await;
    assert_eq!(first.send("WRITE cpu 1 1").await, "OK");
    connections("1 of 64").await;
    let mut others = Vec::new();
    for _ in 0..80 {
        others.push(TcpStream::connect(address).await.unwrap());
    }
    connections("64 of 64").await;
    assert_eq!(first.send("WRITE cpu 2 2").await, "OK");
    drop(others);
    connections("1 of 64").await;
    let mut later = Client::open(address).await;
    assert_eq!(later.send("RANGE cpu 0 9").await, "POINTS 2 1 1;2 2");
}

/// Load balancers ask for the first two, and they say nothing that matters.
#[tokio::test]
async fn only_users_with_the_right_to_read_see_more_than_the_health() {
    const PASSWORD: &str = "correct-horse-battery";
    let directory = tempdir().unwrap();
    let file = directory.path().join("users.toml");
    let password = Password::new(PASSWORD.to_owned()).unwrap();
    let entries = [("reader", Right::Read), ("writer", Right::Write)];
    let entries = entries.map(|(name, right)| describe_user(name, &[right], &password).unwrap());
    // What these pages show is about all series and all clients, so a user that may only use some metrics can't see it.
    let team = describe_user("team", &[Right::Read], &password).unwrap();
    fs::write(&file, entries.concat() + &team + "metrics = [\"team_*\"]\n").unwrap();
    let users = Users::new(None).with_file(&file).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let status = StatusAddress {
        listener,
        access: Some(Access::new(&users).unwrap()),
        certificate: None,
        allow_any_host: false,
    };
    tokio::spawn(serve_status(status, Arc::new(Monitor::default())));

    assert_eq!(get(address, "/health").await.0, 200);
    assert_eq!(get(address, "/ready").await, (503, "starting\n".to_owned()));
    assert_eq!(get(address, "/other").await.0, 404);
    // `reader:correct-horse-battery`, and so on.
    let reader = "cmVhZGVyOmNvcnJlY3QtaG9yc2UtYmF0dGVyeQ==";
    let writer = "d3JpdGVyOmNvcnJlY3QtaG9yc2UtYmF0dGVyeQ==";
    let team = "dGVhbTpjb3JyZWN0LWhvcnNlLWJhdHRlcnk=";
    let wrong = "cmVhZGVyOndyb25n";
    for path in ["/metrics", "/status", "/status?x"] {
        for (header, expected) in [
            (String::new(), "HTTP/1.1 401 Unauthorized\r\n"),
            (format!("Authorization: Basic {wrong}\r\n"), "HTTP/1.1 401 "),
            (
                format!("Authorization: Bearer {reader}\r\n"),
                "HTTP/1.1 401 ",
            ),
            (
                format!("Authorization: Basic {writer}\r\n"),
                "HTTP/1.1 403 ",
            ),
            (format!("Authorization: Basic {team}\r\n"), "HTTP/1.1 403 "),
            (
                format!("Authorization: Basic {reader}\r\n"),
                "HTTP/1.1 200 ",
            ),
            (format!("authorization:basic {reader}\r\n"), "HTTP/1.1 200 "),
        ] {
            let request = format!("GET {path} HTTP/1.1\r\nHost: nova\r\n{header}\r\n");
            let response = exchange(address, &request).await;
            assert!(response.starts_with(expected), "{request}{response}");
            let asks = response.contains("\r\nWWW-Authenticate: Basic ");
            assert_eq!(asks, expected.contains("401"), "{response}");
            let shows = response.contains("version") || response.contains("nova_build");
            assert_eq!(shows, expected.contains("200"), "{response}");
        }
    }
}

#[tokio::test]
async fn an_intact_database_lacks_no_points() {
    let server = Server::start(ServerLimits::default()).await;
    for name in [
        "nova_gaps",
        "nova_points_missing",
        "nova_reads_repeated_total",
    ] {
        let found = metric(server.status, name).await;
        assert!(found.abs() < 1e-9, "{name} is {found}");
    }
}

/// Whoever reaches this address could otherwise make an orchestrator restart a server that works.
#[tokio::test]
async fn silent_connections_keep_nobody_from_an_answer() {
    let server = Server::start(ServerLimits::default()).await;
    let status = server.status;
    // Each opens another connection as soon as the server closes one. Some send a byte now and then.
    let mut silent = tokio::task::JoinSet::new();
    for index in 0..64 {
        silent.spawn(async move {
            loop {
                let mut stream = TcpStream::connect(status).await.unwrap();
                let mut byte = [0];
                loop {
                    let closed = timeout(Duration::from_millis(20), stream.read(&mut byte)).await;
                    if closed.is_ok() || (index % 2 == 0 && stream.write_all(b"G").await.is_err()) {
                        break;
                    }
                }
                // Reopening must not use up the ports of this machine.
                sleep(Duration::from_millis(20)).await;
            }
        });
    }
    sleep(Duration::from_millis(200)).await;
    for _ in 0..50 {
        for (path, expected) in [("/health", "ok\n"), ("/ready", "ready\n")] {
            let answer = timeout(Duration::from_secs(1), get(status, path)).await;
            assert_eq!(answer.expect(path), (200, expected.to_owned()));
        }
        sleep(Duration::from_millis(20)).await;
    }
    assert!(silent.try_join_next().is_none(), "a client ended");
}

/// The browser of somebody on this machine would show a page of `nova.example` what `127.0.0.1` answers, if that name stood
/// for it.
#[tokio::test]
async fn a_web_page_cannot_read_the_status_under_a_name_of_its_own() {
    async fn start(ip: &str, allow_any_host: bool) -> SocketAddr {
        let listener = TcpListener::bind((ip, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let address = StatusAddress {
            allow_any_host,
            ..listener.into()
        };
        tokio::spawn(serve_status(address, Arc::new(Monitor::default())));
        ([127, 0, 0, 1], port).into()
    }
    async fn code(address: SocketAddr, path: &str, hosts: &str) -> String {
        let request = format!("GET {path} HTTP/1.1\r\n{hosts}\r\n");
        let answer = exchange(address, &request).await;
        assert!(answer.contains("\r\nX-Content-Type-Options: nosniff\r\n"));
        let shows = answer.contains("version") || answer.contains("nova_build");
        assert_eq!(shows, answer.starts_with("HTTP/1.1 200 ") && path.len() > 6);
        answer.split(' ').nth(1).unwrap().to_owned()
    }
    let local = start("127.0.0.1", false).await;
    for path in ["/metrics", "/status"] {
        for (hosts, expected) in [
            ("Host: 127.0.0.1:7423\r\n", "200"),
            ("host:LOCALHOST\r\n", "200"),
            ("Host: [::1]:7423\r\n", "200"),
            ("", "200"),
            ("Host: nova.example:7423\r\n", "403"),
            ("Host: localhost\r\nHost: nova.example\r\n", "403"),
            ("Host:\r\n", "403"),
        ] {
            assert_eq!(code(local, path, hosts).await, expected, "{path} {hosts}");
        }
    }
    // It says nothing that matters, and load balancers may use any name.
    let other = "Host: nova.example\r\n";
    assert_eq!(code(local, "/ready", other).await, "503");
    // Prometheus reaches other machines by their names.
    for (ip, allow_any_host) in [("127.0.0.1", true), ("0.0.0.0", false)] {
        let address = start(ip, allow_any_host).await;
        assert_eq!(code(address, "/metrics", other).await, "200", "{ip}");
    }
}

/// Reads and writes that fail because of a file name it in every protocol, and don't say where it is. The log does, and so
/// do the answers to commands that only administrators have.
#[cfg(all(unix, feature = "http"))]
#[tokio::test]
async fn clients_learn_which_file_failed_and_not_where_it_is() {
    use std::{os::unix::fs::PermissionsExt, path::Path};

    fn allow(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }
    /// Returns a command in the protocol of Redis, without the line feed that is sent after it.
    fn resp(command: &str) -> String {
        let words = command.split(' ');
        let words = words.map(|word| format!("${}\r\n{word}\r\n", word.len()));
        let words: Vec<_> = words.collect();
        let text = format!("*{}\r\n{}", words.len(), words.concat());
        text.trim_end_matches('\n').to_owned()
    }

    let parent = tempdir().unwrap();
    let directory = parent.path().join("private-place");
    let arguments = [
        "--status-listen=127.0.0.1:0",
        "--http-listen=127.0.0.1:0",
        "--max-segment-points=4",
    ];
    let mut process = support::ServerProcess::spawn_with(&directory, &arguments);
    let status = process.wait_for_status_address();
    let http = process.wait_for_http_address();
    let address = process.wait_until_ready();
    let mut nova = Client::open(address).await;
    let batch = r#"BATCH cpu 1 1 cpu 2 2 cpu{host="a"} 1 1 cpu{host="a"} 2 2"#;
    assert_eq!(nova.send(batch).await, "OK");
    wait_for_metric(status, "nova_segments", |segments| segments > 0.0).await;

    let files = fs::read_dir(directory.join("segments")).unwrap();
    let paths = files.map(|file| file.unwrap().path());
    let is_segment = |path: &std::path::PathBuf| path.extension().is_some_and(|it| it == "seg");
    let segment = paths.filter(is_segment).collect::<Vec<_>>().pop().unwrap();
    allow(&segment, 0o000);
    if fs::read(&segment).is_ok() {
        // Nothing is refused to an administrator of the system.
        return;
    }

    let mut redis = Client::open(address).await;
    let post = async |path: &str, body: &str| {
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        exchange(http, &request).await
    };
    let name = segment.file_name().unwrap().to_str().unwrap();
    let expected = format!("I/O error on {name}: Permission denied");
    // `TS.GET` needs no file, since the newest point of a series is in memory.
    let mut answers = vec![
        nova.send("RANGE cpu 0 9").await,
        nova.send("QUERY cpu 0 9").await,
        redis.send(&resp("TS.INFO cpu")).await,
        redis.send(&resp("TS.RANGE cpu 0 9")).await,
        redis.send(&resp("TS.MRANGE 0 9 FILTER host=a")).await,
        post("/v1/query", "cpu 0 9").await,
        post("/prometheus/api/v1/query", "query=cpu&time=0.005").await,
        post(
            "/prometheus/api/v1/query_range",
            "query=cpu&start=0&end=1&step=1",
        )
        .await,
    ];
    for answer in &answers {
        assert!(
            answer.contains("IO") && answer.contains(&expected),
            "{answer}"
        );
    }
    allow(&segment, 0o600);

    // A description is stored before its series is created.
    allow(&directory, 0o500);
    answers.push(redis.send(&resp("TS.CREATE new RETENTION 1000")).await);
    let rule = nova.send("RETENTION SET cpu 1h").await;
    allow(&directory, 0o700);
    let created = answers.last().unwrap();
    assert!(created.starts_with("-IO I/O error on "), "{created}");
    for answer in &answers {
        assert!(!answer.contains("private-place"), "{answer}");
        assert!(!answer.contains("segments"), "{answer}");
    }
    assert!(
        rule.starts_with("ERR IO ") && rule.contains("private-place"),
        "{rule}"
    );

    // Everything that is looked for was written before the answers. ThreadSanitizer, which also runs this test, holds
    // back a signal that asks the server to stop, for as long as its first thread sleeps.
    process.kill();
    let (_, output) = process.wait_for_exit();
    let lines = output.lines().filter(|line| {
        line.contains("a read or a write of a client failed")
            && line.contains(segment.to_str().unwrap())
    });
    // One line for all of them, unless the test takes longer than a minute.
    assert_eq!(lines.count(), 1, "{output}");
}
