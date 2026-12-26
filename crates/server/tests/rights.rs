//! What users with different rights can do, with every command in every protocol.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use nova_engine::Engine;
use nova_server::{Access, Monitor, Password, Right, ServerLimits, Users, describe_user, serve};
use tempfile::{TempDir, tempdir};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};

const PATIENCE: Duration = Duration::from_secs(20);
const OWNER: &str = "the-password-of-the-owner";
const ALL: [Right; 3] = [Right::Read, Right::Write, Right::Admin];

/// Commands in Nova's own protocol, with the right that each needs.
const COMMANDS: [(&str, Option<Right>); 23] = [
    ("PING", None),
    ("RANGE cpu 0 9", Some(Right::Read)),
    ("QUERY cpu 0 9", Some(Right::Read)),
    ("EXPLAIN QUERY cpu 0 9", Some(Right::Read)),
    ("INFO", Some(Right::Read)),
    ("RETENTION", Some(Right::Read)),
    ("LIST METRICS", Some(Right::Read)),
    ("LIST LABELS", Some(Right::Read)),
    ("LIST SERIES cpu", Some(Right::Read)),
    ("TOP METRICS", Some(Right::Read)),
    ("MEMORY", Some(Right::Read)),
    ("MEMORY cpu", Some(Right::Read)),
    ("WRITE cpu 1 2", Some(Right::Write)),
    ("BATCH cpu 1 2 cpu 2 3", Some(Right::Write)),
    ("RETENTION SET cpu 1000y", Some(Right::Admin)),
    ("RETENTION REMOVE cpu", Some(Right::Admin)),
    ("DELETE cpu ALL", Some(Right::Admin)),
    ("DELETE MATCHING cpu ALL", Some(Right::Admin)),
    ("BACKUP START", Some(Right::Admin)),
    ("BACKUP STATUS", Some(Right::Admin)),
    ("ROLLUP", Some(Right::Read)),
    ("ROLLUP SET cpu EVERY 1h", Some(Right::Admin)),
    ("ROLLUP REMOVE cpu:1h", Some(Right::Admin)),
];

/// Those that only clients of Redis have.
const REDIS_COMMANDS: [(&str, Option<Right>); 18] = [
    ("ECHO x", None),
    ("SELECT 0", None),
    ("CLIENT ID", None),
    ("CLIENT SETINFO lib-name x", None),
    ("COMMAND DOCS", None),
    ("TS.GET mem", Some(Right::Read)),
    ("TS.MGET FILTER a=b", Some(Right::Read)),
    ("TS.RANGE mem - +", Some(Right::Read)),
    ("TS.MRANGE - + FILTER a=b", Some(Right::Read)),
    ("TS.INFO mem", Some(Right::Read)),
    ("INFO server", Some(Right::Read)),
    ("TS.ADD mem 1 2", Some(Right::Write)),
    ("TS.MADD mem 1 2", Some(Right::Write)),
    ("TS.CREATE mem", Some(Right::Write)),
    ("TS.CREATE disk RETENTION 1000", Some(Right::Write)),
    ("TS.ADD disk 1 2 RETENTION 1000", Some(Right::Write)),
    (
        "TS.CREATERULE mem disk AGGREGATION avg 1000",
        Some(Right::Admin),
    ),
    ("TS.DELETERULE mem disk", Some(Right::Admin)),
];

struct Server {
    address: SocketAddr,
    engine: Arc<Engine>,
    access: Access,
    _directory: TempDir,
}

impl Server {
    /// Starts a server with a user for each set of rights, whose password is the same as the name.
    async fn start(users: &[(&str, &[Right])], owner: Option<&str>) -> Self {
        let owner = owner.map(|password| Password::new(password.to_owned()).unwrap());
        let mut known = Users::new(owner.as_ref());
        if !users.is_empty() {
            known = with_users(known, users);
        }
        Self::start_with(&known).await
    }

    async fn start_with(known: &Users) -> Self {
        let directory = tempdir().unwrap();
        let data = directory.path().join("data");
        let engine = Arc::new(Engine::open(data).unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let shared = Arc::clone(&engine);
        let access = Access::new(known).unwrap();
        let used = access.clone();
        tokio::spawn(async move {
            let monitor = Arc::new(Monitor::default());
            let forever = std::future::pending();
            let limits = ServerLimits::default();
            serve(listener.into(), shared, limits, used, monitor, forever)
                .await
                .unwrap();
        });
        Self {
            address,
            engine,
            access,
            _directory: directory,
        }
    }

    async fn connect(&self) -> Client {
        let stream = TcpStream::connect(self.address).await.unwrap();
        Client(BufReader::new(stream))
    }

    /// Connects as one of the users.
    async fn log_in(&self, user: &str) -> Client {
        let mut client = self.connect().await;
        let login = format!("AUTH {user} {}", password_of(user));
        assert_eq!(client.ask(&login).await, "OK");
        client
    }
}

/// Adds users, whose password is the same as the name.
fn with_users(known: Users, users: &[(&str, &[Right])]) -> Users {
    with_limited_users(known, users, "")
}

/// Adds users, whose password is the same as the name, each with the same settings besides its rights.
fn with_limited_users(known: Users, users: &[(&str, &[Right])], settings: &str) -> Users {
    let entries = users.iter().map(|(name, rights)| {
        let password = Password::new(password_of(name)).unwrap();
        describe_user(name, rights, &password).unwrap() + settings
    });
    let directory = tempdir().unwrap();
    let file = directory.path().join("users.toml");
    std::fs::write(&file, entries.collect::<String>()).unwrap();
    known.with_file(&file).unwrap()
}

fn password_of(user: &str) -> String {
    format!("the-password-of-{user}")
}

struct Client(BufReader<TcpStream>);

impl Client {
    async fn line(&mut self) -> String {
        let mut line = String::new();
        let read = timeout(PATIENCE, self.0.read_line(&mut line)).await;
        read.expect("an answer in time").unwrap();
        line.trim_end().to_owned()
    }

    /// Sends a command, and returns the answer, or its first line if it has several.
    async fn ask(&mut self, command: &str) -> String {
        self.send(&format!("{command}\n")).await;
        self.line().await
    }

    async fn send(&mut self, bytes: &str) {
        let stream = self.0.get_mut();
        stream.write_all(bytes.as_bytes()).await.unwrap();
    }
}

/// What `INFO` shows a user that may only use some metrics: only facts about the server, so that a count of all series
/// that is added later isn't shown.
const ABOUT_THE_SERVER: [&str; 6] = [
    "version",
    "git",
    "rustc",
    "profile",
    "durability",
    "retention",
];

/// Encodes a command as clients of Redis do.
fn resp(command: &str) -> String {
    let words: Vec<_> = command.split(' ').collect();
    let bulk = |word: &&str| format!("${}\r\n{word}\r\n", word.len());
    let bulks: String = words.iter().map(bulk).collect();
    format!("*{}\r\n{bulks}", words.len())
}

fn refused(right: Right) -> String {
    format!("NOPERM this needs the right `{right}`, which your user doesn't have")
}

/// Each command is sent on a connection of its own, because some answers have several lines.
#[tokio::test]
async fn every_command_needs_exactly_its_right() {
    let users = [
        ("reader", &[Right::Read][..]),
        ("writer", &[Right::Write]),
        ("admin", &[Right::Admin]),
        ("all", &ALL),
    ];
    let server = Server::start(&users, None).await;
    for (user, rights) in users {
        for (command, needed) in COMMANDS {
            let expected = needed.filter(|right| !rights.contains(right)).map(refused);
            let answer = server.log_in(user).await.ask(command).await;
            match &expected {
                Some(refused) => assert_eq!(answer, format!("ERR {refused}"), "{user}: {command}"),
                None => assert!(!answer.contains("NOPERM"), "{user}: {command}: {answer}"),
            }
        }
        for (command, needed) in COMMANDS.iter().chain(&REDIS_COMMANDS) {
            let expected = needed.filter(|right| !rights.contains(right)).map(refused);
            let mut client = server.connect().await;
            let login = resp(&format!("AUTH {user} {}", password_of(user)));
            client.send(&(login + &resp(command))).await;
            assert_eq!(client.line().await, "+OK");
            let answer = client.line().await;
            match &expected {
                Some(refused) => assert_eq!(answer, format!("-{refused}"), "{user}: {command}"),
                None => assert!(!answer.contains("NOPERM"), "{user}: {command}: {answer}"),
            }
        }
    }
}

/// Otherwise, anyone could find out which series there are.
#[tokio::test]
async fn a_refusal_changes_nothing_and_tells_nothing() {
    let server = Server::start(&[("nobody", &[Right::Admin])], Some(OWNER)).await;
    let mut owner = server.connect().await;
    assert_eq!(owner.ask(&format!("AUTH {OWNER}")).await, "OK");
    assert_eq!(owner.ask("WRITE cpu 1 2").await, "OK");
    let before = server.engine.status();

    let mut admin = server.log_in("nobody").await;
    for command in [
        "RANGE # 0 9",
        "WRITE # 1 3",
        "BATCH # 1 3 # 2 3",
        "MEMORY #",
    ] {
        let known = admin.ask(&command.replace('#', "cpu")).await;
        let unknown = admin.ask(&command.replace('#', "mem")).await;
        assert!(known.starts_with("ERR NOPERM "), "{known}");
        assert_eq!(known, unknown);
    }
    let after = server.engine.status();
    assert_eq!((after.series, after.points), (before.series, before.points));
    assert_eq!(owner.ask("RANGE cpu 0 9").await, "POINTS 1 1 2");

    // What can't be understood is said to anyone who is logged in, as it has nothing to do with the data.
    assert!(admin.ask("RANGE cpu").await.starts_with("ERR WRONG_ARITY"));
}

#[tokio::test]
async fn commands_sent_together_are_answered_in_order() {
    let server = Server::start(&[("sensor", &[Right::Write])], None).await;
    let mut sensor = server.log_in("sensor").await;
    sensor
        .send("WRITE cpu 1 2\nRANGE cpu 0 9\nWRITE cpu 2 2\nDELETE cpu ALL\nPING\n")
        .await;
    for expected in [
        "OK".to_owned(),
        format!("ERR {}", refused(Right::Read)),
        "OK".to_owned(),
        format!("ERR {}", refused(Right::Admin)),
        "PONG".to_owned(),
    ] {
        assert_eq!(sensor.line().await, expected);
    }
    assert_eq!(server.engine.status().points, 2);
}

/// Another login replaces the rights, one that fails keeps them, and `RESET` ends them.
#[tokio::test]
async fn rights_belong_to_the_last_login() {
    let users = [("reader", &[Right::Read][..]), ("writer", &[Right::Write])];
    let server = Server::start(&users, None).await;
    let mut client = server.log_in("reader").await;
    assert_eq!(client.ask("RANGE cpu 0 9").await, "POINTS 0");
    let login = format!("AUTH writer {}", password_of("writer"));
    assert_eq!(client.ask(&login).await, "OK");
    assert_eq!(client.ask("WRITE cpu 1 2").await, "OK");
    let wrong = client.ask("AUTH reader nonsense").await;
    assert!(wrong.starts_with("ERR WRONGPASS"), "{wrong}");
    assert_eq!(client.ask("WRITE cpu 1 2").await, "OK");
    assert!(client.ask("RANGE cpu 0 9").await.contains("NOPERM"));

    // Without `default`, a password alone belongs to nobody.
    let alone = client.ask(&format!("AUTH {}", password_of("reader"))).await;
    assert!(alone.starts_with("ERR WRONGPASS"), "{alone}");

    let mut redis = server.connect().await;
    let hello = format!("HELLO 2 AUTH reader {}", password_of("reader"));
    redis.send(&resp(&hello)).await;
    assert_eq!(redis.line().await, "*18");
    let mut redis = server.connect().await;
    let login = resp(&format!("AUTH reader {}", password_of("reader")));
    let requests = login + &resp("RESET") + &resp("TS.GET cpu");
    redis.send(&requests).await;
    assert_eq!(redis.line().await, "+OK");
    assert_eq!(redis.line().await, "+RESET");
    assert!(redis.line().await.starts_with("-NOAUTH"));
}

/// Queries of a user who may only read wait for their turn like any others, with as many at once as Nova chooses.
#[tokio::test]
async fn many_queries_of_a_reader_are_answered_at_once() {
    const CLIENTS: usize = 16;
    const QUERIES: usize = 20;
    let users = [("reader", &[Right::Read][..]), ("writer", &[Right::Write])];
    let server = Server::start(&users, None).await;
    let mut writer = server.log_in("writer").await;
    assert_eq!(writer.ask("BATCH cpu 1 1 cpu 2 2 cpu 3 3").await, "OK");

    let mut clients = tokio::task::JoinSet::new();
    for _ in 0..CLIENTS {
        let mut reader = server.log_in("reader").await;
        clients.spawn(async move {
            reader.send(&"QUERY cpu 0 9 SUM\n".repeat(QUERIES)).await;
            for _ in 0..QUERIES {
                let answer = reader.line().await;
                assert!(
                    answer.starts_with("SERIES 1 cpu 1 ") && answer.ends_with(" 6"),
                    "{answer}"
                );
            }
        });
    }
    while let Some(client) = clients.join_next().await {
        client.unwrap();
    }
}

/// `write` is enough to say how long a new series is kept. If it could change that for one that has points, it could
/// delete them.
#[tokio::test]
async fn writing_never_shortens_how_long_points_are_kept() {
    let server = Server::start(&[("sensor", &[Right::Write])], None).await;
    let mut client = server.connect().await;
    let login = resp(&format!("AUTH sensor {}", password_of("sensor")));
    client.send(&(login + &resp("WRITE cpu 1 2"))).await;
    assert_eq!(client.line().await, "+OK");
    assert_eq!(client.line().await, "+OK");
    client.send(&resp("TS.CREATE cpu RETENTION 1")).await;
    let exists = client.line().await;
    assert_eq!(exists, "-ERR TSDB: key already exists");
    client.send(&resp("TS.ADD cpu 2 3 RETENTION 1")).await;
    assert_eq!(client.line().await, ":2");
    // Both points are from 1970, so a limit of any length would hide them.
    let cpu = "cpu".parse().unwrap();
    assert_eq!(server.engine.range(&cpu, 0, 9).unwrap().len(), 2);
}

/// This is what happens if the file with the users changes while the server runs.
#[tokio::test]
async fn changed_users_count_at_once() {
    let before: &[(&str, &[Right])] = &[
        ("stays", &[Right::Write]),
        ("loses", &[Right::Read, Right::Write]),
        ("goes", &[Right::Write]),
        ("idle", &[Right::Write]),
    ];
    let server = Server::start(before, None).await;
    let mut stays = server.log_in("stays").await;
    let mut loses = server.log_in("loses").await;
    let mut goes = server.log_in("goes").await;
    let mut idle = server.log_in("idle").await;
    let mut redis = server.connect().await;
    let login = format!(
        "*3\r\n$4\r\nAUTH\r\n$4\r\nidle\r\n$20\r\n{}\r\n",
        password_of("idle")
    );
    redis.send(&login).await;
    assert_eq!(redis.line().await, "+OK");
    for client in [&mut stays, &mut loses, &mut goes] {
        assert_eq!(client.ask("WRITE cpu 1 2").await, "OK");
    }
    assert_eq!(loses.ask("RANGE cpu 0 9").await, "POINTS 1 1 2");

    let after: &[(&str, &[Right])] = &[
        ("stays", &[Right::Write]),
        ("loses", &[Right::Write]),
        ("comes", &[Right::Read]),
    ];
    server
        .access
        .replace(&with_users(Users::new(None), after))
        .unwrap();

    // Who is gone is told so, also without asking for anything, and is disconnected.
    for client in [&mut goes, &mut idle] {
        assert!(
            client
                .line()
                .await
                .starts_with("ERR NOAUTH your user or its password was removed")
        );
        assert_eq!(client.line().await, "");
    }
    // A client of Redis would take that for the answer to its next request.
    assert_eq!(redis.line().await, "");
    assert_eq!(stays.ask("WRITE cpu 2 2").await, "OK");
    assert_eq!(loses.ask("WRITE cpu 3 2").await, "OK");
    assert!(loses.ask("RANGE cpu 0 9").await.starts_with("ERR NOPERM "));
    server.log_in("comes").await;
    let login = format!("AUTH goes {}", password_of("goes"));
    assert!(
        server
            .connect()
            .await
            .ask(&login)
            .await
            .starts_with("ERR WRONGPASS ")
    );

    // Otherwise, everyone could connect, or nobody could who does now.
    assert!(server.access.replace(&Users::new(None)).is_err());
    assert_eq!(stays.ask("WRITE cpu 4 2").await, "OK");
}

/// As at `maxclients` in Redis, a new login is refused, and the connections there keep going. One program of a team
/// that opens too many can't push out the others.
#[tokio::test]
async fn a_user_with_as_many_connections_as_it_may_cant_log_in_more() {
    let users: &[(&str, &[Right])] = &[
        ("team", &[Right::Read]),
        ("other", &[Right::Read, Right::Admin]),
    ];
    let known = with_limited_users(Users::new(None), users, "max_connections = 2\n");
    let server = Server::start_with(&known).await;
    let mut first = server.log_in("team").await;
    let second = server.log_in("team").await;
    let login = format!("AUTH team {}", password_of("team"));
    let mut third = server.connect().await;
    assert_eq!(
        third.ask(&login).await,
        "ERR USER_CONNECTION_LIMIT the user team has 2 connections already, as many as its max_connections allows"
    );
    // The connection stays, and can log in as someone else, who finds the refusal on record.
    let other = format!("AUTH other {}", password_of("other"));
    assert_eq!(third.ask(&other).await, "OK");
    let audit = third.ask("AUDIT").await;
    assert!(audit.contains("team"), "{audit}");
    assert!(audit.contains("USER_CONNECTION_LIMIT 1 LOGIN"), "{audit}");
    // Logging in again as the same user takes no other place.
    assert_eq!(first.ask(&login).await, "OK");
    assert!(
        first.ask("RANGE cpu 0 9").await.starts_with("POINTS "),
        "the first works on"
    );

    // A place is free again when a connection ends, or when it logs in as someone else.
    drop(second);
    let mut fourth = server.connect().await;
    let until = tokio::time::Instant::now() + PATIENCE;
    loop {
        let answer = fourth.ask(&login).await;
        if answer == "OK" {
            break;
        }
        assert!(answer.contains("USER_CONNECTION_LIMIT"), "{answer}");
        assert!(tokio::time::Instant::now() < until, "the place is freed");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(third.ask(&login).await.contains("USER_CONNECTION_LIMIT"));
    assert_eq!(
        first
            .ask(&format!("AUTH other {}", password_of("other")))
            .await,
        "OK"
    );
    assert_eq!(third.ask(&login).await, "OK");
}

/// Gives each metric of a command a name that begins with a text.
fn with_prefix(command: &str, prefix: &str) -> String {
    let words = command.split(' ').map(|word| match word {
        "cpu" | "mem" | "disk" | "cpu:1h" => format!("{prefix}{word}"),
        _ => word.to_owned(),
    });
    words.collect::<Vec<_>>().join(" ")
}

/// A user with `metrics` sends every command with a metric of its own and with one of somebody else. What names another
/// metric is refused with a text that names only what was sent, and what is about all series is refused until it can
/// leave out the others. Nothing else changes.
#[tokio::test]
async fn a_user_with_metrics_only_reaches_those() {
    // What such a user may send now, of both lists. Everything else is refused.
    const ALLOWED: [&str; 30] = [
        "PING",
        "RANGE cpu 0 9",
        "QUERY cpu 0 9",
        "EXPLAIN QUERY cpu 0 9",
        "INFO",
        "RETENTION",
        "LIST METRICS",
        "LIST LABELS",
        "LIST SERIES cpu",
        "TOP METRICS",
        "MEMORY cpu",
        "WRITE cpu 1 2",
        "BATCH cpu 1 2 cpu 2 3",
        "ROLLUP",
        "ECHO x",
        "SELECT 0",
        "CLIENT ID",
        "CLIENT SETINFO lib-name x",
        "COMMAND DOCS",
        "TS.GET mem",
        "TS.MGET FILTER a=b",
        "TS.RANGE mem - +",
        "TS.MRANGE - + FILTER a=b",
        "TS.INFO mem",
        "INFO server",
        "TS.ADD mem 1 2",
        "TS.MADD mem 1 2",
        "TS.CREATE mem",
        "TS.CREATE disk RETENTION 1000",
        "TS.ADD disk 1 2 RETENTION 1000",
    ];
    let (server, _admin) = start_with_team().await;
    let commands = COMMANDS.iter().map(|(command, _)| (*command, false));
    let commands = commands.chain(REDIS_COMMANDS.iter().map(|(command, _)| (*command, true)));
    for (command, is_redis) in commands {
        for prefix in ["team_", "other_"] {
            let sent = with_prefix(command, prefix);
            let answer = if is_redis {
                let mut client = server.connect().await;
                let login = resp(&format!("AUTH team {}", password_of("team")));
                client.send(&(login + &resp(&sent))).await;
                assert_eq!(client.line().await, "+OK");
                client.line().await
            } else {
                server.log_in("team").await.ask(&sent).await
            };
            let names_metric = sent != command;
            let is_allowed = ALLOWED.contains(&command);
            if is_allowed && (prefix == "team_" || !names_metric) {
                assert!(!answer.contains("NOPERM"), "{sent}: {answer}");
            } else {
                assert!(answer.contains("NOPERM"), "{sent}: {answer}");
            }
            if prefix == "other_" && names_metric && is_allowed {
                let metric = sent
                    .split(' ')
                    .find(|word| word.starts_with("other_"))
                    .unwrap();
                let expected = format!("NOPERM your user may not use the metric {metric}");
                assert!(answer.ends_with(&expected), "{sent}: {answer}");
            }
            for hidden in ["other_", "secret"] {
                assert!(
                    sent.contains(hidden) || !answer.contains(hidden),
                    "{sent}: {answer}"
                );
            }
        }
    }
}

/// Starts a server with the user `team`, which may only use the metrics `team_*`, and `admin`, who has written series
/// of `team` and of others, and rules and rollups for both.
async fn start_with_team() -> (Server, Client) {
    let team: &[(&str, &[Right])] = &[("team", &[Right::Read, Right::Write])];
    let known = with_limited_users(Users::new(None), team, "metrics = [\"team_*\"]\n");
    let known = with_users(known, &[("admin", &ALL)]);
    let server = Server::start_with(&known).await;
    let mut admin = server.log_in("admin").await;
    let setup = [
        "WRITE other_cpu{a=\"b\",secret=\"s\"} 1 2",
        "WRITE team_cpu{a=\"b\"} 1 2",
        "WRITE team_mem 1 2",
        "RETENTION SET other_cpu 10y",
        "RETENTION SET team_cpu 10y",
        "ROLLUP SET other_cpu EVERY 1h",
        "ROLLUP SET team_cpu EVERY 1h",
    ];
    for command in setup {
        let answer = admin.ask(command).await;
        assert!(!answer.starts_with("ERR"), "{command}: {answer}");
    }
    (server, admin)
}

/// Answers about many series are about those of the user's metrics only, as if there were no others.
#[tokio::test]
async fn a_user_with_metrics_sees_only_those() {
    let (server, mut admin) = start_with_team().await;
    let mut client = server.log_in("team").await;
    let answers = [
        ("LIST METRICS", "LIST 2 END team_cpu team_mem"),
        ("LIST LABELS", "LIST 1 END a"),
        ("LIST VALUES a", "LIST 1 END b"),
        ("TOP METRICS", "TOP 2 team_cpu 1 team_mem 1"),
        ("TOP LABELS", "TOP 1 a 1 1"),
    ];
    for (command, expected) in answers {
        assert_eq!(client.ask(command).await, expected, "{command}");
    }
    let info = client.ask("INFO").await;
    let names = info
        .split(' ')
        .skip(1)
        .map(|fact| fact.split('=').next().unwrap());
    assert_eq!(names.collect::<Vec<_>>(), ABOUT_THE_SERVER, "{info}");
    let retention = client.ask("RETENTION").await;
    assert!(
        retention.starts_with("RETENTION ") && retention.contains(" 1 team_cpu "),
        "{retention}"
    );
    let rollups = client.ask("ROLLUP").await;
    // Without the files that wait, which have the points of all series.
    assert!(
        rollups.starts_with("ROLLUPS 1 team_cpu:1h ") && rollups.ends_with(" -"),
        "{rollups}"
    );
    let rollups = admin.ask("ROLLUP").await;
    assert!(!rollups.ends_with(" -"), "{rollups}");
    let mut redis = server.connect().await;
    let login = resp(&format!("AUTH team {}", password_of("team")));
    redis
        .send(&(login.clone() + &resp("TS.MGET FILTER a=b")))
        .await;
    assert_eq!(redis.line().await, "+OK");
    assert_eq!(redis.line().await, "*1", "only the series of the user");
    let mut redis = server.connect().await;
    redis.send(&(login + &resp("INFO"))).await;
    assert_eq!(redis.line().await, "+OK");
    let size: usize = redis.line().await[1..].parse().unwrap();
    let mut names = Vec::new();
    let mut read = 0;
    while read < size {
        let line = redis.line().await;
        read += line.len() + 2;
        if let Some((name, _)) = line.split_once(':') {
            names.push(name.to_owned());
        }
    }
    // And the role, of replication.
    assert_eq!(names[..6], ABOUT_THE_SERVER, "INFO of Redis");
    assert_eq!(names[6..], ["role"], "INFO of Redis");

    // A rollup with a name that the user may use, whose values are made of another's points, is refused as that
    // metric would be, and isn't listed.
    let rollup = "ROLLUP SET other_cpu EVERY 1m AS team_sneaky";
    let answer = admin.ask(rollup).await;
    assert!(!answer.starts_with("ERR"), "{answer}");
    assert_eq!(
        client.ask("QUERY team_sneaky 0 9").await,
        "ERR NOPERM your user may not use the metric team_sneaky"
    );
    assert!(client.ask("ROLLUP").await.starts_with("ROLLUPS 1 "));
    let answer = client.ask("QUERY team_cpu 0 9").await;
    assert!(answer.starts_with("SERIES"), "{answer}");
    // The refusals are on record.
    let audit = admin.ask("AUDIT").await;
    assert!(audit.contains("NOPERM"), "{audit}");
}

/// A rollup can have a name outside the metrics of a user, while its values are in a metric that the user may use.
/// What refuses a write there doesn't name it.
#[tokio::test]
async fn a_refused_write_into_a_rollup_names_no_other_metric() {
    let team: &[(&str, &[Right])] = &[("team", &[Right::Read, Right::Write])];
    let metrics = "metrics = [\"team_*\", \"*:max\"]\n";
    let known = with_limited_users(Users::new(None), team, metrics);
    let known = with_users(known, &[("admin", &ALL)]);
    let server = Server::start_with(&known).await;
    let mut admin = server.log_in("admin").await;
    for command in [
        "WRITE team_cpu 1 2",
        "ROLLUP SET team_cpu EVERY 1h OF MAX AS zq_secret",
    ] {
        let answer = admin.ask(command).await;
        assert!(!answer.starts_with("ERR"), "{command}: {answer}");
    }
    let answer = admin.ask("WRITE zq_secret:max 1 2").await;
    assert!(answer.contains("zq_secret"), "the admin is told: {answer}");
    let mut client = server.log_in("team").await;
    let answer = client.ask("WRITE zq_secret:max 1 2").await;
    assert_eq!(
        answer,
        "ERR ROLLUP_OUTPUT the series has values of a rollup, which only Nova itself can change"
    );
    let mut redis = server.connect().await;
    let login = resp(&format!("AUTH team {}", password_of("team")));
    redis
        .send(&(login + &resp("TS.ADD zq_secret:max 1 2")))
        .await;
    assert_eq!(redis.line().await, "+OK");
    let answer = redis.line().await;
    assert!(
        answer.starts_with("-ROLLUP_OUTPUT ") && !answer.contains("zq_secret"),
        "{answer}"
    );
    // Also where each point has an answer of its own.
    redis
        .send(&resp("TS.MADD zq_secret:max 1 2 team_cpu 5 6"))
        .await;
    assert_eq!(redis.line().await, "*2");
    // The points of one request are stored together, so the other one is refused as well.
    for _ in 0..2 {
        let answer = redis.line().await;
        assert!(
            answer.starts_with("-ROLLUP_OUTPUT ") && !answer.contains("zq_secret"),
            "{answer}"
        );
    }
}

/// When the users file is read again, the next command of a connection that is open uses the metrics that it names
/// then. A command that runs keeps the view with which it started. A user that is removed is told so, and the
/// connection ends.
#[tokio::test]
async fn the_next_command_uses_the_metrics_of_the_users_file_then() {
    let (server, mut admin) = start_with_team().await;
    let team: &[(&str, &[Right])] = &[("team", &[Right::Read, Right::Write])];
    let users = |settings: &str| {
        let known = with_limited_users(Users::new(None), team, settings);
        with_users(known, &[("admin", &ALL)])
    };
    let mut client = server.log_in("team").await;
    let mut quiet = server.log_in("team").await;
    assert_eq!(
        client.ask("LIST METRICS").await,
        "LIST 2 END team_cpu team_mem"
    );
    assert!(
        client
            .ask("RANGE other_cpu 0 9")
            .await
            .starts_with("ERR NOPERM ")
    );

    server
        .access
        .replace(&users("metrics = [\"other_*\"]\n"))
        .unwrap();
    assert_eq!(client.ask("LIST METRICS").await, "LIST 1 END other_cpu");
    assert!(
        client
            .ask("RANGE team_cpu 0 9")
            .await
            .starts_with("ERR NOPERM ")
    );
    // The points are as old as the retention there, so only the right is checked.
    let answer = client
        .ask("RANGE other_cpu{a=\"b\",secret=\"s\"} 0 9")
        .await;
    assert!(answer.starts_with("POINTS "), "{answer}");
    // Also on a connection that sent nothing in between.
    assert_eq!(quiet.ask("LIST METRICS").await, "LIST 1 END other_cpu");

    // Without patterns, all metrics.
    server.access.replace(&users("")).unwrap();
    let all = client.ask("LIST METRICS").await;
    assert!(
        all.starts_with("LIST ") && all.contains("other_cpu") && all.contains("team_cpu"),
        "{all}"
    );

    // Gone: told so, and disconnected.
    server.access.replace(&users_without_team()).unwrap();
    let answer = client.line().await;
    assert!(
        answer.starts_with("ERR NOAUTH your user or its password was removed"),
        "{answer}"
    );
    assert_eq!(client.line().await, "");
    assert!(admin.ask("PING").await.starts_with("PONG"));
}

/// A user that a reload adds may only use its metrics from its first login on, also while many connections log in as
/// it during the reload. Each reading of the users file gives a login its rights and its metrics together.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_user_that_a_reload_adds_has_its_metrics_from_the_first_login() {
    let (server, _admin) = start_with_team().await;
    let team: &[(&str, &[Right])] = &[("team", &[Right::Read, Right::Write])];
    let with = with_users(
        with_limited_users(Users::new(None), team, "metrics = [\"team_*\"]\n"),
        &[("admin", &ALL)],
    );
    let without = users_without_team();
    server.access.replace(&without).unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reloads = {
        let (access, stop) = (server.access.clone(), Arc::clone(&stop));
        tokio::spawn(async move {
            let until = tokio::time::Instant::now() + Duration::from_secs(2);
            while tokio::time::Instant::now() < until {
                access.replace(&without).unwrap();
                access.replace(&with).unwrap();
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
        })
    };
    let logins = (0..8).map(|_| {
        let (address, stop) = (server.address, Arc::clone(&stop));
        tokio::spawn(async move {
            let mut seen = 0;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let Ok(stream) = TcpStream::connect(address).await else {
                    continue;
                };
                let mut client = Client(BufReader::new(stream));
                let login = format!("AUTH team {}\nLIST METRICS\n", password_of("team"));
                if client
                    .0
                    .get_mut()
                    .write_all(login.as_bytes())
                    .await
                    .is_err()
                {
                    continue;
                }
                if client.line().await != "OK" {
                    continue;
                }
                // The user can be removed again since then, which ends the connection.
                let answer = client.line().await;
                if answer.starts_with("ERR NOAUTH ") || answer.is_empty() {
                    continue;
                }
                assert_eq!(answer, "LIST 2 END team_cpu team_mem");
                seen += 1;
            }
            seen
        })
    });
    let mut seen = 0;
    for task in logins.collect::<Vec<_>>() {
        seen += task.await.unwrap();
    }
    reloads.await.unwrap();
    assert!(seen > 0);
}

/// A user that two readings of the users file remove and add again, before its connection sends anything, is
/// another user then: the connection uses its metrics and is counted for it.
#[tokio::test]
async fn a_user_that_comes_back_has_its_new_metrics_and_limits() {
    let (server, _admin) = start_with_team().await;
    let mut client = server.log_in("team").await;
    assert_eq!(
        client.ask("LIST METRICS").await,
        "LIST 2 END team_cpu team_mem"
    );
    let team: &[(&str, &[Right])] = &[("team", &[Right::Read, Right::Write])];
    let settings = "metrics = [\"other_*\"]\nmax_connections = 1\n";
    let back = with_users(
        with_limited_users(Users::new(None), team, settings),
        &[("admin", &ALL)],
    );
    server.access.replace(&users_without_team()).unwrap();
    server.access.replace(&back).unwrap();
    assert_eq!(client.ask("LIST METRICS").await, "LIST 1 END other_cpu");
    let mut other = server.connect().await;
    let answer = other
        .ask(&format!("AUTH team {}", password_of("team")))
        .await;
    assert!(answer.contains("has 1 connections already"), "{answer}");
}

/// A name that a rollup calculates from another metric is refused to a user whose metrics it fits, from the next
/// command on, and readable again once the rollup is removed, since its values stay as ordinary series.
#[tokio::test]
async fn a_name_calculated_from_other_metrics_is_refused_until_its_rollup_is_removed() {
    let team: &[(&str, &[Right])] = &[("team", &[Right::Read, Right::Write])];
    let known = with_limited_users(Users::new(None), team, "metrics = [\"team_*\"]\n");
    let server = Server::start_with(&with_users(known, &[("admin", &ALL)])).await;
    let mut admin = server.log_in("admin").await;
    let mut client = server.log_in("team").await;
    let range = "RANGE team_copy:max 0 9";
    assert!(client.ask(range).await.starts_with("POINTS "));
    for command in [
        "WRITE other_cpu 1 2",
        "ROLLUP SET other_cpu EVERY 1h OF MAX AS team_copy",
    ] {
        let answer = admin.ask(command).await;
        assert!(!answer.starts_with("ERR"), "{command}: {answer}");
    }
    let answer = client.ask(range).await;
    assert!(answer.starts_with("ERR NOPERM "), "{answer}");
    assert_eq!(admin.ask("ROLLUP REMOVE team_copy").await, "OK");
    let answer = client.ask(range).await;
    assert!(answer.starts_with("POINTS "), "{answer}");
}

/// Only `admin`, as in [`start_with_team`].
fn users_without_team() -> Users {
    with_users(Users::new(None), &[("admin", &ALL)])
}
