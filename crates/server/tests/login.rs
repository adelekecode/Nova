//! What clients can do with and without the password, and that it never shows up anywhere.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use nova_engine::Engine;
use nova_server::{Monitor, Password, ServerLimits, serve_monitored};
use nova_types::SeriesKey;
use tempfile::{TempDir, tempdir};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{Instant, sleep, timeout},
};

const PASSWORD: &str = "correct-horse-battery";
const PATIENCE: Duration = Duration::from_secs(30);
const NOAUTH: &str = "NOAUTH Authentication required. Send AUTH <password> first";
const WRONGPASS: &str = "WRONGPASS the user or the password is wrong";

/// Every command in Nova's own protocol, with arguments that it accepts.
const COMMANDS: [&str; 19] = [
    "PING",
    "INFO",
    "WRITE cpu 1 2",
    "BATCH cpu 1 2 cpu 2 3",
    "RANGE cpu 0 9",
    "QUERY cpu 0 9",
    "LIST METRICS",
    "TOP METRICS",
    "MEMORY",
    "EXPLAIN QUERY cpu 0 9",
    "RETENTION",
    "RETENTION SET cpu 1d",
    "RETENTION REMOVE cpu",
    "DELETE cpu ALL",
    "BACKUP START",
    "BACKUP STATUS",
    "NONSENSE",
    "",
    "AUTHOR correct-horse-battery",
];

/// Those that only clients of Redis have.
const REDIS_COMMANDS: [&str; 15] = [
    "TS.ADD cpu 1 2",
    "TS.MADD cpu 1 2",
    "TS.CREATE cpu",
    "TS.GET cpu",
    "TS.MGET FILTER a=b",
    "TS.RANGE cpu - +",
    "TS.MRANGE - + FILTER a=b",
    "ECHO x",
    "SELECT 0",
    "CLIENT ID",
    "CLIENT SETNAME x",
    "COMMAND",
    "MULTI",
    "EXEC",
    "GET x",
];

struct Server {
    address: SocketAddr,
    engine: Arc<Engine>,
    _directory: TempDir,
}

impl Server {
    async fn start() -> Self {
        Self::start_with(Some(PASSWORD), ServerLimits::default()).await
    }

    async fn start_with(password: Option<&str>, limits: ServerLimits) -> Self {
        let directory = tempdir().unwrap();
        let engine = Arc::new(Engine::open(directory.path()).unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let shared = Arc::clone(&engine);
        let password = password.map(|password| Password::new(password.to_owned()).unwrap());
        tokio::spawn(async move {
            let monitor = Arc::new(Monitor::default());
            let forever = std::future::pending();
            serve_monitored(
                listener,
                shared,
                limits,
                password.as_ref(),
                monitor,
                forever,
            )
            .await
            .unwrap();
        });
        Self {
            address,
            engine,
            _directory: directory,
        }
    }

    async fn connect(&self) -> Client {
        Client(TcpStream::connect(self.address).await.unwrap())
    }

    fn is_untouched(&self) -> bool {
        let cpu: SeriesKey = "cpu".parse().unwrap();
        self.engine.retention_rules().is_empty()
            && !self.engine.has_series(&cpu)
            && self.engine.status().series == 0
    }
}

struct Client(TcpStream);

impl Client {
    async fn send(&mut self, bytes: &str) {
        self.0.write_all(bytes.as_bytes()).await.unwrap();
    }

    /// Checks every byte of the next answer.
    async fn expect(&mut self, expected: &str) {
        let mut answer = vec![0; expected.len()];
        let read = timeout(PATIENCE, self.0.read_exact(&mut answer)).await;
        let read = read.expect("an answer in time");
        let answer = String::from_utf8_lossy(&answer);
        assert_eq!(answer, expected, "{read:?}");
    }

    async fn ask(&mut self, request: &str, expected: &str) {
        self.send(request).await;
        self.expect(expected).await;
    }

    async fn ask_line(&mut self, line: &str, expected: &str) {
        self.ask(&format!("{line}\n"), &format!("{expected}\n"))
            .await;
    }

    /// Returns everything that arrives until the server closes the connection.
    async fn rest(&mut self) -> String {
        let mut rest = Vec::new();
        // A connection can end with an error if the server didn't read everything.
        let _ = timeout(PATIENCE, self.0.read_to_end(&mut rest))
            .await
            .expect("the server closes the connection");
        String::from_utf8(rest).unwrap()
    }
}

/// Encodes a command as clients of Redis do.
fn resp(command: &str) -> String {
    let words: Vec<_> = command.split(' ').collect();
    let bulk = |word: &&str| format!("${}\r\n{word}\r\n", word.len());
    let bulks: String = words.iter().map(bulk).collect();
    format!("*{}\r\n{bulks}", words.len())
}

#[tokio::test]
async fn nothing_works_without_a_login() {
    let server = Server::start().await;
    let mut text = server.connect().await;
    let mut redis = server.connect().await;
    let refused = format!("-{NOAUTH}\r\n");
    for attempt in 0..2 {
        for command in COMMANDS {
            text.ask_line(command, &format!("ERR {NOAUTH}")).await;
        }
        // It would say which version of Nova this is.
        text.ask_line("HELLO 1", &format!("ERR {NOAUTH}")).await;
        for command in COMMANDS.iter().chain(&REDIS_COMMANDS) {
            redis.ask(&resp(command), &refused).await;
        }
        // These are known, but only a password helps.
        redis.ask(&resp("HELLO 3"), &refused).await;
        redis.ask(&resp("HELLO"), &refused).await;
        redis.ask(&resp("RESET"), "+RESET\r\n").await;
        if attempt == 0 {
            // A wrong password changes nothing.
            text.ask_line("AUTH wrong", &format!("ERR {WRONGPASS}"))
                .await;
            redis
                .ask(&resp("AUTH wrong"), &format!("-{WRONGPASS}\r\n"))
                .await;
        }
    }
    redis.ask(&resp("QUIT"), "+OK\r\n").await;
    assert_eq!(redis.rest().await, "");
    assert!(server.is_untouched());
}

#[tokio::test]
async fn everything_works_after_a_login_until_a_reset() {
    let server = Server::start().await;
    let mut text = server.connect().await;
    text.ask_line(&format!("AUTH {PASSWORD}"), "OK").await;
    text.ask_line("WRITE cpu 1 2", "OK").await;
    // A failed attempt doesn't end an earlier login.
    text.ask_line("AUTH ann wrong", &format!("ERR {WRONGPASS}"))
        .await;
    text.ask_line("RANGE cpu 0 9", "POINTS 1 1 2").await;
    text.ask_line(&format!("auth default {PASSWORD}"), "OK")
        .await;

    let mut redis = server.connect().await;
    let login = format!("AUTH default {PASSWORD}");
    redis.ask(&resp(&login), "+OK\r\n").await;
    redis.ask(&resp("TS.GET cpu"), "*2\r\n:1\r\n+2\r\n").await;
    redis.ask(&resp("RESET"), "+RESET\r\n").await;
    redis
        .ask(&resp("TS.GET cpu"), &format!("-{NOAUTH}\r\n"))
        .await;
    redis.ask(&resp(&login), "+OK\r\n").await;
    redis.ask(&resp("TS.GET cpu"), "*2\r\n:1\r\n+2\r\n").await;
}

#[tokio::test]
async fn hello_logs_in_and_changes_the_version_together() {
    let server = Server::start().await;
    let mut redis = server.connect().await;
    redis
        .ask(
            &resp("HELLO 3 AUTH default wrong"),
            &format!("-{WRONGPASS}\r\n"),
        )
        .await;
    redis.ask(&resp("PING"), &format!("-{NOAUTH}\r\n")).await;
    let hello = resp(&format!("HELLO 3 AUTH default {PASSWORD} SETNAME me"));
    redis
        .ask(&hello, "%9\r\n$6\r\nserver\r\n$4\r\nnova\r\n")
        .await;
    let mut second = server.connect().await;
    second
        .ask(&resp(&format!("AUTH {PASSWORD}")), "+OK\r\n")
        .await;
    second
        .ask(
            &resp("HELLO 3 AUTH default wrong"),
            &format!("-{WRONGPASS}\r\n"),
        )
        .await;
    // Still version 2, in which a map is an array.
    second.ask(&resp("HELLO"), "*18\r\n").await;
}

#[tokio::test]
async fn requests_sent_ahead_depend_on_the_login_before_them() {
    let server = Server::start().await;
    // The password is wrong, so nothing after it is carried out.
    let mut client = server.connect().await;
    client
        .send("AUTH wrong\nWRITE cpu 1 1\nWRITE cpu 2 2\n")
        .await;
    client
        .expect(&format!("ERR {WRONGPASS}\nERR {NOAUTH}\nERR {NOAUTH}\n"))
        .await;
    assert!(server.is_untouched());

    // A longer request than guests can send is fine after the login.
    let batch = (0..500).fold("BATCH".to_owned(), |batch, time| {
        format!("{batch} cpu {time} 1")
    });
    let requests = format!("AUTH {PASSWORD}\n{batch}\nRANGE cpu 7 7\n");
    client.ask(&requests, "OK\nOK\nPOINTS 1 7 1\n").await;

    // It makes no difference how the request arrives.
    let mut client = server.connect().await;
    for byte in format!("PING\r\nAUTH {PASSWORD}\r\nPING\r\n").chars() {
        client.send(&byte.to_string()).await;
        tokio::task::yield_now().await;
    }
    client.expect(&format!("ERR {NOAUTH}\nOK\nPONG\n")).await;
}

#[tokio::test]
async fn the_third_wrong_password_ends_the_connection() {
    let server = Server::start().await;
    let started = Instant::now();
    let mut client = server.connect().await;
    let request = resp("AUTH wrong").repeat(4) + &resp(&format!("AUTH {PASSWORD}"));
    client.send(&request).await;
    // Repeating the same one costs nothing, but still takes time.
    assert_eq!(client.rest().await, format!("-{WRONGPASS}\r\n").repeat(3));
    assert!(started.elapsed() >= Duration::from_secs(3));
}

#[tokio::test]
async fn guests_get_little_time_and_memory() {
    let server = Server::start().await;
    let mut slow = server.connect().await;
    let started = Instant::now();
    slow.ask_line("PING", &format!("ERR {NOAUTH}")).await;
    // A reset doesn't make the time longer either.
    let mut resetting = server.connect().await;
    resetting.ask(&resp("RESET"), "+RESET\r\n").await;

    let mut long = server.connect().await;
    long.send(&"x".repeat(2_000)).await;
    assert_eq!(long.rest().await, format!("ERR {NOAUTH}\n"));
    let mut long = server.connect().await;
    long.send("*2\r\n$3\r\nGET\r\n$9999\r\n").await;
    assert_eq!(long.rest().await, format!("-{NOAUTH}\r\n"));

    // One that never reads its answers is closed before they take much memory.
    let mut greedy = server.connect().await;
    let requests = "PING\n".repeat(20_000);
    let sent = timeout(PATIENCE, async {
        while greedy.0.write_all(requests.as_bytes()).await.is_ok() {}
    });
    sent.await.expect("the server closes the connection");

    // Being busy doesn't help the slow one.
    let mut last = String::new();
    while started.elapsed() < Duration::from_secs(9) {
        slow.ask_line("PING", &format!("ERR {NOAUTH}")).await;
        resetting.ask(&resp("RESET"), "+RESET\r\n").await;
        sleep(Duration::from_millis(500)).await;
    }
    last += &slow.rest().await;
    assert_eq!(last, format!("ERR {NOAUTH}\n"));
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_secs(9) && elapsed < Duration::from_secs(20));
    // One that keeps resetting is closed at the same time.
    let mut answer = [0; 8];
    while started.elapsed() < Duration::from_secs(15) {
        if resetting
            .0
            .write_all(resp("RESET").as_bytes())
            .await
            .is_err()
        {
            break;
        }
        let read = timeout(PATIENCE, resetting.0.read(&mut answer)).await;
        match read.expect("an answer in time") {
            Ok(8) if &answer == b"+RESET\r\n" => sleep(Duration::from_millis(500)).await,
            _ => break,
        }
    }
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "a reset gave more time"
    );
}

#[tokio::test]
async fn guests_cannot_keep_clients_out() {
    let limits = ServerLimits {
        max_connections: 8,
        ..ServerLimits::default()
    };
    let server = Server::start_with(Some(PASSWORD), limits).await;
    let mut client = server.connect().await;
    client.ask_line(&format!("AUTH {PASSWORD}"), "OK").await;
    let mut guests = Vec::new();
    for _ in 0..20 {
        guests.push(server.connect().await);
    }
    let mut late = server.connect().await;
    late.ask_line(&format!("AUTH {PASSWORD}"), "OK").await;
    for client in [&mut client, &mut late] {
        client.ask_line("PING", "PONG").await;
    }
    assert_eq!(guests[0].rest().await, format!("ERR {NOAUTH}\n"));
}

#[tokio::test]
async fn a_server_without_a_password_says_so() {
    let server = Server::start_with(None, ServerLimits::default()).await;
    let mut client = server.connect().await;
    let refusal = "ERR NO_PASSWORD_SET AUTH was sent, but this server has no password";
    for _ in 0..5 {
        client.ask_line("AUTH x", refusal).await;
    }
    client
        .ask_line(
            "AUTH",
            "ERR WRONG_ARITY wrong number of arguments, expected AUTH [<user>] <password>",
        )
        .await;
    client.ask_line("PING", "PONG").await;
    let mut redis = server.connect().await;
    let refusal = "-ERR AUTH was sent, but this server has no password\r\n";
    redis.ask(&resp("AUTH x"), refusal).await;
    redis.ask(&resp("HELLO 3 AUTH a b"), refusal).await;
    redis.ask(&resp("PING"), "+PONG\r\n").await;
}
