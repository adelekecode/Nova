//! The client against a real server, also over a network that fails.

mod support;

use std::{
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use nova_client::{
    Aggregation, Client, Error, Feature, Function, LabelMatcher, LabelSet, MatchKind, Operation, Options,
    Point, Retention, Selector, SeriesKey,
};
use nova_server::ServerLimits;
use support::{Fault, Network, Server};
use tempfile::tempdir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    task::JoinSet,
    time::{sleep, timeout},
};

const ALL: std::ops::RangeInclusive<i64> = i64::MIN..=i64::MAX;

fn cpu() -> SeriesKey {
    r#"cpu{host="web 01",rack="a\"b\\"}"#.parse().unwrap()
}

fn points(count: i64) -> Vec<Point> {
    let timestamps = 0..count;
    #[expect(clippy::cast_precision_loss, reason = "the numbers are small")]
    let points = timestamps.map(|timestamp| Point::new(timestamp, timestamp as f64 / 8.0));
    points.collect()
}

async fn write_points(client: &Client, series: &SeriesKey, points: &[Point]) -> Result<(), Error> {
    let points = points.iter().map(|point| (series, point.clone()));
    client.write_many(points).await
}

/// Waits until a condition holds, for at most ten seconds.
async fn eventually(mut condition: impl FnMut() -> bool) {
    let waiting = async {
        while !condition() {
            sleep(Duration::from_millis(5)).await;
        }
    };
    timeout(Duration::from_secs(10), waiting).await.unwrap();
}

#[tokio::test]
async fn points_come_back_as_they_were_written() {
    let directory = tempdir().unwrap();
    let server = Server::start(directory.path()).await;
    let client = Client::connect(server.address.to_string()).await.unwrap();
    client.ping().await.unwrap();

    let series = cpu();
    assert_eq!(client.range(&series, ALL).await.unwrap(), []);
    let extremes = [
        Point::new(i64::MIN, f64::MAX),
        Point::new(-1, -0.0),
        Point::new(0, 0.1 + 0.2),
        Point::new(1, f64::MIN_POSITIVE / 2.0),
        Point::new(2, f64::NEG_INFINITY),
        Point::new(i64::MAX, 1e16),
    ];
    for point in &extremes {
        client.write(&series, point.clone()).await.unwrap();
    }
    let read = client.range(&series, ALL).await.unwrap();
    assert_eq!(read, extremes);
    assert!(read[1].value.is_sign_negative());
    let one = client.range(&series, 0..=0).await.unwrap();
    assert_eq!(one, extremes[2..3]);

    client
        .write(&series, Point::new(0, f64::NAN))
        .await
        .unwrap();
    assert!(
        client.range(&series, 0..=0).await.unwrap()[0]
            .value
            .is_nan()
    );

    #[expect(clippy::reversed_empty_ranges, reason = "the server has to refuse it")]
    let error = client.range(&series, 1..=0).await.unwrap_err();
    assert!(
        matches!(&error, Error::Refused { code, .. } if code == "INVALID_RANGE"),
        "{error}"
    );
    assert!(!error.is_uncertain());
}

#[tokio::test]
async fn many_points_are_divided_into_batches_that_the_server_accepts() {
    let directory = tempdir().unwrap();
    let server = Server::start(directory.path()).await;
    let client = Client::connect(server.address.to_string()).await.unwrap();

    // Far more than fit into the requests that are sent at once.
    let points = points(30_000);
    write_points(&client, &cpu(), &points).await.unwrap();
    assert_eq!(client.range(&cpu(), ALL).await.unwrap(), points);

    // The last value counts, also when the two are in different batches.
    let twice = points.iter().chain(&points[..1]).enumerate();
    let twice = twice.map(|(index, point)| {
        let value = if index == points.len() { 7.0 } else { 5.0 };
        (cpu(), Point::new(point.timestamp, value))
    });
    client.write_many(twice).await.unwrap();
    let first = client.range(&cpu(), 0..=1).await.unwrap();
    assert_eq!(first, [Point::new(0, 7.0), Point::new(1, 5.0)]);

    client.write_many::<SeriesKey>([]).await.unwrap();
}

#[tokio::test]
async fn a_batch_is_one_request() {
    let directory = tempdir().unwrap();
    let server = Server::start(directory.path()).await;
    let (network, address) = Network::start(server.address).await;

    // One limit is that of the server for a request, and the other that of its log.
    for (metric, max_request_bytes, limit) in [("a", 1_000, 1_000), ("b", 1_000_000, 16 * 1024)] {
        let options = Options::new(&address).max_request_bytes(max_request_bytes);
        let client = options.connect().await.unwrap();
        let series = metric.parse().unwrap();
        let mut batch = client.batch();
        let mut added = Vec::new();
        let error = loop {
            let point = Point::new(i64::try_from(added.len()).unwrap(), 0.5);
            match batch.add(&series, point.clone()) {
                Ok(()) => added.push(point),
                Err(error) => break error,
            }
        };
        assert!(matches!(error, Error::TooLarge { limit: found } if found == limit));
        assert!(added.len() > 50);
        network.answers.store(0, Ordering::SeqCst);
        client.write_batch(&batch).await.unwrap();
        assert_eq!(network.answers.load(Ordering::SeqCst), 1);
        assert_eq!(client.range(&series, ALL).await.unwrap(), added);
        client.write_batch(&client.batch()).await.unwrap();
    }
}

#[tokio::test]
async fn the_server_describes_itself() {
    let directory = tempdir().unwrap();
    let server = Server::start(directory.path()).await;
    let client = Client::connect(server.address.to_string()).await.unwrap();
    write_points(&client, &cpu(), &points(3)).await.unwrap();
    let info = client.info().await.unwrap();
    for (name, value) in [("version", env!("CARGO_PKG_VERSION")), ("points", "3")] {
        assert!(
            info.contains(&(name.to_owned(), value.to_owned())),
            "{info:?}"
        );
    }
}

#[tokio::test]
async fn queries_select_and_aggregate() {
    let directory = tempdir().unwrap();
    let server = Server::start(directory.path()).await;
    let client = Client::connect(server.address.to_string()).await.unwrap();
    for (host, value) in [("a", 1.0), ("b", 3.0)] {
        for timestamp in [0, 10] {
            let series = format!(r#"load{{host="{host}",region="eu 1"}}"#);
            let point = Point::new(timestamp, value);
            client.write(&series.parse().unwrap(), point).await.unwrap();
        }
    }

    let all: Selector = "load".parse().unwrap();
    assert_eq!(
        client
            .query(&all, ALL, Operation::Points)
            .await
            .unwrap()
            .series
            .len(),
        2
    );
    let one = r#"load{host=~"a|c",region!="us",!rack}"#.parse().unwrap();
    for (operation, timestamp) in [(Operation::First(1), 0), (Operation::Last(1), 10)] {
        let result = client.query(&one, ALL, operation).await.unwrap();
        assert_eq!(result.series.len(), 1);
        assert_eq!(result.series[0].points, [Point::new(timestamp, 1.0)]);
        assert!(!result.is_incomplete());
    }

    for (function, expected) in [
        (Function::Min, 1.0),
        (Function::Max, 3.0),
        (Function::Sum, 4.0),
        (Function::Count, 2.0),
        (Function::Avg, 2.0),
    ] {
        for group_by in [vec![], vec!["region".to_owned()]] {
            let operation = Operation::Aggregate(Aggregation {
                function,
                bucket_width: Some(10),
                group_by: Some(group_by),
            });
            let result = client.query(&all, 0..=10, operation).await.unwrap();
            assert_eq!(result.series.len(), 1);
            let expected = [Point::new(0, expected), Point::new(10, expected)];
            assert_eq!(result.series[0].points, expected, "{function:?}");
        }
    }
    let rate = Operation::Aggregate(Aggregation {
        function: Function::Rate,
        bucket_width: None,
        group_by: None,
    });
    assert_eq!(client.query(&all, ALL, rate).await.unwrap().series.len(), 2);
}

/// Label names and values can be any text, so they could hold another request. They only ever mean themselves.
#[tokio::test]
async fn text_in_a_query_can_not_become_another_request() {
    let directory = tempdir().unwrap();
    let server = Server::start(directory.path()).await;
    let client = Client::connect(server.address.to_string()).await.unwrap();
    let attack = "x\nWRITE planted 1 1";
    let metric = cpu().metric;

    for (name, value) in [("host", attack), (attack, "a"), (r#"a="b"} 0 1 x{"#, "a")] {
        let labels = LabelSet::new([(name, value)]).unwrap();
        let series = SeriesKey::new(metric.clone(), labels);
        client.write(&series, Point::new(1, 1.0)).await.unwrap();
        let selector = Selector {
            metric: metric.clone(),
            matchers: vec![LabelMatcher {
                name: name.to_owned(),
                kind: MatchKind::Equal,
                value: value.to_owned(),
            }],
        };
        let found = client.query(&selector, ALL, Operation::Points).await;
        let found = found.unwrap().series;
        assert_eq!(found.len(), 1, "{name}: {found:?}");
        assert_eq!(found[0].points, [Point::new(1, 1.0)]);
        client
            .set_retention(&selector, Retention::FOREVER)
            .await
            .unwrap();
        let rules = client.retention().await.unwrap().rules;
        assert!(rules.contains(&(selector, Retention::FOREVER)), "{rules:?}");
    }
    for label in [attack, "a b", "a,b", ""] {
        let operation = Operation::Aggregate(Aggregation {
            function: Function::Max,
            bucket_width: None,
            group_by: Some(vec![label.to_owned()]),
        });
        let query = client.query(&"cpu".parse().unwrap(), ALL, operation).await;
        if label.is_empty() {
            assert!(matches!(query, Err(Error::Invalid(_))), "{query:?}");
        } else {
            assert!(!query.unwrap().series.is_empty(), "{label}");
        }
    }
    let planted = "planted".parse().unwrap();
    assert_eq!(client.range(&planted, ALL).await.unwrap(), []);
}

#[tokio::test]
async fn retention_can_be_read_and_changed() {
    let directory = tempdir().unwrap();
    let server = Server::start(directory.path()).await;
    let client = Client::connect(server.address.to_string()).await.unwrap();
    let selector: Selector = r#"cpu{env="a test"}"#.parse().unwrap();
    let month: Retention = "30d".parse().unwrap();

    assert!(client.retention().await.unwrap().rules.is_empty());
    client.set_retention(&selector, month).await.unwrap();
    let list = client.retention().await.unwrap();
    assert_eq!(list.default, Retention::FOREVER);
    assert_eq!(list.rules, [(selector.clone(), month)]);
    assert!(client.remove_retention(&selector).await.unwrap());
    assert!(!client.remove_retention(&selector).await.unwrap());
}

#[tokio::test]
async fn a_restart_goes_unnoticed() {
    let directory = tempdir().unwrap();
    // Other tests start servers on any free port of 127.0.0.1, and one could take this port while it is free. They
    // don't use IPv6, which has ports of its own. A machine without IPv6 has only 127.0.0.1.
    let any_port = if std::net::TcpListener::bind("[::1]:0").is_ok() {
        "[::1]:0"
    } else {
        "127.0.0.1:0"
    };
    let server = Server::start_at(any_port, directory.path(), ServerLimits::default()).await;
    let address = server.address.to_string();
    let client = Client::connect(&address).await.unwrap();
    client.write(&cpu(), Point::new(1, 1.0)).await.unwrap();

    // The connection that the client has kept is closed now.
    server.stop().await;
    let server = Server::start_at(&address, directory.path(), ServerLimits::default()).await;
    client.write(&cpu(), Point::new(2, 2.0)).await.unwrap();

    // The server comes back only after the first attempts have failed.
    server.stop().await;
    let restart = async {
        sleep(Duration::from_millis(250)).await;
        Server::start_at(&address, directory.path(), ServerLimits::default()).await
    };
    let series = cpu();
    let (_server, write, read) = tokio::join!(
        restart,
        client.write(&series, Point::new(3, 3.0)),
        client.range(&series, 1..=2),
    );
    write.unwrap();
    assert_eq!(read.unwrap().len(), 2);
    assert_eq!(client.range(&cpu(), ALL).await.unwrap().len(), 3);
}

#[tokio::test]
async fn says_that_nothing_was_sent_if_there_is_no_server() {
    let directory = tempdir().unwrap();
    let server = Server::start(directory.path()).await;
    let address = server.address.to_string();
    let options = Options::new(&address).retries(1);
    let client = options.clone().connect().await.unwrap();
    server.stop().await;

    let error = client.write(&cpu(), Point::new(1, 1.0)).await.unwrap_err();
    assert!(matches!(error, Error::Connect { .. }), "{error}");
    assert!(error.to_string().contains(&address));
    assert!(!error.is_uncertain());
    assert!(options.connect().await.is_err());
}

/// Returns everything that an error shows.
fn shown(error: &Error) -> String {
    let source = std::error::Error::source(error).map(ToString::to_string);
    format!("{error} {error:?} {source:?}")
}

#[tokio::test]
async fn logs_in_with_a_password() {
    const PASSWORD: &str = "correct-horse-battery";
    let directory = tempdir().unwrap();
    let start = async |address: &str, password| {
        let limits = ServerLimits::default();
        Server::start_with(address, directory.path(), limits, password).await
    };
    let server = start("127.0.0.1:0", Some(PASSWORD)).await;
    let address = server.address.to_string();

    let options = Options::new(&address).password(PASSWORD);
    assert!(!format!("{options:?}").contains(PASSWORD));
    let client = options.clone().connect().await.unwrap();
    client.write(&cpu(), Point::new(1, 1.0)).await.unwrap();
    server.stop().await;
    let server = start(&address, Some(PASSWORD)).await;
    client.write(&cpu(), Point::new(2, 1.0)).await.unwrap();

    let refusal = async |options: Options| {
        let started = Instant::now();
        let error = options.connect().await.unwrap_err();
        assert!(!shown(&error).contains("horse"), "{error:?}");
        // Each wrong password is answered after a second, so it was only tried once.
        assert!(started.elapsed() < Duration::from_millis(1_900));
        match error {
            Error::Refused { code, .. } => code,
            error => panic!("{error}"),
        }
    };
    assert_eq!(refusal(Options::new(&address)).await, "NOAUTH");
    let wrong = Options::new(&address).password("staple-horse-battery");
    assert_eq!(refusal(wrong).await, "WRONGPASS");

    let named = Options::new(&address).user("default").password(PASSWORD);
    named.connect().await.unwrap();
    let other = Options::new(&address).user("ann").password(PASSWORD);
    assert_eq!(refusal(other).await, "WRONGPASS");

    // A client that expects a password should know that there is none.
    server.stop().await;
    let _server = start(&address, None).await;
    assert_eq!(refusal(options).await, "NO_PASSWORD_SET");

    for invalid in ["", "correct horse", "correct-horse\nWRITE planted 1 1"] {
        let options = Options::new(&address).password(invalid);
        let error = options.connect().await.unwrap_err();
        assert!(matches!(error, Error::Invalid(_)), "{error}");
        assert!(!shown(&error).contains("horse"), "{error:?}");
    }
}

#[tokio::test]
async fn names_of_users_cannot_be_other_commands() {
    let start = || Options::new("127.0.0.1:1").password("correct-horse-battery");
    for options in [
        start().user(""),
        start().user("ann ben"),
        start().user("ann x\nWRITE planted 1 1"),
        Options::new("127.0.0.1:1").user("ann"),
    ] {
        let error = options.connect().await.unwrap_err();
        assert!(matches!(error, Error::Invalid(_)), "{error}");
    }
}

/// Starts a server for one connection, which answers what comes at its start in this way, and then everything else.
async fn answers_with(hello: &'static str, others: &'static str) -> Options {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        // A client that tried again would wait for this forever.
        let _listener = listener;
        let (reader, mut writer) = stream.into_split();
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let answer = match line.as_str() {
                "PING" => "PONG",
                "HELLO 1" => hello,
                _ => others,
            };
            let sent = writer.write_all(format!("{answer}\n").as_bytes()).await;
            if sent.is_err() {
                return;
            }
        }
    });
    Options::new(address)
}

#[tokio::test]
async fn the_server_says_what_it_can_do() {
    let directory = tempdir().unwrap();
    let server = Server::start(directory.path()).await;
    let client = Client::connect(server.address.to_string()).await.unwrap();
    let hello = client.hello().await.unwrap().unwrap();
    assert_eq!(hello.version, env!("CARGO_PKG_VERSION"));
    assert!(hello.has(Feature::Retention));
}

#[tokio::test]
async fn what_an_older_server_lacks_is_named() {
    const UNKNOWN: &str = "ERR UNKNOWN_COMMAND unknown command";
    const HELLO: &str =
        "HELLO server=nova version=0.2.0 protocol=1 protocols=1-1 features=batch,query";
    let options = answers_with(HELLO, UNKNOWN).await;
    let client = options.connect().await.unwrap();
    let error = client.retention().await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "this needs a server with retention; this one has version 0.2.0"
    );
    assert!(!error.is_uncertain());
    // The server says that it knows this, so its answer is passed on.
    let selector = "cpu".parse().unwrap();
    let query = client.query(&selector, 0..=1, Operation::Points).await;
    assert!(matches!(query, Err(Error::Refused { code, .. }) if code == "UNKNOWN_COMMAND"));

    // A server from before HELLO works, but can't say what it lacks.
    let client = answers_with(UNKNOWN, UNKNOWN)
        .await
        .connect()
        .await
        .unwrap();
    assert_eq!(client.hello().await.unwrap(), None);
    let error = client.retention().await.unwrap_err();
    assert!(matches!(error, Error::Refused { code, .. } if code == "UNKNOWN_COMMAND"));

    // The server may be able to do more than it says.
    let client = answers_with(HELLO, "RETENTION forever 0").await;
    client.connect().await.unwrap().retention().await.unwrap();
}

/// Trying again would not help, so the reason arrives at once.
#[tokio::test]
async fn a_server_that_no_longer_speaks_this_version_says_so() {
    let answer = "ERR PROTOCOL_VERSION this server speaks versions 2 to 3";
    let options = answers_with(answer, "OK").await;
    let error = options.connect().await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "PROTOCOL_VERSION: this server speaks versions 2 to 3"
    );
}

/// Something else than Nova can listen at the address, and send back what it receives.
#[tokio::test]
async fn an_answer_with_the_password_is_not_shown() {
    for greeting in ["", "ERR UNKNOWN_COMMAND "] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let options = Options::new(listener.local_addr().unwrap().to_string())
            .password("correct-horse-battery")
            .retries(0);
        let server = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut received = [0; 100];
            let length = stream.read(&mut received).await.unwrap();
            stream.write_all(greeting.as_bytes()).await.unwrap();
            stream.write_all(&received[..length]).await.unwrap();
        };
        let (client, ()) = tokio::join!(options.connect(), server);
        let error = client.unwrap_err();
        assert!(matches!(error, Error::Connect { .. }), "{error}");
        assert!(!shown(&error).contains("horse"), "{error:?}");
    }
}

/// Something else can listen at the address, and may never say anything.
#[tokio::test]
async fn other_servers_are_recognized() {
    for greeting in [Some("HTTP/1.1 400 Bad Request\r\n"), None] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let options = Options::new(listener.local_addr().unwrap().to_string())
            .connect_timeout(Duration::from_millis(100))
            .retries(0);
        let server = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            if let Some(greeting) = greeting {
                stream.write_all(greeting.as_bytes()).await.unwrap();
            }
            stream
        };
        let (client, _stream) = tokio::join!(options.connect(), server);
        let error = client.unwrap_err();
        assert!(matches!(error, Error::Connect { .. }), "{error}");
    }
}

#[tokio::test]
async fn a_write_without_an_answer_is_only_repeated_if_asked_for() {
    let directory = tempdir().unwrap();
    let server = Server::start(directory.path()).await;
    let (network, address) = Network::start(server.address).await;
    let client = Client::connect(&address).await.unwrap();

    network.fail_after(0, Fault::Cut);
    let error = client.write(&cpu(), Point::new(1, 1.0)).await.unwrap_err();
    assert!(matches!(error, Error::Lost(_)), "{error}");
    assert!(error.is_uncertain());
    // In this case, it was stored.
    network.fail_after(0, Fault::Cut);
    assert_eq!(client.range(&cpu(), ALL).await.unwrap().len(), 1);
    assert!(network.has_failed(), "the read was repeated");

    let repeating = Options::new(&address)
        .repeat_writes(true)
        .connect()
        .await
        .unwrap();
    network.fail_after(0, Fault::Cut);
    repeating.write(&cpu(), Point::new(2, 2.0)).await.unwrap();
    assert!(network.has_failed());
    assert_eq!(client.range(&cpu(), ALL).await.unwrap().len(), 2);

    // Changes of rules are never repeated.
    network.fail_after(0, Fault::Cut);
    let selector = "cpu".parse().unwrap();
    let error = repeating.remove_retention(&selector).await.unwrap_err();
    assert!(matches!(error, Error::Lost(_)), "{error}");
}

/// The server only says so if it didn't read the request, so this is harmless.
#[tokio::test]
async fn a_write_that_came_too_late_for_its_connection_is_sent_again() {
    let directory = tempdir().unwrap();
    let server = Server::start(directory.path()).await;
    let (network, address) = Network::start(server.address).await;
    let client = Client::connect(&address).await.unwrap();

    network.fail_after(0, Fault::Evict);
    client.write(&cpu(), Point::new(1, 1.0)).await.unwrap();
    assert!(network.has_failed());

    let client = Options::new(&address).retries(0).connect().await.unwrap();
    network.fail_after(0, Fault::Evict);
    let error = client.write(&cpu(), Point::new(1, 1.0)).await.unwrap_err();
    assert!(!error.is_uncertain(), "{error}");
}

/// If the first attempt may have been stored, a second one that can't be sent changes nothing about that.
#[tokio::test]
async fn a_failed_repetition_does_not_hide_that_a_write_may_be_stored() {
    let directory = tempdir().unwrap();
    let server = Server::start(directory.path()).await;
    let (network, address) = Network::start(server.address).await;
    let options = Options::new(&address).repeat_writes(true);
    let client = options.connect().await.unwrap();

    network.fail_after(0, Fault::Break);
    let error = client.write(&cpu(), Point::new(1, 1.0)).await.unwrap_err();
    assert!(matches!(error, Error::Lost(_)), "{error}");
    assert_eq!(server.engine.status().points, 1);
    // Nothing was sent this time.
    let error = client.write(&cpu(), Point::new(2, 1.0)).await.unwrap_err();
    assert!(matches!(error, Error::Connect { .. }), "{error}");
}

#[tokio::test]
async fn an_interrupted_large_write_goes_on_where_it_stopped() {
    let directory = tempdir().unwrap();
    let server = Server::start(directory.path()).await;
    let (network, address) = Network::start(server.address).await;
    let options = Options::new(&address)
        .repeat_writes(true)
        .max_request_bytes(200);
    let client = options.connect().await.unwrap();
    let points = points(2_000);
    let answers = || network.answers.swap(0, Ordering::SeqCst);

    write_points(&client, &"first0".parse().unwrap(), &points)
        .await
        .unwrap();
    let requests = answers();
    for interruption in [0, 1, 30, 100] {
        network.fail_after(interruption, Fault::Cut);
        let series = format!("cpu{interruption:03}").parse().unwrap();
        write_points(&client, &series, &points).await.unwrap();
        assert_eq!(
            answers(),
            requests,
            "only what had no answer was sent again"
        );
        assert!(network.has_failed(), "{interruption} of {requests}");
        assert_eq!(client.range(&series, ALL).await.unwrap(), points);
        answers();
    }
}

#[tokio::test]
async fn a_slow_server_does_not_mix_up_answers() {
    let directory = tempdir().unwrap();
    let server = Server::start(directory.path()).await;
    let (network, address) = Network::start(server.address).await;
    let limit = Duration::from_secs(1);
    let options = Options::new(&address)
        .max_connections(1)
        .answer_timeout(limit);
    let client = options.connect().await.unwrap();

    for is_read in [false, true] {
        network.fail_after(0, Fault::Hold);
        let started = Instant::now();
        let error = if is_read {
            client.range(&cpu(), ALL).await.unwrap_err()
        } else {
            client.write(&cpu(), Point::new(1, 1.0)).await.unwrap_err()
        };
        assert!(matches!(error, Error::Timeout), "{error}");
        assert!(error.is_uncertain());
        assert!(started.elapsed() >= limit);
        // This would get the answer to the request before, if the connection was still in use.
        assert_eq!(client.range(&cpu(), ALL).await.unwrap().len(), 1);
    }

    // The same if the caller doesn't want to wait any longer. It gives up once the answer is held, which can take
    // longer than writing the point on a busy machine, and the fault would otherwise hold the next answer instead.
    network.fail_after(0, Fault::Hold);
    let series = cpu();
    let write = client.write(&series, Point::new(2, 1.0));
    tokio::select! {
        result = write => panic!("the answer was held, but it came: {result:?}"),
        () = eventually(|| network.has_failed()) => {}
    }
    assert_eq!(client.range(&cpu(), ALL).await.unwrap().len(), 2);
}

/// Programs that measure a server have to notice every interruption.
#[tokio::test]
async fn does_not_connect_again_if_that_is_not_wanted() {
    let directory = tempdir().unwrap();
    let server = Server::start(directory.path()).await;
    let (network, address) = Network::start(server.address).await;
    let options = Options::new(&address).reconnect(false).repeat_writes(true);
    let check_lost = async |client: &Client| {
        for _ in 0..2 {
            let error = client.ping().await.unwrap_err();
            assert!(matches!(error, Error::Connect { .. }), "{error}");
            assert!(shown(&error).contains("a connection was lost"), "{error:?}");
        }
    };

    for fault in [Fault::Cut, Fault::Evict] {
        let client = options.clone().connect().await.unwrap();
        client.write(&cpu(), Point::new(1, 1.0)).await.unwrap();
        network.fail_after(0, fault);
        let error = client.range(&cpu(), ALL).await.unwrap_err();
        assert_eq!(error.is_uncertain(), matches!(fault, Fault::Cut));
        check_lost(&client).await;
    }

    // Nobody waits for the answer any more.
    let client = options.connect().await.unwrap();
    network.fail_after(0, Fault::Hold);
    let range = cpu();
    let request = client.range(&range, ALL);
    assert!(timeout(Duration::from_millis(50), request).await.is_err());
    check_lost(&client).await;

    // The server closes the connection while nobody uses it.
    let options = Options::new(server.address.to_string()).reconnect(false);
    let client = options.connect().await.unwrap();
    server.stop().await;
    sleep(Duration::from_millis(100)).await;
    check_lost(&client).await;
}

#[tokio::test]
async fn requests_wait_for_a_connection() {
    let directory = tempdir().unwrap();
    let server = Server::start(directory.path()).await;
    let (network, address) = Network::start(server.address).await;
    let client = Options::new(&address)
        .max_connections(3)
        .connect()
        .await
        .unwrap();

    let mut tasks = JoinSet::new();
    for task in 0..50 {
        let client = client.clone();
        tasks.spawn(async move {
            let series = format!("task{task}").parse().unwrap();
            for point in points(10) {
                client.write(&series, point).await.unwrap();
            }
            assert_eq!(client.range(&series, ALL).await.unwrap(), points(10));
        });
    }
    tasks.join_all().await;
    assert_eq!(network.most_connections.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn a_full_pool_refuses_requests_after_a_while() {
    let directory = tempdir().unwrap();
    let server = Server::start(directory.path()).await;
    let (network, address) = Network::start(server.address).await;
    let options = Options::new(&address)
        .max_connections(0)
        .pool_timeout(Duration::from_millis(100));
    let client = options.connect().await.unwrap();

    network.fail_after(0, Fault::Hold);
    let series = cpu();
    let held = client.write(&series, Point::new(1, 1.0));
    tokio::pin!(held);
    assert!(timeout(Duration::from_millis(50), &mut held).await.is_err());
    let error = client.ping().await.unwrap_err();
    assert!(matches!(error, Error::Busy), "{error}");
    assert!(!error.is_uncertain());
}

#[tokio::test]
async fn clients_share_a_server_that_has_no_place_left() {
    let directory = tempdir().unwrap();
    let limits = ServerLimits {
        max_connections: 1,
        client_idle_timeout: Duration::from_secs(1),
        ..ServerLimits::default()
    };
    let server = Server::start_at("127.0.0.1:0", directory.path(), limits).await;
    let options = Options::new(server.address.to_string());
    let first = options.clone().connect().await.unwrap();

    let error = options.clone().retries(0).connect().await.unwrap_err();
    assert!(matches!(error, Error::Connect { .. }), "{error}");
    let source = std::error::Error::source(&error).unwrap().to_string();
    assert!(source.contains("TOO_MANY_CONNECTIONS"), "{source}");

    // Once the other connection was idle for long enough, the server closes it.
    let second = options.retries(5).connect().await.unwrap();
    second.write(&cpu(), Point::new(1, 1.0)).await.unwrap();
    sleep(limits.client_idle_timeout).await;
    first.write(&cpu(), Point::new(2, 1.0)).await.unwrap();
}

/// A write that got no connection wasn't sent, so it can be repeated without a doubt.
#[tokio::test]
async fn a_write_that_a_full_server_refused_is_not_uncertain() {
    let directory = tempdir().unwrap();
    let limits = ServerLimits {
        max_connections: 1,
        client_idle_timeout: Duration::from_secs(1),
        ..ServerLimits::default()
    };
    let server = Server::start_at("127.0.0.1:0", directory.path(), limits).await;
    let options = Options::new(server.address.to_string());
    let first = options.clone().retries(0).connect().await.unwrap();
    sleep(limits.client_idle_timeout).await;
    let second = options.retries(5).connect().await.unwrap();
    second.write(&cpu(), Point::new(1, 1.0)).await.unwrap();

    // The server closed its connection for the second client, and has no place for another one.
    let error = first.write(&cpu(), Point::new(2, 1.0)).await.unwrap_err();
    assert!(matches!(error, Error::Connect { .. }), "{error}");
    assert!(!error.is_uncertain());
    let source = std::error::Error::source(&error).unwrap().to_string();
    assert_eq!(
        source,
        "ERR TOO_MANY_CONNECTIONS maximum connection limit reached"
    );
    let points = second.range(&cpu(), ALL).await.unwrap();
    assert_eq!(points, [Point::new(1, 1.0)]);
}

#[tokio::test]
async fn refusals_are_reported() {
    let directory = tempdir().unwrap();
    let limits = ServerLimits {
        max_request_bytes: 100,
        ..ServerLimits::default()
    };
    let server = Server::start_at("127.0.0.1:0", directory.path(), limits).await;
    let options = Options::new(server.address.to_string()).repeat_writes(true);

    // The client is told a limit that the server doesn't have.
    let client = options.clone().connect().await.unwrap();
    let error = write_points(&client, &cpu(), &points(5)).await.unwrap_err();
    assert!(
        matches!(&error, Error::Refused { code, .. } if code == "REQUEST_TOO_LARGE"),
        "{error}"
    );
    // The server closes the connection after that.
    client.ping().await.unwrap();

    let client = options.max_request_bytes(100).connect().await.unwrap();
    write_points(&client, &cpu(), &points(50)).await.unwrap();
    let long = format!("cpu{{host=\"{}\"}}", "a".repeat(100))
        .parse()
        .unwrap();
    let error = client.write(&long, Point::new(1, 1.0)).await.unwrap_err();
    assert!(matches!(error, Error::TooLarge { limit: 100 }), "{error}");
    assert_eq!(client.range(&cpu(), ALL).await.unwrap(), points(50));
}

#[tokio::test]
async fn closing_waits_for_requests_and_refuses_later_ones() {
    let directory = tempdir().unwrap();
    let server = Server::start(directory.path()).await;
    let (network, address) = Network::start(server.address).await;
    let client = Client::connect(&address).await.unwrap();

    let mut tasks = JoinSet::new();
    for timestamp in 0..20 {
        let client = client.clone();
        tasks.spawn(async move { client.write(&cpu(), Point::new(timestamp, 1.0)).await });
    }
    eventually(|| server.engine.status().points > 0).await;
    let other = client.clone();
    client.close().await;
    other.close().await;
    let error = other.ping().await.unwrap_err();
    assert!(matches!(error, Error::Closed), "{error}");
    eventually(|| network.connections.load(Ordering::SeqCst) == 0).await;
    let stored = tasks
        .join_all()
        .await
        .iter()
        .filter(|write| write.is_ok())
        .count();
    assert_eq!(server.engine.status().points, stored);
}

#[tokio::test]
async fn a_writer_sends_full_batches_at_once_and_others_after_a_while() {
    let directory = tempdir().unwrap();
    let server = Server::start(directory.path()).await;
    let address = server.address.to_string();
    let status = || server.engine.status().points;

    // Without a flush, a batch that isn't full waits for the delay.
    let delay = Duration::from_millis(300);
    let client = Options::new(&address)
        .batch_delay(delay)
        .connect()
        .await
        .unwrap();
    let mut writer = client.writer();
    let started = Instant::now();
    writer.write(&cpu(), Point::new(0, 0.0)).await.unwrap();
    eventually(|| status() == 1).await;
    assert!(started.elapsed() >= delay);

    // Full batches and a flush don't wait.
    let client = Options::new(&address)
        .batch_delay(Duration::from_secs(1000))
        .connect()
        .await
        .unwrap();
    let mut writer = client.writer();
    let points = points(3_000);
    for point in &points {
        writer.write(&cpu(), point.clone()).await.unwrap();
    }
    eventually(|| status() > 2_000).await;
    writer.flush().await.unwrap();
    assert_eq!(client.range(&cpu(), ALL).await.unwrap(), points);
    writer.flush().await.unwrap();

    // What a dropped writer was given is still sent.
    writer.write(&cpu(), Point::new(-1, 0.0)).await.unwrap();
    drop(writer);
    eventually(|| status() == 3_001).await;
}

#[tokio::test]
async fn a_writer_reports_failures_until_the_next_flush() {
    let directory = tempdir().unwrap();
    let server = Server::start(directory.path()).await;
    let (network, address) = Network::start(server.address).await;
    let client = Options::new(&address)
        .batch_delay(Duration::ZERO)
        .max_request_bytes(100)
        .connect()
        .await
        .unwrap();
    let mut writer = client.writer();
    let long = "a".repeat(100).parse().unwrap();
    let error = writer.write(&long, Point::new(1, 1.0)).await.unwrap_err();
    assert!(matches!(error, Error::TooLarge { .. }), "{error}");

    network.fail_after(0, Fault::Cut);
    writer.write(&cpu(), Point::new(1, 1.0)).await.unwrap();
    let waiting = async {
        while writer.write(&cpu(), Point::new(2, 1.0)).await.is_ok() {
            sleep(Duration::from_millis(1)).await;
        }
    };
    timeout(Duration::from_secs(10), waiting).await.unwrap();
    assert!(writer.write(&cpu(), Point::new(3, 1.0)).await.is_err());
    let error = writer.flush().await.unwrap_err();
    assert!(error.is_uncertain(), "{error}");

    // After that, it works as before.
    writer.write(&cpu(), Point::new(4, 1.0)).await.unwrap();
    writer.flush().await.unwrap();
    assert_eq!(client.range(&cpu(), 3..=4).await.unwrap().len(), 1);

    client.close().await;
    writer.write(&cpu(), Point::new(5, 1.0)).await.unwrap();
    let error = writer.flush().await.unwrap_err();
    assert!(matches!(error, Error::Closed), "{error}");
}

#[test]
fn clients_can_be_used_from_any_thread() {
    fn check<T: Send + Sync + std::fmt::Debug>() {}
    check::<Client>();
    check::<nova_client::Writer>();
    check::<Error>();
}
