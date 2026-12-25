use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use nova_engine::{Engine, EngineLimits, MemoryLimits};
use nova_query::Limits;
use nova_server::{ServerLimits, serve_with_limits_until_shutdown};
use tempfile::tempdir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time::{sleep, timeout},
};

async fn start_server() -> (SocketAddr, oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    start_server_with_limits(ServerLimits::default()).await
}

async fn start_server_with_limits(
    limits: ServerLimits,
) -> (SocketAddr, oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    start_server_with_engine(limits, EngineLimits::default()).await
}

async fn start_server_with_engine(
    limits: ServerLimits,
    engine_limits: EngineLimits,
) -> (SocketAddr, oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    let directory = tempdir().expect("temporary data directory");
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind server");
    let address = listener.local_addr().expect("local address");
    let engine = Engine::open_with_limits(directory.path(), engine_limits);
    let engine = Arc::new(engine.expect("open engine"));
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

/// A long answer that comes first takes the place of the output, and one that follows is added to it.
#[tokio::test]
async fn long_answers_arrive_whole_and_in_order() {
    let (address, shutdown, server) = start_server().await;
    let batches: Vec<_> = (0..20)
        .map(|batch| {
            (0..500).fold("BATCH".to_owned(), |command, index| {
                format!("{command} long {} 1.5", batch * 500 + index)
            })
        })
        .collect();
    let commands: Vec<_> = batches.iter().map(String::as_str).collect();
    assert!(
        send_all(address, &commands)
            .await
            .iter()
            .all(|answer| answer == "OK")
    );

    let points = (0..10_000).map(|timestamp| format!(" {timestamp} 1.5"));
    let expected = format!("SERIES 1 long 10000{}", points.collect::<String>());
    assert!(expected.len() > 64 * 1024);
    let mut stream = TcpStream::connect(address).await.unwrap();
    let query = "QUERY long 0 99999\n";
    stream
        .write_all(format!("{query}PING\n{query}").as_bytes())
        .await
        .unwrap();
    let mut lines = BufReader::new(stream).lines();
    for wanted in [expected.as_str(), "PONG", expected.as_str()] {
        let answer = timeout(Duration::from_secs(10), lines.next_line()).await;
        assert!(
            answer.unwrap().unwrap().unwrap() == wanted,
            "an answer is not what it should be"
        );
    }
    shutdown.send(()).unwrap();
    server.await.unwrap();
}

/// Sends requests without reading any response until the connection fails. Counts those that were sent.
async fn request_without_reading(stream: &mut TcpStream, sent: &AtomicUsize) -> std::io::Error {
    loop {
        if let Err(error) = stream.write_all(b"RANGE big 0 999999\n").await {
            return error;
        }
        sent.fetch_add(1, Ordering::Relaxed);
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

/// Large writes have to wait for memory here, and the small one after each of them would fit at once.
#[tokio::test]
async fn writes_of_a_connection_keep_their_order_while_they_wait_for_memory() {
    const ROUNDS: usize = 200;
    let engine_limits = EngineLimits {
        memory: MemoryLimits {
            total_bytes: 16 * 1024 * 1024,
            segment_bytes: 4 * 1024 * 1024,
            ..MemoryLimits::default()
        },
        ..EngineLimits::default()
    };
    let (address, shutdown, server) =
        start_server_with_engine(ServerLimits::default(), engine_limits).await;
    // So many short labels take more than 10 times as much memory as text.
    let labels: Vec<_> = ('a'..='z').map(|name| format!("{name}=\"1\"")).collect();
    let labels = labels.join(",");
    let commands: Vec<_> = (0..ROUNDS)
        .map(|round| {
            let points = (0..60).map(|number| format!(" m{number}{{{labels}}} {round} {round}"));
            let points: Vec<_> = points.collect();
            format!(
                "BATCH{}\nWRITE m0{{{labels}}} {round} {round}.5\n",
                points.concat()
            )
        })
        .collect();
    let commands = commands.concat();

    let stream = TcpStream::connect(address).await.unwrap();
    let (reader, mut writer) = stream.into_split();
    let sending = tokio::spawn(async move {
        writer.write_all(commands.as_bytes()).await.unwrap();
        writer
    });
    let mut lines = BufReader::new(reader).lines();
    for _ in 0..2 * ROUNDS {
        let line = timeout(Duration::from_secs(30), lines.next_line()).await;
        assert_eq!(line.unwrap().unwrap().unwrap(), "OK");
    }
    drop(sending.await.unwrap());

    for (series, end) in [("m0", ".5"), ("m59", "")] {
        let points: Vec<_> = (0..ROUNDS)
            .map(|round| format!("{round} {round}{end}"))
            .collect();
        let found = send(address, &format!("RANGE {series}{{{labels}}} 0 {ROUNDS}")).await;
        assert_eq!(found, format!("POINTS {ROUNDS} {}", points.join(";")));
    }
    let _ = shutdown.send(());
    server.await.unwrap();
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

    let (sent, sent_halfway) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let halfway = {
        let (sent, sent_halfway) = (Arc::clone(&sent), Arc::clone(&sent_halfway));
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            sent_halfway.store(sent.load(Ordering::Relaxed), Ordering::Relaxed);
        })
    };
    timeout(
        Duration::from_secs(20),
        request_without_reading(&mut stream, &sent),
    )
    .await
    .unwrap_or_else(|_| {
        // If the number still grew until the end, the server took requests, and the buffers of the system were not
        // full yet. Otherwise, it stopped making progress, but didn't close the connection.
        let sent = (sent.load(Ordering::Relaxed), sent_halfway.load(Ordering::Relaxed));
        panic!("the server didn't close the stalled connection: {sent:?} requests sent at the end and halfway")
    });
    halfway.abort();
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
    // Nothing is missing, which every server says.
    let whole = " points=4 segments_unusable=0 gaps=0 points_missing=0 damaged_logs=0";
    assert!(info.ends_with(whole), "{info}");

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
        "ERR UNKNOWN_COMMAND unknown command. Nova only stores time series, and docs/COMMANDS.md lists its commands"
    );
    let oversized_batch = format!("BATCH{}", " a 1 1".repeat(1_800));
    assert_eq!(
        send(address, &oversized_batch).await,
        "ERR BATCH_TOO_LARGE batch exceeds the maximum of 32768 encoded bytes; split it into \
         smaller batches"
    );

    shutdown.send(()).expect("send shutdown");
    server.await.expect("server task");
}

#[tokio::test]
async fn a_rollup_can_be_queried_by_its_name() {
    let (address, shutdown, server) = start_server().await;
    let answers = send_all(
        address,
        &[
            "ROLLUP SET cpu EVERY 1m",
            "BATCH cpu{host=\"a\"} 1000 1 cpu{host=\"a\"} 61000 3 cpu{host=\"b\"} 2000 8",
            "QUERY cpu:1m 0 119999 AVG EVERY 120000",
            "QUERY cpu 0 119999 AVG EVERY 120000",
            "QUERY cpu:1m 0 119999",
            "QUERY cpu:1m 0 119999 MAX EVERY 90000",
        ],
    )
    .await;
    assert_eq!(answers[..2], ["OK", "OK"]);
    assert_eq!(answers[2], answers[3].replace("cpu", "cpu:1m"));
    assert!(answers[3].contains("host"), "{}", answers[3]);
    assert!(
        answers[4].starts_with("ERR NOT_IN_ROLLUP "),
        "{}",
        answers[4]
    );
    assert!(
        answers[5].starts_with("ERR INVALID_BUCKET EVERY must be a multiple of 60000"),
        "{}",
        answers[5]
    );

    shutdown.send(()).expect("send shutdown");
    server.await.expect("server task");
}

/// Otherwise, a web page could make a browser carry out commands, which it sends as the text of a form.
#[tokio::test]
async fn nothing_in_an_http_request_is_carried_out() {
    let (address, shutdown, server) = start_server().await;
    let body = "WRITE planted 1 1\nAUTH x\n";
    for start in [
        "POST / HTTP/1.1",
        "GET /a?b=c HTTP/1.0",
        "OPTIONS * http/1.1",
    ] {
        let request = format!("{start}\r\nHost: 127.0.0.1:7422\r\n\r\n{body}");
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        // The connection can also be reset, since the server doesn't read the rest.
        let _ = stream.read_to_string(&mut answer).await;
        assert!(answer.is_empty() || answer.starts_with("ERR HTTP_NOT_SUPPORTED "));
        assert!(answer.lines().count() <= 1, "{answer}");
    }
    assert_eq!(send(address, "RANGE planted 0 9").await, "POINTS 0 ");
    // This is no such request.
    let limit = r#"RETENTION REMOVE a{b="GET / HTTP/1.1"}"#;
    assert!(!send(address, limit).await.contains("HTTP_NOT"));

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
    assert!(info.contains(" points=4 "), "{info}");

    shutdown.send(()).expect("send shutdown");
    server.await.expect("server task");
}

#[tokio::test]
async fn retention_is_set_for_each_series() {
    let (address, shutdown, server) = start_server().await;

    let responses = send_all(
        address,
        &[
            "RETENTION",
            // Both points are from 1970.
            "BATCH cpu 100 1 mem 100 2",
            r#"RETENTION SET cpu{ host!="web 1", az="b" } 24h"#,
            "retention set cpu 30d",
            r#"RETENTION SET mem{host=~"a|b"} 1h"#,
            "RETENTION",
            "RANGE cpu 0 300",
            "QUERY cpu 0 300 COUNT",
            "RANGE mem 0 300",
            "RETENTION REMOVE cpu",
            "RANGE cpu 0 300",
            "RETENTION REMOVE cpu",
            r#"RETENTION REMOVE cpu{az="b",host!="web 1"}"#,
            "RETENTION SET cpu 30",
            r#"RETENTION SET cpu{host=~"("} 1d"#,
            "RETENTION SET cpu",
            "RETENTION",
        ],
    )
    .await;
    assert_eq!(
        responses,
        [
            "RETENTION forever 0",
            "OK",
            "OK",
            "OK",
            "OK",
            r#"RETENTION forever 3 cpu 30d cpu{az="b",host!="web 1"} 1d mem{host=~"a|b"} 1h"#,
            "POINTS 0 ",
            "SERIES 0",
            "POINTS 1 100 2",
            "OK",
            "POINTS 1 100 1",
            "ERR UNKNOWN_RULE there is no retention rule with exactly these conditions",
            "OK",
            "ERR INVALID_RETENTION a retention must be forever, or a positive whole number with a unit: ms, s, m, h, d, w, or y",
            r#"ERR INVALID_REGEX invalid regular expression for label "host": unclosed group"#,
            "ERR WRONG_ARITY wrong number of arguments, expected RETENTION SET <selector> <limit>",
            r#"RETENTION forever 1 mem{host=~"a|b"} 1h"#,
        ]
    );
    let info = send(address, "INFO").await;
    assert!(
        info.contains(" retention=forever retention_rules=1 "),
        "{info}"
    );

    shutdown.send(()).expect("send shutdown");
    server.await.expect("server task");
}

#[tokio::test]
async fn names_are_listed() {
    let limits = ServerLimits {
        query: Limits {
            max_series: 3,
            ..Limits::default()
        },
        ..ServerLimits::default()
    };
    let (address, shutdown, server) = start_server_with_limits(limits).await;
    for (command, expected) in [
        ("LIST METRICS", "LIST 0 END"),
        (
            r#"BATCH cpu{host="web 1"} 1 1 cpu{az="b",host="a"} 1 1 mem 1 1 disk 1 1 net 1 1"#,
            "OK",
        ),
        ("LIST METRICS", "LIST 3 MORE cpu disk mem"),
        ("list metrics after mem", "LIST 1 END net"),
        // The server's own limit is lower.
        ("LIST METRICS LIMIT 100", "LIST 3 MORE cpu disk mem"),
        ("LIST LABELS LIMIT 1", "LIST 1 MORE az"),
        ("LIST LABELS mem", "LIST 0 END"),
        ("LIST VALUES host", r#"LIST 2 END a "web 1""#),
        (
            r#"LIST VALUES host cpu{!az} AFTER "v 1""#,
            r#"LIST 1 END "web 1""#,
        ),
        (
            "LIST SERIES cpu",
            r#"LIST 2 END cpu{az="b",host="a"} cpu{host="web 1"}"#,
        ),
        (
            r#"LIST SERIES cpu AFTER cpu{host="a",az="b"}"#,
            r#"LIST 1 END cpu{host="web 1"}"#,
        ),
        (
            "LIST",
            "ERR WRONG_ARITY wrong number of arguments, expected LIST METRICS, LIST LABELS [<selector>], LIST VALUES \
             <label> [<selector>], or LIST SERIES <selector>, with optional AFTER <name> and then LIMIT <count>",
        ),
        ("TOP METRICS LIMIT 2", "TOP 2 cpu 2 disk 1"),
        ("TOP METRICS", "TOP 3 cpu 2 disk 1 mem 1"),
        ("TOP LABELS", "TOP 2 host 2 2 az 1 1"),
        ("TOP VALUES host", r#"TOP 2 a 1 "web 1" 1"#),
        (
            "MEMORY none",
            "MEMORY series=0 total_bytes=0 index_bytes=0 point_bytes=0 segment_index_bytes=0 description_bytes=0",
        ),
        (
            r#"LIST SERIES cpu{host=~"("}"#,
            r#"ERR INVALID_REGEX invalid regular expression for label "host": unclosed group"#,
        ),
    ] {
        assert_eq!(send(address, command).await, expected, "{command}");
    }
    for (command, series) in [("MEMORY", 5), ("MEMORY cpu", 2), ("MEMORY cpu{az}", 1)] {
        let answer = send(address, command).await;
        assert!(
            answer.starts_with(&format!("MEMORY series={series} total_bytes=")),
            "{answer}"
        );
    }

    shutdown.send(()).expect("send shutdown");
    server.await.expect("server task");
}

#[tokio::test]
async fn points_are_deleted_by_series_and_by_selector() {
    let (address, shutdown, server) = start_server().await;

    let responses = send_all(
        address,
        &[
            r#"BATCH cpu 1 1 cpu 2 2 cpu 3 3 cpu{host="a"} 1 4 cpu{host="b"} 1 5 mem 1 6"#,
            // Directly after a write that it has to include.
            "DELETE cpu 2 3",
            "RANGE cpu 0 9",
            "WRITE cpu 2 7",
            "RANGE cpu 0 9",
            r#"DELETE MATCHING cpu{host=~"a|c"} 0 5"#,
            "QUERY cpu 0 9 COUNT",
            "DELETE cpu ALL",
            "delete matching mem all",
            "QUERY cpu 0 9 COUNT",
            "RANGE mem 0 9",
            "DELETE unknown ALL",
            "DELETE cpu 2 1",
            "DELETE cpu",
            r#"DELETE cpu{host=~"b"} ALL"#,
            r#"DELETE MATCHING cpu{host=~"("} ALL"#,
            "QUERY cpu 0 9 COUNT",
        ],
    )
    .await;
    assert_eq!(
        responses,
        [
            "OK",
            "OK",
            "POINTS 1 1 1",
            "OK",
            "POINTS 2 1 1;2 7",
            "OK",
            r#"SERIES 2 cpu 1 0 2 cpu{host="b"} 1 0 1"#,
            "OK",
            "OK",
            r#"SERIES 1 cpu{host="b"} 1 0 1"#,
            "POINTS 0 ",
            "OK",
            "ERR INVALID_RANGE range start must be less than or equal to range end",
            "ERR WRONG_ARITY wrong number of arguments, expected DELETE <series> <start-ms> <end-ms>, or DELETE \
             MATCHING <selector> <start-ms> <end-ms>, with ALL in place of both times to delete all points",
            "ERR INVALID_LABELS labels must be written as {name=\"value\",...}",
            r#"ERR INVALID_REGEX invalid regular expression for label "host": unclosed group"#,
            r#"SERIES 1 cpu{host="b"} 1 0 1"#,
        ]
    );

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
async fn hello_says_what_the_server_speaks_and_changes_nothing() {
    let (address, shutdown, server) = start_server().await;
    let mut client = BufReader::new(TcpStream::connect(address).await.unwrap());
    // All at once, between other requests, as clients send it that don't wait.
    let requests = "WRITE cpu 1 1\nHELLO\nhello 1\r\nHELLO 2\nHELLO 0\nHELLO x\nHELLO 3 AUTH a b\nRANGE cpu 0 9\n";
    client.write_all(requests.as_bytes()).await.unwrap();
    let mut answers = Vec::new();
    for _ in 0..8 {
        let mut line = String::new();
        client.read_line(&mut line).await.unwrap();
        answers.push(line);
    }
    let http = if cfg!(feature = "http") { "http," } else { "" };
    let hello = format!(
        "HELLO server=nova version={} protocol=1 protocols=1-1 features=audit,backup,batch,delete,describe,{http}lists,\
         previews,query,replication,retention,rollup-names,rollups,rules,timeseries\n",
        env!("CARGO_PKG_VERSION")
    );
    let wrong = "ERR PROTOCOL_VERSION this server speaks versions 1 to 1\n";
    let expected = [
        "OK\n",
        &hello,
        &hello,
        wrong,
        wrong,
        wrong,
        "ERR WRONG_ARITY wrong number of arguments, expected HELLO [<version>]\n",
        "POINTS 1 1 1\n",
    ];
    assert_eq!(answers, expected);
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
    // The client sent nothing, and gets the exact words of Redis, which libraries for Redis look for.
    let mut rejection = Vec::new();
    let mut second = BufReader::new(second);
    second
        .read_to_end(&mut rejection)
        .await
        .expect("read rejection");
    assert_eq!(rejection, b"-ERR max number of clients reached\r\n");

    shutdown.send(()).expect("send shutdown");
    server.await.expect("server task");
}

#[tokio::test]
async fn an_idle_connection_is_only_closed_to_make_room() {
    let limits = ServerLimits {
        max_connections: 2,
        client_idle_timeout: Duration::from_millis(50),
        ..ServerLimits::default()
    };
    let (address, shutdown, server) = start_server_with_limits(limits).await;
    let mut clients = Vec::new();
    for _ in 0..2 {
        let mut client = BufReader::new(TcpStream::connect(address).await.unwrap());
        assert_eq!(ask(&mut client, "PING\n").await, "PONG\n");
        clients.push(client);
        sleep(Duration::from_millis(20)).await;
    }
    sleep(Duration::from_millis(150)).await;
    // Nobody needs their places, so both still work. This one is now the idlest.
    assert_eq!(ask(&mut clients[1], "PING\n").await, "PONG\n");
    assert_eq!(ask(&mut clients[0], "PING\n").await, "PONG\n");
    sleep(Duration::from_millis(100)).await;

    let mut third = BufReader::new(TcpStream::connect(address).await.unwrap());
    assert_eq!(ask(&mut third, "PING\n").await, "PONG\n");
    let mut rest = String::new();
    clients[1].read_to_string(&mut rest).await.unwrap();
    assert_eq!(
        rest,
        "ERR IDLE_TIMEOUT connection idle for more than 50 ms\n"
    );
    assert_eq!(ask(&mut clients[0], "PING\n").await, "PONG\n");

    shutdown.send(()).expect("send shutdown");
    server.await.expect("server task");
}

/// A client that dies while it sends `42.5` must not store `4`.
#[tokio::test]
async fn a_command_that_was_cut_off_is_ignored() {
    let (address, shutdown, server) = start_server().await;
    for request in [
        "WRITE cpu 1 4",
        "*4\r\n$5\r\nWRITE\r\n$3\r\ncpu\r\n$1\r\n1\r\n$2\r\n42",
    ] {
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        assert_eq!(answer, "");
    }
    assert_eq!(send(address, "RANGE cpu 0 9").await, "POINTS 0 ");
    shutdown.send(()).expect("send shutdown");
    server.await.expect("server task");
}

/// Sends a request, and returns the first line of the answer.
async fn ask(client: &mut BufReader<TcpStream>, request: &str) -> String {
    client.write_all(request.as_bytes()).await.unwrap();
    let mut answer = String::new();
    client.read_line(&mut answer).await.unwrap();
    answer
}

#[tokio::test]
async fn queries_select_and_aggregate_series() {
    let (address, shutdown, server) = start_server().await;

    let responses = send_all(
        address,
        &[
            r#"BATCH cpu{host="web 1",az="a"} 100 1 cpu{host="web 1",az="a"} 250 2"#,
            r#"BATCH cpu{host="web 2",az="a"} 110 10 cpu{host="db",az="b"} 120 100 cpu 130 1000"#,
            r#"QUERY cpu{host=~"web.*"} 0 200"#,
            "QUERY cpu{az} 0 300 LAST 1",
            "QUERY cpu 0 300 SUM EVERY 100 COMBINED",
            "query cpu{az} 0 300 max by az",
            "QUERY cpu 400 500",
            "QUERY none 0 300 AVG",
            "QUERY cpu 300 0",
            "QUERY cpu 0 300 LAST 0",
            "QUERY cpu 0 300 AVG EVERY 0",
            "QUERY cpu 0 300 AVG BY az,az",
            "QUERY cpu 0 300 MEDIAN",
            r#"QUERY cpu{host=~"("} 0 300"#,
            "QUERY cpu{host=web} 0 300",
            "QUERY cpu{1a} 0 300",
        ],
    )
    .await;
    assert_eq!(
        responses,
        [
            "OK",
            "OK",
            r#"SERIES 2 cpu{az="a",host="web 1"} 1 100 1 cpu{az="a",host="web 2"} 1 110 10"#,
            r#"SERIES 3 cpu{az="a",host="web 1"} 1 250 2 cpu{az="a",host="web 2"} 1 110 10 cpu{az="b",host="db"} 1 120 100"#,
            "SERIES 1 cpu 2 100 1111 200 2",
            r#"SERIES 2 cpu{az="a"} 1 0 10 cpu{az="b"} 1 0 100"#,
            "SERIES 0",
            "SERIES 0",
            "ERR INVALID_RANGE range start must be less than or equal to range end",
            "ERR INVALID_LAST the number of points must be at least 1",
            "ERR INVALID_BUCKET bucket width must be at least 1 millisecond",
            r#"ERR INVALID_GROUPING invalid or repeated label name in grouping: "az""#,
            "ERR INVALID_OPERATION expected FIRST <count>, LAST <count>, or MIN, MAX, SUM, COUNT, AVG, or RATE with optional EVERY <ms> and BY <label>,... or COMBINED",
            r#"ERR INVALID_REGEX invalid regular expression for label "host": unclosed group"#,
            r#"ERR INVALID_MATCHER conditions must be written as {name="value",...} with =, !=, =~, or !~, or as name or !name"#,
            r#"ERR INVALID_MATCHER a name of a label that isn't of the form [A-Za-z_][A-Za-z0-9_.]* is written in quotes, as in {"http route"="/"}"#,
        ]
    );

    let explained = send(address, "EXPLAIN QUERY cpu{az} 0 200 COUNT COMBINED").await;
    assert!(
        explained.starts_with(
            "EXPLAIN series_considered=3 chunks_read=3 chunks_pruned=0 chunks_from_statistics=0 \
             chunks_lost=0 points_scanned=3 points_returned=1 peak_memory_bytes="
        ),
        "{explained}"
    );

    shutdown.send(()).expect("send shutdown");
    server.await.expect("server task");
}

#[tokio::test]
async fn queries_over_a_limit_are_refused() {
    let limits = ServerLimits {
        query: Limits {
            max_series: 2,
            max_result_points: 3,
            ..Limits::default()
        },
        ..ServerLimits::default()
    };
    let (address, shutdown, server) = start_server_with_limits(limits).await;
    let responses = send_all(
        address,
        &[
            r#"BATCH a 1 1 a 2 1 a 3 1 a 4 1 b{x="1"} 1 1 b{x="2"} 1 1 b{x="3"} 1 1"#,
            "QUERY a 1 3",
            "QUERY a 1 4",
            "QUERY a 1 4 COUNT",
            r#"QUERY b{x!="3"} 1 4 LAST 1"#,
            "QUERY b 1 4 LAST 1",
            "EXPLAIN QUERY b 1 4 LAST 1",
        ],
    )
    .await;
    assert_eq!(
        responses,
        [
            "OK",
            "SERIES 1 a 3 1 1 2 1 3 1",
            "ERR RESULT_LIMIT query returns more than the maximum of 3 points",
            "SERIES 1 a 1 1 4",
            r#"SERIES 2 b{x="1"} 1 1 1 b{x="2"} 1 1 1"#,
            "ERR SERIES_LIMIT query matches more than the maximum of 2 series",
            "ERR SERIES_LIMIT query matches more than the maximum of 2 series",
        ]
    );

    shutdown.send(()).expect("send shutdown");
    server.await.expect("server task");
}
