//! What the client does while another server takes over as the primary, against a server that answers as told.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use nova_client::{Client, Error, Options, Point, Retention, SeriesKey};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};

const READ_ONLY: &str = "ERR READ_ONLY this server is a replica; write to 10.0.0.5:7422";
const REPLACED: &str = "ERR REPLACED another server took over: the replica 10.0.0.6:7422";
const NO_MAJORITY: &str = "ERR NO_MAJORITY this server can't confirm that it is still the primary";

/// A server that answers `PING`, and every other request with what `answer` returns for its number.
struct FakeServer {
    address: String,
    connections: Arc<AtomicUsize>,
    requests: Arc<AtomicUsize>,
}

impl FakeServer {
    async fn start(answer: fn(usize) -> &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let connections = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let (opened, received) = (Arc::clone(&connections), Arc::clone(&requests));
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                opened.fetch_add(1, Ordering::SeqCst);
                let received = Arc::clone(&received);
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let text = if line == "PING" {
                            "PONG"
                        } else {
                            answer(received.fetch_add(1, Ordering::SeqCst))
                        };
                        if writer
                            .write_all(format!("{text}\n").as_bytes())
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });
        Self {
            address,
            connections,
            requests,
        }
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    async fn client(&self, repeat_writes: bool) -> Client {
        let options = Options::new(&self.address).repeat_writes(repeat_writes);
        options.connect().await.unwrap()
    }
}

fn cpu() -> SeriesKey {
    "cpu".parse().unwrap()
}

fn code(error: &Error) -> &str {
    match error {
        Error::Refused { code, .. } => code,
        _ => panic!("not refused: {error}"),
    }
}

#[tokio::test]
async fn writes_are_repeated_on_new_connections_while_another_server_takes_over() {
    let server =
        FakeServer::start(|number| *[READ_ONLY, REPLACED].get(number).unwrap_or(&"OK")).await;
    let client = server.client(false).await;
    client.write(&cpu(), Point::new(1, 1.0)).await.unwrap();
    // The first connection, and a new one after each refusal, which can lead to the new primary.
    assert_eq!((server.requests(), server.connections()), (3, 3));
}

#[tokio::test]
async fn a_write_that_got_no_majority_may_have_been_stored() {
    let server = FakeServer::start(|number| if number == 0 { NO_MAJORITY } else { "OK" }).await;
    // It is only repeated if writes may be repeated.
    let error = server
        .client(false)
        .await
        .write(&cpu(), Point::new(1, 1.0))
        .await
        .unwrap_err();
    assert_eq!(code(&error), "NO_MAJORITY");
    assert!(error.is_uncertain());
    assert!(
        error.to_string().contains("may have been stored"),
        "{error}"
    );
    assert_eq!(server.requests(), 1);

    let server = FakeServer::start(|number| if number == 0 { NO_MAJORITY } else { "OK" }).await;
    server
        .client(true)
        .await
        .write(&cpu(), Point::new(1, 1.0))
        .await
        .unwrap();
    assert_eq!(server.requests(), 2);
}

#[tokio::test]
async fn after_10_seconds_the_error_says_that_the_write_may_have_been_stored() {
    let server =
        FakeServer::start(|number| if number == 0 { NO_MAJORITY } else { READ_ONLY }).await;
    let client = server.client(true).await;
    let start = Instant::now();
    let error = client.write(&cpu(), Point::new(1, 1.0)).await.unwrap_err();
    let elapsed = start.elapsed();
    assert!(
        elapsed > Duration::from_secs(8) && elapsed < Duration::from_secs(12),
        "{elapsed:?}"
    );
    // The last answer was READ_ONLY, but the first one may have stored it.
    assert_eq!(code(&error), "NO_MAJORITY");
    assert!(error.is_uncertain());
    assert!(
        error.to_string().contains("may have been stored"),
        "{error}"
    );
    assert!(!error.to_string().contains("not stored"), "{error}");
}

#[tokio::test]
async fn other_requests_and_refusals_are_not_repeated() {
    let server = FakeServer::start(|number| {
        if number == 0 {
            READ_ONLY
        } else {
            "ERR SERIES_LIMIT too many series"
        }
    })
    .await;
    let client = server.client(true).await;
    // A change of how long points are kept is never repeated, but its connection is closed.
    let selector = "cpu".parse().unwrap();
    let error = client
        .set_retention(&selector, Retention::FOREVER)
        .await
        .unwrap_err();
    assert_eq!((code(&error), server.requests()), ("READ_ONLY", 1));
    assert!(!error.is_uncertain());
    let error = client.write(&cpu(), Point::new(1, 1.0)).await.unwrap_err();
    assert_eq!(
        (code(&error), server.requests(), server.connections()),
        ("SERIES_LIMIT", 2, 2)
    );
    // That one is kept.
    let _ = client.write(&cpu(), Point::new(1, 1.0)).await;
    assert_eq!(server.connections(), 2);

    // Without retries, nothing is repeated.
    let server = FakeServer::start(|_| READ_ONLY).await;
    let client = Options::new(&server.address)
        .retries(0)
        .connect()
        .await
        .unwrap();
    let error = client.write(&cpu(), Point::new(1, 1.0)).await.unwrap_err();
    assert_eq!((code(&error), server.requests()), ("READ_ONLY", 1));
}
