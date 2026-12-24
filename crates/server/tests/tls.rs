//! Encrypted connections, as clients see them.
#![cfg(feature = "tls")]

mod support;

use std::{
    fmt::Write as _,
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use nova_engine::Engine;
use nova_server::{
    Access, Addresses, Certificate, HttpAddress, Monitor, Password, ServerLimits, StatusAddress,
    Users, serve, serve_status,
};
use rcgen::{CertificateParams, KeyPair, date_time_ymd};
use rustls::{
    ClientConfig, RootCertStore,
    crypto::aws_lc_rs,
    pki_types::{CertificateDer, ServerName, pem::PemObject},
};
use support::ServerProcess;
use tempfile::{TempDir, tempdir};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::JoinHandle,
    time::{Instant, sleep, timeout},
};
use tokio_rustls::{TlsConnector, client::TlsStream};

const PASSWORD: &str = "correct-horse-battery";
const PATIENCE: Duration = Duration::from_secs(30);

/// Files with a certificate and its key.
struct Files {
    certificate: PathBuf,
    key: PathBuf,
}

/// Makes a certificate for `localhost` that is valid in these years.
fn make_certificate(directory: &Path, name: &str, from: i32, until: i32) -> Files {
    let key = KeyPair::generate().unwrap();
    let mut parameters = CertificateParams::new(["localhost".to_owned()]).unwrap();
    parameters.not_before = date_time_ymd(from, 1, 1);
    parameters.not_after = date_time_ymd(until, 1, 1);
    let certificate = parameters.self_signed(&key).unwrap();
    let files = Files {
        certificate: directory.join(format!("{name}.pem")),
        key: directory.join(format!("{name}-key.pem")),
    };
    fs::write(&files.certificate, certificate.pem()).unwrap();
    fs::write(&files.key, key.serialize_pem()).unwrap();
    files
}

struct Server {
    plain: SocketAddr,
    encrypted: SocketAddr,
    http: Option<SocketAddr>,
    certificate: PathBuf,
    used: Certificate,
    engine: Arc<Engine>,
    monitor: Arc<Monitor>,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
    _directory: TempDir,
}

impl Server {
    async fn start(password: Option<&str>, limits: ServerLimits) -> Self {
        let directory = tempdir().unwrap();
        let files = make_certificate(directory.path(), "server", 2020, 2100);
        let certificate = Certificate::read(&files.certificate, &files.key).unwrap();
        assert_eq!(certificate.problem(), None);
        let engine = Arc::new(Engine::open(directory.path().join("data")).unwrap());
        let listen = async || {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            (listener, address)
        };
        let (plain, plain_address) = listen().await;
        let (encrypted, encrypted_address) = listen().await;
        let (http, http_address) = listen().await;
        let http = cfg!(feature = "http").then(|| HttpAddress {
            listener: http,
            certificate: Some(certificate.clone()),
            max_body_bytes: 4 * 1024 * 1024,
            allow_any_host: false,
        });
        let password = password.map(|password| Password::new(password.to_owned()).unwrap());
        let access = Access::new(&Users::new(password.as_ref())).unwrap();
        let used = certificate.clone();
        let monitor = Arc::new(Monitor::default());
        let (stop, stopped) = oneshot::channel();
        let http_address = http.is_some().then_some(http_address);
        let (shared, observer) = (Arc::clone(&engine), Arc::clone(&monitor));
        let task = tokio::spawn(async move {
            let addresses = Addresses {
                plain: Some(plain),
                encrypted: Some((encrypted, certificate)),
                http,
            };
            let until = async {
                let _ = stopped.await;
                Ok(())
            };
            serve(addresses, shared, limits, access, observer, until)
                .await
                .unwrap();
        });
        Self {
            plain: plain_address,
            encrypted: encrypted_address,
            http: http_address,
            certificate: files.certificate,
            used,
            engine,
            monitor,
            stop: Some(stop),
            task,
            _directory: directory,
        }
    }

    async fn connect(&self) -> Client<TlsStream<TcpStream>> {
        self.connect_to(self.encrypted).await
    }

    async fn connect_to(&self, address: SocketAddr) -> Client<TlsStream<TcpStream>> {
        let stream = TcpStream::connect(address).await.unwrap();
        let name = ServerName::try_from("localhost").unwrap();
        let connecting = connector(&self.certificate).connect(name, stream);
        let stream = timeout(PATIENCE, connecting).await.expect("a handshake");
        Client(stream.unwrap())
    }
}

/// Trusts only this certificate.
fn connector(certificate: &Path) -> TlsConnector {
    let mut roots = RootCertStore::empty();
    let certificate = CertificateDer::from_pem_file(certificate).unwrap();
    roots.add(certificate).unwrap();
    let provider = Arc::new(aws_lc_rs::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    TlsConnector::from(Arc::new(config))
}

struct Client<S>(S);

impl<S: AsyncRead + AsyncWrite + Unpin> Client<S> {
    async fn send(&mut self, bytes: &[u8]) {
        timeout(PATIENCE, async {
            self.0.write_all(bytes).await.unwrap();
            self.0.flush().await.unwrap();
        })
        .await
        .expect("room for a request");
    }

    /// Checks every byte of the next answer.
    async fn expect(&mut self, expected: &str) {
        let mut answer = vec![0; expected.len()];
        let read = timeout(PATIENCE, self.0.read_exact(&mut answer)).await;
        let read = read.expect("an answer in time");
        assert_eq!(String::from_utf8_lossy(&answer), expected, "{read:?}");
    }

    async fn ask(&mut self, request: &str, expected: &str) {
        self.send(request.as_bytes()).await;
        self.expect(expected).await;
    }

    /// Returns everything that arrives until the server closes the connection.
    async fn rest(&mut self) -> String {
        let mut rest = Vec::new();
        let _ = timeout(PATIENCE, self.0.read_to_end(&mut rest))
            .await
            .expect("the server closes the connection");
        String::from_utf8_lossy(&rest).into_owned()
    }
}

fn limits() -> ServerLimits {
    ServerLimits::default()
}

#[tokio::test]
async fn both_protocols_work() {
    let server = Server::start(Some(PASSWORD), limits()).await;
    let mut text = server.connect().await;
    text.ask(
        "PING\n",
        "ERR NOAUTH Authentication required. Send AUTH <password> first\n",
    )
    .await;
    let login = format!("AUTH {PASSWORD}\n");
    text.ask(&login, "OK\n").await;
    text.ask("WRITE cpu 1 2\nRANGE cpu 0 9\n", "OK\nPOINTS 1 1 2\n")
        .await;
    // However the bytes are divided.
    for byte in b"WRITE cpu 2 3\r\nRANGE cpu 2 2\r\n" {
        text.send(&[*byte]).await;
    }
    text.expect("OK\nPOINTS 1 2 3\n").await;

    let mut redis = server.connect().await;
    let bulk = format!("${}\r\n{PASSWORD}\r\n", PASSWORD.len());
    redis
        .ask(&format!("*2\r\n$4\r\nAUTH\r\n{bulk}"), "+OK\r\n")
        .await;
    redis
        .ask("*2\r\n$6\r\nTS.GET\r\n$3\r\ncpu\r\n", "*2\r\n:2\r\n+3\r\n")
        .await;
    redis.ask("*1\r\n$4\r\nQUIT\r\n", "+OK\r\n").await;
    // It also says that this is the end, so nobody else can have cut it off.
    let mut end = [0];
    let read = timeout(PATIENCE, redis.0.read(&mut end)).await.unwrap();
    assert_eq!(read.unwrap(), 0);
}

/// More than fits into the buffers of both sides, and the client only reads once it has sent everything.
#[tokio::test]
async fn long_answers_arrive_completely() {
    const POINTS: usize = 2_000;
    const REQUESTS: usize = 400;
    let server = Server::start(None, limits()).await;
    let mut client = server.connect().await;
    // A batch has to fit in one frame of the log.
    for first in (0..POINTS).step_by(500) {
        let points = (first..first + 500).fold(String::new(), |mut points, time| {
            let _ = write!(points, " cpu {time} 1.5");
            points
        });
        client.ask(&format!("BATCH{points}\n"), "OK\n").await;
    }
    let points: Vec<_> = (0..POINTS).map(|time| format!("{time} 1.5")).collect();
    let answer = format!("POINTS {POINTS} {}", points.join(";"));
    client
        .send("RANGE cpu 0 100000\n".repeat(REQUESTS).as_bytes())
        .await;
    for _ in 0..REQUESTS {
        client.expect(&answer).await;
        client.expect("\n").await;
    }
}

#[tokio::test]
async fn a_request_that_was_cut_off_is_not_carried_out() {
    let server = Server::start(None, limits()).await;
    let mut client = server.connect().await;
    client.ask("WRITE cpu 1 2\n", "OK\n").await;
    // It could have been a longer time or another value.
    client.send(b"WRITE cpu 2 3").await;
    // Leaves without saying so.
    let (stream, _) = client.0.into_inner();
    drop(stream);
    let mut other = server.connect().await;
    other.ask("RANGE cpu 0 9\n", "POINTS 1 1 2\n").await;
    assert_eq!(server.engine.status().points, 1);
}

/// The answer is one that the client can show, in the protocol that it speaks.
#[tokio::test]
async fn clients_that_do_not_encrypt_are_told_so() {
    let server = Server::start(Some(PASSWORD), limits()).await;
    for (request, start) in [
        (format!("AUTH {PASSWORD}\n"), "ERR TLS_NEEDED "),
        ("*1\r\n$4\r\nPING\r\n".to_owned(), "-TLS_NEEDED "),
    ] {
        let mut client = Client(TcpStream::connect(server.encrypted).await.unwrap());
        client.send(request.as_bytes()).await;
        let answer = client.rest().await;
        assert!(
            answer.starts_with(start) && answer.ends_with('\n'),
            "{answer}"
        );
        assert!(!answer.contains(PASSWORD));
    }
    if let Some(address) = server.http {
        let mut client = Client(TcpStream::connect(address).await.unwrap());
        client
            .send(b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await;
        let answer = client.rest().await;
        assert!(answer.starts_with("HTTP/1.1 400 "), "{answer}");
        assert!(answer.contains("\"code\":\"TLS_NEEDED\""), "{answer}");
    }

    // The other way around, the connection ends at once, and isn't left waiting for the rest of a line.
    let stream = TcpStream::connect(server.plain).await.unwrap();
    let name = ServerName::try_from("localhost").unwrap();
    let started = Instant::now();
    let connecting = connector(&server.certificate).connect(name, stream);
    let failed = timeout(PATIENCE, connecting).await.expect("an end");
    assert!(failed.is_err());
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn a_client_that_does_not_trust_the_certificate_leaves() {
    let directory = tempdir().unwrap();
    let other = make_certificate(directory.path(), "other", 2020, 2100);
    let server = Server::start(None, limits()).await;
    let wrong = [
        (&other.certificate, "localhost"),
        (&server.certificate, "example.com"),
    ];
    for (certificate, name) in wrong {
        let stream = TcpStream::connect(server.encrypted).await.unwrap();
        let name = ServerName::try_from(name).unwrap();
        let connecting = connector(certificate).connect(name, stream);
        assert!(timeout(PATIENCE, connecting).await.unwrap().is_err());
    }
    server.connect().await.ask("PING\n", "PONG\n").await;
}

/// There are as many places and as much time as for connections that wait for a login.
#[tokio::test]
async fn unfinished_handshakes_take_no_places_from_others() {
    let limits = ServerLimits {
        max_connections: 8,
        ..limits()
    };
    let server = Server::start(Some(PASSWORD), limits).await;
    let started = Instant::now();
    let mut silent = Client(TcpStream::connect(server.encrypted).await.unwrap());
    // Others would push this one out.
    assert_eq!(silent.rest().await, "");
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_secs(9) && elapsed < Duration::from_secs(20));

    let mut waiting = Vec::new();
    for _ in 0..20 {
        let mut stream = TcpStream::connect(server.encrypted).await.unwrap();
        // The start of a handshake that never goes on.
        stream.write_all(&[0x16, 3, 1]).await.unwrap();
        waiting.push(stream);
    }
    let mut client = server.connect().await;
    client.ask(&format!("AUTH {PASSWORD}\n"), "OK\n").await;
}

#[tokio::test]
async fn a_stop_waits_for_no_handshake() {
    let mut server = Server::start(None, limits()).await;
    let mut client = server.connect().await;
    client.ask("WRITE cpu 1 2\n", "OK\n").await;
    let _silent = TcpStream::connect(server.encrypted).await.unwrap();
    let started = Instant::now();
    server.stop.take().unwrap().send(()).unwrap();
    assert_eq!(client.rest().await, "");
    timeout(PATIENCE, server.task).await.unwrap().unwrap();
    assert!(started.elapsed() < Duration::from_secs(4));
    drop(server.monitor);
}

#[cfg(feature = "http")]
#[tokio::test]
async fn http_works_too() {
    let server = Server::start(None, limits()).await;
    let address = server.http.unwrap();
    let mut client = server.connect_to(address).await;
    let body = "cpu 1 2";
    let request = format!(
        "POST /v1/write HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    client.send(request.as_bytes()).await;
    let answer = client.rest().await;
    assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
    assert_eq!(server.engine.status().points, 1);
}

#[test]
fn mistakes_in_the_files_are_explained() {
    let directory = tempdir().unwrap();
    let path = directory.path();
    let good = make_certificate(path, "good", 2020, 2100);
    let other = make_certificate(path, "other", 2020, 2100);
    let empty = path.join("empty");
    fs::write(&empty, "").unwrap();
    let secret = fs::read_to_string(&good.key).unwrap();
    let damaged = path.join("damaged");
    fs::write(&damaged, secret.replace("-----END", "!!!!!!")).unwrap();
    let missing = path.join("missing");
    for (certificate, key, expected) in [
        (&missing, &good.key, "tls_cert_file can't be used: "),
        (&empty, &good.key, "there is no certificate in it"),
        (&good.key, &good.key, "there is no certificate in it"),
        (&good.certificate, &missing, "tls_key_file can't be used: "),
        (&good.certificate, &empty, "there is no private key"),
        (
            &good.certificate,
            &good.certificate,
            "there is no private key",
        ),
        (&good.certificate, &damaged, "it is not a valid PEM file"),
        (
            &good.certificate,
            &other.key,
            "doesn't belong to the certificate",
        ),
    ] {
        let error = format!("{:#}", Certificate::read(certificate, key).unwrap_err());
        assert!(error.contains(expected), "{error}");
        for line in secret.lines().filter(|line| !line.starts_with('-')) {
            assert!(!error.contains(line), "{error}");
        }
    }
}

#[test]
fn says_if_clients_will_refuse_the_certificate() {
    let directory = tempdir().unwrap();
    for (from, until, expected) in [
        (2000, 2001, Some("the certificate expired ")),
        (2098, 2099, Some("the certificate isn't valid yet")),
        (2000, 2099, None),
    ] {
        let files = make_certificate(directory.path(), "any", from, until);
        let certificate = Certificate::read(&files.certificate, &files.key).unwrap();
        let problem = certificate.problem();
        assert_eq!(problem.is_some(), expected.is_some(), "{problem:?}");
        assert!(
            problem
                .unwrap_or_default()
                .starts_with(expected.unwrap_or(""))
        );
    }
}

/// Who is connected goes on with the old one.
#[tokio::test]
async fn uses_a_new_certificate_for_new_connections() {
    let server = Server::start(None, ServerLimits::default()).await;
    let mut before = server.connect().await;
    before.ask("PING\n", "PONG\n").await;

    let directory = tempdir().unwrap();
    let files = make_certificate(directory.path(), "next", 2020, 2100);
    let next = Certificate::read(&files.certificate, &files.key).unwrap();
    server.used.replace(&next);
    before.ask("PING\n", "PONG\n").await;
    for address in [Some(server.encrypted), server.http].into_iter().flatten() {
        let name = || ServerName::try_from("localhost").unwrap();
        let connect = |certificate: PathBuf| async move {
            let stream = TcpStream::connect(address).await.unwrap();
            let connecting = connector(&certificate).connect(name(), stream);
            timeout(PATIENCE, connecting).await.expect("a handshake")
        };
        assert!(connect(files.certificate.clone()).await.is_ok());
        assert!(connect(server.certificate.clone()).await.is_err());
    }
}

#[tokio::test]
async fn encrypts_the_status_address() {
    let directory = tempdir().unwrap();
    let files = make_certificate(directory.path(), "server", 2020, 2100);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let status = StatusAddress {
        listener,
        access: None,
        certificate: Some(Certificate::read(&files.certificate, &files.key).unwrap()),
        allow_any_host: false,
    };
    tokio::spawn(serve_status(status, Arc::new(Monitor::default())));

    let request = "GET /status HTTP/1.1\r\nHost: localhost\r\n\r\n";
    let stream = TcpStream::connect(address).await.unwrap();
    let name = ServerName::try_from("localhost").unwrap();
    let stream = connector(&files.certificate).connect(name, stream).await;
    let mut client = Client(stream.unwrap());
    client.send(request.as_bytes()).await;
    let answer = client.rest().await;
    assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
    assert!(answer.contains("state: starting"), "{answer}");

    let mut client = Client(TcpStream::connect(address).await.unwrap());
    client.send(request.as_bytes()).await;
    let answer = client.rest().await;
    assert!(answer.starts_with("HTTP/1.1 400 "), "{answer}");
    assert!(answer.contains("TLS_NEEDED"), "{answer}");
}

/// The program itself, with its settings. Everything else is tested without waiting for the files.
#[tokio::test]
async fn the_program_uses_new_files_without_a_restart() {
    const NEXT: &str = "battery-horse-correct";
    let directory = tempdir().unwrap();
    let first = make_certificate(directory.path(), "first", 2020, 2100);
    let second = make_certificate(directory.path(), "second", 2020, 2100);
    let used = |name: &str| directory.path().join(name);
    let install = |files: &Files| {
        fs::copy(&files.certificate, used("cert.pem")).unwrap();
        fs::copy(&files.key, used("key.pem")).unwrap();
    };
    install(&first);
    fs::write(used("password"), PASSWORD).unwrap();
    let text = |name: &str| used(name).to_str().unwrap().to_owned();
    let (certificate, key, password) = (text("cert.pem"), text("key.pem"), text("password"));
    let data = directory.path().join("data");
    let mut server = ServerProcess::spawn_with(
        &data,
        &[
            "--listen",
            "off",
            "--tls-listen",
            "127.0.0.1:0",
            "--tls-cert-file",
            &certificate,
            "--tls-key-file",
            &key,
            "--password-file",
            &password,
        ],
    );
    let address = server.wait_for_tls_address();
    let log_in = async |files: &Files, password: &str| {
        let stream = TcpStream::connect(address).await.unwrap();
        let name = ServerName::try_from("localhost").unwrap();
        let connecting = connector(&files.certificate).connect(name, stream);
        let stream = timeout(PATIENCE, connecting).await.expect("a handshake");
        let mut client = Client(stream.ok()?);
        client
            .send(format!("AUTH {password}\nPING\n").as_bytes())
            .await;
        let mut answer = [0; 3];
        let read = timeout(PATIENCE, client.0.read_exact(&mut answer)).await;
        read.expect("an answer in time").ok()?;
        (answer == *b"OK\n").then_some(client)
    };
    let mut before = log_in(&first, PASSWORD).await.expect("the first login");
    before.expect("PONG\n").await;

    install(&second);
    fs::write(used("password"), NEXT).unwrap();
    let changed = Instant::now();
    while log_in(&second, NEXT).await.is_none() {
        assert!(changed.elapsed() < Duration::from_secs(40));
        sleep(Duration::from_secs(1)).await;
    }
    assert!(log_in(&first, PASSWORD).await.is_none());
    let goodbye = before.rest().await;
    assert!(goodbye.starts_with("ERR NOAUTH "), "{goodbye}");
}
