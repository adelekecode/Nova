//! What programs that use a client library for Redis get to see.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use nova_engine::{Durability, Engine, EngineOptions};
use nova_server::{ServerLimits, serve_with_limits_until_shutdown};
use tempfile::{TempDir, tempdir};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

struct Server {
    address: SocketAddr,
    engine: Arc<Engine>,
    _directory: TempDir,
}

impl Server {
    async fn start(limits: ServerLimits) -> Self {
        let directory = tempdir().unwrap();
        let options = EngineOptions {
            durability: Durability::Group,
            ..EngineOptions::default()
        };
        let engine = Arc::new(Engine::open_with_options(directory.path(), options).unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let shared = Arc::clone(&engine);
        tokio::spawn(serve_with_limits_until_shutdown(
            listener,
            shared,
            limits,
            std::future::pending(),
        ));
        Self {
            address,
            engine,
            _directory: directory,
        }
    }

    async fn connect(&self) -> TcpStream {
        TcpStream::connect(self.address).await.unwrap()
    }
}

/// Encodes a command as clients do.
fn command(words: &[&str]) -> String {
    let words = words
        .iter()
        .map(|word| format!("${}\r\n{word}\r\n", word.len()));
    format!("*{}\r\n{}", words.len(), words.collect::<String>())
}

/// Sends a request and checks every byte of the answer.
async fn expect(stream: &mut TcpStream, request: &str, expected: &str) {
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = vec![0; expected.len()];
    let read = timeout(Duration::from_secs(20), stream.read_exact(&mut answer));
    read.await.expect("an answer in time").unwrap();
    assert_eq!(String::from_utf8(answer).unwrap(), expected);
}

#[tokio::test]
async fn a_client_connects_and_uses_nova_commands() {
    let server = Server::start(ServerLimits::default()).await;
    let mut stream = server.connect().await;
    let version = env!("CARGO_PKG_VERSION");
    let hello = format!(
        "%6\r\n$6\r\nserver\r\n$4\r\nnova\r\n$7\r\nversion\r\n${}\r\n{version}\r\n$5\r\nproto\r\n:3\r\n\
         $4\r\nmode\r\n$10\r\nstandalone\r\n$4\r\nrole\r\n$6\r\nmaster\r\n$7\r\nmodules\r\n*0\r\n",
        version.len()
    );
    expect(&mut stream, &command(&["HELLO", "3"]), &hello).await;
    for (words, expected) in [
        (&["CLIENT", "SETINFO", "LIB-NAME", "x"][..], "+OK\r\n"),
        (&["client", "getname"], "_\r\n"),
        (&["PING"], "+PONG\r\n"),
        (&["PING", "a\r\nb"], "$4\r\na\r\nb\r\n"),
        (&["WRITE", "cpu", "1", "2.5"], "+OK\r\n"),
        (&["RANGE", "cpu", "0", "9"], "$14\r\nPOINTS 1 1 2.5\r\n"),
        (&["GET", "x"], "-ERR unknown command 'GET'\r\n"),
        (
            &["WRITE", "cpu", "1"],
            "-WRONG_ARITY wrong number of arguments\r\n",
        ),
        (&["RESET"], "+RESET\r\n"),
        (&["CLIENT", "GETNAME"], "$-1\r\n"),
        (&["QUIT"], "+OK\r\n"),
    ] {
        expect(&mut stream, &command(words), expected).await;
    }
    let mut rest = String::new();
    stream.read_to_string(&mut rest).await.unwrap();
    assert_eq!(rest, "");
}

#[tokio::test]
async fn requests_sent_ahead_are_answered_in_order() {
    let server = Server::start(ServerLimits::default()).await;
    let mut stream = server.connect().await;
    let words = [
        &["WRITE", "cpu", "1", "1"][..],
        &["RANGE", "cpu", "0", "9"],
        &["WRITE", "cpu", "x", "1"],
        &["WRITE", "cpu", "1", "2"],
        &["PING"],
        &["RANGE", "cpu", "0", "9"],
    ];
    let request: String = words.into_iter().map(command).collect();
    let expected = "+OK\r\n$12\r\nPOINTS 1 1 1\r\n-INVALID_NUMBER invalid number\r\n+OK\r\n+PONG\r\n\
                    $12\r\nPOINTS 1 1 2\r\n";
    expect(&mut stream, &request, expected).await;

    // Also if it arrives in pieces, and in Nova's own protocol.
    let mut stream = server.connect().await;
    stream.set_nodelay(true).unwrap();
    for byte in request.as_bytes() {
        stream.write_all(&[*byte]).await.unwrap();
        tokio::task::yield_now().await;
    }
    expect(&mut stream, "", expected).await;
    let mut stream = server.connect().await;
    let request = "WRITE mem 1 1\nRANGE mem 0 9\nNOPE\nWRITE mem 1 2\r\nRANGE mem 0 9\n";
    let expected = "OK\nPOINTS 1 1 1\nERR UNKNOWN_COMMAND unknown command\nOK\nPOINTS 1 1 2\n";
    expect(&mut stream, request, expected).await;
}

#[tokio::test]
async fn writes_sent_ahead_share_synchronizations() {
    const WRITES: usize = 10_000;
    let server = Server::start(ServerLimits::default()).await;
    let mut stream = server.connect().await;
    let request: String = (0..WRITES)
        .map(|index| command(&["WRITE", "cpu", &index.to_string(), "1"]))
        .collect();
    let (mut reader, mut writer) = stream.split();
    let mut answer = vec![0; WRITES * 5];
    let (sent, read) = tokio::join!(
        writer.write_all(request.as_bytes()),
        timeout(Duration::from_secs(60), reader.read_exact(&mut answer)),
    );
    sent.unwrap();
    read.expect("answers in time").unwrap();
    assert_eq!(String::from_utf8(answer).unwrap(), "+OK\r\n".repeat(WRITES));
    let points = server.engine.status().points;
    assert_eq!(points, WRITES);
    let groups = server.engine.metrics().log_append_writes.count();
    assert!(groups < 1000, "{groups} synchronizations");
}

#[tokio::test]
async fn what_is_not_a_request_ends_the_connection() {
    let limits = ServerLimits {
        max_request_bytes: 100,
        ..ServerLimits::default()
    };
    let server = Server::start(limits).await;
    for (request, expected) in [
        ("*1\r\n:1\r\n", "-ERR expected an array of bulk strings\r\n"),
        (
            "*1\r\n$4\r\nPING\r\n*1\r\n$200\r\n",
            "+PONG\r\n-REQUEST_TOO_LARGE request exceeds maximum of 100 bytes\r\n",
        ),
    ] {
        let mut stream = server.connect().await;
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        let read = timeout(Duration::from_secs(20), stream.read_to_string(&mut answer));
        read.await.expect("the end in time").unwrap();
        assert_eq!(answer, expected);
    }
}
