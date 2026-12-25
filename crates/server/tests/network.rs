//! Faults of the network between a client and the server, and between a primary and its replica: links that are slow,
//! that pass one byte at a time, that stall, and that are cut in the middle of a message. A proxy between the two sides
//! causes them. Each test checks what the client sees and what is stored. The cut of a whole network between servers
//! is in `scripts/partition.py`.
#![cfg(unix)]

mod support;

use std::{
    collections::BTreeSet,
    fs,
    io::{self, BufRead, BufReader, ErrorKind, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use support::ServerProcess;
use tempfile::{TempDir, tempdir};

const PATIENCE: Duration = Duration::from_secs(60);

/// What the proxy does with the bytes that pass it, in both directions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    None,
    /// Waits this long before it passes on what it read.
    Delay(Duration),
    /// Passes on one byte at a time.
    OneByte,
    /// Passes on nothing, and reads nothing, without closing anything. A connection that stalled stays so for good, as
    /// one whose route is gone, so only a new one passes data once the fault ends.
    Stall,
}

/// Passes connections on to `target`, with a fault that can be changed at any time.
struct Proxy {
    address: SocketAddr,
    fault: Arc<Mutex<Fault>>,
    /// Both ends of every connection, to cut them. They keep a stalled connection open.
    streams: Arc<Mutex<Vec<TcpStream>>>,
    /// How many connections it accepted.
    accepted: Arc<AtomicUsize>,
}

impl Proxy {
    fn start(target: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let fault = Arc::new(Mutex::new(Fault::None));
        let streams = Arc::new(Mutex::new(Vec::new()));
        let accepted = Arc::new(AtomicUsize::new(0));
        let (accepted_fault, accepted_streams) = (Arc::clone(&fault), Arc::clone(&streams));
        let count = Arc::clone(&accepted);
        thread::spawn(move || {
            for client in listener.incoming() {
                let Ok(client) = client else { return };
                count.fetch_add(1, Ordering::Relaxed);
                let Ok(server) = TcpStream::connect(target) else {
                    continue;
                };
                for stream in [&client, &server] {
                    stream.set_nodelay(true).unwrap();
                    lock(&accepted_streams).push(stream.try_clone().unwrap());
                }
                for (from, to) in [
                    (client.try_clone().unwrap(), server.try_clone().unwrap()),
                    (server, client),
                ] {
                    let fault = Arc::clone(&accepted_fault);
                    thread::spawn(move || pump(from, to, &fault));
                }
            }
        });
        Self {
            address,
            fault,
            streams,
            accepted,
        }
    }

    fn accepted(&self) -> usize {
        self.accepted.load(Ordering::Relaxed)
    }

    fn set(&self, fault: Fault) {
        *lock(&self.fault) = fault;
    }

    /// Closes every connection at once, wherever its messages are.
    fn cut(&self) {
        for stream in lock(&self.streams).drain(..) {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn pump(mut from: TcpStream, mut to: TcpStream, fault: &Mutex<Fault>) {
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let now = *lock(fault);
        // The clones in the proxy keep both ends open.
        if now == Fault::Stall {
            return;
        }
        let wanted = if now == Fault::OneByte {
            1
        } else {
            buffer.len()
        };
        let read = match from.read(&mut buffer[..wanted]) {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        if *lock(fault) == Fault::Stall {
            return;
        }
        if let Fault::Delay(delay) = now {
            thread::sleep(delay);
        }
        if to.write_all(&buffer[..read]).is_err() {
            break;
        }
    }
    let _ = from.shutdown(Shutdown::Both);
    let _ = to.shutdown(Shutdown::Both);
}

fn spawn(directory: &TempDir, settings: &str) -> ServerProcess {
    let file = directory.path().join("nova.toml");
    fs::write(&file, settings).unwrap();
    ServerProcess::spawn_with(
        &directory.path().join("data"),
        &["--config", file.to_str().unwrap()],
    )
}

fn start(directory: &TempDir, settings: &str) -> (ServerProcess, SocketAddr) {
    let mut server = spawn(directory, settings);
    let address = server.wait_until_ready();
    (server, address)
}

/// Returns how many connections of clients a server has, from its metrics.
fn connections(status: SocketAddr) -> u64 {
    let mut stream = TcpStream::connect(status).unwrap();
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    let request = "GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    stream.write_all(request.as_bytes()).unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    let mut lines = answer.lines();
    let found = lines.find_map(|line| line.strip_prefix("nova_connections "));
    found.unwrap().parse().unwrap()
}

/// Sends commands on one connection, and returns the answer to each.
fn ask(address: SocketAddr, commands: &[String]) -> Vec<String> {
    let stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    let mut text = commands.join("\n");
    text.push('\n');
    (&stream).write_all(text.as_bytes()).unwrap();
    let mut reader = BufReader::new(stream);
    (0..commands.len())
        .map(|_| {
            let mut answer = String::new();
            reader.read_line(&mut answer).unwrap();
            answer.trim_end().to_owned()
        })
        .collect()
}

fn writes(timestamps: impl IntoIterator<Item = i64>) -> Vec<String> {
    timestamps
        .into_iter()
        .map(|timestamp| format!("WRITE cpu {timestamp} 1.5"))
        .collect()
}

/// The points of `cpu`, with their values.
fn points(address: SocketAddr) -> Vec<(i64, String)> {
    let answer = ask(address, &[format!("RANGE cpu {} {}", i64::MIN, i64::MAX)]).remove(0);
    let body = answer
        .strip_prefix("POINTS ")
        .and_then(|rest| rest.split_once(' '))
        .map_or("", |(_, body)| body);
    body.split(';')
        .filter(|point| !point.is_empty())
        .map(|point| {
            let (timestamp, value) = point.split_once(' ').unwrap();
            (timestamp.parse().unwrap(), value.to_owned())
        })
        .collect()
}

fn timestamps(address: SocketAddr) -> BTreeSet<i64> {
    points(address)
        .into_iter()
        .map(|(timestamp, _)| timestamp)
        .collect()
}

fn wait_until(what: &str, mut is_done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !is_done() {
        assert!(started.elapsed() < PATIENCE, "waited for: {what}");
        thread::sleep(Duration::from_millis(50));
    }
}

/// A cut in the middle of a line stores nothing of that line: `WRITE cpu 2 1.` would be a complete write of 1.0.
/// What was answered before is stored, and the server goes on.
#[test]
fn a_line_that_a_cut_ends_is_not_stored() {
    let directory = tempdir().unwrap();
    let (_server, address) = start(&directory, "");
    let proxy = Proxy::start(address);
    let stream = TcpStream::connect(proxy.address).unwrap();
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    (&stream).write_all(b"WRITE cpu 1 1.5\n").unwrap();
    let mut answer = String::new();
    BufReader::new(&stream).read_line(&mut answer).unwrap();
    assert_eq!(answer, "OK\n");
    (&stream).write_all(b"WRITE cpu 2 1.").unwrap();
    // Until the server has read it.
    thread::sleep(Duration::from_millis(300));
    proxy.cut();
    thread::sleep(Duration::from_millis(300));
    assert_eq!(points(address), [(1, "1.5".to_owned())]);
    assert_eq!(ask(address, &writes([3])), ["OK"]);
}

/// Requests that arrive one byte at a time, and answers that leave one byte at a time, are whole: every write is
/// answered and stored.
#[test]
fn writes_that_arrive_one_byte_at_a_time_are_all_stored() {
    let directory = tempdir().unwrap();
    let (_server, address) = start(&directory, "");
    let proxy = Proxy::start(address);
    proxy.set(Fault::OneByte);
    let answers = ask(proxy.address, &writes(1..=50));
    assert!(answers.iter().all(|answer| answer == "OK"), "{answers:?}");
    proxy.set(Fault::None);
    assert_eq!(timestamps(address), (1..=50).collect::<BTreeSet<_>>());
}

/// A client that sends requests but takes no answers is closed once it has taken nothing for
/// `client_idle_timeout_ms`, and the server answers other clients meanwhile.
#[test]
fn a_client_that_takes_no_answers_is_closed_and_others_go_on() {
    let directory = tempdir().unwrap();
    let settings = "client_idle_timeout_ms = 2000\nstatus_listen = \"127.0.0.1:0\"\n";
    let mut server = spawn(&directory, settings);
    let status = server.wait_for_status_address();
    let address = server.wait_until_ready();
    assert_eq!(ask(address, &writes(1..=1000)), vec!["OK"; 1000]);
    // Each answer has every point, so the answers fill what the network holds long before the requests end.
    let stalled = TcpStream::connect(address).unwrap();
    let range = format!("RANGE cpu {} {}\n", i64::MIN, i64::MAX);
    stalled
        .set_write_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let mut sent = 0;
    while sent < 10_000 && (&stalled).write_all(range.as_bytes()).is_ok() {
        sent += 1;
    }
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(3) {
        let begun = Instant::now();
        assert_eq!(ask(address, &writes([2000])), ["OK"]);
        assert!(
            begun.elapsed() < Duration::from_secs(1),
            "{:?}",
            begun.elapsed()
        );
        thread::sleep(Duration::from_millis(100));
    }
    // Reading before the server has given it up would go on with the answers, as for any client that is only slow.
    wait_until("the end of the connection", || connections(status) == 0);
    // Closed: what it has not read yet ends, rather than going on forever. Some systems refuse to change a connection
    // that the other side has closed already.
    let _ = stalled.set_read_timeout(Some(PATIENCE));
    let mut rest = Vec::new();
    let ended = (&stalled).read_to_end(&mut rest);
    let is_open =
        |error: &io::Error| matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut);
    assert!(!ended.as_ref().is_err_and(is_open), "still open: {ended:?}");
    let complete = rest
        .split_inclusive(|byte| *byte == b'\n')
        .filter(|answer| answer.ends_with(b"\n"))
        .count();
    assert!(complete < sent, "{complete} of {sent} answers");
}

/// A primary and a replica that follows it through a proxy.
struct Pair {
    _primary: ServerProcess,
    primary: SocketAddr,
    _replica: ServerProcess,
    replica: SocketAddr,
    proxy: Proxy,
    _directories: [TempDir; 2],
}

impl Pair {
    fn start() -> Self {
        let directories = [tempdir().unwrap(), tempdir().unwrap()];
        let (primary_process, primary) = start(&directories[0], "replication = true\n");
        let proxy = Proxy::start(primary);
        let (replica_process, replica) = start(
            &directories[1],
            &format!(
                "replica_of = \"{}\"\nreplica_name = \"replica\"\n",
                proxy.address
            ),
        );
        Self {
            _primary: primary_process,
            primary,
            _replica: replica_process,
            replica,
            proxy,
            _directories: directories,
        }
    }

    fn wait_for_same_points(&self) {
        let expected = points(self.primary);
        wait_until("the replica has every point of the primary", || {
            points(self.replica) == expected
        });
    }
}

/// A slow link, one that passes one byte at a time, and cuts in the middle of messages, while the primary is written
/// to: the replica ends with every point of the primary, each once and with its value.
#[test]
fn a_replica_behind_a_faulty_link_gets_every_change() {
    let pair = Pair::start();
    assert_eq!(ask(pair.primary, &writes(1..=100)), vec!["OK"; 100]);
    pair.wait_for_same_points();

    pair.proxy.set(Fault::Delay(Duration::from_millis(50)));
    assert_eq!(ask(pair.primary, &writes(101..=300)), vec!["OK"; 200]);
    pair.wait_for_same_points();

    pair.proxy.set(Fault::OneByte);
    assert_eq!(ask(pair.primary, &writes(301..=400)), vec!["OK"; 100]);
    pair.wait_for_same_points();

    pair.proxy.set(Fault::None);
    for round in 0..5 {
        let first = 1000 + round * 100;
        assert_eq!(
            ask(pair.primary, &writes(first..first + 50)),
            vec!["OK"; 50]
        );
        pair.proxy.cut();
        assert_eq!(
            ask(pair.primary, &writes(first + 50..first + 100)),
            vec!["OK"; 50]
        );
        thread::sleep(Duration::from_millis(100));
    }
    pair.wait_for_same_points();
    assert_eq!(timestamps(pair.replica).len(), 900);
}

/// A link that passes nothing for longer than the replica waits for its primary, and closes nothing: the replica
/// connects again, and gets what was written meanwhile. It takes more than 10 seconds, so it runs where
/// `NOVA_FAULTS` is set, as in the weekly workflow.
#[test]
fn a_replica_whose_link_stalls_connects_again() {
    if std::env::var_os("NOVA_FAULTS").is_none() {
        eprintln!("skipped: set NOVA_FAULTS to let a link stall for 15 seconds");
        return;
    }
    let pair = Pair::start();
    assert_eq!(ask(pair.primary, &writes(1..=100)), vec!["OK"; 100]);
    pair.wait_for_same_points();
    let accepted = pair.proxy.accepted();
    pair.proxy.set(Fault::Stall);
    assert_eq!(ask(pair.primary, &writes(101..=200)), vec!["OK"; 100]);
    thread::sleep(Duration::from_secs(15));
    // The stalled connections stay open and pass nothing for good, so only a new one can bring the rest.
    pair.proxy.set(Fault::None);
    assert_eq!(ask(pair.primary, &writes(201..=300)), vec!["OK"; 100]);
    pair.wait_for_same_points();
    assert_eq!(timestamps(pair.replica).len(), 300);
    assert!(pair.proxy.accepted() > accepted);
}
