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
    let http = if cfg!(feature = "http") { "http," } else { "" };
    let features = format!(
        "audit,backup,batch,delete,describe,{http}lists,previews,query,replication,retention,rollup-names,rollups,rules,timeseries"
    );
    let id = command(&["CLIENT", "ID"]);
    stream.write_all(id.as_bytes()).await.unwrap();
    let mut id = String::new();
    while !id.ends_with('\n') {
        id.push(char::from(stream.read_u8().await.unwrap()));
    }
    let hello = format!(
        "%9\r\n$6\r\nserver\r\n$4\r\nnova\r\n$7\r\nversion\r\n${}\r\n{version}\r\n$5\r\nproto\r\n:3\r\n\
         $2\r\nid\r\n{id}$4\r\nmode\r\n$10\r\nstandalone\r\n$4\r\nrole\r\n$6\r\nmaster\r\n$7\r\nmodules\r\n*0\r\n\
         $13\r\nnova_protocol\r\n:1\r\n$13\r\nnova_features\r\n${}\r\n{features}\r\n",
        version.len(),
        features.len()
    );
    expect(&mut stream, &command(&["HELLO", "3"]), &hello).await;
    for (words, expected) in [
        (&["CLIENT", "SETINFO", "LIB-NAME", "x"][..], "+OK\r\n"),
        (&["client", "getname"], "_\r\n"),
        (&["PING"], "+PONG\r\n"),
        (&["PING", "a\r\nb"], "$4\r\na\r\nb\r\n"),
        (&["WRITE", "cpu", "1", "2.5"], "+OK\r\n"),
        // Not two points, and none of them is stored.
        (
            &["BATCH", "cpu 2 5 cpu", "3", "4"],
            "-INVALID_ARGUMENT the argument `cpu 2 5 cpu` has more than one word. Send each word as an argument of \
             its own\r\n",
        ),
        (&["RANGE", "cpu", "0", "9"], "$14\r\nPOINTS 1 1 2.5\r\n"),
        (
            &["GET", "x"],
            "-ERR unknown command 'GET'. Nova only stores time series, and docs/REDIS.md lists its commands\r\n",
        ),
        (&["COMMAND", "DOCS"], "%0\r\n"),
        (&["COMMAND"], "*0\r\n"),
        (
            &["WRITE", "cpu", "1"],
            "-WRONG_ARITY wrong number of arguments, expected WRITE <series> <timestamp-ms> <value>\r\n",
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
    let expected = "+OK\r\n$12\r\nPOINTS 1 1 1\r\n-INVALID_NUMBER the timestamp `x` is not a whole number of \
                    milliseconds since 1970\r\n+OK\r\n+PONG\r\n$12\r\nPOINTS 1 1 2\r\n";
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
    let expected = "OK\nPOINTS 1 1 1\nERR UNKNOWN_COMMAND unknown command. Nova only stores time series, and docs/COMMANDS.md \
                    lists its commands\nOK\nPOINTS 1 1 2\n";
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
        (
            "*1\r\n:1\r\n",
            "-ERR Protocol error: expected an array of bulk strings\r\n",
        ),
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

#[tokio::test]
async fn a_rule_keeps_values_of_a_series_in_another() {
    let server = Server::start(ServerLimits::default()).await;
    let mut stream = server.connect().await;
    for (words, expected) in [
        ("TS.CREATE a", "+OK\r\n"),
        (
            "TS.CREATERULE a b AGGREGATION avg 1000",
            "-ERR TSDB: the key does not exist\r\n",
        ),
        ("TS.CREATE b", "+OK\r\n"),
        ("TS.CREATERULE a b AGGREGATION avg 1000", "+OK\r\n"),
        (
            "TS.CREATERULE a b AGGREGATION avg 1000",
            "-ERR TSDB: the destination key already has a src rule\r\n",
        ),
        (
            "TS.CREATERULE a b AGGREGATION twa 1000",
            "-ERR TSDB: AGGREGATION twa is not supported\r\n",
        ),
        (
            "TS.DELETERULE b a",
            "-ERR TSDB: compaction rule does not exist\r\n",
        ),
        ("TS.DELETERULE a b", "+OK\r\n"),
        (
            "TS.DELETERULE a b",
            "-ERR TSDB: compaction rule does not exist\r\n",
        ),
    ] {
        let words: Vec<_> = words.split(' ').collect();
        expect(&mut stream, &command(&words), expected).await;
        if words == ["TS.CREATERULE", "a", "b", "AGGREGATION", "twa", "1000"] {
            // It is listed with the rollups, under the name of its destination.
            let request = command(&["ROLLUP"]);
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut answer = String::new();
            while !answer.ends_with(" 0\r\n") {
                let mut byte = [0];
                let read = timeout(Duration::from_secs(20), stream.read_exact(&mut byte));
                read.await.expect("an answer in time").unwrap();
                answer.push(char::from(byte[0]));
            }
            assert!(
                answer.contains("\r\nROLLUPS 1 b a 1s AVG forever "),
                "{answer}"
            );
        }
    }
}

#[tokio::test]
async fn the_destination_of_a_rule_has_each_period_once_it_has_ended() {
    let server = Server::start(ServerLimits::default()).await;
    let mut stream = server.connect().await;
    let info_of_b = concat!(
        "*16\r\n+totalSamples\r\n:1\r\n+firstTimestamp\r\n:1000\r\n",
        "+lastTimestamp\r\n:1000\r\n+retentionTime\r\n:0\r\n",
        "+duplicatePolicy\r\n$4\r\nlast\r\n+labels\r\n*1\r\n*2\r\n$4\r\nkind\r\n$4\r\nrule\r\n",
        "+sourceKey\r\n$1\r\na\r\n+rules\r\n*0\r\n",
    );
    let info_of_a = concat!(
        "*16\r\n+totalSamples\r\n:3\r\n+firstTimestamp\r\n:1000\r\n",
        "+lastTimestamp\r\n:2000\r\n+retentionTime\r\n:0\r\n",
        "+duplicatePolicy\r\n$4\r\nlast\r\n+labels\r\n*0\r\n",
        "+sourceKey\r\n$-1\r\n+rules\r\n*1\r\n*4\r\n$1\r\nb\r\n:1000\r\n+SUM\r\n:0\r\n",
    );
    for (words, expected) in [
        ("TS.CREATE a RETENTION 0", "+OK\r\n"),
        ("TS.CREATE b RETENTION 0 LABELS kind rule", "+OK\r\n"),
        ("TS.CREATERULE a b AGGREGATION sum 1000", "+OK\r\n"),
        ("TS.MADD a 1000 1 a 1500 2", "*2\r\n:1000\r\n:1500\r\n"),
        // The period hasn't ended, since the source has no later point.
        ("TS.RANGE b - +", "*0\r\n"),
        ("TS.GET b", "*0\r\n"),
        ("TS.ADD a 2000 4", ":2000\r\n"),
        ("TS.RANGE b - +", "*1\r\n*2\r\n:1000\r\n+3\r\n"),
        (
            "TS.RANGE b - + LATEST",
            "*2\r\n*2\r\n:1000\r\n+3\r\n*2\r\n:2000\r\n+4\r\n",
        ),
        (
            "TS.RANGE b - + LATEST AGGREGATION max 2000",
            "*2\r\n*2\r\n:0\r\n+3\r\n*2\r\n:2000\r\n+4\r\n",
        ),
        ("TS.GET b", "*2\r\n:1000\r\n+3\r\n"),
        ("TS.GET b LATEST", "*2\r\n:2000\r\n+4\r\n"),
        (
            "TS.MGET LATEST FILTER kind=rule",
            "*1\r\n*3\r\n$1\r\nb\r\n*0\r\n*2\r\n:2000\r\n+4\r\n",
        ),
        ("TS.INFO b", info_of_b),
        ("TS.INFO a", info_of_a),
        ("TS.INFO c", "-ERR TSDB: the key does not exist\r\n"),
    ] {
        let words: Vec<_> = words.split(' ').collect();
        expect(&mut stream, &command(&words), expected).await;
    }
}

#[tokio::test]
async fn series_are_created_written_and_read() {
    let server = Server::start(ServerLimits::default()).await;
    let mut stream = server.connect().await;
    for (words, expected) in [
        ("TS.GET a", "-ERR TSDB: the key does not exist\r\n"),
        ("TS.RANGE a - +", "-ERR TSDB: the key does not exist\r\n"),
        ("TS.CREATE a RETENTION 0 LABELS room hall", "+OK\r\n"),
        ("TS.CREATE a", "-ERR TSDB: key already exists\r\n"),
        ("TS.GET a", "*0\r\n"),
        ("TS.RANGE a - +", "*0\r\n"),
        ("TS.ADD a 1000 1.5", ":1000\r\n"),
        // The labels only count for a series that is new.
        ("TS.ADD a 1500 2 LABELS room roof", ":1500\r\n"),
        ("TS.ADD b{x=\"1\"} 1000 3 LABELS room roof", ":1000\r\n"),
        (
            "TS.MADD a 2000 4 b x 1 c 1000 nan-x c 1000 5",
            "*4\r\n:2000\r\n-ERR TSDB: invalid timestamp\r\n-ERR TSDB: invalid value\r\n:1000\r\n",
        ),
        ("TS.GET a", "*2\r\n:2000\r\n+4\r\n"),
        ("TS.RANGE a 1001 + COUNT 1", "*1\r\n*2\r\n:1500\r\n+2\r\n"),
        (
            "TS.RANGE a - + FILTER_BY_VALUE 2 9 COUNT 1",
            "*1\r\n*2\r\n:1500\r\n+2\r\n",
        ),
        (
            "TS.RANGE a 1200 + AGGREGATION max 1000",
            "*2\r\n*2\r\n:1000\r\n+2\r\n*2\r\n:2000\r\n+4\r\n",
        ),
        (
            "TS.RANGE a - + COUNT 1 AGGREGATION count 1000 BUCKETTIMESTAMP +",
            "*1\r\n*2\r\n:2000\r\n+2\r\n",
        ),
        ("TS.RANGE a 5 1", "*0\r\n"),
        ("TS.RANGE a 5 1 AGGREGATION max 10", "*0\r\n"),
        (
            "MULTI x",
            "-ERR unknown command 'MULTI'. Nova only stores time series, and docs/REDIS.md lists its commands\r\n",
        ),
        (
            "TS.NOPE",
            "-ERR unknown command 'TS.NOPE'. docs/REDIS.md lists those that Nova has\r\n",
        ),
    ] {
        let words: Vec<_> = words.split(' ').collect();
        expect(&mut stream, &command(&words), expected).await;
    }
    // What clients of Redis wrote can be read with Nova's own commands, and the other way around.
    let mut stream = server.connect().await;
    let request = "RANGE c 0 9999\nWRITE d 1 1\n";
    expect(&mut stream, request, "POINTS 1 1000 5\nOK\n").await;
    let mut stream = server.connect().await;
    let request = command(&["ts.get", "d"]);
    expect(&mut stream, &request, "*2\r\n:1\r\n+1\r\n").await;
}

/// Prometheus and `PromQL` use this name for the metric.
#[tokio::test]
async fn a_reserved_label_is_refused_on_every_way_in() {
    let server = Server::start(ServerLimits::default()).await;
    let mut stream = server.connect().await;
    let error = "the label name __name__ is reserved, because it stands for the name of the metric in Prometheus";
    let refused = format!("-INVALID_LABELS {error}\r\n");
    let key = r#"a{__name__="x"}"#;
    for words in [
        &["WRITE", key, "1", "2"][..],
        &["BATCH", "a", "1", "2", key, "1", "2"],
        &["TS.CREATE", key],
        &["TS.CREATE", "a", "LABELS", "__name__", "x"],
        &["TS.ADD", key, "1", "2"],
        &["TS.ADD", "a", "1", "2", "LABELS", "__name__", "x"],
    ] {
        expect(&mut stream, &command(words), &refused).await;
    }
    expect(
        &mut stream,
        &command(&["LIST", "METRICS"]),
        "$10\r\nLIST 0 END\r\n",
    )
    .await;
    // The other points are stored, as with every error of this command.
    let words = ["TS.MADD", "a", "1", "2", key, "1", "2", "b", "3", "4"];
    expect(
        &mut stream,
        &command(&words),
        &format!("*3\r\n:1\r\n{refused}:3\r\n"),
    )
    .await;
    // Conditions can still use the name.
    let words = ["RANGE", key, "0", "9"];
    expect(&mut stream, &command(&words), "$9\r\nPOINTS 0 \r\n").await;
}

/// Whoever uses a list to see what a deletion would delete has to know this, so the documents warn about it.
#[tokio::test]
async fn deletions_only_know_the_labels_in_keys() {
    let server = Server::start(ServerLimits::default()).await;
    let mut stream = server.connect().await;
    let text = |text: &str| format!("${}\r\n{text}\r\n", text.len());
    let both = text(r#"SERIES 2 cpu{host="a"} 1 0 1 cpu{host="b"} 1 0 1"#);
    for (words, expected) in [
        (
            r#"TS.ADD cpu{host="a"} 1 1 LABELS room hall"#,
            ":1\r\n".to_owned(),
        ),
        (r#"TS.ADD cpu{host="b"} 1 1"#, ":1\r\n".to_owned()),
        // The list has fewer series than the deletion would delete, and then more.
        (
            "LIST SERIES cpu{!room}",
            text(r#"LIST 1 END cpu{host="b"}"#),
        ),
        ("QUERY cpu{!room} 0 9 COUNT", both.clone()),
        (
            r#"LIST SERIES cpu{room="hall"}"#,
            text(r#"LIST 1 END cpu{host="a"}"#),
        ),
        (r#"QUERY cpu{room="hall"} 0 9 COUNT"#, text("SERIES 0")),
        (
            r#"DELETE MATCHING cpu{room="hall"} ALL"#,
            "+OK\r\n".to_owned(),
        ),
        ("QUERY cpu 0 9 COUNT", both),
        ("DELETE MATCHING cpu{!room} ALL", "+OK\r\n".to_owned()),
        ("QUERY cpu 0 9 COUNT", text("SERIES 0")),
    ] {
        let request = command(&words.split(' ').collect::<Vec<_>>());
        expect(&mut stream, &request, &expected).await;
    }
}

#[tokio::test]
async fn series_are_found_by_their_labels() {
    let server = Server::start(ServerLimits::default()).await;
    let mut stream = server.connect().await;
    let request = [
        "TS.CREATE a LABELS room hall",
        "TS.ADD b{x=\"1\"} 1000 3 LABELS room hall",
        "TS.ADD c 1000 4 LABELS room roof",
    ]
    .map(|words| command(&words.split(' ').collect::<Vec<_>>()));
    expect(&mut stream, &request.concat(), "+OK\r\n:1000\r\n:1000\r\n").await;

    // `LIST` also finds what a series was described with, and series without points.
    for (words, expected) in [
        ("LIST METRICS", "LIST 3 END a b c"),
        ("LIST LABELS", "LIST 2 END room x"),
        ("LIST VALUES room", "LIST 2 END hall roof"),
        ("TOP METRICS", "TOP 2 b 1 c 1"),
        ("TOP LABELS", "TOP 2 room 3 2 x 1 1"),
        ("TOP VALUES room", "TOP 2 hall 2 roof 1"),
        ("LIST SERIES b{room=\"hall\"}", "LIST 1 END b{x=\"1\"}"),
    ] {
        let request = command(&words.split(' ').collect::<Vec<_>>());
        let expected = format!("${}\r\n{expected}\r\n", expected.len());
        expect(&mut stream, &request, &expected).await;
    }

    let a = "$1\r\na\r\n";
    let b = "$8\r\nb{x=\"1\"}\r\n";
    let (room, hall) = ("$4\r\nroom\r\n", "$4\r\nhall\r\n");
    let x = "$1\r\nx\r\n";
    let one = "$1\r\n1\r\n";
    let max = "%1\r\n$11\r\naggregators\r\n*1\r\n$3\r\nmax\r\n";
    let none = "%1\r\n$11\r\naggregators\r\n*0\r\n";
    for (version, words, expected) in [
        (
            "2",
            "TS.MGET FILTER room=hall",
            format!("*2\r\n*3\r\n{a}*0\r\n*0\r\n*3\r\n{b}*0\r\n*2\r\n:1000\r\n+3\r\n"),
        ),
        (
            "2",
            "TS.MRANGE - + WITHLABELS FILTER room=(hall,cellar) x=1",
            format!(
                "*1\r\n*3\r\n{b}*2\r\n*2\r\n{x}{one}*2\r\n{room}{hall}*1\r\n*2\r\n:1000\r\n+3\r\n"
            ),
        ),
        (
            "2",
            "TS.MGET SELECTED_LABELS room x FILTER room=hall x=",
            format!("*1\r\n*3\r\n{a}*2\r\n*2\r\n{room}{hall}*2\r\n{x}$-1\r\n*0\r\n"),
        ),
        ("2", "TS.MGET FILTER room=cellar", "*0\r\n".to_owned()),
        (
            "3",
            "TS.MGET WITHLABELS FILTER room=hall",
            format!(
                "%2\r\n{a}*2\r\n%1\r\n{room}{hall}*0\r\n\
                 {b}*2\r\n%2\r\n{x}{one}{room}{hall}*2\r\n:1000\r\n,3\r\n"
            ),
        ),
        (
            "3",
            "TS.MRANGE - + AGGREGATION max 1000 FILTER room=hall x=1",
            format!("%1\r\n{b}*3\r\n%0\r\n{max}*1\r\n*2\r\n:1000\r\n,3\r\n"),
        ),
        (
            "3",
            "TS.MRANGE 1 2 FILTER room=hall x=1",
            format!("%1\r\n{b}*3\r\n%0\r\n{none}*0\r\n"),
        ),
        (
            "3",
            "TS.MRANGE 2 1 FILTER room=hall x=1",
            format!("%1\r\n{b}*3\r\n%0\r\n{none}*0\r\n"),
        ),
        ("3", "TS.MGET FILTER room=cellar", "%0\r\n".to_owned()),
    ] {
        let mut stream = server.connect().await;
        stream
            .write_all(command(&["HELLO", version]).as_bytes())
            .await
            .unwrap();
        let mut answer = Vec::new();
        // The features come last.
        while !answer.ends_with(b"timeseries\r\n") {
            answer.push(stream.read_u8().await.unwrap());
        }
        let words: Vec<_> = words.split(' ').collect();
        expect(&mut stream, &command(&words), &expected).await;
    }
}

/// A batch has to fit in one part of the log, but a client doesn't know that.
#[tokio::test]
async fn many_points_can_be_written_at_once() {
    const POINTS: usize = 1000;
    let server = Server::start(ServerLimits::default()).await;
    let mut stream = server.connect().await;
    let long = format!("a{{x=\"{}\"}}", "x".repeat(200));
    let mut words = vec!["TS.MADD".to_owned()];
    let mut expected = format!("*{}\r\n", POINTS + 1);
    for timestamp in 0..POINTS {
        if timestamp == 600 {
            words.extend([long.clone(), "x".to_owned(), "1".to_owned()]);
            expected.push_str("-ERR TSDB: invalid timestamp\r\n");
        }
        words.extend([long.clone(), timestamp.to_string(), "1".to_owned()]);
        expected.push_str(&[":", &timestamp.to_string(), "\r\n"].concat());
    }
    let words: Vec<_> = words.iter().map(String::as_str).collect();
    expect(&mut stream, &command(&words), &expected).await;
    assert_eq!(server.engine.status().points, POINTS);
}

/// Most clients send a whole pipeline before they read the first answer.
#[tokio::test]
async fn answers_can_be_read_after_everything_was_sent() {
    const REQUESTS: usize = 200_000;
    let server = Server::start(ServerLimits::default()).await;
    let mut stream = server.connect().await;
    let message = "x".repeat(40);
    let request = command(&["PING", &message]).repeat(REQUESTS);
    timeout(
        Duration::from_secs(60),
        stream.write_all(request.as_bytes()),
    )
    .await
    .expect("the server takes everything")
    .unwrap();
    let expected = format!("$40\r\n{message}\r\n").repeat(REQUESTS);
    expect(&mut stream, "", &expected).await;
    // Also by a client that says that it won't send more.
    let mut stream = server.connect().await;
    stream.write_all(request.as_bytes()).await.unwrap();
    stream.shutdown().await.unwrap();
    let mut answers = String::new();
    stream.read_to_string(&mut answers).await.unwrap();
    assert!(answers == expected);
}

#[tokio::test]
async fn series_of_a_pipeline_are_created_together() {
    let server = Server::start(ServerLimits::default()).await;
    let mut stream = server.connect().await;
    let mut requests = String::new();
    let mut expected = String::new();
    let mut add = |words: &str, answer: &str| {
        requests.push_str(&command(&words.split(' ').collect::<Vec<_>>()));
        expected.push_str(answer);
    };
    for index in 0..2000 {
        add(
            &format!("TS.ADD s{index} 1 {index} LABELS room hall"),
            ":1\r\n",
        );
    }
    let exists = "-ERR TSDB: key already exists\r\n";
    for (words, answer) in [
        // Whatever comes before a command has happened when it is carried out.
        ("TS.ADD s0 2 5", ":2\r\n"),
        ("TS.CREATE s0", exists),
        ("TS.CREATE a LABELS room hall", "+OK\r\n"),
        ("TS.CREATE a", exists),
        ("TS.ADD b 1 1", ":1\r\n"),
        ("TS.CREATE b LABELS room hall", exists),
        (
            "TS.CREATE c LABELS room hall room roof",
            "-INVALID_LABELS duplicate label name\r\n",
        ),
        ("TS.ADD s0 2 6 LABELS room roof", ":2\r\n"),
        ("TS.CREATE d", "+OK\r\n"),
        ("TS.ADD d 3 7", ":3\r\n"),
        ("TS.CREATE e", "+OK\r\n"),
        ("WRITE e 4 8", "+OK\r\n"),
        ("TS.GET s0", "*2\r\n:2\r\n+6\r\n"),
        ("TS.GET d", "*2\r\n:3\r\n+7\r\n"),
        ("TS.GET e", "*2\r\n:4\r\n+8\r\n"),
        ("TS.MGET FILTER room=roof", "*0\r\n"),
    ] {
        add(words, answer);
    }
    expect(&mut stream, &requests, &expected).await;
    assert_eq!(server.engine.status().points, 2004);
}
