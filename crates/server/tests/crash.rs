//! Repeatedly stops a real server under concurrent writes and checks what survives each restart.
//! Most rounds kill it, and some ask it to shut down cleanly.
//!
//! This covers process crashes. Writes cut short by power loss or a full disk are covered byte by
//! byte in the engine's `crash_matrix` tests and the WAL's fault-injection tests.

mod support;

use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Write},
    net::{SocketAddr, TcpStream},
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

use support::ServerProcess;
use tempfile::tempdir;

const ROUNDS: u32 = 24;
const CLIENTS: usize = 8;
const BATCH_POINTS: i64 = 8;
const TIMEOUT: Duration = Duration::from_secs(10);

struct Connection {
    writer: TcpStream,
    reader: BufReader<TcpStream>,
}

impl Connection {
    fn open(address: SocketAddr) -> std::io::Result<Self> {
        let writer = TcpStream::connect(address)?;
        writer.set_read_timeout(Some(TIMEOUT))?;
        let reader = BufReader::new(writer.try_clone()?);
        Ok(Self { writer, reader })
    }

    /// Returns `None` when the server went away before sending a complete response.
    fn request(&mut self, command: &str) -> Option<String> {
        self.writer
            .write_all(format!("{command}\n").as_bytes())
            .ok()?;
        let mut response = String::new();
        self.reader.read_line(&mut response).ok()?;
        response.strip_suffix('\n').map(str::to_owned)
    }
}

/// One `WRITE` or `BATCH`, covering consecutive timestamps.
struct Operation {
    first: i64,
    points: i64,
    /// Whether the points must be present from now on.
    durable: bool,
}

impl Operation {
    fn timestamps(&self) -> std::ops::Range<i64> {
        self.first..self.first + self.points
    }
}

/// A client that owns one metric and remembers everything it sent.
struct Client {
    metric: String,
    next_timestamp: i64,
    operations: Vec<Operation>,
}

#[allow(clippy::cast_precision_loss, reason = "test timestamps are small")]
fn value_at(timestamp: i64) -> f64 {
    timestamp as f64 + 0.5
}

impl Client {
    fn new(index: usize) -> Self {
        Self {
            metric: format!("client.{index}"),
            next_timestamp: 0,
            operations: Vec::new(),
        }
    }

    /// Alternates single writes and batches until the server goes away.
    fn write_until_crash(&mut self, address: SocketAddr, acknowledged: &AtomicUsize) {
        let Ok(mut connection) = Connection::open(address) else {
            return;
        };
        loop {
            let points = if self.operations.len().is_multiple_of(2) {
                1
            } else {
                BATCH_POINTS
            };
            let mut operation = Operation {
                first: self.next_timestamp,
                points,
                durable: false,
            };
            self.next_timestamp += points;
            let name = if points == 1 { "WRITE" } else { "BATCH" };
            let command = operation
                .timestamps()
                .fold(name.to_owned(), |command, timestamp| {
                    format!(
                        "{command} {} {timestamp} {}",
                        self.metric,
                        value_at(timestamp)
                    )
                });

            let response = connection.request(&command);
            operation.durable = response.is_some();
            self.operations.push(operation);
            match response.as_deref() {
                Some("OK") => acknowledged.fetch_add(1, Ordering::Relaxed),
                Some(error) => panic!("write refused: {error}"),
                None => return,
            };
        }
    }

    /// Checks the recovered points against every operation sent so far. Returns how many
    /// unacknowledged operations turned out to have been stored.
    fn verify(&mut self, connection: &mut Connection, round: u32) -> usize {
        let metric = &self.metric;
        let response = connection
            .request(&format!("RANGE {metric} {} {}", i64::MIN, i64::MAX))
            .expect("range response");
        let mut recovered = parse_points(&response);
        let mut unacknowledged = 0;

        self.operations.retain_mut(|operation| {
            let found: Vec<_> = operation
                .timestamps()
                .filter_map(|timestamp| {
                    recovered.remove(&timestamp).map(|value| (timestamp, value))
                })
                .collect();
            for (timestamp, value) in &found {
                assert_eq!(
                    value.to_bits(),
                    value_at(*timestamp).to_bits(),
                    "round {round}: wrong value for {metric} at {timestamp}"
                );
            }

            let complete = found.len() == operation.timestamps().count();
            if operation.durable {
                assert!(
                    complete,
                    "round {round}: lost durable points of {metric} from {}",
                    operation.first
                );
            } else {
                assert!(
                    complete || found.is_empty(),
                    "round {round}: partial batch of {metric} from {}",
                    operation.first
                );
                unacknowledged += usize::from(complete);
            }
            // A stored operation must stay stored. One that was not must never reappear.
            operation.durable = complete;
            complete
        });

        assert!(
            recovered.is_empty(),
            "round {round}: unexpected points in {metric}: {recovered:?}"
        );
        unacknowledged
    }
}

fn parse_points(response: &str) -> BTreeMap<i64, f64> {
    let body = response
        .strip_prefix("POINTS ")
        .and_then(|rest| rest.split_once(' '))
        .unwrap_or_else(|| panic!("unexpected response: {response}"))
        .1;
    body.split(';')
        .filter(|point| !point.is_empty())
        .map(|point| {
            let (timestamp, value) = point.split_once(' ').expect("timestamp and value");
            (timestamp.parse().unwrap(), value.parse().unwrap())
        })
        .collect()
}

fn verify_all(clients: &mut [Client], address: SocketAddr, round: u32) -> usize {
    let mut connection = Connection::open(address).expect("connect to restarted server");
    clients
        .iter_mut()
        .map(|client| client.verify(&mut connection, round))
        .sum()
}

/// Kills the server, or in every fifth round shuts it down cleanly while writes are in progress.
fn stop(server: &mut ServerProcess, round: u32) {
    #[cfg(unix)]
    if round % 5 == 4 {
        server.signal("-TERM");
        let (status, output) = server.wait_for_exit();
        assert!(status.success(), "round {round}: {output}");
        return;
    }
    let _ = round;
    server.kill();
}

#[test]
fn acknowledged_writes_survive_repeated_crashes() {
    stop_repeatedly(tempdir().unwrap().path(), &[], 0);
}

/// Losing power can undo writes in this mode, but the end of the process can't.
#[test]
fn acknowledged_writes_survive_crashes_before_they_are_synchronized() {
    let arguments = ["--durability", "fast", "--max-segment-points", "100"];
    stop_repeatedly(tempdir().unwrap().path(), &arguments, 20);
}

/// Every group or two fills a segment, so most stops interrupt a step of moving points to disk or of
/// merging segments.
#[test]
fn acknowledged_writes_survive_crashes_while_segments_are_written() {
    let directory = tempdir().unwrap();
    let arguments = ["--max-segment-points", "20"];
    let mut clients = stop_repeatedly(directory.path(), &arguments, 20);

    // Merging catches up once the server is left alone, and every write is still there. Each merge syncs
    // files, which takes long while something else uses the disk, so only one that stands still fails.
    let mut server = ServerProcess::spawn_with(directory.path(), &arguments);
    let address = server.wait_until_ready();
    let started = Instant::now();
    let (mut progress, mut seen) = (started, 0);
    let (newest, left) = loop {
        let numbers = segment_numbers(directory.path());
        let newest = numbers.iter().copied().max().unwrap_or(0);
        if newest != seen {
            (progress, seen) = (Instant::now(), newest);
        }
        // Fewer than 8 for each of the 5 sizes that there can be.
        if numbers.len() < 40
            || progress.elapsed() > 3 * TIMEOUT
            || started.elapsed() > 30 * TIMEOUT
        {
            break (newest, numbers.len());
        }
        thread::sleep(Duration::from_millis(5));
    };
    println!("{newest} segments were started and {left} are left");
    // A busy machine writes fewer, but always enough to need merging.
    assert!(newest > 60 && left < 40, "{left} of {newest} are left");
    verify_all(&mut clients, address, ROUNDS + 1);
    server.kill();
}

/// Each request has several parts, of which any can be stored if there was no answer. Sending the same again completes
/// them.
#[cfg(feature = "http")]
#[test]
fn points_that_were_confirmed_over_http_survive_repeated_crashes() {
    /// More than two records of the log can hold.
    const POINTS: i64 = 1_500;

    let directory = tempdir().unwrap();
    let arguments = ["--http-listen", "127.0.0.1:0"];
    // For each client, how many points were confirmed.
    let mut clients = [0_i64; 4];
    for round in 0..13 {
        let mut server = ServerProcess::spawn_with(directory.path(), &arguments);
        let http = server.wait_for_http_address();
        let mut connection = Connection::open(server.wait_until_ready()).unwrap();
        for (index, &confirmed) in clients.iter().enumerate() {
            let all = format!("RANGE http.{index} {} {}", i64::MIN, i64::MAX);
            let points = parse_points(&connection.request(&all).expect("range response"));
            let found = points.range(..confirmed).count();
            assert_eq!(i64::try_from(found), Ok(confirmed), "round {round}");
            for (&timestamp, value) in &points {
                assert_eq!(value.to_bits(), value_at(timestamp).to_bits());
                assert!((0..confirmed + POINTS).contains(&timestamp));
            }
        }
        let answers = AtomicUsize::new(0);
        thread::scope(|scope| {
            for (index, confirmed) in clients.iter_mut().enumerate() {
                let answers = &answers;
                scope.spawn(move || {
                    let Ok(mut connection) = Connection::open(http) else {
                        return;
                    };
                    loop {
                        let lines = (*confirmed..*confirmed + POINTS).map(|timestamp| {
                            format!("http.{index} {timestamp} {}\n", value_at(timestamp))
                        });
                        let body: String = lines.collect();
                        let length = body.len();
                        let request = format!(
                            "POST /v1/write HTTP/1.1\r\nHost: localhost\r\nContent-Length: {length}\r\n\r\n{body}"
                        );
                        // The answer has a line for its status, some headers, and a line for its body.
                        let Some(status) = connection.request(&request) else {
                            return;
                        };
                        assert_eq!(status, "HTTP/1.1 200 OK\r");
                        let mut line = String::new();
                        while !line.starts_with('{') {
                            line.clear();
                            if !matches!(connection.reader.read_line(&mut line), Ok(1..)) {
                                return;
                            }
                        }
                        assert_eq!(line, format!("{{\"points\":{POINTS}}}\n"));
                        *confirmed += POINTS;
                        answers.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
            let deadline = Instant::now() + TIMEOUT;
            while answers.load(Ordering::Relaxed) < 3 + round % 4 && Instant::now() < deadline {
                thread::sleep(Duration::from_micros(100));
            }
            thread::sleep(Duration::from_micros(700 * round as u64));
            server.kill();
        });
        assert!(answers.into_inner() >= 3, "round {round}: writes stalled");
    }
}

/// Waits for a few acknowledged writes, and at least `min_writes`, before each stop. Returns the
/// clients, which know what they wrote.
fn stop_repeatedly(directory: &Path, arguments: &[&str], min_writes: usize) -> Vec<Client> {
    let mut clients: Vec<_> = (0..CLIENTS).map(Client::new).collect();
    let mut total_acknowledged = 0;
    let mut total_unacknowledged = 0;

    for round in 0..ROUNDS {
        // Sometimes crash during startup too, so recovery itself gets interrupted.
        if round % 3 == 2 {
            let mut interrupted = ServerProcess::spawn_with(directory, arguments);
            thread::sleep(Duration::from_millis(u64::from(round)));
            interrupted.kill();
        }

        let mut server = ServerProcess::spawn_with(directory, arguments);
        let address = server.wait_until_ready();
        total_unacknowledged += verify_all(&mut clients, address, round);

        let acknowledged = AtomicUsize::new(0);
        // Vary the progress made before the crash, and where it lands within a write.
        let target = min_writes + round as usize % 8;
        let extra_delay = Duration::from_micros(u64::from(round) * 350 % 6_000);
        thread::scope(|scope| {
            for client in &mut clients {
                let acknowledged = &acknowledged;
                scope.spawn(move || client.write_until_crash(address, acknowledged));
            }
            let deadline = Instant::now() + TIMEOUT;
            while acknowledged.load(Ordering::Relaxed) < target && Instant::now() < deadline {
                thread::sleep(Duration::from_micros(100));
            }
            thread::sleep(extra_delay);
            stop(&mut server, round);
        });
        let acknowledged = acknowledged.into_inner();
        assert!(acknowledged >= target, "round {round}: writes stalled");
        total_acknowledged += acknowledged;
    }

    let mut server = ServerProcess::spawn_with(directory, arguments);
    let address = server.wait_until_ready();
    total_unacknowledged += verify_all(&mut clients, address, ROUNDS);
    println!(
        "{ROUNDS} stops: {total_acknowledged} writes acknowledged, {total_unacknowledged} stored \
         without an acknowledgment"
    );
    clients
}

/// Segments are numbered in the order they were started.
fn segment_numbers(directory: &Path) -> Vec<u64> {
    let files = fs::read_dir(directory.join("segments")).unwrap();
    let names = files.map(|file| file.unwrap().file_name().into_string().unwrap());
    names
        .filter_map(|name| name.split('.').next()?.parse().ok())
        .collect()
}
