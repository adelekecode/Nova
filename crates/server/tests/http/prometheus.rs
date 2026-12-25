//! Receiving data from Prometheus, as it sends it.

use std::time::Duration;

use nova_engine::EngineOptions;
use nova_types::{MAX_LABELS, STALE_MARKER};
use tokio::time::Instant;

use super::{Answer, Client, LOGIN, PASSWORD, Server, Settings, WRONG_LOGIN};

#[path = "../../../prometheus/tests/reading/write.rs"]
mod write;
pub use write::series;
use write::{Message, Series, field, number};

const PATH: &str = "/prometheus/api/v1/write";
const HEADERS: &str = "Content-Type: application/x-protobuf\r\nContent-Encoding: snappy\r\n\
                       X-Prometheus-Remote-Write-Version: 0.1.0\r\nUser-Agent: Prometheus/3.17.0\r\n";
const WRITTEN: &str = "x-prometheus-remote-write-samples-written: ";

/// Compresses as little as possible: every element is a piece of the text.
fn compress(message: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    let mut size = message.len();
    while size >= 0x80 {
        body.push(size.to_le_bytes()[0] | 0x80);
        size >>= 7;
    }
    body.push(size.to_le_bytes()[0]);
    for piece in message.chunks(1 << 16) {
        let length = u16::try_from(piece.len() - 1).unwrap();
        body.push(61 << 2);
        body.extend(length.to_le_bytes());
        body.extend_from_slice(piece);
    }
    body
}

/// `headers` are complete lines.
fn request(headers: &str, body: &[u8]) -> Vec<u8> {
    let length = body.len();
    let head = format!(
        "POST {PATH} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {length}\r\n{headers}\r\n"
    );
    [head.as_bytes(), body].concat()
}

async fn send(client: &mut Client, message: &[u8]) -> Answer {
    client.send(request(HEADERS, &compress(message))).await;
    client.answer().await
}

/// Sends one sample on a connection that is open already, with a login, which is a complete line or nothing.
pub async fn send_one(client: &mut Client, login: &str) -> Answer {
    let body = compress(&Message(vec![series("prometheus_up", &[], vec![(1, 1.0)])]).encode());
    client
        .send(request(&format!("{HEADERS}{login}"), &body))
        .await;
    client.answer().await
}

/// Sends series on a connection that is open already, with a login, which is a complete line.
pub async fn send_as(client: &mut Client, login: &str, series: Vec<Series>) -> Answer {
    let body = compress(&Message(series).encode());
    client
        .send(request(&format!("{HEADERS}{login}"), &body))
        .await;
    client.answer().await
}

async fn receive(server: &Server, series: Vec<Series>) -> Answer {
    send(&mut server.connect().await, &Message(series).encode()).await
}

#[tokio::test]
async fn samples_are_stored_and_found() {
    let server = Server::start().await;
    let mut client = server.connect().await;
    let ended = f64::from_bits(STALE_MARKER);
    let message = Message(vec![
        series(
            "up",
            &[("job", "node"), ("empty", ""), ("instance", "a:9100")],
            vec![(2, 1.0), (1, 0.0)],
        ),
        series("up", &[("job", "db")], vec![(1, 5.0), (2, ended)]),
        series("up", &[("job", "nothing")], vec![]),
    ])
    .encode();
    // Sending all of it again changes nothing.
    for _ in 0..2 {
        let answer = send(&mut client, &message).await;
        assert_eq!((answer.status, &*answer.body), (204, ""), "{answer:?}");
        assert!(answer.head.contains(&format!("\r\n{WRITTEN}4\r\n")));
        assert!(!answer.is_last());
    }
    let found = server.query("up{} 0 9").await.json();
    let found = found["series"].as_array().unwrap();
    assert_eq!(found.len(), 2, "{found:?}");
    // Series come in the order of their keys, in which `instance` is before `job`.
    let labels = super::json!({"instance": "a:9100", "job": "node"});
    assert_eq!(found[0]["labels"], labels);
    assert_eq!(found[0]["points"], super::json!([[1, 0], [2, 1]]));
    assert_eq!(found[1]["labels"], super::json!({"job": "db"}));
    assert_eq!(found[1]["points"], super::json!([[1, 5]]));

    // Once a minute, there are only descriptions.
    let descriptions = field(3, &field(2, b"up"));
    let answer = send(&mut client, &descriptions).await;
    assert_eq!(answer.status, 204);
    assert!(answer.head.contains(&format!("\r\n{WRITTEN}0\r\n")));
    assert_eq!(send(&mut client, b"").await.status, 204);
}

/// Prometheus sends a request again after 503, and nothing else before that works. New series would hold back all others.
#[tokio::test]
async fn only_new_series_are_left_out_while_the_machine_is_short_of_memory() {
    let server = Server::start().await;
    let all = |time: i64| {
        let known = |name| series(name, &[], vec![(time, 1.0)]);
        vec![known("a"), known("new"), known("b")]
    };
    let mut known = all(1);
    known.remove(1);
    assert_eq!(receive(&server, known).await.status, 204);

    server.engine.refuse_new_series(true);
    let answer = receive(&server, all(2)).await;
    assert_eq!(answer.status, 400, "{answer:?}");
    assert!(answer.head.contains(&format!("\r\n{WRITTEN}2\r\n")));
    assert!(
        answer
            .body
            .starts_with("SERIES_REFUSED: Nova stored 2 of 3 samples."),
        "{answer:?}"
    );
    assert_eq!(server.points(), 4);

    server.engine.refuse_new_series(false);
    assert_eq!(receive(&server, all(3)).await.status, 204);
    assert_eq!(server.points(), 7);
}

/// A large request has many parts, and the samples of one series can be in several of them.
#[tokio::test]
async fn nothing_of_a_large_request_is_missing() {
    let server = Server::start().await;
    let samples = |count: i32| (0..count).map(|time| (i64::from(time), f64::from(time)));
    let mut all = vec![series("long", &[], samples(20_000).collect())];
    let names: Vec<_> = (0..2_000).map(|number| number.to_string()).collect();
    let text = "x".repeat(100);
    all.extend(
        names
            .iter()
            .map(|name| series("many", &[("n", name), ("text", &text)], vec![(1, 2.0)])),
    );
    all.push(series("last", &[], samples(3).collect()));
    let body = compress(&Message(all).encode());
    assert!(body.len() > 500_000);

    // Without its length, and in several pieces.
    let mut client = server.connect().await;
    let head = format!(
        "POST {PATH} HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n{HEADERS}\r\n"
    );
    client.send(head).await;
    for piece in [&body[..1], &body[1..3], &body[3..100_000], &body[100_000..]] {
        client.send(format!("{:x}\r\n", piece.len())).await;
        client.send(piece).await;
        client.send("\r\n").await;
    }
    client.send("0\r\n\r\n").await;
    let answer = client.answer().await;
    assert_eq!(answer.status, 204, "{answer:?}");
    assert!(answer.head.contains(&format!("\r\n{WRITTEN}22003\r\n")));
    for (query, expected) in [
        ("SUM(long)", 199_990_000),
        ("COUNT(long)", 20_000),
        ("COUNT(many)", 2_000),
        ("SUM(last)", 3),
    ] {
        let (function, name) = query.trim_end_matches(')').split_once('(').unwrap();
        let answer = server
            .query(&format!("{name} 0 99999 {function} COMBINED"))
            .await;
        let points = &answer.json()["series"][0]["points"];
        assert_eq!(points[0][1], expected, "{query} {answer:?}");
    }
}

#[tokio::test]
async fn what_cannot_be_stored_is_left_out() {
    let server = Server::start().await;
    let names: Vec<_> = (0..=MAX_LABELS)
        .map(|number| format!("l{number}"))
        .collect();
    let labels: Vec<_> = names.iter().map(|name| (name.as_str(), "1")).collect();
    let mut with_others = series("cpu", &[], vec![(3, 3.0)]).encode();
    with_others.extend(field(4, &number(1, 5)));
    let message = [
        Message(vec![
            series("cpu", &[], vec![(1, 1.0)]),
            series("http requests\n", &[], vec![(1, 1.0), (2, 1.0)]),
            series("pods", &labels, vec![(1, 1.0)]),
            series("cpu", &[], vec![(2, 2.0)]),
        ])
        .encode(),
        field(1, &with_others),
    ]
    .concat();
    let answer = send(&mut server.connect().await, &message).await;
    assert_eq!(answer.status, 400);
    assert!(answer.head.contains(&format!("\r\n{WRITTEN}3\r\n")));
    assert!(answer.head.contains("content-type: text/plain"));
    let text = &answer.body;
    assert!(
        text.starts_with("SERIES_REFUSED: Nova stored 3 of 6 samples. Refused: "),
        "{text}"
    );
    for part in [
        "1 sample in 1 series, such as pods",
        r#"2 samples in 1 series, such as "http requests\n""#,
        "1 histogram in 1 series, such as cpu",
        "docs/PROMETHEUS.md",
    ] {
        assert!(text.contains(part), "{text}");
    }
    assert_eq!(text.lines().count(), 1);
    assert_eq!(server.points(), 3);
}

#[tokio::test]
async fn known_series_go_on_at_the_limit() {
    let mut engine = EngineOptions::default();
    engine.limits.series.series = 2;
    let server = Server::start_with(Settings {
        engine,
        ..Settings::default()
    })
    .await;
    let one = |name, time| series(name, &[], vec![(time, 1.0)]);
    let first = receive(&server, vec![one("a", 1), one("b", 1)]).await;
    assert_eq!(first.status, 204);
    let all = vec![
        one("no name", 1),
        one("c", 1),
        series("a", &[], (2..1_500).map(|time| (time, 1.0)).collect()),
        one("d", 1),
        one("b", 2),
    ];
    let answer = receive(&server, all).await;
    assert_eq!(answer.status, 400);
    let text = &answer.body;
    assert!(text.contains("stored 1499 of 1502 samples"), "{text}");
    assert!(
        text.contains(
            "2 samples in 2 series, such as c (the database has too many series already)"
        )
    );
    assert_eq!(server.points(), 1_501);
}

/// Prometheus repeats a request only after a status from 500, and drops the data after any other.
#[tokio::test]
async fn each_mistake_has_its_status() {
    let settings = Settings {
        max_body_bytes: Some(1_000),
        ..Settings::default()
    };
    let server = Server::start_with(settings).await;
    let good = compress(&Message(vec![series("cpu", &[], vec![(1, 1.0)])]).encode());
    let many = |count| {
        let samples = (0..count).map(|time| (time, 1.0)).collect();
        compress(&Message(vec![series("cpu", &[], samples)]).encode())
    };
    let kind = "Content-Type: application/x-protobuf\r\n";
    let snappy = "Content-Encoding: snappy\r\n";
    let second = format!(
        "Content-Type: application/x-protobuf;proto=io.prometheus.write.v2.Request\r\n{snappy}"
    );
    let other = format!("Content-Type: application/x-protobuf; proto=\"a.B\"\r\n{snappy}");
    let json = format!("Content-Type: application/json\r\n{snappy}");
    let gzip = format!("{kind}Content-Encoding: gzip\r\n");
    let mut half = Message(vec![series("cpu", &[], vec![(1, 1.0)])]).encode();
    half.extend(field(1, b"\xff"));
    let long = [&good[..], &[0; 100]].concat();
    for (headers, body, status, text) in [
        (
            &*second,
            &*good,
            415,
            "INVALID_ARGUMENT: Nova doesn't support remote write 2.0 yet. Remove protobuf_message",
        ),
        (&other, &good, 415, "prometheus.WriteRequest"),
        (&json, &good, 415, "remote_write"),
        (snappy, &good, 415, "remote_write"),
        (kind, &good, 415, "Snappy"),
        (&gzip, &good, 415, "Snappy"),
        (
            HEADERS,
            &many(100),
            413,
            "REQUEST_TOO_LARGE: request exceeds maximum of 1000 bytes",
        ),
        (HEADERS, b"\xff\xff\xff\xff\x0f", 413, "REQUEST_TOO_LARGE"),
        (HEADERS, b"\xff\xff\xff\xff\xff\x0f", 400, "Snappy"),
        (HEADERS, b"", 400, "malformed"),
        (HEADERS, b"\xff", 400, "malformed"),
        (HEADERS, b"\xe7\x07\x00", 400, "too short"),
        (HEADERS, &long, 400, "longer"),
        (HEADERS, &good[..good.len() - 1], 400, "Snappy"),
        (HEADERS, &compress(&half), 400, "malformed"),
    ] {
        let mut client = server.connect().await;
        client.send(request(headers, body)).await;
        let answer = client.answer().await;
        assert_eq!(answer.status, status, "{headers} {body:?} {answer:?}");
        assert!(answer.body.contains(text), "{text}: {answer:?}");
        assert_eq!(answer.head.contains("\r\naccept: "), status == 415);
        assert!(!answer.head.contains(WRITTEN));
        assert_eq!(server.points(), 0);
    }

    let mut client = server.connect().await;
    let answer = client.get(PATH, "").await;
    assert_eq!(answer.status, 405);
    assert!(answer.head.contains("allow: post") && answer.body.starts_with("UNKNOWN_COMMAND: "));
    let with_kind = "Content-Type: application/x-protobuf; Proto=\"prometheus.WriteRequest\"\r\n";
    client
        .send(request(&format!("{with_kind}{snappy}"), &good))
        .await;
    assert_eq!(client.answer().await.status, 204);
    assert_eq!(server.points(), 1);
}

/// A body without a length can't be longer than one that expands to the announced size.
#[tokio::test]
async fn a_body_that_is_too_long_is_not_read_to_its_end() {
    let server = Server::start().await;
    let mut client = server.connect().await;
    let head = format!(
        "POST {PATH} HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n{HEADERS}\r\n"
    );
    client.send(head).await;
    let body = [&[100][..], &[0; 999]].concat();
    client.send([b"3e8\r\n", &body[..], b"\r\n"].concat()).await;
    let answer = client.answer().await;
    assert_eq!(answer.status, 400, "{answer:?}");
    assert!(answer.body.contains("longer"), "{answer:?}");
    assert!(answer.is_last());
}

#[tokio::test]
async fn the_password_is_needed_here_too() {
    let settings = Settings {
        password: Some(PASSWORD),
        ..Settings::default()
    };
    let server = Server::start_with(settings).await;
    let body = compress(&Message(vec![series("cpu", &[], vec![(1, 1.0)])]).encode());
    for (login, status) in [("", 401), (WRONG_LOGIN, 401), (LOGIN, 204)] {
        let mut client = server.connect().await;
        client
            .send(request(&format!("{HEADERS}{login}"), &body))
            .await;
        let answer = client.answer().await;
        assert_eq!(answer.status, status, "{answer:?}");
        assert_eq!(server.points(), u64::from(status == 204));
    }
}

/// With other statuses, Prometheus would drop what it sends, until there is space again.
#[tokio::test]
async fn a_full_disk_is_a_reason_to_wait() {
    let mut engine = EngineOptions::default();
    engine.disk.min_free_bytes = Some(u64::MAX / 4);
    let server = Server::start_with(Settings {
        engine,
        ..Settings::default()
    })
    .await;
    let started = Instant::now();
    let answer = receive(&server, vec![series("cpu", &[], vec![(1, 1.0)])]).await;
    assert_eq!(answer.status, 503, "{answer:?}");
    assert!(answer.body.starts_with("DISK_FULL: "), "{answer:?}");
    assert!(answer.head.contains("\r\nretry-after: 5\r\n"));
    assert!(started.elapsed() < Duration::from_secs(10));
}
