//! Faults of the network between a client and the server, and between a primary and its replica: links that are slow,
//! that pass one byte at a time, that stall, and that are cut in the middle of a message. A proxy between the two sides
//! causes them. Each test checks what the client sees and what is stored. The cut of a whole network between servers
//! is in `scripts/partition.py`.
#![cfg(unix)]

mod support;

use std::{
    collections::BTreeSet,
    fmt::Write as _,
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
    /// How many bytes it passed on, in both directions.
    passed: Arc<AtomicUsize>,
}

impl Proxy {
    fn start(target: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let fault = Arc::new(Mutex::new(Fault::None));
        let streams = Arc::new(Mutex::new(Vec::new()));
        let accepted = Arc::new(AtomicUsize::new(0));
        let passed = Arc::new(AtomicUsize::new(0));
        let (accepted_fault, accepted_streams) = (Arc::clone(&fault), Arc::clone(&streams));
        let (count, all_passed) = (Arc::clone(&accepted), Arc::clone(&passed));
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
                    let (fault, passed) = (Arc::clone(&accepted_fault), Arc::clone(&all_passed));
                    thread::spawn(move || pump(from, to, &fault, &passed));
                }
            }
        });
        Self {
            address,
            fault,
            streams,
            accepted,
            passed,
        }
    }

    fn accepted(&self) -> usize {
        self.accepted.load(Ordering::Relaxed)
    }

    fn passed(&self) -> usize {
        self.passed.load(Ordering::Relaxed)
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

fn pump(mut from: TcpStream, mut to: TcpStream, fault: &Mutex<Fault>, passed: &AtomicUsize) {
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
            // One side that only stops sending, as a replica that receives a copy does, still receives.
            Ok(0) => {
                let _ = to.shutdown(Shutdown::Write);
                return;
            }
            Err(_) => break,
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
        passed.fetch_add(read, Ordering::Relaxed);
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
    try_ask(address, commands).unwrap()
}

/// Does the same, but returns an error if the connection fails, as while the server starts again.
fn try_ask(address: SocketAddr, commands: &[String]) -> io::Result<Vec<String>> {
    let stream = TcpStream::connect(address)?;
    stream.set_read_timeout(Some(PATIENCE))?;
    let mut text = commands.join("\n");
    text.push('\n');
    (&stream).write_all(text.as_bytes())?;
    let mut reader = BufReader::new(stream);
    (0..commands.len())
        .map(|_| {
            let mut answer = String::new();
            if reader.read_line(&mut answer)? == 0 {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            Ok(answer.trim_end().to_owned())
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
    try_points(address).unwrap()
}

fn try_points(address: SocketAddr) -> io::Result<Vec<(i64, String)>> {
    let answer = try_ask(address, &[format!("RANGE cpu {} {}", i64::MIN, i64::MAX)])?.remove(0);
    let body = answer
        .strip_prefix("POINTS ")
        .and_then(|rest| rest.split_once(' '))
        .map_or("", |(_, body)| body);
    let points = body
        .split(';')
        .filter(|point| !point.is_empty())
        .map(|point| {
            let (timestamp, value) = point.split_once(' ').unwrap();
            (timestamp.parse().unwrap(), value.to_owned())
        })
        .collect();
    Ok(points)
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

/// A request over HTTP that writes the points of these times, and asks the server to close the connection after its
/// answer.
#[cfg(feature = "http")]
fn post(timestamps: impl IntoIterator<Item = i64>) -> (String, String) {
    let mut body = String::new();
    for timestamp in timestamps {
        writeln!(body, "cpu {timestamp} 1.5").unwrap();
    }
    let headers = format!(
        "POST /v1/write HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    (headers, body)
}

/// Sends a request and returns everything that arrives until the server closes the connection.
#[cfg(feature = "http")]
fn send_request(stream: &mut (impl Read + Write), (headers, body): &(String, String)) -> String {
    stream.write_all(headers.as_bytes()).unwrap();
    stream.write_all(body.as_bytes()).unwrap();
    stream.flush().unwrap();
    let mut answer = Vec::new();
    // An encrypted connection may end without saying so first, which is an error for the client, but not here.
    let _ = stream.read_to_end(&mut answer);
    String::from_utf8_lossy(&answer).into_owned()
}

/// Sends the headers and half of the body, and cuts every connection of the proxy once the server has read them.
#[cfg(feature = "http")]
fn cut_in_the_body(proxy: &Proxy, stream: &mut impl Write, (headers, body): &(String, String)) {
    stream.write_all(headers.as_bytes()).unwrap();
    stream
        .write_all(&body.as_bytes()[..body.len() / 2])
        .unwrap();
    stream.flush().unwrap();
    thread::sleep(Duration::from_millis(300));
    proxy.cut();
    thread::sleep(Duration::from_millis(300));
}

/// Writes over HTTP through a link that passes one byte at a time, then through a slow one, and then one that is cut in
/// the middle of a body: what was answered is stored, the request that was cut stores nothing, and sending it again
/// stores it.
#[cfg(feature = "http")]
#[test]
fn writes_over_http_behind_a_faulty_link_are_stored_whole() {
    let directory = tempdir().unwrap();
    let mut server = spawn(&directory, "http_listen = \"127.0.0.1:0\"\n");
    let http = server.wait_for_http_address();
    let address = server.wait_until_ready();
    let proxy = Proxy::start(http);
    let connect = || {
        let stream = TcpStream::connect(proxy.address).unwrap();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        stream
    };

    proxy.set(Fault::OneByte);
    let answer = send_request(&mut connect(), &post(1..=20));
    assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
    proxy.set(Fault::Delay(Duration::from_millis(20)));
    let answer = send_request(&mut connect(), &post(21..=40));
    assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
    assert_eq!(timestamps(address), (1..=40).collect::<BTreeSet<_>>());

    proxy.set(Fault::None);
    let request = post(41..=60);
    cut_in_the_body(&proxy, &mut connect(), &request);
    assert_eq!(timestamps(address), (1..=40).collect::<BTreeSet<_>>());
    let answer = send_request(&mut connect(), &request);
    assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
    assert_eq!(timestamps(address), (1..=60).collect::<BTreeSet<_>>());
}

/// Makes a certificate for `localhost`, and returns the files of it and of its key.
#[cfg(feature = "tls")]
fn make_certificate(directory: &TempDir) -> (std::path::PathBuf, std::path::PathBuf) {
    let key = rcgen::KeyPair::generate().unwrap();
    let parameters = rcgen::CertificateParams::new(["localhost".to_owned()]).unwrap();
    let certificate = parameters.self_signed(&key).unwrap();
    let files = (
        directory.path().join("cert.pem"),
        directory.path().join("key.pem"),
    );
    fs::write(&files.0, certificate.pem()).unwrap();
    fs::write(&files.1, key.serialize_pem()).unwrap();
    files
}

/// Settings that encrypt connections with the certificate.
#[cfg(feature = "tls")]
fn encrypted_settings(directory: &TempDir, more: &str) -> String {
    let (certificate, key) = make_certificate(directory);
    format!(
        "tls_cert_file = {:?}\ntls_key_file = {:?}\n{more}",
        certificate.to_str().unwrap(),
        key.to_str().unwrap()
    )
}

/// Connects to `address` and starts to encrypt what is sent, trusting only the certificate in `directory`. The
/// handshake happens with the first bytes that are written or read.
#[cfg(feature = "tls")]
fn connect_encrypted(
    directory: &TempDir,
    address: SocketAddr,
) -> rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
    use rustls::{
        ClientConfig, ClientConnection, RootCertStore, StreamOwned,
        crypto::aws_lc_rs,
        pki_types::{CertificateDer, ServerName, pem::PemObject},
    };

    let mut roots = RootCertStore::empty();
    let certificate = CertificateDer::from_pem_file(directory.path().join("cert.pem")).unwrap();
    roots.add(certificate).unwrap();
    let config = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = ServerName::try_from("localhost").unwrap();
    let connection = ClientConnection::new(Arc::new(config), name).unwrap();
    let stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    StreamOwned::new(connection, stream)
}

/// Sends commands on an encrypted connection, and returns the answer to each.
#[cfg(feature = "tls")]
fn ask_encrypted(
    stream: rustls::StreamOwned<rustls::ClientConnection, TcpStream>,
    commands: &[String],
) -> Vec<String> {
    let mut reader = BufReader::new(stream);
    let mut text = commands.join("\n");
    text.push('\n');
    reader.get_mut().write_all(text.as_bytes()).unwrap();
    reader.get_mut().flush().unwrap();
    (0..commands.len())
        .map(|_| {
            let mut answer = String::new();
            reader.read_line(&mut answer).unwrap();
            answer.trim_end().to_owned()
        })
        .collect()
}

/// Encrypted connections through a link that passes one byte at a time, also during the handshake, and through one that
/// is cut in the middle of a line: every write that was answered is stored, the line that was cut isn't, and the server
/// goes on.
#[cfg(feature = "tls")]
#[test]
fn encrypted_writes_behind_a_faulty_link_are_stored_whole() {
    let directory = tempdir().unwrap();
    let settings = encrypted_settings(&directory, "tls_listen = \"127.0.0.1:0\"\n");
    let mut server = spawn(&directory, &settings);
    let encrypted = server.wait_for_tls_address();
    let address = server.wait_until_ready();
    let proxy = Proxy::start(encrypted);

    proxy.set(Fault::OneByte);
    let answers = ask_encrypted(
        connect_encrypted(&directory, proxy.address),
        &writes(1..=50),
    );
    assert_eq!(answers, vec!["OK"; 50]);
    proxy.set(Fault::Delay(Duration::from_millis(20)));
    let answers = ask_encrypted(
        connect_encrypted(&directory, proxy.address),
        &writes(51..=60),
    );
    assert_eq!(answers, vec!["OK"; 10]);

    proxy.set(Fault::None);
    let mut stream = connect_encrypted(&directory, proxy.address);
    stream.write_all(b"WRITE cpu 61 1.5\n").unwrap();
    let mut answer = String::new();
    BufReader::new(&mut stream).read_line(&mut answer).unwrap();
    assert_eq!(answer, "OK\n");
    stream.write_all(b"WRITE cpu 62 1.").unwrap();
    stream.flush().unwrap();
    thread::sleep(Duration::from_millis(300));
    proxy.cut();
    thread::sleep(Duration::from_millis(300));
    assert_eq!(timestamps(address), (1..=61).collect::<BTreeSet<_>>());
    let answers = ask_encrypted(connect_encrypted(&directory, proxy.address), &writes([63]));
    assert_eq!(answers, ["OK"]);
}

/// The same over HTTP with encryption: a request that passes one byte at a time is answered and stored, and one that is
/// cut in the middle of its body stores nothing.
#[cfg(all(feature = "http", feature = "tls"))]
#[test]
fn encrypted_writes_over_http_behind_a_faulty_link_are_stored_whole() {
    let directory = tempdir().unwrap();
    let settings = encrypted_settings(
        &directory,
        "http_listen = \"127.0.0.1:0\"\nhttp_tls = true\n",
    );
    let mut server = spawn(&directory, &settings);
    let http = server.wait_for_http_address();
    let address = server.wait_until_ready();
    let proxy = Proxy::start(http);

    proxy.set(Fault::OneByte);
    let answer = send_request(
        &mut connect_encrypted(&directory, proxy.address),
        &post(1..=20),
    );
    assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
    proxy.set(Fault::None);
    let request = post(21..=40);
    cut_in_the_body(
        &proxy,
        &mut connect_encrypted(&directory, proxy.address),
        &request,
    );
    assert_eq!(timestamps(address), (1..=20).collect::<BTreeSet<_>>());
    let answer = send_request(&mut connect_encrypted(&directory, proxy.address), &request);
    assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
    assert_eq!(timestamps(address), (1..=40).collect::<BTreeSet<_>>());
}

/// A new replica gets a full copy of its primary through a slow link that is cut twice in the middle of it. It asks
/// again, ends with every point of the primary, and leaves nothing of the copies that were cut.
#[test]
fn a_copy_that_a_cut_ends_is_sent_again() {
    const POINTS: usize = 200_000;
    let directories = [tempdir().unwrap(), tempdir().unwrap()];
    let settings = "replication = true\nreplication_log_bytes = 0\nmax_segment_points = 1000\n";
    let (_primary, primary) = start(&directories[0], settings);
    let batches: Vec<_> = (0..POINTS)
        .step_by(500)
        .map(|first| {
            let mut command = "BATCH".to_owned();
            for point in first..first + 500 {
                // Values that don't compress to almost nothing, so that the copy has a size.
                let value = f64::from(u32::try_from(point).unwrap()).sqrt();
                write!(command, " cpu {point} {value}").unwrap();
            }
            command
        })
        .collect();
    assert_eq!(ask(primary, &batches), vec!["OK"; batches.len()]);
    let expected = points(primary);
    assert_eq!(expected.len(), POINTS);

    let proxy = Proxy::start(primary);
    proxy.set(Fault::Delay(Duration::from_millis(50)));
    let settings = format!(
        "replica_of = \"{}\"\nreplica_name = \"replica\"\n",
        proxy.address
    );
    let mut replica = spawn(&directories[1], &settings);
    // Each copy is far larger than what passes before a cut.
    let size = bytes_in(&directories[0].path().join("data"));
    assert!(size > 1024 * 1024, "a copy of {size} bytes");
    for _ in 0..2 {
        let from = proxy.passed();
        wait_until("a part of the copy", || proxy.passed() > from + 256 * 1024);
        proxy.cut();
    }
    proxy.set(Fault::None);
    let mut address = replica.wait_until_ready();
    let started = Instant::now();
    loop {
        match try_points(address) {
            Ok(found) if found == expected => break,
            // It starts again to put the copy in place, and may listen on another port then.
            Err(error) if error.kind() == ErrorKind::ConnectionRefused => {
                address = replica.wait_until_ready();
                continue;
            }
            // Points are missing, or it stopped while it answered.
            _ => {}
        }
        assert!(
            started.elapsed() < PATIENCE,
            "the replica lacks points of the primary"
        );
        thread::sleep(Duration::from_millis(50));
    }
    assert!(proxy.accepted() > 2);
    let data = directories[1].path().join("data");
    // COPIED stays: it says which copy the data came from.
    for name in ["incoming", "installing", "MOVING-COPY"] {
        assert!(!data.join(name).exists(), "{name} is left");
    }
}

/// Counts the bytes of all files in a directory and those in it. The server that uses it may delete some meanwhile.
fn bytes_in(directory: &std::path::Path) -> u64 {
    let gone = |error: &std::io::Error| error.kind() == ErrorKind::NotFound;
    let entries = match fs::read_dir(directory) {
        Err(error) if gone(&error) => return 0,
        entries => entries.unwrap(),
    };
    entries
        .map(|entry| {
            let entry = entry.unwrap();
            match entry.metadata() {
                Err(error) if gone(&error) => 0,
                metadata if metadata.as_ref().unwrap().is_dir() => bytes_in(&entry.path()),
                metadata => metadata.unwrap().len(),
            }
        })
        .sum()
}
