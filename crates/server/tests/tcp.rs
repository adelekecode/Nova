use std::{net::SocketAddr, sync::Arc, time::Duration};

use nova_engine::Engine;
use nova_server::{ServerLimits, serve_with_limits_until_shutdown};
use tempfile::tempdir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time::timeout,
};

async fn start_server() -> (SocketAddr, oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    start_server_with_limits(ServerLimits::default()).await
}

async fn start_server_with_limits(
    limits: ServerLimits,
) -> (SocketAddr, oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    let directory = tempdir().expect("temporary data directory");
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind server");
    let address = listener.local_addr().expect("local address");
    let engine = Arc::new(Engine::open(directory.path()).expect("open engine"));
    let (shutdown_sender, shutdown_receiver) = oneshot::channel();

    let server = tokio::spawn(async move {
        let result = serve_with_limits_until_shutdown(listener, engine, limits, async {
            let _ = shutdown_receiver.await;
            Ok(())
        })
        .await;
        assert!(result.is_ok(), "server failed: {result:?}");
        drop(directory);
    });

    (address, shutdown_sender, server)
}

async fn send(address: SocketAddr, command: &str) -> String {
    let responses = send_all(address, &[command]).await;
    responses.into_iter().next().expect("one response")
}

async fn send_all(address: SocketAddr, commands: &[&str]) -> Vec<String> {
    let stream = TcpStream::connect(address)
        .await
        .expect("connect to server");
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    let mut responses = Vec::with_capacity(commands.len());

    for command in commands {
        writer
            .write_all(format!("{command}\n").as_bytes())
            .await
            .expect("write command");
        responses.push(
            lines
                .next_line()
                .await
                .expect("read response")
                .expect("server response"),
        );
    }

    responses
}

/// Stores enough points that unread `RANGE` responses quickly fill the socket buffers.
async fn store_large_series(address: SocketAddr) {
    let batches: Vec<_> = (0..20)
        .map(|batch| {
            (0..40).fold("BATCH".to_owned(), |command, index| {
                format!("{command} big {} 1.5", batch * 40 + index)
            })
        })
        .collect();
    let commands: Vec<_> = batches.iter().map(String::as_str).collect();
    assert!(
        send_all(address, &commands)
            .await
            .iter()
            .all(|response| response == "OK")
    );
}

/// Sends requests without reading any response until the connection fails.
async fn request_without_reading(stream: &mut TcpStream) -> std::io::Error {
    loop {
        if let Err(error) = stream.write_all(b"RANGE big 0 999999\n").await {
            return error;
        }
    }
}

#[tokio::test]
async fn shutdown_is_not_blocked_by_a_client_that_stops_reading() {
    let limits = ServerLimits {
        shutdown_grace: Duration::from_millis(100),
        ..ServerLimits::default()
    };
    let (address, shutdown, server) = start_server_with_limits(limits).await;
    store_large_series(address).await;
    let mut stream = TcpStream::connect(address).await.expect("connect client");

    // Requests stall only once the server is stuck writing a response.
    while timeout(
        Duration::from_millis(500),
        stream.write_all(b"RANGE big 0 999999\n"),
    )
    .await
    .is_ok()
    {}

    shutdown.send(()).expect("send shutdown");
    timeout(Duration::from_secs(10), server)
        .await
        .expect("shutdown finishes while the client is still connected")
        .expect("server task");
}

#[tokio::test]
async fn closes_clients_that_stop_reading_responses() {
    let limits = ServerLimits {
        client_idle_timeout: Duration::from_millis(200),
        ..ServerLimits::default()
    };
    let (address, shutdown, server) = start_server_with_limits(limits).await;
    store_large_series(address).await;
    let mut stream = TcpStream::connect(address).await.expect("connect client");

    timeout(
        Duration::from_secs(20),
        request_without_reading(&mut stream),
    )
    .await
    .expect("server closes the stalled connection");
    assert_eq!(send(address, "PING").await, "PONG");

    shutdown.send(()).expect("send shutdown");
    server.await.expect("server task");
}

#[tokio::test]
async fn serves_real_tcp_commands() {
    let (address, shutdown, server) = start_server().await;

    let responses = send_all(
        address,
        &[
            "PING",
            "WRITE cpu.usage 100 1.5",
            "WRITE cpu.usage 200 2.5",
            "BATCH mem.used 100 4.5 mem.used 200 5.5",
            "RANGE cpu.usage 0 200",
            "RANGE mem.used 0 200",
        ],
    )
    .await;
    assert_eq!(
        responses,
        [
            "PONG",
            "OK",
            "OK",
            "OK",
            "POINTS 2 100 1.5;200 2.5",
            "POINTS 2 100 4.5;200 5.5"
        ]
    );

    let info = send(address, "INFO").await;
    assert!(info.starts_with("INFO version="), "{info}");
    assert!(info.contains(" metrics=2 "), "{info}");
    assert!(info.ends_with(" points=4"), "{info}");

    shutdown.send(()).expect("send shutdown");
    server.await.expect("server task");
}

#[tokio::test]
async fn reports_structured_errors_over_tcp() {
    let (address, shutdown, server) = start_server().await;

    assert_eq!(
        send(address, "RANGE cpu.usage 200 100").await,
        "ERR INVALID_RANGE range start must be less than or equal to range end"
    );
    assert_eq!(
        send(address, "WRITE bad/name 100 1.5").await,
        "ERR INVALID_METRIC invalid metric name"
    );
    assert_eq!(
        send(address, "NOPE").await,
        "ERR UNKNOWN_COMMAND unknown command"
    );
    let oversized_batch = format!("BATCH{}", " a 1 1".repeat(900));
    assert_eq!(
        send(address, &oversized_batch).await,
        "ERR BATCH_TOO_LARGE batch exceeds the maximum of 16384 encoded bytes; split it into \
         smaller batches"
    );

    shutdown.send(()).expect("send shutdown");
    server.await.expect("server task");
}

#[tokio::test]
async fn labels_select_separate_series() {
    let (address, shutdown, server) = start_server().await;

    let responses = send_all(
        address,
        &[
            "WRITE cpu 100 1",
            r#"WRITE cpu{host="web 1",az="b"} 100 2"#,
            r#"BATCH cpu{host="web 2"} 100 3 cpu 200 4"#,
            "RANGE cpu 0 300",
            r#"RANGE cpu{ az="b", host="web 1" } 0 300"#,
            r#"RANGE cpu{host="web 3"} 0 300"#,
            r#"WRITE cpu{host="web 1"#,
            r#"WRITE cpu{host="a",host="b"} 100 1"#,
        ],
    )
    .await;
    assert_eq!(
        responses,
        [
            "OK",
            "OK",
            "OK",
            "POINTS 2 100 1;200 4",
            "POINTS 1 100 2",
            "POINTS 0 ",
            r#"ERR INVALID_LABELS labels must be written as {name="value",...}"#,
            "ERR INVALID_LABELS duplicate label name",
        ]
    );
    let info = send(address, "INFO").await;
    assert!(info.contains(" metrics=1 series=3 memory_bytes="), "{info}");
    assert!(info.ends_with(" points=4"), "{info}");

    shutdown.send(()).expect("send shutdown");
    server.await.expect("server task");
}

#[tokio::test]
async fn invalid_batch_does_not_partially_apply() {
    let (address, shutdown, server) = start_server().await;

    assert_eq!(
        send(address, "BATCH cpu.usage 100 1.5 bad/name 100 2.5").await,
        "ERR INVALID_METRIC invalid metric name"
    );
    assert_eq!(send(address, "RANGE cpu.usage 0 200").await, "POINTS 0 ");

    shutdown.send(()).expect("send shutdown");
    server.await.expect("server task");
}

#[tokio::test]
async fn shutdown_closes_idle_connections() {
    let (address, shutdown, server) = start_server().await;
    let mut stream = TcpStream::connect(address)
        .await
        .expect("connect to server");

    stream.write_all(b"PING\n").await.expect("write ping");
    let mut reader = BufReader::new(stream);
    let mut response = String::new();
    reader.read_line(&mut response).await.expect("read pong");
    assert_eq!(response.trim_end(), "PONG");

    shutdown.send(()).expect("send shutdown");

    let mut buffer = [0_u8; 1];
    assert_eq!(reader.read(&mut buffer).await.expect("read eof"), 0);
    server.await.expect("server task");
}

#[tokio::test]
async fn rejects_oversized_requests() {
    let limits = ServerLimits {
        max_request_bytes: 8,
        ..ServerLimits::default()
    };
    let (address, shutdown, server) = start_server_with_limits(limits).await;

    assert_eq!(
        send(address, "PING plus-extra").await,
        "ERR REQUEST_TOO_LARGE request exceeds maximum of 8 bytes"
    );

    shutdown.send(()).expect("send shutdown");
    server.await.expect("server task");
}

#[tokio::test]
async fn rejects_connections_over_the_limit() {
    let limits = ServerLimits {
        max_connections: 1,
        max_request_bytes: 1024,
        ..ServerLimits::default()
    };
    let (address, shutdown, server) = start_server_with_limits(limits).await;
    let first = TcpStream::connect(address)
        .await
        .expect("connect first client");
    let (reader, mut writer) = first.into_split();
    let mut lines = BufReader::new(reader).lines();

    writer.write_all(b"PING\n").await.expect("write ping");
    assert_eq!(
        lines
            .next_line()
            .await
            .expect("read first response")
            .expect("first response"),
        "PONG"
    );

    let second = TcpStream::connect(address)
        .await
        .expect("connect second client");
    let mut second_lines = BufReader::new(second).lines();
    assert_eq!(
        second_lines
            .next_line()
            .await
            .expect("read rejection")
            .expect("rejection response"),
        "ERR TOO_MANY_CONNECTIONS maximum connection limit reached"
    );

    shutdown.send(()).expect("send shutdown");
    server.await.expect("server task");
}

#[tokio::test]
async fn closes_idle_connections_after_timeout() {
    let limits = ServerLimits {
        client_idle_timeout: Duration::from_millis(50),
        ..ServerLimits::default()
    };
    let (address, shutdown, server) = start_server_with_limits(limits).await;
    let stream = TcpStream::connect(address)
        .await
        .expect("connect idle client");
    let mut lines = BufReader::new(stream).lines();

    assert_eq!(
        lines
            .next_line()
            .await
            .expect("read idle timeout")
            .expect("idle timeout response"),
        "ERR IDLE_TIMEOUT connection idle for more than 50 ms"
    );
    assert!(
        lines
            .next_line()
            .await
            .expect("read eof after idle timeout")
            .is_none()
    );

    shutdown.send(()).expect("send shutdown");
    server.await.expect("server task");
}
