//! Writing and querying over HTTP, as clients see it.
#![cfg(feature = "http")]

#[path = "http/prometheus.rs"]
mod prometheus;

use std::{fmt::Write as _, net::SocketAddr, sync::Arc, time::Duration};

use nova_engine::{Description, Durability, Engine, EngineOptions, RollupFunctions};
use nova_server::{
    Access, Addresses, HttpAddress, Monitor, Password, Right, ServerLimits, Users, describe_user,
    serve,
};
use nova_types::SeriesKey;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::JoinHandle,
    time::{Instant, sleep, timeout},
};

const PATIENCE: Duration = Duration::from_secs(20);
const PASSWORD: &str = "correct-horse-battery";
/// `default` and the password, as `Authorization: Basic` has them.
const LOGIN: &str = "Authorization: Basic ZGVmYXVsdDpjb3JyZWN0LWhvcnNlLWJhdHRlcnk=\r\n";
const WRONG_LOGIN: &str = "Authorization: Basic ZGVmYXVsdDp3cm9uZw==\r\n";

struct Server {
    address: SocketAddr,
    nova_address: SocketAddr,
    engine: Arc<Engine>,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
    _directory: TempDir,
}

#[derive(Default)]
struct Settings {
    password: Option<&'static str>,
    /// Others who can log in. Nobody needs to if there is neither this nor a password.
    users: Option<Users>,
    allow_any_host: bool,
    max_body_bytes: Option<usize>,
    limits: ServerLimits,
    engine: EngineOptions,
}

impl Server {
    async fn start() -> Self {
        Self::start_with(Settings::default()).await
    }

    async fn start_with(settings: Settings) -> Self {
        let directory = tempdir().unwrap();
        let mut options = settings.engine;
        options.durability = Durability::Fast;
        let engine = Arc::new(Engine::open_with_options(directory.path(), options).unwrap());
        let nova = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (address, nova_address) = (listener.local_addr().unwrap(), nova.local_addr().unwrap());
        let shared = Arc::clone(&engine);
        let password = settings.password;
        let password = password.map(|password| Password::new(password.to_owned()).unwrap());
        let (stop, stopped) = oneshot::channel();
        let http = HttpAddress {
            listener,
            certificate: None,
            max_body_bytes: settings.max_body_bytes.unwrap_or(4 * 1024 * 1024),
            allow_any_host: settings.allow_any_host,
        };
        let task = tokio::spawn(async move {
            let monitor = Arc::new(Monitor::default());
            let until = async {
                let _ = stopped.await;
                Ok(())
            };
            let users = settings
                .users
                .unwrap_or_else(|| Users::new(password.as_ref()));
            let addresses = Addresses {
                plain: Some(nova),
                http: Some(http),
                ..Addresses::default()
            };
            serve(
                addresses,
                shared,
                settings.limits,
                Access::new(&users).unwrap(),
                monitor,
                until,
            )
            .await
            .unwrap();
        });
        Self {
            address,
            nova_address,
            engine,
            stop: Some(stop),
            task,
            _directory: directory,
        }
    }

    async fn connect(&self) -> Client {
        Client {
            stream: TcpStream::connect(self.address).await.unwrap(),
            rest: Vec::new(),
        }
    }

    async fn write(&self, body: &str) -> Answer {
        self.connect().await.post("/v1/write", "", body).await
    }

    async fn query(&self, text: &str) -> Answer {
        self.connect().await.post("/v1/query", "", text).await
    }

    fn points(&self) -> u64 {
        self.engine.status().points as u64
    }
}

struct Client {
    stream: TcpStream,
    rest: Vec<u8>,
}

#[derive(Debug)]
struct Answer {
    status: u16,
    head: String,
    body: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|error| panic!("{error}: {self:?}"))
    }

    fn code(&self) -> String {
        self.json()["error"]["code"].as_str().unwrap().to_owned()
    }

    fn is_last(&self) -> bool {
        self.head.contains("connection: close")
    }
}

impl Client {
    async fn send(&mut self, bytes: impl AsRef<[u8]>) {
        let written = self.stream.write_all(bytes.as_ref());
        timeout(PATIENCE, written)
            .await
            .expect("room for a request")
            .unwrap();
    }

    /// Reads the next answer.
    async fn answer(&mut self) -> Answer {
        timeout(PATIENCE, self.read(true))
            .await
            .expect("an answer in time")
    }

    async fn read(&mut self, has_body: bool) -> Answer {
        let end = loop {
            if let Some(end) = self.rest.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                break end + 4;
            }
            self.more().await;
        };
        let head: Vec<_> = self.rest.drain(..end).collect();
        let head = String::from_utf8(head).unwrap().to_lowercase();
        let length = head
            .split("\r\n")
            .find_map(|line| line.strip_prefix("content-length: "));
        let length = length.map_or(0, |length| length.parse().unwrap());
        let length = if has_body { length } else { 0 };
        while self.rest.len() < length {
            self.more().await;
        }
        let body: Vec<_> = self.rest.drain(..length).collect();
        Answer {
            status: head.split(' ').nth(1).unwrap().parse().unwrap(),
            head,
            body: String::from_utf8(body).unwrap(),
        }
    }

    async fn more(&mut self) {
        let read = self.stream.read_buf(&mut self.rest);
        let read = timeout(PATIENCE, read)
            .await
            .expect("more of an answer in time")
            .unwrap();
        assert!(
            read > 0,
            "the connection ended after {:?}",
            String::from_utf8_lossy(&self.rest)
        );
    }

    /// `headers` are complete lines.
    async fn request(&mut self, method: &str, path: &str, headers: &str, body: &str) -> Answer {
        self.send(request(method, path, headers, body)).await;
        self.answer().await
    }

    async fn post(&mut self, path: &str, headers: &str, body: &str) -> Answer {
        self.request("POST", path, headers, body).await
    }

    async fn get(&mut self, path: &str, headers: &str) -> Answer {
        self.send(format!(
            "GET {path} HTTP/1.1\r\nHost: localhost\r\n{headers}\r\n"
        ))
        .await;
        self.answer().await
    }

    /// Waits until the server closes the connection, and returns how long that took.
    async fn closed(&mut self) -> Duration {
        let started = Instant::now();
        let mut rest = Vec::new();
        // It can end with an error if the server didn't read everything.
        let _ = timeout(PATIENCE, self.stream.read_to_end(&mut rest))
            .await
            .expect("an end in time");
        started.elapsed()
    }
}

fn request(method: &str, path: &str, headers: &str, body: &str) -> String {
    let length = body.len();
    format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {length}\r\n{headers}\r\n{body}"
    )
}

#[tokio::test]
async fn writes_points_and_finds_them() {
    let server = Server::start().await;
    let mut client = server.connect().await;
    let body = "\ncpu{host=\"b\"} 1000 0.30000000000000004\r\ncpu{host=\"a\"} 5 1\ncpu{host=\"a\"} 5 -2e300\n\n\
                cpu{host=\"a\"} 7 NaN\n";
    let answer = client.post("/v1/write", "", body).await;
    assert_eq!((answer.status, answer.json()), (200, json!({"points": 3})));
    assert!(answer.head.contains("content-type: application/json\r\n"));
    assert!(answer.head.contains("cache-control: no-store\r\n"));

    // On the same connection, and in all ways to ask.
    let expected = json!({"series": [
        {"metric": "cpu", "labels": {"host": "a"}, "points": [[5, -2e300], [7, "NaN"]]},
        {"metric": "cpu", "labels": {"host": "b"}, "points": [[1000, 0.300_000_000_000_000_04]]},
    ]});
    assert_eq!(
        client.post("/v1/query", "", "cpu 0 2000\n").await.json(),
        expected
    );
    assert_eq!(
        client.get("/v1/query?q=cpu+0%202000", "").await.json(),
        expected
    );
    let found = client
        .post("/v1/query", "", "cpu{host=\"b\"} 0 now COUNT EVERY 1m")
        .await;
    assert_eq!(found.json()["series"][0]["points"], json!([[0, 1]]));
    assert_eq!(
        client.post("/v1/query", "", "mem -1h now").await.json(),
        json!({"series": []})
    );

    // Other clients see the same.
    let mut nova = TcpStream::connect(server.nova_address).await.unwrap();
    nova.write_all(b"RANGE cpu{host=\"b\"} 0 2000\n")
        .await
        .unwrap();
    let mut answer = [0; 64];
    let read = timeout(PATIENCE, nova.read(&mut answer));
    let read = read.await.expect("an answer in time").unwrap();
    assert_eq!(&answer[..read], b"POINTS 1 1000 0.30000000000000004\n");
}

/// Only Nova writes the destination of a rule from `TS.CREATERULE`, also over HTTP.
#[tokio::test]
async fn writes_to_the_destination_of_a_rule_are_refused() {
    let server = Server::start().await;
    let (source, destination): (SeriesKey, SeriesKey) =
        ("cpu".parse().unwrap(), "cpu_min".parse().unwrap());
    let engine = &server.engine;
    for key in [&source, &destination] {
        engine
            .create_series(key.clone(), Description::default())
            .unwrap();
    }
    engine
        .create_rule(&source, &destination, RollupFunctions::MIN, 60_000)
        .unwrap();
    let answer = server.write("cpu_min 5000 1\n").await;
    assert_eq!(
        (answer.status, answer.code()),
        (422, "ROLLUP_OUTPUT".to_owned()),
        "{answer:?}"
    );
    assert_eq!(server.write("cpu 5000 1\n").await.status, 200);
    let found = server.query("cpu_min 0 10000").await;
    assert_eq!(found.json(), json!({"series": []}));
}

#[tokio::test]
async fn a_body_can_be_larger_than_a_record() {
    let server = Server::start().await;
    let lines: Vec<_> = (0..30_000)
        .map(|number| format!("metric{{host=\"web-{}\"}} {number} {number}", number % 300))
        .collect();
    let mut client = server.connect().await;
    let body = lines.join("\n");
    assert_eq!(
        client.post("/v1/write", "", &body).await.json(),
        json!({"points": 30_000})
    );
    assert_eq!(server.points(), 30_000);
    let found = client
        .post("/v1/query", "", "metric 0 30000 SUM COMBINED")
        .await;
    assert_eq!(
        found.json()["series"][0]["points"],
        json!([[0, 449_985_000]])
    );

    // In chunks, and answers that are larger than one piece.
    let mut chunks =
        "POST /v1/write HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n"
            .to_owned();
    for part in body.as_bytes().chunks(50_000) {
        let part = std::str::from_utf8(part).unwrap();
        write!(chunks, "{:x}\r\n{part}\r\n", part.len()).unwrap();
    }
    client.send(chunks + "0\r\n\r\n").await;
    assert_eq!(client.answer().await.json(), json!({"points": 30_000}));
    assert_eq!(server.points(), 30_000);
    let all = client.post("/v1/query", "", "metric 0 30000").await;
    assert!(all.body.len() > 300_000);
    let series = all.json()["series"].as_array().unwrap().len();
    assert_eq!(series, 300);
}

#[tokio::test]
async fn nothing_of_a_malformed_body_is_stored() {
    let server = Server::start().await;
    let mut client = server.connect().await;
    for (body, code, line) in [
        ("cpu 1 2\ncpu 2", "WRONG_ARITY", json!(2)),
        ("cpu 1 2\n\ncpu now 2", "INVALID_NUMBER", json!(3)),
        (
            "cpu 1 2\ncpu{__name__=\"a\"} 2 2",
            "INVALID_LABELS",
            json!(2),
        ),
        ("cpu 1 2\na/b 1 2", "INVALID_METRIC", json!(2)),
        ("\n{}", "INVALID_ARGUMENT", json!(2)),
        (
            "[{\"metric\": \"cpu\", \"points\": [[1, 2]]},\n{\"metric\": \"a/b\", \"points\": []}]",
            "INVALID_METRIC",
            json!(2),
        ),
    ] {
        let answer = client.post("/v1/write", "", body).await;
        assert_eq!((answer.status, &*answer.code()), (400, code), "{body}");
        assert_eq!(answer.json()["error"]["line"], line, "{body}");
    }
    client
        .send(
            b"POST /v1/write HTTP/1.1\r\nHost: localhost\r\nContent-Length: 8\r\n\r\ncpu 1 \xff\n",
        )
        .await;
    assert_eq!(client.answer().await.code(), "INVALID_TEXT");
    assert_eq!(server.engine.status().series, 0);
    // A body that ends early isn't carried out either, however complete it looks.
    let mut client = server.connect().await;
    client
        .send("POST /v1/write HTTP/1.1\r\nHost: localhost\r\nContent-Length: 100\r\n\r\ncpu 1 2\n")
        .await;
    client.stream.shutdown().await.unwrap();
    client.closed().await;
    assert_eq!(server.engine.status().series, 0);
}

#[tokio::test]
async fn the_result_of_a_query_can_be_written_again() {
    let (from, to) = (Server::start().await, Server::start().await);
    from.write("cpu{host=\"a\\\"ü\"} 1 0.1\ncpu{host=\"b\"} 2 NaN\nmem 3 -inf\ncpu 4 1e300")
        .await;
    for query in ["cpu 0 9", "mem 0 9"] {
        let answer = from.query(query).await;
        let answer_to_write = to.write(&answer.json()["series"].to_string()).await;
        assert_eq!(answer_to_write.status, 200, "{answer_to_write:?}");
        assert_eq!(to.query(query).await.json(), answer.json());
    }
    assert_eq!(to.points(), 4);
}

#[tokio::test]
async fn malformed_queries_are_refused() {
    let server = Server::start().await;
    let mut client = server.connect().await;
    for (text, code) in [
        ("", "WRONG_ARITY"),
        ("cpu 0 1\nmem 0 1", "INVALID_ARGUMENT"),
        ("cpu 2 1", "INVALID_RANGE"),
        ("cpu 0 1 MEDIAN", "INVALID_OPERATION"),
        ("cpu{a=~\"(\"} 0 1", "INVALID_REGEX"),
        ("cpu 0 1 LAST 0", "INVALID_LAST"),
        // A name of a label that isn't plain is written in quotes.
        ("cpu{!my-host} 0 1", "INVALID_MATCHER"),
    ] {
        let answer = client.post("/v1/query", "", text).await;
        assert_eq!((answer.status, &*answer.code()), (400, code), "{text}");
    }
    let quoted = client
        .get("/v1/query?q=cpu%7B!%22my-host%22%7D+0+1", "")
        .await;
    assert_eq!((quoted.status, quoted.json()), (200, json!({"series": []})));
    for path in [
        "/v1/query",
        "/v1/query?q=cpu+0+1&step=5",
        "/v1/query?q=%",
        "/v1/query?Q=cpu",
    ] {
        let answer = client.get(path, "").await;
        assert_eq!(
            (answer.status, &*answer.code()),
            (400, "INVALID_ARGUMENT"),
            "{path}"
        );
    }
    let answer = client.post("/v1/write?precision=s", "", "cpu 1 2").await;
    assert_eq!((answer.status, &*answer.code()), (400, "INVALID_ARGUMENT"));
    assert_eq!(server.points(), 0);
}

#[tokio::test]
async fn paths_and_methods_are_checked() {
    let server = Server::start().await;
    let mut client = server.connect().await;
    let answer = client.get("/v1/write", "").await;
    assert_eq!((answer.status, &*answer.code()), (405, "UNKNOWN_COMMAND"));
    assert!(answer.head.contains("\r\nallow: post\r\n"), "{answer:?}");
    for path in ["/", "/v1", "/v1/write/", "/v1/Write"] {
        let answer = client.post(path, "", "cpu 1 2").await;
        assert_eq!(
            (answer.status, &*answer.code()),
            (404, "UNKNOWN_COMMAND"),
            "{path}"
        );
    }
    // Under /prometheus/api/, errors are as Prometheus writes them.
    let answer = client.post("/prometheus/api/v1/read", "", "cpu 1 2").await;
    let body = answer.json();
    assert_eq!(
        (answer.status, &body["errorType"]),
        (404, &json!("not_found"))
    );
    let text = body["error"].as_str().unwrap();
    assert!(text.starts_with("UNKNOWN_COMMAND "), "{text}");
    for path in ["/health", "/ready"] {
        let answer = client.get(path, "").await;
        assert_eq!(answer.status, 200, "{path}");
        client
            .send(format!("HEAD {path} HTTP/1.1\r\nHost: localhost\r\n\r\n"))
            .await;
        assert_eq!(client.read(false).await.status, 200);
        assert_eq!(client.post(path, "", "").await.status, 405);
    }
    assert_eq!(server.points(), 0);
}

#[tokio::test]
async fn everything_needs_the_password() {
    let settings = Settings {
        password: Some(PASSWORD),
        ..Settings::default()
    };
    let server = Server::start_with(settings).await;
    for (method, path) in [
        ("POST", "/v1/write"),
        ("GET", "/v1/write"),
        ("POST", "/v1/query"),
        ("GET", "/v1/query?q=cpu+0+1"),
        ("DELETE", "/anything"),
    ] {
        let mut client = server.connect().await;
        let answer = client.request(method, path, "", "cpu 1 2").await;
        assert_eq!(
            (answer.status, &*answer.code()),
            (401, "NOAUTH"),
            "{method} {path}"
        );
        assert!(
            answer
                .head
                .contains("\r\nwww-authenticate: basic realm=\"nova\"")
        );
        let answer = client.request(method, path, WRONG_LOGIN, "cpu 1 2").await;
        assert_eq!(
            (answer.status, &*answer.code()),
            (401, "WRONGPASS"),
            "{method} {path}"
        );
    }
    let mut client = server.connect().await;
    assert_eq!(client.get("/health", "").await.status, 200);
    assert_eq!(client.get("/ready", "").await.status, 200);
    assert_eq!(server.engine.status().series, 0);

    let answer = client.post("/v1/write", LOGIN, "cpu 1 2").await;
    assert_eq!(answer.status, 200, "{answer:?}");
    // Each request needs it, also after one that had it.
    assert_eq!(client.post("/v1/write", "", "cpu 2 2").await.status, 401);
    // The header can't be anything else.
    for header in ["Bearer abc", "Basic", "Basic !", "Basic YWJj"] {
        let header = format!("Authorization: {header}\r\n");
        assert_eq!(
            client.post("/v1/write", &header, "cpu 2 2").await.code(),
            "NOAUTH"
        );
    }
    assert_eq!(client.post("/v1/query", LOGIN, "cpu 0 5").await.status, 200);
    assert_eq!(server.points(), 1);
}

#[tokio::test]
async fn users_can_only_do_what_they_have_the_right_to() {
    let directory = tempdir().unwrap();
    let file = directory.path().join("users.toml");
    let mut logins = Vec::new();
    let mut entries = String::new();
    for (name, right) in [
        ("reader", Right::Read),
        ("writer", Right::Write),
        ("admin", Right::Admin),
    ] {
        let password = format!("the-password-of-{name}");
        logins.push(format!(
            "Authorization: Basic {}\r\n",
            base64(&format!("{name}:{password}"))
        ));
        entries += &describe_user(name, &[right], &Password::new(password).unwrap()).unwrap();
    }
    std::fs::write(&file, entries).unwrap();
    let settings = Settings {
        users: Some(Users::default().with_file(&file).unwrap()),
        ..Settings::default()
    };
    let server = Server::start_with(settings).await;
    let [reader, writer, admin] = &logins[..] else {
        unreachable!()
    };
    // On the same connection, so that nobody gets the rights of whoever sent the last request.
    let mut client = server.connect().await;
    for _ in 0..2 {
        for (path, login, status) in [
            ("/v1/write", writer, 200),
            ("/v1/write", reader, 403),
            ("/v1/write", admin, 403),
            ("/v1/query", reader, 200),
            ("/v1/query", writer, 403),
            ("/v1/query", admin, 403),
        ] {
            let body = if path == "/v1/write" {
                "cpu 1 2"
            } else {
                "cpu 0 5"
            };
            let answer = client.post(path, login, body).await;
            assert_eq!(answer.status, status, "{path}: {answer:?}");
            if status == 403 {
                assert_eq!(answer.code(), "NOPERM");
            }
        }
        for (login, status) in [(writer, 204), (reader, 403), (admin, 403)] {
            let answer = prometheus::send_one(&mut client, login).await;
            assert_eq!(answer.status, status, "Prometheus: {answer:?}");
            // Prometheus gets plain text.
            if status == 403 {
                assert!(answer.body.starts_with("NOPERM: "), "{answer:?}");
            }
        }
        // There is no `default`.
        assert_eq!(client.post("/v1/query", "", "cpu 0 5").await.status, 401);
    }
    assert_eq!(server.points(), 2);
}

/// A connection over HTTP counts for the user of its last request that was allowed, with those of the other protocols.
#[tokio::test]
async fn a_user_with_as_many_connections_as_it_may_is_refused() {
    let directory = tempdir().unwrap();
    let file = directory.path().join("users.toml");
    let password = "the-password-of-team";
    let entry = describe_user(
        "team",
        &[Right::Read],
        &Password::new(password.to_owned()).unwrap(),
    );
    std::fs::write(&file, entry.unwrap() + "max_connections = 1\n").unwrap();
    let settings = Settings {
        users: Some(Users::default().with_file(&file).unwrap()),
        ..Settings::default()
    };
    let server = Server::start_with(settings).await;
    let login = format!(
        "Authorization: Basic {}\r\n",
        base64(&format!("team:{password}"))
    );
    let mut first = server.connect().await;
    for _ in 0..2 {
        assert_eq!(first.post("/v1/query", &login, "cpu 0 5").await.status, 200);
    }
    let mut second = server.connect().await;
    let answer = second.post("/v1/query", &login, "cpu 0 5").await;
    assert_eq!(
        (answer.status, answer.code()),
        (503, "USER_CONNECTION_LIMIT".to_owned())
    );
    let mut native = TcpStream::connect(server.nova_address).await.unwrap();
    native
        .write_all(format!("AUTH team {password}\n").as_bytes())
        .await
        .unwrap();
    let mut line = vec![0; 25];
    native.read_exact(&mut line).await.unwrap();
    assert_eq!(line, b"ERR USER_CONNECTION_LIMIT");
    drop(native);

    // Once the first connection ends, the place is free.
    drop(first);
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let answer = server
            .connect()
            .await
            .post("/v1/query", &login, "cpu 0 5")
            .await;
        if answer.status == 200 {
            break;
        }
        assert_eq!(answer.code(), "USER_CONNECTION_LIMIT");
        assert!(Instant::now() < until, "the place is freed");
        sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn guessing_passwords_is_slow_but_not_for_others() {
    let settings = Settings {
        password: Some(PASSWORD),
        ..Settings::default()
    };
    let server = Server::start_with(settings).await;
    let mut known = server.connect().await;
    assert_eq!(known.post("/v1/write", LOGIN, "cpu 1 2").await.status, 200);
    // The connection ends after three.
    let mut client = server.connect().await;
    for attempt in 1..=3 {
        let answer = client.post("/v1/write", WRONG_LOGIN, "cpu 2 2").await;
        assert_eq!(answer.status, 401);
        assert_eq!(answer.is_last(), attempt == 3);
    }
    client.closed().await;

    // Uses up the attempts of the address, with a different password each time.
    let mut guesses = Vec::new();
    for number in 0..40 {
        let mut client = server.connect().await;
        let login = format!(
            "Authorization: Basic {}\r\n",
            base64(&format!("default:{number}"))
        );
        client
            .send(request("POST", "/v1/write", &login, "cpu 2 2"))
            .await;
        guesses.push(client);
    }
    sleep(Duration::from_millis(300)).await;
    let started = Instant::now();
    assert_eq!(known.post("/v1/write", LOGIN, "cpu 3 2").await.status, 200);
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "{:?}",
        started.elapsed()
    );
    let mut is_limited = false;
    for client in &mut guesses[30..] {
        let answer = client.answer().await;
        if answer.status == 429 {
            assert!(answer.head.contains("\r\nretry-after: ") && answer.is_last());
            is_limited = true;
        }
    }
    assert!(is_limited);
    assert_eq!(server.points(), 2);
}

fn base64(text: &str) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut result = String::new();
    for part in text.as_bytes().chunks(3) {
        let bits = part
            .iter()
            .fold(0_u32, |bits, &byte| bits << 8 | u32::from(byte))
            << (8 * (3 - part.len()));
        for place in 0..4 {
            if place <= part.len() {
                result.push(char::from(
                    LETTERS[(bits >> (18 - 6 * place) & 63) as usize],
                ));
            } else {
                result.push('=');
            }
        }
    }
    result
}

#[tokio::test]
async fn web_pages_are_refused() {
    let server = Server::start().await;
    let refused = |answer: Answer| {
        assert_eq!((answer.status, &*answer.code()), (403, "FORBIDDEN_ORIGIN"));
        assert!(!answer.head.contains("access-control"));
    };
    let mut client = server.connect().await;
    for origin in ["https://example.com", "null", "http://127.0.0.1"] {
        let origin = format!("Origin: {origin}\r\n");
        refused(client.post("/v1/write", &origin, "cpu 1 2").await);
        refused(client.get("/v1/query?q=cpu+0+1", &origin).await);
        refused(client.get("/health", &origin).await);
    }
    // A page can let its own name stand for this machine.
    let ask = |target: &str, host: &str| format!("GET {target} HTTP/1.1\r\n{host}\r\n");
    for (target, host) in [
        ("/v1/query?q=cpu+0+1", "Host: example.com:7424\r\n"),
        (
            "/v1/query?q=cpu+0+1",
            "Host: localhost\r\nHost: example.com\r\n",
        ),
        (
            "http://example.com/v1/query?q=cpu+0+1",
            "Host: localhost\r\n",
        ),
    ] {
        client.send(ask(target, host)).await;
        refused(client.answer().await);
    }
    assert_eq!(server.engine.status().series, 0);

    let settings = Settings {
        allow_any_host: true,
        ..Settings::default()
    };
    let open = Server::start_with(settings).await;
    let mut client = open.connect().await;
    client
        .send(ask("/v1/query?q=cpu+0+1", "Host: nova:7424\r\n"))
        .await;
    assert_eq!(client.answer().await.status, 200);
    refused(
        client
            .post("/v1/write", "Origin: http://nova\r\n", "cpu 1 2")
            .await,
    );
}

#[tokio::test]
async fn too_much_is_refused() {
    let limits = ServerLimits {
        max_request_bytes: 100,
        ..ServerLimits::default()
    };
    let settings = Settings {
        max_body_bytes: Some(2000),
        limits,
        ..Settings::default()
    };
    let server = Server::start_with(settings).await;
    let large = "cpu 1 2\n".repeat(251);
    let answer = server.write(&large).await;
    assert_eq!((answer.status, &*answer.code()), (413, "REQUEST_TOO_LARGE"));
    // Without its length, it is only noticed later.
    let mut client = server.connect().await;
    let head = "POST /v1/write HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n";
    client
        .send(format!("{head}{:x}\r\n{large}\r\n0\r\n\r\n", large.len()))
        .await;
    assert_eq!(client.answer().await.status, 413);
    assert_eq!(server.points(), 0);
    assert_eq!(server.write(&large[..2000]).await.status, 200);

    let long = format!("cpu{{a=\"{}\"}} 0 1", "x".repeat(100));
    assert_eq!(server.query(&long).await.status, 413);
    let mut client = server.connect().await;
    let path = format!("/v1/query?q=cpu+0+1{}", "+".repeat(200));
    assert_eq!(
        client.get(&path, "").await.status,
        200,
        "spaces at the end don't count"
    );

    // Headers, for which `hyper` answers by itself.
    let mut client = server.connect().await;
    let header = format!("X-Long: {}\r\n", "x".repeat(20_000));
    client
        .send(format!(
            "GET /health HTTP/1.1\r\nHost: localhost\r\n{header}\r\n"
        ))
        .await;
    assert_eq!(client.answer().await.status, 431);

    let mut client = server.connect().await;
    let answer = client
        .post("/v1/write", "Content-Encoding: gzip\r\n", "x")
        .await;
    assert_eq!((answer.status, &*answer.code()), (415, "INVALID_ARGUMENT"));
}

#[tokio::test]
async fn a_body_is_only_asked_for_if_it_is_wanted() {
    let settings = Settings {
        password: Some(PASSWORD),
        ..Settings::default()
    };
    let server = Server::start_with(settings).await;
    let head = |login: &str| {
        format!(
            "POST /v1/write HTTP/1.1\r\nHost: a\r\nExpect: 100-continue\r\nContent-Length: 8\r\n{login}\r\n"
        )
    };
    let mut client = server.connect().await;
    client.send(head("")).await;
    let answer = client.answer().await;
    assert_eq!(answer.status, 401);
    assert!(answer.is_last());
    let mut client = server.connect().await;
    client.send(head(LOGIN)).await;
    assert_eq!(client.read(false).await.status, 100);
    client.send("cpu 1 2\n").await;
    assert_eq!(client.answer().await.status, 200);
}

#[tokio::test]
async fn points_of_known_series_are_stored_at_the_limit() {
    let mut engine = EngineOptions::default();
    engine.limits.series.series = 2;
    let server = Server::start_with(Settings {
        engine,
        ..Settings::default()
    })
    .await;
    assert_eq!(server.write("a 1 1\nb 1 1").await.status, 200);
    let answer = server.write("c 1 1\na 2 2\nd 1 1\nb 2 2\nb 3 3").await;
    assert_eq!((answer.status, &*answer.code()), (422, "SERIES_LIMIT"));
    assert_eq!(answer.json()["points"], 3);
    let c: SeriesKey = "c".parse().unwrap();
    assert!(!server.engine.has_series(&c));
    assert_eq!(server.points(), 5);
}

#[tokio::test]
async fn points_of_known_series_are_stored_while_the_machine_is_short_of_memory() {
    let server = Server::start().await;
    assert_eq!(server.write("a 1 1\nb 1 1").await.status, 200);
    server.engine.refuse_new_series(true);
    let all = "c 1 1\na 2 2\nd 1 1\nb 2 2\nb 3 3";
    let answer = server.write(all).await;
    assert_eq!((answer.status, &*answer.code()), (503, "MEMORY_SHORT"));
    assert!(answer.head.contains("\r\nretry-after: 5\r\n"), "{answer:?}");
    assert_eq!(answer.json()["points"], 3);
    assert_eq!(server.points(), 5);

    server.engine.refuse_new_series(false);
    assert_eq!(server.write(all).await.status, 200);
    assert_eq!(server.points(), 7);
}

#[tokio::test]
async fn a_query_that_needs_too_much_is_not_worth_repeating() {
    let mut limits = ServerLimits::default();
    limits.query.max_result_points = 2;
    let server = Server::start_with(Settings {
        limits,
        ..Settings::default()
    })
    .await;
    server.write("a 1 1\na 2 1\na 3 1").await;
    let answer = server.query("a 0 9").await;
    assert_eq!((answer.status, &*answer.code()), (422, "RESULT_LIMIT"));
    assert!(!answer.head.contains("retry-after"));
}

#[tokio::test]
async fn idle_connections_make_room() {
    let limits = ServerLimits {
        max_connections: 2,
        client_idle_timeout: Duration::from_millis(50),
        ..ServerLimits::default()
    };
    let server = Server::start_with(Settings {
        limits,
        ..Settings::default()
    })
    .await;
    let mut idle = server.connect().await;
    assert_eq!(idle.get("/health", "").await.status, 200);
    // A request that has begun isn't idle.
    let mut busy = server.connect().await;
    busy.send("POST /v1/write HTTP/1.1\r\nHost: localhost\r\nContent-Length: 8\r\n\r\ncpu")
        .await;
    sleep(Duration::from_millis(200)).await;
    let mut third = server.connect().await;
    third
        .send("GET /health HTTP/1.1\r\nHost: localhost\r\nX: ")
        .await;
    idle.closed().await;
    sleep(Duration::from_millis(200)).await;
    let mut fourth = server.connect().await;
    let answer = fourth.answer().await;
    assert_eq!(
        (answer.status, &*answer.code()),
        (503, "TOO_MANY_CONNECTIONS")
    );
    assert!(answer.head.contains("retry-after"));
    busy.send(" 1 2\n").await;
    assert_eq!(busy.answer().await.status, 200);
}

/// Bodies take memory as they arrive, and those that hold it while others wait give it up after a while.
#[tokio::test]
async fn slow_bodies_hold_up_others_only_for_a_while() {
    let limits = ServerLimits {
        // A third of it is for bodies.
        max_waiting_bytes: 9 * 1024 * 1024,
        client_idle_timeout: Duration::from_secs(1),
        ..ServerLimits::default()
    };
    let server = Server::start_with(Settings {
        limits,
        ..Settings::default()
    })
    .await;
    let head = |length: usize| {
        format!("POST /v1/write HTTP/1.1\r\nHost: localhost\r\nContent-Length: {length}\r\n\r\n")
    };
    // Many say that they have much, and send little.
    let mut slow = Vec::new();
    for _ in 0..10 {
        let mut client = server.connect().await;
        client.send(head(1 << 20) + "cpu").await;
        slow.push(client);
    }
    sleep(Duration::from_millis(200)).await;
    assert_eq!(server.write("cpu 1 1\n").await.status, 200);
    drop(slow);
    sleep(Duration::from_millis(200)).await;

    // These have sent nearly all, and hold two thirds of the memory for bodies.
    let body = "cpu 1 1\n".repeat(1 << 17);
    let mut holding = Vec::new();
    for _ in 0..2 {
        let mut client = server.connect().await;
        client
            .send(head(body.len()) + &body[..body.len() - 1])
            .await;
        holding.push(client);
    }
    sleep(Duration::from_millis(200)).await;
    // This needs more than is left.
    let large = "cpu 2 2\n".repeat(3 << 16);
    assert_eq!(server.write(&large).await.status, 200);
    // One or both give it up, as they began at nearly the same time.
    let mut refused = 0;
    for mut client in holding {
        if let Ok(answer) = timeout(Duration::from_secs(1), client.read(true)).await {
            assert_eq!((answer.status, &*answer.code()), (503, "MEMORY_LIMIT"));
            refused += 1;
        }
    }
    assert!(refused >= 1);
}

#[tokio::test]
async fn requests_can_be_sent_ahead() {
    let server = Server::start().await;
    let mut client = server.connect().await;
    let mut all = String::new();
    for time in 0..50 {
        all += &request("POST", "/v1/write", "", &format!("cpu {time} 1"));
    }
    all += &request("POST", "/v1/query", "", "cpu 0 100 COUNT");
    client.send(all).await;
    for _ in 0..50 {
        assert_eq!(client.answer().await.json(), json!({"points": 1}));
    }
    let found = client.answer().await;
    assert_eq!(found.json()["series"][0]["points"][0][1], 50);
}

#[tokio::test]
async fn unclear_lengths_are_refused() {
    let server = Server::start().await;
    for headers in [
        "Content-Length: 7\r\nContent-Length: 8\r\n",
        "Transfer-Encoding: chunked\r\nTransfer-Encoding: identity\r\n",
        "Content-Length: -1\r\n",
    ] {
        let mut client = server.connect().await;
        client
            .send(format!(
                "POST /v1/write HTTP/1.1\r\nHost: localhost\r\n{headers}\r\ncpu 1 2\n"
            ))
            .await;
        assert_eq!(client.answer().await.status, 400, "{headers}");
        client.closed().await;
    }
    // With both, the length doesn't count, and nothing after the request may be taken for another one.
    let mut client = server.connect().await;
    client
        .send(
            "POST /v1/write HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\nTransfer-Encoding: chunked\r\n\r\n\
             zz\r\n",
        )
        .await;
    assert_eq!(client.answer().await.status, 400);
    client.closed().await;
    assert_eq!(server.points(), 0);
}

#[tokio::test]
async fn a_stopping_server_finishes_its_requests() {
    let mut server = Server::start().await;
    let mut idle = server.connect().await;
    assert_eq!(idle.get("/health", "").await.status, 200);
    let mut busy = server.connect().await;
    busy.send("POST /v1/write HTTP/1.1\r\nHost: localhost\r\nContent-Length: 8\r\n\r\ncpu")
        .await;
    sleep(Duration::from_millis(100)).await;
    server.stop.take().unwrap().send(()).unwrap();
    assert!(idle.closed().await < Duration::from_secs(2));
    busy.send(" 1 2\n").await;
    let answer = busy.answer().await;
    assert_eq!(answer.status, 200);
    assert!(answer.is_last());
    timeout(PATIENCE, &mut server.task)
        .await
        .expect("an end in time")
        .unwrap();
    assert_eq!(server.points(), 1);
}

/// Returns the status, what Prometheus calls the error, and the text.
fn prometheus_error(answer: &Answer) -> (u16, String, String) {
    let body = answer.json();
    assert_eq!(body["status"], "error");
    let text = |name: &str| body[name].as_str().unwrap().to_owned();
    (answer.status, text("errorType"), text("error"))
}

#[tokio::test]
async fn grafana_gets_answers_like_those_of_prometheus() {
    let server = Server::start().await;
    let mut client = server.connect().await;
    let query = "/prometheus/api/v1/query";
    let answer = client.get(&format!("{query}?query=1%2B1&time=4"), "").await;
    assert_eq!(answer.status, 200, "{answer:?}");
    let expected = json!({"resultType": "scalar", "result": [4, "2"]});
    assert_eq!(answer.json()["data"], expected);

    server
        .write("cpu{host=\"a\"} 1000 1\ncpu{host=\"b\"} 2000 3")
        .await;
    let form = "Content-Type: application/x-www-form-urlencoded\r\n";
    let body = "query=sum%28cpu%29&start=1&end=2&step=1";
    let answer = client.post("/prometheus/api/v1/query_range", form, body);
    let expected = json!({"resultType": "matrix", "result": [
        {"metric": {}, "values": [[1, "1"], [2, "4"]]}
    ]});
    assert_eq!(answer.await.json()["data"], expected);
    // What is in the form comes before the address.
    let address = format!("{query}?query=x&time=2");
    let answer = client.post(&address, form, "query=cpu%3E1").await;
    let expected = json!([{"metric": {"__name__": "cpu", "host": "b"}, "value": [2, "3"]}]);
    assert_eq!(answer.json()["data"]["result"], expected);
    let answer = client.get("/prometheus/api/v1/label/host/values", "").await;
    assert_eq!(answer.json()["data"], json!(["a", "b"]));
}

#[tokio::test]
async fn errors_below_prometheus_look_like_its_own() {
    let settings = Settings {
        password: Some(PASSWORD),
        limits: ServerLimits {
            max_request_bytes: 100,
            ..ServerLimits::default()
        },
        ..Settings::default()
    };
    let server = Server::start_with(settings).await;
    let mut client = server.connect().await;
    let query = "/prometheus/api/v1/query";
    for (method, path, headers, body, expected) in [
        ("GET", query, "", "", (401, "bad_data", "NOAUTH ")),
        ("GET", "/prometheus/x", "", "", (401, "bad_data", "NOAUTH ")),
        (
            "GET",
            "/prometheus/x",
            LOGIN,
            "",
            (404, "not_found", "UNKNOWN_COMMAND "),
        ),
        (
            "GET",
            "/prometheus",
            LOGIN,
            "",
            (404, "not_found", "UNKNOWN_COMMAND "),
        ),
        (
            "DELETE",
            query,
            LOGIN,
            "",
            (405, "bad_data", "UNKNOWN_COMMAND "),
        ),
        (
            "POST",
            query,
            LOGIN,
            "query=%",
            (400, "bad_data", "INVALID_ARGUMENT "),
        ),
        (
            "POST",
            query,
            LOGIN,
            "query=topk%281,x%29",
            (400, "bad_data", "at 1:1: "),
        ),
        (
            "POST",
            query,
            LOGIN,
            &"x".repeat(301),
            (400, "bad_data", "REQUEST_TOO_LARGE "),
        ),
    ] {
        let answer = client.request(method, path, headers, body).await;
        let (status, kind, text) = prometheus_error(&answer);
        assert_eq!((status, &*kind), (expected.0, expected.1), "{text}");
        assert!(text.starts_with(expected.2), "{method} {path}: {text}");
        if answer.is_last() {
            client = server.connect().await;
        }
    }
    // Only this area does that.
    let answer = client.get("/prometheusx", LOGIN).await;
    assert_eq!((answer.status, &*answer.code()), (404, "UNKNOWN_COMMAND"));
    let headers = format!("{LOGIN}Origin: http://a.b\r\n");
    let answer = client.get(&format!("{query}?query=1"), &headers).await;
    assert_eq!(prometheus_error(&answer).0, 403);
}

/// A user with `metrics` writes and reads only those, and is refused what is about all series.
#[tokio::test]
async fn a_user_with_metrics_only_reaches_those() {
    let directory = tempdir().unwrap();
    let file = directory.path().join("users.toml");
    let entry = |name: &str, rights: &[Right]| {
        let password = Password::new(format!("the-password-of-{name}")).unwrap();
        describe_user(name, rights, &password).unwrap()
    };
    let text = entry("team", &[Right::Read, Right::Write])
        + "metrics = [\"team_*\"]\n"
        + &entry("admin", &[Right::Read, Right::Write, Right::Admin]);
    std::fs::write(&file, text).unwrap();
    let settings = Settings {
        users: Some(Users::default().with_file(&file).unwrap()),
        ..Settings::default()
    };
    let server = Server::start_with(settings).await;
    let login = |name: &str| {
        let pair = format!("{name}:the-password-of-{name}");
        format!("Authorization: Basic {}\r\n", base64(&pair))
    };
    let (team, admin) = (login("team"), login("admin"));
    let mut client = server.connect().await;
    let written = "other_cpu{secret=\"s\"} 1000 2\nteam_cpu{a=\"b\"} 1000 2\n";
    let written = client.post("/v1/write", &admin, written).await;
    assert_eq!(written.status, 200, "{written:?}");

    // A batch with another's metric is refused whole, with only the name that was sent.
    let refused = "team_cpu{a=\"b\"} 3 4\nother_cpu 3 4\n";
    let answer = client.post("/v1/write", &team, refused).await;
    assert_eq!(answer.code(), "NOPERM", "{answer:?}");
    let expected = "your user may not use the metric other_cpu";
    assert!(answer.body.contains(expected), "{answer:?}");
    let answer = client
        .post("/v1/write", &team, "team_cpu{a=\"b\"} 5 6\n")
        .await;
    assert_eq!(answer.status, 200, "{answer:?}");
    let answer = client.post("/v1/query", &team, "team_cpu 0 9999").await;
    assert_eq!(answer.status, 200, "{answer:?}");
    assert!(
        !answer.body.contains("\"3\"") && answer.body.contains("team_cpu"),
        "{answer:?}"
    );
    for query in ["other_cpu 0 9999", "missing 0 9999"] {
        let answer = client.post("/v1/query", &team, query).await;
        assert_eq!(answer.code(), "NOPERM", "{answer:?}");
    }

    // PromQL finds only the series of the user's metrics, as if there were no others.
    let prometheus = [
        ("query?query=team_cpu&time=2", "team_cpu"),
        ("query?query=count(%7Ba%3D%22b%22%7D)&time=2", "\"1\""),
        ("query?query=other_cpu&time=2", "\"result\":[]"),
        ("labels", "\"a\""),
        ("label/__name__/values", "\"team_cpu\""),
        ("series?match%5B%5D=%7Ba%3D%22b%22%7D", "team_cpu"),
    ];
    for (path, expected) in prometheus {
        let path = format!("/prometheus/api/v1/{path}");
        let answer = client.get(&path, &team).await;
        assert_eq!(answer.status, 200, "{path}: {answer:?}");
        assert!(answer.body.contains(expected), "{path}: {answer:?}");
        for hidden in ["other_cpu\"", "secret"] {
            assert!(!answer.body.contains(hidden), "{path}: {answer:?}");
        }
    }
    let answer = client.get("/prometheus/api/v1/labels", &admin).await;
    assert!(answer.body.contains("secret"), "{answer:?}");
}

/// Starts a server with the user `team`, which may only use the metrics `team_*`, and `admin`. Returns the headers
/// with which they log in.
async fn start_with_team() -> (Server, String, String, TempDir) {
    let directory = tempdir().unwrap();
    let file = directory.path().join("users.toml");
    let entry = |name: &str, rights: &[Right]| {
        let password = Password::new(format!("the-password-of-{name}")).unwrap();
        describe_user(name, rights, &password).unwrap()
    };
    let text = entry("team", &[Right::Read, Right::Write])
        + "metrics = [\"team_*\"]\n"
        + &entry("admin", &[Right::Read, Right::Write, Right::Admin]);
    std::fs::write(&file, text).unwrap();
    let settings = Settings {
        users: Some(Users::default().with_file(&file).unwrap()),
        ..Settings::default()
    };
    let server = Server::start_with(settings).await;
    let login = |name: &str| {
        let pair = format!("{name}:the-password-of-{name}");
        format!("Authorization: Basic {}\r\n", base64(&pair))
    };
    (server, login("team"), login("admin"), directory)
}

/// A name outside the metrics of a user is in no answer to it, nor in a header or an error, whatever it asks.
#[tokio::test]
async fn names_outside_a_users_metrics_are_in_no_answer() {
    const HIDDEN: [&str; 2] = ["zq_unique_metric", "zq_unique_value"];
    let (server, team, admin, _directory) = start_with_team().await;
    let mut client = server.connect().await;
    let written = "zq_unique_metric{a=\"b\",zq_unique_label=\"zq_unique_value\"} 1000 2\n\
                   team_cpu{a=\"b\"} 1000 2\nother{a=\"zq_unique_value\"} 1000 2\n";
    let answer = client.post("/v1/write", &admin, written).await;
    assert_eq!(answer.status, 200, "{answer:?}");

    let posts = [
        ("/v1/write", "team_cpu{a=\"b\"} 2000 3\n"),
        ("/v1/write", "other_cpu 2000 3\n"),
        ("/v1/write", "not a line"),
        ("/v1/query", "team_cpu 0 9999"),
        ("/v1/query", "team_missing 0 9999"),
        ("/v1/query", "other_cpu 0 9999"),
        ("/v1/query", "nonsense"),
        ("/prometheus/api/v1/query", "query=%7Ba%3D%22b%22%7D&time=2"),
        (
            "/prometheus/api/v1/series",
            "match%5B%5D=%7Ba%3D~%22.%2B%22%7D",
        ),
        ("/prometheus/api/v1/labels", ""),
    ];
    let encoded = |text: &str| {
        text.replace('{', "%7B")
            .replace('}', "%7D")
            .replace('"', "%22")
    };
    let queries = [
        "team_cpu",
        "{a=\"b\"}",
        "{a=~\".+\"}",
        "{__name__=~\".+\"}",
        "count by (__name__, zq_unique_label) ({a=~\".*\"})",
        "{a=\"zq_unique_value\"}",
        "nonsense(",
    ];
    let mut gets: Vec<String> = Vec::new();
    for query in queries {
        let query = encoded(query).replace('+', "%2B").replace(' ', "%20");
        gets.push(format!("/prometheus/api/v1/query?query={query}&time=2"));
        gets.push(format!(
            "/prometheus/api/v1/query_range?query={query}&start=0&end=2&step=1"
        ));
        gets.push(format!("/prometheus/api/v1/series?match[]={query}").replace("[]", "%5B%5D"));
        gets.push(format!("/prometheus/api/v1/labels?match%5B%5D={query}"));
    }
    for listed in ["__name__", "a", "zq_unique_label"] {
        gets.push(format!("/prometheus/api/v1/label/{listed}/values"));
    }
    for path in [
        "/prometheus/api/v1/labels",
        "/prometheus/api/v1/status/buildinfo",
        "/prometheus/api/v1/metadata",
        "/prometheus/api/v1/rules",
        "/prometheus/api/v1/nothing",
        "/health",
        "/ready",
        "/nothing",
    ] {
        gets.push(path.to_owned());
    }
    let mut answers = Vec::new();
    for (path, body) in posts {
        let answer = client.post(path, &team, body).await;
        answers.push((format!("POST {path} {body}"), answer));
        client = server.connect().await;
    }
    for path in &gets {
        let answer = client.get(path, &team).await;
        answers.push((format!("GET {path}"), answer));
        client = server.connect().await;
    }
    for series in [
        prometheus::series("team_up", &[("a", "b")], vec![(1, 1.0)]),
        prometheus::series("other_up", &[("a", "b")], vec![(1, 1.0)]),
    ] {
        let answer = prometheus::send_as(&mut client, &team, vec![series]).await;
        answers.push(("remote write".to_owned(), answer));
        client = server.connect().await;
    }
    for (asked, answer) in &answers {
        for hidden in HIDDEN {
            let whole = format!("{}{}", answer.head, answer.body);
            assert!(!whole.contains(hidden), "{asked}: {answer:?}");
        }
    }
    // The admin, who may use every metric, finds them, so that the test isn't empty.
    let answer = client.get("/prometheus/api/v1/labels", &admin).await;
    assert!(answer.body.contains("zq_unique_label"), "{answer:?}");
}

/// The values of a series that `TS.CREATERULE` calculates from another metric can't be read by a user whose metrics
/// its name fits, in any way, and lists without names leave it out.
#[tokio::test]
async fn a_series_calculated_from_another_metric_is_read_in_no_way() {
    const SECRET: &str = "4242";
    let (server, team, _, _directory) = start_with_team().await;
    let mut redis = open(&server, "admin", true).await;
    for command in [
        "TS.ADD team_cpu 1000 1 LABELS a b",
        "TS.CREATE other_cpu LABELS a b",
        "TS.CREATE team_copy LABELS a b",
        "TS.CREATERULE other_cpu team_copy AGGREGATION max 1000",
        "TS.ADD other_cpu 1000 4242",
        "TS.ADD other_cpu 2500 1",
    ] {
        let answer = ask(&mut redis, command, true).await;
        assert!(!answer.starts_with('-'), "{command}: {answer}");
    }
    // The admin reads it, so that the test isn't empty.
    let answer = ask(&mut redis, "TS.GET team_copy", true).await;
    assert!(answer.contains(SECRET), "{answer}");

    let mut redis = open(&server, "team", true).await;
    let mut nova = open(&server, "team", false).await;
    let mut answers = Vec::new();
    for command in [
        "TS.GET team_copy",
        "TS.RANGE team_copy - +",
        "TS.INFO team_copy",
        "TS.INFO other_cpu",
    ] {
        let answer = ask(&mut redis, command, true).await;
        assert!(answer.starts_with("-NOPERM "), "{command}: {answer}");
        answers.push((command, answer, true));
    }
    for command in ["RANGE team_copy 0 9999", "QUERY team_copy 0 9999"] {
        let answer = ask(&mut nova, command, false).await;
        assert!(answer.starts_with("ERR NOPERM "), "{command}: {answer}");
        answers.push((command, answer, true));
    }
    // Without the name, the user's own series are there, and this one isn't.
    for command in ["TS.MGET FILTER a=b", "TS.MRANGE - + FILTER a=b"] {
        let answer = ask(&mut redis, command, true).await;
        assert!(answer.contains("team_cpu"), "{command}: {answer}");
        answers.push((command, answer, false));
    }
    let answer = ask(&mut redis, "TS.INFO team_cpu", true).await;
    assert!(answer.starts_with("*16\r\n"), "{answer}");
    answers.push(("TS.INFO team_cpu", answer, false));
    for command in [
        "LIST METRICS",
        "LIST LABELS",
        "LIST VALUES a",
        "TOP METRICS",
        "TOP VALUES a",
    ] {
        let answer = ask(&mut nova, command, false).await;
        assert!(!answer.starts_with("ERR"), "{command}: {answer}");
        answers.push((command, answer, false));
    }
    // The answers for Prometheus are only shown to hold neither the value nor the name where they don't name it: until
    // the rollup has stored the value, which takes minutes, an admin gets empty answers from them as well.
    let mut client = server.connect().await;
    for path in [
        "/prometheus/api/v1/query?query=team_copy&time=3",
        "/prometheus/api/v1/query_range?query=team_copy&start=0&end=3&step=1",
        "/prometheus/api/v1/query?query=%7Ba%3D%22b%22%7D&time=3",
        "/prometheus/api/v1/series?match%5B%5D=%7Ba%3D%22b%22%7D",
        "/prometheus/api/v1/label/__name__/values",
    ] {
        let answer = client.get(path, &team).await;
        let named = path.contains("team_copy");
        answers.push((path, format!("{} {}", answer.status, answer.body), named));
        client = server.connect().await;
    }
    let answer = client.post("/v1/query", &team, "team_copy 0 9999").await;
    assert_eq!(answer.status, 403, "{answer:?}");
    answers.push(("/v1/query", answer.body, true));
    for (asked, answer, named) in answers {
        assert!(!answer.contains(SECRET), "{asked}: {answer}");
        assert!(named || !answer.contains("team_copy"), "{asked}: {answer}");
    }
    // The admin finds the name in lists.
    let mut nova = open(&server, "admin", false).await;
    let answer = ask(&mut nova, "LIST METRICS", false).await;
    assert!(answer.contains("team_copy"), "{answer}");
}

/// Returns a command in the protocol of Redis.
fn resp(command: &str) -> String {
    let words: Vec<_> = command.split(' ').collect();
    let mut text = format!("*{}\r\n", words.len());
    for word in words {
        let _ = write!(text, "${}\r\n{word}\r\n", word.len());
    }
    text
}

/// Opens a connection to the address for Nova's own protocol and that of Redis, logged in as a user of
/// [`start_with_team`].
async fn open(server: &Server, user: &str, is_resp: bool) -> TcpStream {
    let mut stream = TcpStream::connect(server.nova_address).await.unwrap();
    let login = format!("AUTH {user} the-password-of-{user}");
    let (login, ok) = if is_resp {
        (resp(&login), "+OK\r\n")
    } else {
        (login + "\n", "OK\n")
    };
    stream.write_all(login.as_bytes()).await.unwrap();
    let mut answer = vec![0; ok.len()];
    stream.read_exact(&mut answer).await.unwrap();
    assert_eq!(answer, ok.as_bytes());
    stream
}

/// Returns the whole answer to a command, which ends where the one to `PING` after it begins.
async fn ask(stream: &mut TcpStream, command: &str, is_resp: bool) -> String {
    let (request, end) = if is_resp {
        (resp(command) + &resp("PING"), "+PONG\r\n")
    } else {
        (format!("{command}\nPING\n"), "PONG\n")
    };
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    while !answer.ends_with(end.as_bytes()) {
        let read = timeout(PATIENCE, stream.read_buf(&mut answer));
        assert_ne!(read.await.expect("an answer in time").unwrap(), 0);
    }
    answer.truncate(answer.len() - end.len());
    String::from_utf8(answer).unwrap()
}
