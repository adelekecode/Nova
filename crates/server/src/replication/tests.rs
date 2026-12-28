//! Primaries and replicas in one process, connected over TCP.

use std::{
    fmt::Write as _,
    io::ErrorKind,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nova_engine::{Engine, EngineOptions};
use nova_replication::{Role, StreamId, TermId};
use nova_types::{Point, Retention, SeriesKey};
use tempfile::{TempDir, tempdir};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::JoinHandle,
    time::sleep,
};

use super::{
    Hub, NEWEST_RECORD, ReplicationSettings, archive_options, fit::Fit, prepare, set_engine_options,
};
use crate::{Access, Monitor, ServerLimits, Users, serve_replicated};

mod far_terms;
#[cfg(unix)]
mod forced_failover;
mod handover_crash;
#[cfg(unix)]
mod no_space;

struct Server {
    address: SocketAddr,
    engine: Arc<Engine>,
    hub: Option<Arc<Hub>>,
    monitor: Arc<Monitor>,
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl Server {
    async fn start(directory: &Path, settings: &ReplicationSettings) -> Self {
        Self::start_with(directory, settings, EngineOptions::default()).await
    }

    async fn start_with(
        directory: &Path,
        settings: &ReplicationSettings,
        options: EngineOptions,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        Self::start_on(listener, directory, settings, options)
    }

    /// Starts a server whose copies are held at `at` (see [`Hub::copy_held_at`]) from its start on, before it joins.
    async fn start_holding_copies(
        directory: &Path,
        settings: &ReplicationSettings,
        options: EngineOptions,
        at: u8,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let monitor = Arc::new(Monitor::default());
        let limits = ServerLimits::default();
        Self::start_limited(
            listener,
            directory,
            settings,
            options,
            monitor,
            limits,
            |hub| hub.copy_held_at.store(at, Ordering::Relaxed),
        )
    }

    /// Starts a server on an address that was chosen before, as voters need.
    fn start_on(
        listener: TcpListener,
        directory: &Path,
        settings: &ReplicationSettings,
        options: EngineOptions,
    ) -> Self {
        let monitor = Arc::new(Monitor::default());
        Self::start_watched(listener, directory, settings, options, monitor, None)
    }

    /// Starts a server that speaks other versions of replication, as another build would.
    fn start_speaking(
        listener: TcpListener,
        directory: &Path,
        settings: &ReplicationSettings,
        speaks: super::Speaks,
    ) -> Self {
        let monitor = Arc::new(Monitor::default());
        Self::start_watched(
            listener,
            directory,
            settings,
            EngineOptions::default(),
            monitor,
            Some(speaks),
        )
    }

    /// Starts a server again in the same process, as a replica does once it received a copy: the monitor stays.
    async fn start_again(
        directory: &Path,
        settings: &ReplicationSettings,
        monitor: Arc<Monitor>,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        Self::start_watched(
            listener,
            directory,
            settings,
            EngineOptions::default(),
            monitor,
            None,
        )
    }

    fn start_watched(
        listener: TcpListener,
        directory: &Path,
        settings: &ReplicationSettings,
        options: EngineOptions,
        monitor: Arc<Monitor>,
        speaks: Option<super::Speaks>,
    ) -> Self {
        let limits = ServerLimits::default();
        Self::start_limited(
            listener,
            directory,
            settings,
            options,
            monitor,
            limits,
            |hub| {
                if let Some(speaks) = speaks {
                    *hub.test.speaks.lock().unwrap() = Some(speaks);
                    hub.newest_record
                        .store(speaks.newest_record, Ordering::Relaxed);
                }
            },
        )
    }

    fn start_limited(
        listener: TcpListener,
        directory: &Path,
        settings: &ReplicationSettings,
        options: EngineOptions,
        monitor: Arc<Monitor>,
        limits: ServerLimits,
        before_join: impl FnOnce(&Hub),
    ) -> Self {
        let prepared = prepare(directory, settings).unwrap();
        let mut options = options;
        set_engine_options(prepared.as_ref(), directory, settings, &mut options).unwrap();
        let engine = Arc::new(Engine::open_with_options(directory, options).unwrap());
        let hub = prepared.map(|prepared| Hub::start(prepared, &engine));
        // Before the replica joins, which the task below begins.
        if let Some(hub) = &hub {
            before_join(hub);
        }
        let address = listener.local_addr().unwrap();
        let access = Access::new(&Users::new(None)).unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn({
            let engine = Arc::clone(&engine);
            let hub = hub.clone();
            let monitor = Arc::clone(&monitor);
            async move {
                let shutdown = async {
                    let _ = stopped.await;
                    Ok(())
                };
                let served = serve_replicated(
                    listener.into(),
                    engine,
                    limits,
                    access,
                    monitor,
                    hub,
                    shutdown,
                );
                served.await.unwrap();
            }
        });
        Self {
            address,
            engine,
            hub,
            monitor,
            stop,
            task,
        }
    }

    async fn stop(self) {
        let _ = self.stop.send(());
        self.task.await.unwrap();
        // A change that a replica is storing holds the engine until it is stored.
        let engine = self.engine;
        drop(self.hub);
        wait_until("nobody else uses the engine", || {
            Arc::strong_count(&engine) == 1
        })
        .await;
    }

    fn timestamps(&self, series: &str) -> Vec<i64> {
        let key: SeriesKey = series.parse().unwrap();
        let points = self.engine.range(&key, i64::MIN, i64::MAX).unwrap();
        points.iter().map(|point| point.timestamp).collect()
    }

    /// The timestamps and values of a series.
    fn points(&self, series: &str) -> Vec<(i64, f64)> {
        let key: SeriesKey = series.parse().unwrap();
        let points = self.engine.range(&key, i64::MIN, i64::MAX).unwrap();
        points
            .iter()
            .map(|point| (point.timestamp, point.value))
            .collect()
    }
}

fn primary_settings() -> ReplicationSettings {
    ReplicationSettings {
        enabled: true,
        ..ReplicationSettings::default()
    }
}

fn replica_settings(primary: &Server) -> ReplicationSettings {
    ReplicationSettings {
        replica_of: Some(primary.address.to_string()),
        replica_name: Some("test".to_owned()),
        ..ReplicationSettings::default()
    }
}

/// Sends requests in Nova's protocol, and returns the answers.
async fn ask(address: SocketAddr, requests: &[&str]) -> Vec<String> {
    let stream = TcpStream::connect(address).await.unwrap();
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    let mut answers = Vec::new();
    for request in requests {
        writer
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        answers.push(lines.next_line().await.unwrap().unwrap());
    }
    answers
}

async fn write(address: SocketAddr, series: &str, timestamps: std::ops::RangeInclusive<i64>) {
    let requests: Vec<_> = timestamps
        .map(|timestamp| format!("WRITE {series} {timestamp} 1.5"))
        .collect();
    let requests: Vec<_> = requests.iter().map(String::as_str).collect();
    for answer in ask(address, &requests).await {
        assert_eq!(answer, "OK");
    }
}

async fn wait_until(what: &str, mut is_done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !is_done() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "waited for: {what}"
        );
        sleep(Duration::from_millis(10)).await;
    }
}

fn data_directory() -> TempDir {
    tempdir().unwrap()
}

/// A new, empty replica of a server that archived logs before replication started gets every point: it gets a copy
/// if the logs don't reach back to the beginning, because the server had data before the archive, or because the
/// archive was off for a while.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_of_a_server_with_an_archive_gets_every_point() {
    let archive = ReplicationSettings {
        archive_bytes: 1 << 30,
        ..ReplicationSettings::default()
    };
    let plain = ReplicationSettings::default();
    let cases = [
        ("data before the archive", [&plain, &archive], true),
        ("the archive was off for a while", [&archive, &plain], true),
        (
            "the archive from the beginning",
            [&archive, &archive],
            false,
        ),
    ];
    for (case, [first, second], needs_copy) in cases {
        let directory = data_directory();
        for (settings, timestamps) in [(first, 1..=3), (second, 4..=6), (&archive, 7..=9)] {
            let server = Server::start(directory.path(), settings).await;
            write(server.address, "cpu", timestamps).await;
            server.engine.move_logs_to_segments().unwrap();
            server.stop().await;
        }
        let settings = ReplicationSettings {
            enabled: true,
            ..archive.clone()
        };
        let primary = Server::start(directory.path(), &settings).await;
        write(primary.address, "cpu", 10..=12).await;
        let replica_directory = data_directory();
        let mut replica =
            Server::start(replica_directory.path(), &replica_settings(&primary)).await;
        let all: Vec<i64> = (1..=12).collect();
        let started = Instant::now();
        let mut was_copied = false;
        while replica.timestamps("cpu") != all && started.elapsed() < Duration::from_secs(20) {
            if !was_copied && replica.hub.as_ref().unwrap().has_copy() {
                // As the server does then.
                was_copied = true;
                let monitor = Arc::clone(&replica.monitor);
                replica.stop().await;
                let settings = replica_settings(&primary);
                replica = Server::start_again(replica_directory.path(), &settings, monitor).await;
            }
            sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(replica.timestamps("cpu"), all, "{case}");
        assert_eq!(was_copied, needs_copy, "{case}");
        write(primary.address, "cpu", 13..=13).await;
        wait_until(case, || replica.timestamps("cpu").len() == 13).await;
        assert_eq!(
            primary.timestamps("cpu"),
            replica.timestamps("cpu"),
            "{case}"
        );
        replica.stop().await;
        primary.stop().await;
    }
}

/// A server without replication that archives logs gets a stream for their positions, and nothing else of
/// replication. If replication starts later, the stream goes on, so that the archive still fits.
#[test]
fn an_archive_gives_logs_positions_without_replication() {
    let directory = data_directory();
    let directory = directory.path();
    let state = directory.join(nova_replication::STATE_FILE_NAME);
    assert_eq!(
        archive_options(directory, &ReplicationSettings::default()).unwrap(),
        None
    );
    assert!(!state.exists());

    let settings = ReplicationSettings {
        archive_bytes: 1 << 20,
        ..ReplicationSettings::default()
    };
    assert!(prepare(directory, &settings).unwrap().is_none());
    let options = archive_options(directory, &settings).unwrap().unwrap();
    assert_eq!(options.keep_log_bytes, 1 << 20);
    // The file is data from before at the next start, but the logs say where they are then.
    let again = archive_options(directory, &settings).unwrap().unwrap();
    assert_eq!((again.stream, again.term), (options.stream, options.term));
    assert!(prepare(directory, &settings).unwrap().is_none());

    let engine = Engine::open_with_options(
        directory,
        EngineOptions {
            replication: Some(options),
            ..EngineOptions::default()
        },
    )
    .unwrap();
    engine
        .write("cpu".parse().unwrap(), &nova_types::Point::new(1, 2.0))
        .unwrap();
    engine.move_logs_to_segments().unwrap();
    drop(engine);
    let kept: Vec<_> = std::fs::read_dir(directory.join("kept-logs"))
        .unwrap()
        .collect();
    assert_eq!(kept.len(), 1);

    let settings = ReplicationSettings {
        enabled: true,
        ..settings
    };
    let prepared = prepare(directory, &settings).unwrap().unwrap();
    assert_eq!(prepared.role(), Role::Primary);
    let replicated = prepared.positions().unwrap();
    assert_eq!(replicated.stream, options.stream);
    assert_eq!(replicated.term, options.term);
    assert!(replicated.keep_log_bytes >= 1 << 20);
}

/// Binds a port for a voter on IPv6's loopback address, which has ports of its own. Most other tests bind 127.0.0.1,
/// and one of them could take the port of a voter that is stopped and started again. Without IPv6, it is 127.0.0.1.
async fn bind_voter() -> TcpListener {
    match TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).await {
        Ok(listener) => listener,
        Err(_) => TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap(),
    }
}

/// Binds the address of a voter that was stopped. Another test that starts voters can have it for a while.
async fn bind_again(address: SocketAddr) -> TcpListener {
    let started = Instant::now();
    loop {
        match TcpListener::bind(address).await {
            Err(error)
                if error.kind() == ErrorKind::AddrInUse
                    && started.elapsed() < Duration::from_secs(20) =>
            {
                sleep(Duration::from_millis(50)).await;
            }
            result => return result.unwrap(),
        }
    }
}

/// What a build of the next version would speak: one more version of the protocol, and with `new_records` a newer kind
/// of record than this one.
fn next_version(new_records: bool) -> super::Speaks {
    super::Speaks {
        lowest: super::LOWEST_VERSION,
        highest: super::VERSION + 1,
        newest_record: NEWEST_RECORD + u8::from(new_records),
    }
}

async fn local_listener() -> TcpListener {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap()
}

/// A replica of the next version follows a primary of this one, with a copy first and then its changes, in the version
/// that both speak, and has every point with its value.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_newer_replica_follows_an_older_primary() {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    write(primary.address, "cpu", 1..=3).await;
    let replica = Server::start_speaking(
        local_listener().await,
        replica_directory.path(),
        &replica_settings(&primary),
        next_version(true),
    );
    write(primary.address, "cpu", 4..=6).await;
    wait_until("the replica has every point", || {
        replica.timestamps("cpu") == [1, 2, 3, 4, 5, 6]
    })
    .await;
    assert_eq!(replica.points("cpu"), primary.points("cpu"));
    let hub = replica.hub.as_ref().unwrap();
    assert_eq!(hub.test.joined.load(Ordering::Relaxed), super::VERSION);
    assert_eq!(primary_failure(&replica), None);
    replica.stop().await;
    primary.stop().await;
}

/// A replica of this version follows a primary of the next one, which speaks this version too and sends no kind of
/// record that the replica doesn't know.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_older_replica_follows_a_newer_primary_with_the_same_records() {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let primary = Server::start_speaking(
        local_listener().await,
        primary_directory.path(),
        &primary_settings(),
        next_version(false),
    );
    write(primary.address, "cpu", 1..=3).await;
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    write(primary.address, "cpu", 4..=6).await;
    wait_until("the replica has every point", || {
        replica.timestamps("cpu") == [1, 2, 3, 4, 5, 6]
    })
    .await;
    assert_eq!(replica.points("cpu"), primary.points("cpu"));
    let hub = replica.hub.as_ref().unwrap();
    assert_eq!(hub.test.joined.load(Ordering::Relaxed), super::VERSION);
    replica.stop().await;
    primary.stop().await;
}

/// Servers without a version in common don't replicate, and the replica says which one to upgrade.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn servers_without_a_common_version_say_which_to_upgrade() {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let primary = Server::start_speaking(
        local_listener().await,
        primary_directory.path(),
        &primary_settings(),
        super::Speaks {
            lowest: super::VERSION + 1,
            highest: super::VERSION + 1,
            newest_record: NEWEST_RECORD,
        },
    );
    write(primary.address, "cpu", 1..=1).await;
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    wait_until("the replica says why it can't follow", || {
        primary_failure(&replica).is_some_and(|failure| failure.contains("REPLICATION_VERSION"))
    })
    .await;
    let failure = primary_failure(&replica).unwrap();
    assert!(failure.contains("Upgrade the replica"), "{failure}");
    assert!(replica.timestamps("cpu").is_empty());
    replica.stop().await;
    primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_says_that_its_primary_is_full_and_joins_once_there_is_a_place() {
    let primary_directory = data_directory();
    let limits = ServerLimits {
        max_connections: 1,
        ..ServerLimits::default()
    };
    let primary = Server::start_limited(
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
        primary_directory.path(),
        &primary_settings(),
        EngineOptions::default(),
        Arc::default(),
        limits,
        |_| {},
    );
    write(primary.address, "cpu", 1..=3).await;
    // The place of the connection that wrote is free a moment after it was closed.
    let only = loop {
        let mut only = BufReader::new(TcpStream::connect(primary.address).await.unwrap());
        let mut answer = String::new();
        // A connection that is refused can be closed before the command is sent, or while its answer is read.
        let is_sent = only.write_all(b"PING\n").await.is_ok();
        if is_sent && only.read_line(&mut answer).await.is_ok() && answer == "PONG\n" {
            break only;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };

    let replica_directory = data_directory();
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    wait_until("the replica says why it can't join", || {
        primary_failure(&replica).is_some_and(|failure| failure.contains("TOO_MANY_CONNECTIONS"))
    })
    .await;
    assert!(replica.timestamps("cpu").is_empty());

    drop(only);
    wait_until("the replica has the points", || {
        replica.timestamps("cpu") == [1, 2, 3]
    })
    .await;
    assert_eq!(primary_failure(&replica), None);
    replica.stop().await;
    primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_follows_its_primary_and_refuses_writes() {
    let primary_directory = data_directory();
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    write(primary.address, "cpu", 1..=5).await;

    // A new replica gets what was written before, from the kept logs, and what is written after.
    let replica_directory = data_directory();
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    assert_eq!(replica.hub.as_ref().unwrap().role(), Role::Replica);
    wait_until("the replica has the first points", || {
        replica.timestamps("cpu") == [1, 2, 3, 4, 5]
    })
    .await;
    write(primary.address, "cpu", 6..=8).await;
    wait_until("the replica has the next points", || {
        replica.timestamps("cpu").len() == 8
    })
    .await;
    assert_eq!(
        replica.engine.replication_position(),
        primary.engine.replication_position()
    );
    let hub = primary.hub.as_ref().unwrap();
    wait_until("the primary knows what the replica confirmed", || {
        hub.replicas()
            .first()
            .is_some_and(|replica| replica.confirmed.get() == 8)
    })
    .await;

    // Writes, in both protocols, go to the primary.
    let answers = ask(replica.address, &["WRITE cpu 9 1.5", "RANGE cpu 0 100"]).await;
    let expected = format!(
        "ERR READ_ONLY this server is a replica; write to {}",
        primary.address
    );
    assert_eq!(answers[0], expected);
    assert!(answers[1].starts_with("POINTS 8 "), "{}", answers[1]);

    // A replica that restarts goes on where it was.
    replica.stop().await;
    write(primary.address, "cpu", 9..=10).await;
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    wait_until("the replica caught up after a restart", || {
        replica.timestamps("cpu").len() == 10
    })
    .await;
    assert_eq!(replica.engine.replication_position(), Some(10));

    replica.stop().await;
    primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replication_is_refused_where_it_cannot_work() {
    let plain_directory = data_directory();
    let plain = Server::start(plain_directory.path(), &ReplicationSettings::default()).await;
    assert!(plain.hub.is_none());
    let answers = ask(plain.address, &["REPLICATE 1 1", "REPLICATE 2"]).await;
    assert!(
        answers[0].starts_with("ERR REPLICATION_OFF "),
        "{}",
        answers[0]
    );
    assert!(answers[1].starts_with("ERR WRONG_ARITY "), "{}", answers[1]);

    let primary_directory = data_directory();
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    let answers = ask(primary.address, &["REPLICATE 4 5"]).await;
    assert!(
        answers[0].starts_with("ERR REPLICATION_VERSION "),
        "{}",
        answers[0]
    );
    assert!(
        answers[0].ends_with("Upgrade the primary"),
        "{}",
        answers[0]
    );
    // A replica that speaks more versions gets the highest that both speak.
    let answers = ask(primary.address, &["REPLICATE 1 5"]).await;
    assert!(answers[0].starts_with("OK 3 "), "{}", answers[0]);

    // A replica doesn't send to others, and says where its primary is.
    let replica_directory = data_directory();
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    let answers = ask(replica.address, &["REPLICATE 1 1"]).await;
    assert!(answers[0].starts_with("ERR NOT_PRIMARY "), "{}", answers[0]);
    assert!(answers[0].ends_with(&primary.address.to_string()));

    // A directory with data can't become a replica.
    let settings = replica_settings(&primary);
    let refused = prepare(plain_directory.path(), &settings);
    assert!(refused.is_err());

    replica.stop().await;
    primary.stop().await;
    plain.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_gets_the_data_from_before_replication_was_on() {
    let primary_directory = data_directory();
    let alone = Server::start(primary_directory.path(), &ReplicationSettings::default()).await;
    write(alone.address, "cpu", 1..=2).await;
    alone.stop().await;
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    write(primary.address, "cpu", 3..=3).await;

    // The logs that give changes positions lack the first two points, so the replica asks for a copy.
    let replica_directory = data_directory();
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    wait_until("the replica received a copy", || hub.has_copy()).await;
    drop(hub);
    replica.stop().await;
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    write(primary.address, "cpu", 4..=4).await;
    wait_until("the replica has every point", || {
        replica.timestamps("cpu") == [1, 2, 3, 4]
    })
    .await;
    replica.stop().await;

    // The primary keeps its place in the stream when it starts again.
    let position = primary.engine.replication_position();
    primary.stop().await;
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    assert_eq!(primary.engine.replication_position(), position);
    primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_gets_a_copy_once_the_logs_it_needs_are_gone() {
    // A primary that keeps no logs for replicas that were away.
    let primary_directory = data_directory();
    let settings = ReplicationSettings {
        log_bytes: Some(0),
        ..primary_settings()
    };
    // Small segments, so that logs are soon replaced, and the old ones go once their points are in segments.
    let mut options = EngineOptions::default();
    options.limits.memory.segment_points = 2;
    let primary = Server::start_with(primary_directory.path(), &settings, options).await;
    write(primary.address, "cpu", 1..=7).await;
    wait_until("the first changes are gone from the logs", || {
        primary.engine.find_change(0).unwrap().is_none()
    })
    .await;

    // A new replica needs the first changes, which only a copy has. Once it is there, the server stops.
    let replica_directory = data_directory();
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    wait_until("the replica received a copy", || hub.has_copy()).await;
    drop(hub);
    let monitor = Arc::clone(&replica.monitor);
    // By itself: a server that is asked to stop meanwhile doesn't start again.
    wait_until("the replica stopped to start again", || {
        replica.task.is_finished()
    })
    .await;
    replica.stop().await;
    assert!(
        replica_directory
            .path()
            .join(super::copy::INCOMING_NAME)
            .exists()
    );
    // While the copy goes in place, the server is starting, and nothing is wrong with it.
    assert_eq!(
        (monitor.health(), monitor.readiness()),
        (Ok(()), Err("starting"))
    );
    // What a voter stored, and changes that only an old primary had, outlive the data.
    let kept = ["VOTES", "FAILOVER_OFF", "replaced/1-x.changes"];
    std::fs::create_dir(replica_directory.path().join("replaced")).unwrap();
    for name in kept {
        std::fs::write(replica_directory.path().join(name), name).unwrap();
    }

    // At its next start, the copy takes the place of its data, and it follows from where the copy ends. The process
    // stays the same, and so does what it knows about its health.
    let replica = Server::start_again(
        replica_directory.path(),
        &replica_settings(&primary),
        monitor,
    )
    .await;
    assert!(
        !replica_directory
            .path()
            .join(super::copy::INCOMING_NAME)
            .exists()
    );
    assert!(
        replica_directory
            .path()
            .join(super::copy::COPIED_NAME)
            .exists()
    );
    for name in kept {
        assert_eq!(
            std::fs::read_to_string(replica_directory.path().join(name)).unwrap(),
            name
        );
    }
    wait_until(
        "the replica has the points of the copy and after it",
        || replica.timestamps("cpu") == [1, 2, 3, 4, 5, 6, 7],
    )
    .await;
    assert_eq!(replica.monitor.health(), Ok(()));
    wait_until("the replica is ready", || {
        replica.monitor.readiness().is_ok()
    })
    .await;
    assert_eq!(replica.monitor.primary_readiness(), Err("not the primary"));
    write(primary.address, "cpu", 8..=9).await;
    wait_until("the replica follows after the copy", || {
        replica.timestamps("cpu").len() == 9
    })
    .await;
    assert_eq!(
        replica.engine.replication_position(),
        primary.engine.replication_position()
    );
    // The primary deleted the copy once it was sent.
    wait_until("the primary deleted the copy", || {
        !has_copies(primary_directory.path())
    })
    .await;

    // A restart goes on where the replica was, also before anything follows the copy.
    replica.stop().await;
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    write(primary.address, "cpu", 10..=10).await;
    wait_until("the replica caught up after a restart", || {
        replica.timestamps("cpu").len() == 10
    })
    .await;

    replica.stop().await;
    primary.stop().await;
}

/// Returns whether a primary keeps copies for replicas.
fn has_copies(directory: &Path) -> bool {
    let copies = directory.join(nova_engine::COPIES_DIRECTORY_NAME);
    let mut names = std::fs::read_dir(copies)
        .unwrap()
        .map(|entry| entry.unwrap().file_name());
    names.any(|name| name.to_string_lossy().starts_with("copy-"))
}

/// Returns the oldest segment in a directory of segments, if there is one.
fn oldest_segment(segments: &Path) -> Option<std::path::PathBuf> {
    let entries = std::fs::read_dir(segments).ok()?;
    let mut found: Vec<_> = entries
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.extension().is_some_and(|extension| extension == "seg"))
        .collect();
    found.sort();
    found.into_iter().next()
}

/// Returns the times that a query of all points of `cpu` says it lacks.
fn lacked(engine: &Engine) -> Vec<(i64, i64)> {
    use nova_query::{Cancellation, Limits, Operation, Query, TimeRange};
    let range = TimeRange::new(i64::MIN, i64::MAX).unwrap();
    let selector: nova_types::Selector = "cpu".parse().unwrap();
    let query = Query::new(selector, range, Operation::Points).unwrap();
    let result = engine
        .query(&query, &Limits::default(), &Cancellation::new())
        .unwrap();
    let ranges = result.incomplete.iter();
    ranges
        .map(|lacked| (lacked.range.start(), lacked.range.end()))
        .collect()
}

/// A primary that can't read a segment gives a replica a copy without it, and with notes that say what it had. The
/// replica's answers lack the same points, and say so, as those of the primary do.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_says_what_its_copy_lacks_as_the_primary_does() {
    let primary_directory = data_directory();
    let settings = ReplicationSettings {
        log_bytes: Some(0),
        ..primary_settings()
    };
    let options = || {
        let mut options = EngineOptions::default();
        options.limits.memory.segment_points = 2;
        options
    };
    let primary = Server::start_with(primary_directory.path(), &settings, options()).await;
    write(primary.address, "cpu", 1..=7).await;
    let segments = primary_directory.path().join("segments");
    wait_until("the oldest segment has a copy of its index", || {
        oldest_segment(&segments).is_some_and(|path| path.with_extension("index").exists())
    })
    .await;
    wait_until("the first changes are gone from the logs", || {
        primary.engine.find_change(0).unwrap().is_none()
    })
    .await;
    primary.stop().await;
    // The copy of its index still says what it had.
    std::fs::remove_file(oldest_segment(&segments).unwrap()).unwrap();
    let primary = Server::start_with(primary_directory.path(), &settings, options()).await;
    let lacked_on_primary = lacked(&primary.engine);
    assert!(!lacked_on_primary.is_empty());

    let replica_directory = data_directory();
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    wait_until("the replica received a copy", || hub.has_copy()).await;
    drop(hub);
    let monitor = Arc::clone(&replica.monitor);
    replica.stop().await;
    let replica = Server::start_again(
        replica_directory.path(),
        &replica_settings(&primary),
        monitor,
    )
    .await;
    let on_primary = primary.timestamps("cpu");
    assert!(on_primary.len() < 7, "{on_primary:?}");
    wait_until("the replica has the copy", || {
        replica.timestamps("cpu") == on_primary
    })
    .await;
    assert_eq!(lacked(&replica.engine), lacked_on_primary);
    replica.stop().await;
    primary.stop().await;
}

/// What a replica noted about a change of its primary that it refused.
fn refused_of(directory: &Path) -> Option<super::refused::Refused> {
    super::refused::Refused::read(directory).unwrap()
}

fn primary_failure(server: &Server) -> Option<String> {
    let report = server.hub.as_ref().unwrap().report();
    report.primary.and_then(|primary| primary.failure)
}

/// Starts a primary with points 1 and 2, and a replica that has them.
async fn primary_and_replica(
    primary_directory: &Path,
    replica_directory: &Path,
) -> (Server, Server) {
    let primary = Server::start(primary_directory, &primary_settings()).await;
    write(primary.address, "cpu", 1..=2).await;
    let replica = Server::start(replica_directory, &replica_settings(&primary)).await;
    wait_until("the replica follows", || {
        replica.timestamps("cpu") == [1, 2]
    })
    .await;
    (primary, replica)
}

/// A primary may write kinds of records that an older replica can't read, so it refuses one that knows fewer, with a
/// code of its own. The replica keeps its data, tries again, and follows by itself once it is upgraded.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_older_replica_is_refused_until_it_is_upgraded() {
    let primary_directory = data_directory();
    let replica_directory = data_directory();
    let (primary, replica) =
        primary_and_replica(primary_directory.path(), replica_directory.path()).await;
    // The primary is upgraded to a build with a newer kind of record first, which is the wrong order.
    replica.stop().await;
    let newer = NEWEST_RECORD + 1;
    let primary_hub = primary.hub.as_ref().unwrap();
    primary_hub.newest_record.store(newer, Ordering::Relaxed);
    write(primary.address, "cpu", 3..=3).await;
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    wait_until("the primary refuses the replica", || {
        primary_failure(&replica).is_some_and(|failure| failure.contains("REPLICA_TOO_OLD"))
    })
    .await;
    let failure = primary_failure(&replica).unwrap();
    for expected in [
        "Upgrade the replica",
        "upgraded before their primary",
        "keeps its data",
    ] {
        assert!(failure.contains(expected), "{failure}");
    }
    assert_eq!(replica.timestamps("cpu"), [1, 2]);
    assert!(primary_hub.replicas().is_empty());

    // Upgraded, it follows without anything done by hand on the primary.
    let replica_hub = replica.hub.as_ref().unwrap();
    replica_hub.newest_record.store(newer, Ordering::Relaxed);
    wait_until("the upgraded replica follows", || {
        replica.timestamps("cpu") == [1, 2, 3]
    })
    .await;
    // Such as a series with the longest names, which needs the newer kind of record.
    let long = format!(r#"m{{"a b"="x\ny",v="{}"}}"#, "x".repeat(12_270));
    write(primary.address, &long, 1..=1).await;
    wait_until("the replica has the longest series", || {
        replica.timestamps(&long) == [1]
    })
    .await;
    // And a rule from one series into another, which needs the third.
    let (source, destination): (SeriesKey, SeriesKey) =
        ("cpu".parse().unwrap(), "cpu_min".parse().unwrap());
    let description = nova_engine::Description::default();
    primary
        .engine
        .create_series(destination.clone(), description)
        .unwrap();
    let function = nova_engine::RollupFunctions::MIN;
    primary
        .engine
        .create_rule(&source, &destination, function, 60_000)
        .unwrap();
    wait_until("the replica has the rule", || {
        replica.engine.rules_of_series(&destination).source.as_ref() == Some(&source)
    })
    .await;
    replica.stop().await;
    primary.stop().await;
}

/// Lets a replica refuse the next change of `primary`, and waits until it received a copy for that. Starts it again,
/// as the server does then.
async fn refuse_until_copied(
    primary: &Server,
    replica: Server,
    directory: &Path,
    timestamp: i64,
) -> Server {
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    hub.store_fails.store(1, Ordering::Relaxed);
    write(primary.address, "cpu", timestamp..=timestamp).await;
    wait_until("the replica received a copy", || hub.has_copy()).await;
    drop(hub);
    let monitor = Arc::clone(&replica.monitor);
    replica.stop().await;
    Server::start_again(directory, &replica_settings(primary), monitor).await
}

/// A replica that refuses a change of its primary can't store anything after it. It asks for a new copy, which has
/// the change, and follows after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_that_refuses_a_change_gets_a_new_copy() {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let (primary, replica) =
        primary_and_replica(primary_directory.path(), replica_directory.path()).await;
    let after = replica.engine.replication_position().unwrap();
    let replica = refuse_until_copied(&primary, replica, replica_directory.path(), 3).await;
    let refused = refused_of(replica_directory.path()).unwrap();
    assert_eq!(
        (
            refused.after,
            refused.code.as_str(),
            refused.copies,
            refused.asked
        ),
        (after, "RULE_LIMIT", 1, true)
    );
    wait_until("the replica has the copy", || {
        replica.timestamps("cpu") == [1, 2, 3]
    })
    .await;

    // Once it stored a change after the one it refused, the next refusal is the first one again.
    write(primary.address, "cpu", 4..=4).await;
    wait_until("the replica forgot the refusal", || {
        refused_of(replica_directory.path()).is_none()
    })
    .await;
    assert_eq!(replica.timestamps("cpu"), [1, 2, 3, 4]);
    assert_eq!(primary_failure(&replica), None);
    replica.stop().await;
    primary.stop().await;
}

/// A refusal that comes back after the copy waits longer before each copy, and goes on by itself. The count outlives
/// the copy and a restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_that_comes_back_after_a_copy_waits_before_the_next_one() {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let (primary, replica) =
        primary_and_replica(primary_directory.path(), replica_directory.path()).await;
    let replica = refuse_until_copied(&primary, replica, replica_directory.path(), 3).await;
    wait_until("the replica has the copy", || {
        replica.timestamps("cpu") == [1, 2, 3]
    })
    .await;

    // The next change is refused too, before the replica stored any after the first one.
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    hub.store_fails.store(1, Ordering::Relaxed);
    write(primary.address, "cpu", 4..=4).await;
    wait_until("the replica counted the second copy", || {
        refused_of(replica_directory.path()).is_some_and(|refused| refused.copies == 2)
            && primary_failure(&replica).is_some_and(|failure| failure.contains("number 2"))
    })
    .await;
    let refused = refused_of(replica_directory.path()).unwrap();
    assert!(!refused.asked);
    assert!(!hub.has_copy());
    let due = refused.due_ms;
    let failure = primary_failure(&replica).unwrap();
    assert!(
        failure.contains("refused the primary's change after position"),
        "{failure}"
    );
    assert!(failure.contains("with RULE_LIMIT"), "{failure}");
    assert!(failure.contains("asks for a new copy in"), "{failure}");
    // It keeps its data meanwhile.
    assert_eq!(replica.timestamps("cpu"), [1, 2, 3]);

    // A restart in between keeps the count and the time that the copy is due, and then it asks for that copy.
    drop(hub);
    replica.stop().await;
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    wait_until("the replica received the second copy", || hub.has_copy()).await;
    let refused = refused_of(replica_directory.path()).unwrap();
    assert_eq!(
        (refused.copies, refused.asked, refused.due_ms),
        (2, true, due)
    );
    assert!(
        super::refused::now_ms() >= due,
        "the copy came before it was due"
    );
    drop(hub);
    let monitor = Arc::clone(&replica.monitor);
    replica.stop().await;
    let replica = Server::start_again(
        replica_directory.path(),
        &replica_settings(&primary),
        monitor,
    )
    .await;
    wait_until("the replica has the second copy", || {
        replica.timestamps("cpu") == [1, 2, 3, 4]
    })
    .await;
    write(primary.address, "cpu", 5..=5).await;
    wait_until("the replica forgot the refusal", || {
        refused_of(replica_directory.path()).is_none()
    })
    .await;
    replica.stop().await;
    primary.stop().await;
}

/// A replica that fails to store a change tries it again: that can work, and a copy wouldn't help.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_that_fails_to_store_a_change_asks_for_no_copy() {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let (primary, replica) =
        primary_and_replica(primary_directory.path(), replica_directory.path()).await;
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    hub.store_fails.store(2, Ordering::Relaxed);
    write(primary.address, "cpu", 3..=3).await;
    wait_until("the replica failed to store it", || {
        primary_failure(&replica).is_some_and(|failure| failure.contains("almost full"))
    })
    .await;
    assert_eq!(refused_of(replica_directory.path()), None);
    assert!(
        !replica_directory
            .path()
            .join(super::rejoin::COPY_WANTED_NAME)
            .exists()
    );
    hub.store_fails.store(0, Ordering::Relaxed);
    wait_until("the replica stored it after all", || {
        replica.timestamps("cpu") == [1, 2, 3]
    })
    .await;
    assert!(!hub.has_copy());
    drop(hub);
    replica.stop().await;
    primary.stop().await;
}

/// Returns the changes of an engine's stream, from the first.
fn all_changes(engine: &Engine) -> Vec<Vec<u8>> {
    let mut cursor = engine.find_change(0).unwrap().expect("the logs have it");
    let mut payloads = Vec::new();
    loop {
        let before = payloads.len();
        engine
            .read_changes(&mut cursor, 1 << 20, &mut payloads)
            .unwrap();
        if payloads.len() == before {
            return payloads;
        }
    }
}

/// A replica that stored a change, but whose disk failed to make it durable, joins again and goes on from the position
/// that it has: it has each change once, with the primary's positions, live and after a restart, and needs no copy.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_whose_confirmation_failed_goes_on_from_its_position() {
    use nova_wal::no_space::{Fault, NoSpace};

    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let (primary, replica) =
        primary_and_replica(primary_directory.path(), replica_directory.path()).await;
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    let (no_space, watch) = NoSpace::watch(replica_directory.path(), Fault::Never);
    // Only that of the log after the change, not one of the background thread, which can come at any time.
    no_space.fail_next_where(|what, callers| {
        let is_log = what.strip_prefix("file ").is_some_and(|name| {
            name.starts_with("nova-")
                && Path::new(name)
                    .extension()
                    .is_some_and(|kind| kind == "wal")
        });
        is_log && callers.iter().any(|name| name.ends_with("::apply_changes"))
    });
    // Another thread can make a change durable before apply_changes asks for that, which then needs no space. So the
    // primary writes until one synchronization of apply_changes failed.
    let mut last = 2;
    while no_space.failed().is_none() {
        assert!(
            last < 50,
            "no synchronization of a change failed: {:?}",
            no_space.seen()
        );
        last += 1;
        write(primary.address, "cpu", last..=last).await;
        wait_until("the change or the failed synchronization", || {
            no_space.failed().is_some() || replica.timestamps("cpu").contains(&last)
        })
        .await;
    }
    // The synchronization of the replica's log after it wrote the change. Only `append_frames` lets `append_all` ask for
    // one, and it has no name of its own in an optimized program.
    let failed = no_space.failed().unwrap();
    assert!(failed.starts_with("file nova-"), "{failed}");
    assert!(failed.contains("append_all"), "{failed}");
    let end = last + 3;
    write(primary.address, "cpu", last + 1..=end).await;
    let expected: Vec<i64> = (1..=end).collect();
    let check = |replica: &Server, when: &str| {
        let position = primary.engine.replication_position();
        assert_eq!(replica.engine.replication_position(), position, "{when}");
        assert_eq!(replica.timestamps("cpu"), expected, "{when}");
        assert_eq!(
            all_changes(&replica.engine),
            all_changes(&primary.engine),
            "{when}"
        );
    };
    wait_until("the replica has every change", || {
        replica.timestamps("cpu").len() == expected.len()
            && replica.engine.replication_position() == primary.engine.replication_position()
    })
    .await;
    check(&replica, "live");
    assert!(!hub.has_copy());
    drop((hub, watch));
    replica.stop().await;

    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    check(&replica, "after a restart");
    assert!(!replica.hub.as_ref().unwrap().has_copy());
    replica.stop().await;
    primary.stop().await;
}

/// A note of a refused change, as a replica writes it, with the next copy due in ten years.
fn refused_years_ahead(primary: String, after: u64, copies: u32) -> super::refused::Refused {
    super::refused::Refused {
        primary,
        after,
        code: "RULE_LIMIT".to_owned(),
        text: "too many rules".to_owned(),
        copies,
        due_ms: super::refused::now_ms() + 10 * 365 * 24 * 60 * 60 * 1000,
        asked: false,
    }
}

/// The time that the next copy is due comes from the clock. If that was far ahead when it was written, and is right
/// again after a restart, the replica still waits no longer than the wait for its count.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_clock_that_was_ahead_holds_back_no_copy() {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let (primary, replica) =
        primary_and_replica(primary_directory.path(), replica_directory.path()).await;
    let after = replica.engine.replication_position().unwrap();
    let address = replica.hub.as_ref().unwrap().primary_address();
    replica.stop().await;
    refused_years_ahead(address, after, 3)
        .write(replica_directory.path())
        .unwrap();

    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    wait_until("the replica received the copy", || hub.has_copy()).await;
    let refused = refused_of(replica_directory.path()).unwrap();
    assert_eq!((refused.copies, refused.asked), (3, true));
    assert!(refused.due_ms <= super::refused::now_ms());
    drop(hub);
    replica.stop().await;
    primary.stop().await;
}

/// A replica that waits after copies that failed their check says so, with how many, why, and when it joins again, and
/// then follows its primary.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_that_waits_after_bad_copies_says_why_and_then_follows() {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let (primary, replica) =
        primary_and_replica(primary_directory.path(), replica_directory.path()).await;
    replica.stop().await;
    let wait_ms = 4000;
    let bad = super::bad_copy::BadCopies {
        copies: 2,
        due_ms: super::refused::now_ms() + wait_ms,
        wait_ms,
        reason: "CORRUPT a segment doesn't match its checksum".to_owned(),
    };
    bad.write(replica_directory.path()).unwrap();

    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    let shown = &ask(replica.address, &["REPLICA"]).await[0];
    assert!(
        shown.contains(" copy_failed_checks=2 ") && shown.contains(" copy_next_try_ms="),
        "{shown}"
    );
    wait_until("the replica says why it waits", || {
        hub.report().primary.is_some_and(|primary| {
            primary.failure.is_some_and(|failure| {
                failure.contains("failed its check") && failure.contains("checksum")
            })
        })
    })
    .await;
    let status = hub.report().describe();
    assert!(
        status
            .iter()
            .any(|(name, text)| name == "copy_failed_check" && text.contains("copy number 2")),
        "{status:?}"
    );
    assert!(hub.report().is_failing());
    wait_until("the replica follows again", || hub.following().connected).await;
    let report = hub.report();
    let primary_report = report.primary.as_ref().unwrap();
    assert!(primary_report.bad_copies.is_none() && primary_report.failure.is_none());
    drop((hub, report));
    replica.stop().await;
    primary.stop().await;
}

/// A refusal belongs to the primary that sent the change. Another one may not have it, so the replica joins that one at
/// once, without a copy, and keeps the count. A server that is not a replica forgets the refusal, after a promotion as
/// well as at a start.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_of_another_primary_holds_back_nothing_and_ends_with_a_promotion() {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let (primary, replica) =
        primary_and_replica(primary_directory.path(), replica_directory.path()).await;
    replica.stop().await;
    // Its count waits 8 seconds, and it is never past the position.
    refused_years_ahead("198.51.100.1:7379".to_owned(), u64::MAX / 2, 9)
        .write(replica_directory.path())
        .unwrap();

    let started = Instant::now();
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    write(primary.address, "cpu", 3..=3).await;
    wait_until("the replica follows", || {
        replica.timestamps("cpu") == [1, 2, 3]
    })
    .await;
    // Had it waited for its count, it would follow no sooner than that wait after it started, however fast the machine.
    assert!(
        started.elapsed() < super::refused::MAX_WAIT,
        "the replica waited for the copy of another primary"
    );
    assert!(!replica.hub.as_ref().unwrap().has_copy());
    assert!(
        !replica_directory
            .path()
            .join(super::rejoin::COPY_WANTED_NAME)
            .exists()
    );
    assert_eq!(
        refused_of(replica_directory.path()).map(|refused| refused.copies),
        Some(9)
    );

    let started = Instant::now();
    while !ask(replica.address, &["REPLICA"]).await[0].contains(" connected=true ") {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "waited for: the replica is connected"
        );
        sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(ask(replica.address, &["REPLICA PROMOTE"]).await, ["OK"]);
    wait_until("the new primary forgot the refusal", || {
        refused_of(replica_directory.path()).is_none()
    })
    .await;
    replica.stop().await;
    primary.stop().await;

    // A start as the primary forgets it as well.
    let directory = data_directory();
    refused_years_ahead("198.51.100.1:7379".to_owned(), 0, 2)
        .write(directory.path())
        .unwrap();
    let server = Server::start(directory.path(), &primary_settings()).await;
    wait_until("the primary forgot the refusal", || {
        refused_of(directory.path()).is_none()
    })
    .await;
    server.stop().await;
}

/// A replica that refused a change and asked for a copy can still be promoted with its old data while its primary is
/// gone. The refusal and the copy that it asked for go with the old primary.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_that_asked_for_a_copy_after_a_refusal_forgets_both_when_forced_to_be_the_primary()
 {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let (primary, replica) =
        primary_and_replica(primary_directory.path(), replica_directory.path()).await;
    let after = replica.engine.replication_position().unwrap();
    let address = replica.hub.as_ref().unwrap().primary_address();
    let settings = replica_settings(&primary);
    replica.stop().await;
    primary.stop().await;
    let refused = super::refused::Refused {
        asked: true,
        ..refused_years_ahead(address, after, 3)
    };
    refused.write(replica_directory.path()).unwrap();
    let wanted = replica_directory
        .path()
        .join(super::rejoin::COPY_WANTED_NAME);
    std::fs::write(&wanted, b"").unwrap();

    let replica = Server::start(replica_directory.path(), &settings).await;
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    wait_until("the replica read the note", || {
        hub.following().refused.is_some()
    })
    .await;
    let answer = &ask(replica.address, &["REPLICA PROMOTE FORCE"]).await[0];
    assert!(
        answer.starts_with("OK this server goes on with its own data"),
        "{answer}"
    );
    assert_eq!(hub.role(), Role::Primary);
    assert_eq!(refused_of(replica_directory.path()), None);
    assert!(hub.following().refused.is_none());
    assert!(!wanted.exists());
    assert_eq!(replica.timestamps("cpu"), [1, 2]);
    write(replica.address, "cpu", 3..=3).await;
    assert_eq!(replica.timestamps("cpu"), [1, 2, 3]);
    drop(hub);
    replica.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_promoted_after_a_copy_is_ready_as_the_primary() {
    let primary_directory = data_directory();
    let settings = ReplicationSettings {
        log_bytes: Some(0),
        ..primary_settings()
    };
    let mut options = EngineOptions::default();
    options.limits.memory.segment_points = 2;
    let primary = Server::start_with(primary_directory.path(), &settings, options).await;
    write(primary.address, "cpu", 1..=7).await;
    wait_until("the first changes are gone from the logs", || {
        primary.engine.find_change(0).unwrap().is_none()
    })
    .await;
    let replica_directory = data_directory();
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    wait_until("the replica received a copy", || hub.has_copy()).await;
    drop(hub);
    let monitor = Arc::clone(&replica.monitor);
    replica.stop().await;
    let replica = Server::start_again(
        replica_directory.path(),
        &replica_settings(&primary),
        monitor,
    )
    .await;
    // Its points came with the copy. It can hand over only once it is connected to the primary again, and it promotes
    // without a warning only once the primary's first STATE told it how far behind it is.
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    wait_until("the replica heard the primary's state", || {
        hub.report()
            .primary
            .is_some_and(|primary| primary.behind_changes.is_some())
    })
    .await;
    drop(hub);

    // A load balancer sends writes to the new primary once it says that it is ready to be one.
    assert_eq!(ask(replica.address, &["REPLICA PROMOTE"]).await, ["OK"]);
    wait_until("the new primary is ready", || {
        replica.monitor.primary_readiness().is_ok()
    })
    .await;
    replica.stop().await;
    primary.stop().await;
}

/// A replica that has nothing to follow from yet, for tests that need its hub but no server.
fn idle_replica(directory: &Path) -> (Arc<Engine>, Arc<Hub>) {
    let settings = ReplicationSettings {
        replica_of: Some("127.0.0.1:9".to_owned()),
        replica_name: Some("test".to_owned()),
        ..ReplicationSettings::default()
    };
    let prepared = prepare(directory, &settings).unwrap().unwrap();
    let mut options = EngineOptions::default();
    prepared.set_options(&mut options);
    let engine = Arc::new(Engine::open_with_options(directory, options).unwrap());
    let hub = Hub::start(prepared, &engine);
    (engine, hub)
}

#[tokio::test]
async fn a_stop_that_was_asked_for_ends_the_server_also_when_a_copy_completes() {
    // The stop comes first, and the copy completes before the task that receives it has stopped.
    let directory = data_directory();
    let (_engine, hub) = idle_replica(directory.path());
    crate::until_copied(async { Ok(()) }, Some(Arc::clone(&hub)))
        .await
        .unwrap();
    hub.copy_is_ready();
    assert!(hub.has_copy());
    assert!(!hub.starts_again());

    // Without a stop, the server starts again to put the copy in place.
    let directory = data_directory();
    let (_engine, hub) = idle_replica(directory.path());
    let stop = std::future::pending::<anyhow::Result<()>>();
    let waiting = tokio::spawn(crate::until_copied(stop, Some(Arc::clone(&hub))));
    hub.copy_is_ready();
    waiting.await.unwrap().unwrap();
    assert!(hub.starts_again());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deletions_and_retention_rules_reach_a_replica() {
    let primary_directory = data_directory();
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    write(primary.address, "cpu", 1..=5).await;
    let replica_directory = data_directory();
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;

    let answers = ask(
        primary.address,
        &[
            "DELETE cpu 2 3",
            "RETENTION SET mem 3650d",
            "DELETE MATCHING cpu 5 5",
        ],
    )
    .await;
    assert!(
        answers.iter().all(|answer| answer.starts_with("OK")),
        "{answers:?}"
    );
    write(primary.address, "cpu", 6..=6).await;
    wait_until("the replica has the deletions", || {
        replica.timestamps("cpu") == [1, 4, 6]
    })
    .await;
    assert_eq!(replica.engine.retention_rules().len(), 1);
    assert_eq!(
        replica.engine.replication_position(),
        primary.engine.replication_position()
    );

    // A replica that restarts keeps them, and doesn't carry them out again.
    replica.stop().await;
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    write(primary.address, "cpu", 2..=2).await;
    wait_until("the replica caught up after a restart", || {
        replica.timestamps("cpu") == [1, 2, 4, 6]
    })
    .await;
    assert_eq!(replica.engine.retention_rules().len(), 1);

    replica.stop().await;
    primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn both_sides_report_how_far_the_replica_is_behind() {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    write(primary.address, "cpu", 1..=5).await;
    let settings = ReplicationSettings {
        max_lag_ms: 3_000,
        ..replica_settings(&primary)
    };
    let replica = Server::start(replica_directory.path(), &settings).await;
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    wait_until("the replica hears that it is up to date", || {
        let report = hub.report();
        report.primary.unwrap().behind_changes == Some(0) && report.position == Some(5)
    })
    .await;
    let primary_hub = Arc::clone(primary.hub.as_ref().unwrap());
    wait_until("the primary hears it too", || {
        let replicas = primary_hub.report().replicas;
        replicas.len() == 1 && replicas[0].behind_changes == 0
    })
    .await;

    let report = hub.report().primary.unwrap();
    assert!(report.connected);
    assert!(report.behind_ms.unwrap() < 3_000);
    assert_eq!(replica.monitor.readiness(), Ok(()));
    // Also while the state is held, as it is while it is written to a disk that may hang.
    let held = hub.lock_state();
    let (answer, answered) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let answers = (
                replica.monitor.readiness(),
                replica.monitor.primary_readiness(),
            );
            let _ = answer.send(answers);
        });
        let answers = answered.recv_timeout(Duration::from_secs(5));
        drop(held);
        assert_eq!(answers, Ok((Ok(()), Err("not the primary"))));
    });
    // scripts/install.sh relies on this text to restart a replica.
    assert_eq!(replica.monitor.primary_readiness(), Err("not the primary"));
    assert_eq!(primary.monitor.primary_readiness(), Ok(()));
    let metrics = replica.monitor.exposition();
    for line in [
        "nova_replication_role{role=\"replica\"} 1",
        "nova_replication_role{role=\"primary\"} 0",
        "nova_replica_lag_changes 0",
        "nova_replication_copies_total ",
        "nova_failing{task=\"replication\"} 0",
    ] {
        assert!(metrics.contains(line), "{line} in:\n{metrics}");
    }
    let metrics = primary.monitor.exposition();
    for line in [
        "nova_replication_role{role=\"primary\"} 1",
        "nova_replicas 1",
        "nova_replica_lag_changes{replica=\"test\"} 0",
        "nova_replication_position 5",
        "nova_replication_log_limit_bytes ",
    ] {
        assert!(metrics.contains(line), "{line} in:\n{metrics}");
    }
    assert!(
        replica
            .monitor
            .describe()
            .contains("primary_connected: true")
    );

    // Cut off, the replica falls behind by the clock, and a load balancer should stop sending it reads.
    drop(primary_hub);
    primary.stop().await;
    wait_until("the replica is no longer ready", || {
        replica.monitor.readiness().is_err()
    })
    .await;
    let metrics = replica.monitor.exposition();
    assert!(metrics.contains("nova_failing{task=\"replication\"} 1"));
    // It still answers queries.
    assert_eq!(replica.timestamps("cpu"), [1, 2, 3, 4, 5]);
    drop(hub);
    replica.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_planned_promotion_loses_nothing_and_the_old_primary_refuses_writes() {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    write(primary.address, "cpu", 1..=5).await;
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    wait_until("the replica is up to date", || {
        replica.timestamps("cpu").len() == 5
    })
    .await;
    let answers = ask(
        primary.address,
        &["REPLICA PROMOTE", "REPLICA promote force now"],
    )
    .await;
    assert_eq!(
        answers[0],
        "ERR NOT_REPLICA this server is the primary already"
    );
    assert!(
        answers[1].starts_with("ERR INVALID_ARGUMENT unknown form of REPLICA"),
        "{}",
        answers[1]
    );

    assert_eq!(ask(replica.address, &["REPLICA PROMOTE"]).await, ["OK"]);
    let (old, new) = (primary.hub.as_ref().unwrap(), replica.hub.as_ref().unwrap());
    assert_eq!(new.role(), Role::Primary);
    wait_until("the old primary hears it", || old.role() == Role::Replaced).await;
    // Both agree on the terms: the second begins after the last change of the first.
    let terms = new.lock_state().terms.clone();
    assert_eq!(terms.last().number, 2);
    assert_eq!(terms.last().start.get(), 5);
    assert_eq!(old.lock_state().terms, terms);
    assert_replaced_names_no_primary(primary.address).await;
    let (role, info) = shown_to_redis(replica.address).await;
    assert_eq!(
        (role.as_deref(), info[1].as_str()),
        (Some("master"), "role:master")
    );

    write(replica.address, "cpu", 6..=6).await;
    assert_eq!(replica.timestamps("cpu"), [1, 2, 3, 4, 5, 6]);
    let answers = ask(primary.address, &["WRITE cpu 7 1.5", "REPLICA"]).await;
    assert_eq!(
        answers[0],
        "ERR REPLACED another server took over: the replica test. This one accepts no writes"
    );
    assert!(
        answers[1].starts_with("REPLICA role=replaced position=5 "),
        "{}",
        answers[1]
    );
    let answer = &ask(replica.address, &["REPLICA"]).await[0];
    assert!(
        answer.starts_with("REPLICA role=primary position=6 "),
        "{answer}"
    );

    // The old primary keeps refusing writes after a restart.
    primary.stop().await;
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    assert_eq!(primary.hub.as_ref().unwrap().role(), Role::Replaced);
    let answer = &ask(primary.address, &["WRITE cpu 7 1.5"]).await[0];
    assert!(answer.starts_with("ERR REPLACED"), "{answer}");
    primary.stop().await;
    replica.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_its_primary_a_replica_is_only_promoted_with_force() {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    write(primary.address, "cpu", 1..=5).await;
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    wait_until("the replica hears that it is up to date", || {
        hub.report().primary.unwrap().behind_changes == Some(0)
    })
    .await;
    let address = primary.address;
    primary.stop().await;
    wait_until("the replica notices", || !hub.following().connected).await;

    let answer = &ask(replica.address, &["REPLICA PROMOTE"]).await[0];
    let expected = format!(
        "ERR PRIMARY_UNREACHABLE {address} doesn't answer. This replica has everything up to "
    );
    assert!(answer.starts_with(&expected), "{answer}");
    assert!(
        answer.ends_with("Make sure that the old server is off, then use REPLICA PROMOTE FORCE")
    );
    assert_eq!(hub.role(), Role::Replica);

    assert_eq!(
        ask(replica.address, &["replica promote force"]).await,
        ["OK"]
    );
    assert_eq!(hub.role(), Role::Primary);
    write(replica.address, "cpu", 6..=7).await;
    assert_eq!(replica.timestamps("cpu"), [1, 2, 3, 4, 5, 6, 7]);
    drop(hub);
    replica.stop().await;

    // A replica that never had the data of a primary can't become one.
    let directory = data_directory();
    let settings = ReplicationSettings {
        replica_of: Some(address.to_string()),
        ..ReplicationSettings::default()
    };
    let replica = Server::start(directory.path(), &settings).await;
    let answer = &ask(replica.address, &["REPLICA PROMOTE FORCE"]).await[0];
    assert!(answer.starts_with("ERR COPY_INCOMPLETE"), "{answer}");
    replica.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_whose_default_limit_differs_says_so_and_doesnt_stand() {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    // A hundred years keeps the points of 1970 that the test writes.
    let century = Retention::from_millis(100 * 365 * 24 * 60 * 60 * 1000);
    let options = EngineOptions {
        retention: Some(century),
        ..EngineOptions::default()
    };
    let primary = Server::start_with(primary_directory.path(), &primary_settings(), options).await;
    write(primary.address, "cpu", 1..=5).await;
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    wait_until("the replica hears from its primary", || {
        hub.report().primary.unwrap().behind_changes == Some(0)
    })
    .await;
    let unfit = "its default limit is forever, and the primary's is 36500d";
    assert_eq!(hub.fit(), Fit::Unfit(unfit.to_owned()));
    let report = hub.report();
    let off = report.primary.as_ref().unwrap().clock_off_ms.unwrap();
    assert!(off.abs() < 5_000, "{off}");
    assert!(
        report
            .describe()
            .contains(&("unfit_to_promote".to_owned(), unfit.to_owned()))
    );
    let shown = &ask(replica.address, &["REPLICA"]).await[0];
    assert!(shown.contains(" clock_off_ms="), "{shown}");
    assert!(shown.contains(" fits_primary=false"), "{shown}");
    // The primary's own answer has neither, since it follows nobody.
    let shown = &ask(primary.address, &["REPLICA"]).await[0];
    assert!(!shown.contains("clock_off_ms"), "{shown}");

    // A person may still promote it, and hears why that may delete points.
    let answer = &ask(replica.address, &["REPLICA PROMOTE"]).await[0];
    assert_eq!(
        answer,
        &format!("OK {unfit}. It deletes expired points by both once expiry_delay_ms is over")
    );
    assert_eq!(hub.role(), Role::Primary);
    drop(hub);
    replica.stop().await;
    primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_that_hands_over_refuses_writes_until_the_replica_gives_up() {
    let directory = data_directory();
    let primary = Server::start(directory.path(), &primary_settings()).await;
    write(primary.address, "cpu", 1..=3).await;
    let hub = Arc::clone(primary.hub.as_ref().unwrap());
    let last = tokio::task::spawn_blocking({
        let hub = Arc::clone(&hub);
        move || hub.begin_handover()
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(last.map(nova_replication::Position::get), Some(3));
    assert_eq!(hub.begin_handover().unwrap(), None);
    let answers = ask(primary.address, &["WRITE cpu 4 1.5", "REPLICA PROMOTE"]).await;
    assert_eq!(
        answers[0],
        "ERR READ_ONLY this server is handing over, and accepts no writes"
    );
    assert!(
        answers[1].starts_with("ERR NOT_REPLICA this server is handing over."),
        "{}",
        answers[1]
    );
    hub.end_handover().unwrap();
    write(primary.address, "cpu", 4..=4).await;

    // An operator can also make it the primary again, in a new term.
    hub.begin_handover().unwrap();
    assert_eq!(
        ask(primary.address, &["REPLICA PROMOTE FORCE"]).await,
        ["OK"]
    );
    assert_eq!(hub.role(), Role::Primary);
    assert_eq!(hub.lock_state().terms.last().number, 2);
    write(primary.address, "cpu", 5..=5).await;
    assert_eq!(primary.timestamps("cpu"), [1, 2, 3, 4, 5]);
    // Without replication, there is nothing to show.
    drop(hub);
    primary.stop().await;
    let directory = data_directory();
    let plain = Server::start(directory.path(), &ReplicationSettings::default()).await;
    let answer = &ask(plain.address, &["REPLICA"]).await[0];
    assert!(answer.starts_with("ERR REPLICATION_OFF"), "{answer}");
    plain.stop().await;
}

/// Settings for one of three voters, which listens on `own`.
fn voter_settings(
    base: ReplicationSettings,
    voters: &[SocketAddr],
    own: SocketAddr,
) -> ReplicationSettings {
    voter_settings_in(super::FailoverMode::Observe, base, voters, own)
}

fn voter_settings_in(
    mode: super::FailoverMode,
    base: ReplicationSettings,
    voters: &[SocketAddr],
    own: SocketAddr,
) -> ReplicationSettings {
    let mut settings = base;
    settings.failover = super::FailoverSettings {
        mode,
        voters: Some(super::Voters(
            voters.iter().map(ToString::to_string).collect(),
        )),
        lease_ms: 1_000,
        stall_ms: 1_000,
        listen: vec![own.to_string()],
        ..super::FailoverSettings::default()
    };
    settings
}

fn failover_of(server: &Server) -> super::FailoverReport {
    server.hub.as_ref().unwrap().report().failover.unwrap()
}

/// Waits until `primary`'s lease holds for most of its length, so that it holds while a request is carried out even on
/// a busy machine.
async fn wait_for_a_long_lease(primary: &Server) {
    wait_until("the lease holds for long", || {
        let failover = failover_of(primary);
        failover.is_primary && failover.lease_left() >= Duration::from_millis(600)
    })
    .await;
}

/// A primary, a replica, and a witness or another replica, which vote in this order.
struct Voters {
    servers: [Server; 3],
    addresses: [SocketAddr; 3],
    directories: [TempDir; 3],
}

async fn start_voters() -> Voters {
    start_voters_in(super::FailoverMode::Observe, true).await
}

/// The settings of the voter at `index`.
fn voters_settings(
    mode: super::FailoverMode,
    with_witness: bool,
    addresses: &[SocketAddr; 3],
    index: usize,
) -> ReplicationSettings {
    let base = match index {
        0 => primary_settings(),
        2 if with_witness => ReplicationSettings::default(),
        _ => ReplicationSettings {
            replica_of: Some(addresses[0].to_string()),
            replica_name: Some(format!("replica {index}")),
            ..ReplicationSettings::default()
        },
    };
    let mut settings = voter_settings_in(mode, base, addresses, addresses[index]);
    settings.failover.witness = with_witness && index == 2;
    settings
}

async fn start_voters_in(mode: super::FailoverMode, with_witness: bool) -> Voters {
    start_voters_with_lease(mode, with_witness, 1_000).await
}

/// Like [`start_voters_in`], with a lease of `lease_ms` instead of 1 s.
async fn start_voters_with_lease(
    mode: super::FailoverMode,
    with_witness: bool,
    lease_ms: u64,
) -> Voters {
    let listeners = [bind_voter().await, bind_voter().await, bind_voter().await];
    let addresses = listeners
        .each_ref()
        .map(|listener| listener.local_addr().unwrap());
    let directories = [data_directory(), data_directory(), data_directory()];
    let mut index = 0;
    let servers = listeners.map(|listener| {
        let mut settings = voters_settings(mode, with_witness, &addresses, index);
        settings.failover.lease_ms = lease_ms;
        let directory = directories[index].path();
        index += 1;
        Server::start_on(listener, directory, &settings, EngineOptions::default())
    });
    Voters {
        servers,
        addresses,
        directories,
    }
}

/// Checks that a witness answers only what it may.
async fn check_witness(witness: &Server) {
    let answers = ask(
        witness.address,
        &[
            "WRITE cpu 4 1",
            "RANGE cpu 0 10",
            "PING",
            "REPLICA",
            "HELLO",
        ],
    )
    .await;
    assert!(answers[0].starts_with("ERR WITNESS "), "{answers:?}");
    assert!(answers[1].starts_with("ERR WITNESS "), "{answers:?}");
    assert_eq!(answers[2], "PONG");
    assert!(answers[3].contains("role=witness"), "{answers:?}");
    assert!(answers[4].ends_with(" features=replication"), "{answers:?}");
    // Clients of Redis must not take a witness for the primary.
    let hello = redis_lines(witness.address, &["HELLO", "2"], "modules").await;
    assert!(!hello.iter().any(|line| line == "role"), "{hello:?}");
    let info = ask_redis(witness.address, &["INFO", "replication"]).await;
    assert!(info.starts_with('-'), "{info}");
    // scripts/install.sh relies on this text to restart a witness.
    assert_eq!(witness.monitor.primary_readiness(), Err("not the primary"));
    // An alert for a primary without replicas must not fire for a witness.
    let metrics = witness.monitor.exposition();
    assert!(!metrics.contains("\nnova_replicas "), "{metrics}");
    assert!(
        metrics.contains("\nnova_failover_voters_reachable ")
            && metrics.contains("\nnova_failover_lease_limit_seconds ")
            && !metrics.contains("nova_max_failover_lag_seconds"),
        "{metrics}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn voters_observe_a_primary_and_would_replace_it_once_it_is_gone() {
    let Voters {
        servers: [primary, replica, witness],
        addresses,
        directories,
    } = start_voters().await;
    wait_until("the primary holds a lease from all voters", || {
        let failover = failover_of(&primary);
        failover.is_primary && !failover.lease_left().is_zero() && failover.reachable == 3
    })
    .await;
    wait_until("the others take it for the primary", || {
        [&replica, &witness].iter().all(|server| {
            let failover = failover_of(server);
            failover.primary == Some(addresses[0].to_string()) && failover.reachable == 3
        })
    })
    .await;
    write(primary.address, "cpu", 1..=3).await;
    check_witness(&witness).await;
    let shown = ask(primary.address, &["REPLICA"]).await;
    assert!(
        shown[0].contains(" failover=observe ") && shown[0].contains(" voters_reachable=3/3 "),
        "{shown:?}"
    );
    assert!(shown[0].contains(" failover_failing=false"), "{shown:?}");
    // Only voters get in.
    // Version 1 lacks the round of `RELEASE`, so it doesn't vote with version 2.
    let refused = ask(primary.address, &["VOTE 2 2 1", "VOTE 2 2 4", "VOTE 1 1 2"]).await;
    assert!(
        refused[0].starts_with("ERR INVALID_ARGUMENT "),
        "{refused:?}"
    );
    assert!(
        refused[1].starts_with("ERR INVALID_ARGUMENT "),
        "{refused:?}"
    );
    assert!(
        refused[2].starts_with("ERR REPLICATION_VERSION "),
        "{refused:?}"
    );

    let term = failover_of(&replica).term;
    primary.stop().await;
    let stopped = Instant::now();
    // A win is counted when it is decided, and the voter's report shows its new term once it has noted it.
    wait_until("the replica would win an election", || {
        let failover = failover_of(&replica);
        failover.wins == 1 && failover.is_primary && failover.term > term
    })
    .await;
    // The lease of 1 s, the voters' extra second, and a random wait of up to half a second, with room for a busy
    // machine. RFC 0026 promises less than 7 s with a lease of 4 s.
    assert!(
        stopped.elapsed() < Duration::from_secs(5),
        "{:?}",
        stopped.elapsed()
    );
    let failover = failover_of(&replica);
    wait_until("the witness takes the replica for the primary", || {
        failover_of(&witness).primary == Some(addresses[1].to_string())
    })
    .await;
    // Observing changes no role.
    assert_eq!(replica.hub.as_ref().unwrap().role(), Role::Replica);
    let refused = ask(replica.address, &["WRITE cpu 5 1"]).await;
    assert!(refused[0].starts_with("ERR READ_ONLY "), "{refused:?}");
    // The term is stored, and holds after a restart.
    let stored = std::fs::read(directories[2].path().join("VOTES")).unwrap();
    let stored = nova_replication::failover::Votes::decode(&stored).unwrap();
    assert_eq!(stored.term, failover.term);
    replica.stop().await;
    witness.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failover_is_refused_where_it_cannot_work() {
    let directory = data_directory();
    let voters: Vec<SocketAddr> = ["127.0.0.1:7001", "127.0.0.1:7002", "127.0.0.1:7003"]
        .map(|address| address.parse().unwrap())
        .into();
    let settings = voter_settings(ReplicationSettings::default(), &voters, voters[0]);
    let error = prepare(directory.path(), &settings).err().unwrap();
    assert!(
        format!("{error:#}").contains("failover needs replication"),
        "{error:#}"
    );
    // A witness can't use the directory of a server with data, nor the other way round.
    let settings = voter_settings(primary_settings(), &voters, voters[0]);
    prepare(directory.path(), &settings).unwrap();
    let mut witness = settings.clone();
    witness.failover.witness = true;
    let error = prepare(directory.path(), &witness).err().unwrap();
    assert!(
        format!("{error:#}").contains("directory of its own"),
        "{error:#}"
    );
    let other = data_directory();
    prepare(other.path(), &witness).unwrap();
    let error = prepare(other.path(), &settings).err().unwrap();
    assert!(
        format!("{error:#}").contains("belongs to a witness"),
        "{error:#}"
    );
    // A server without failover doesn't vote.
    let server = Server::start(data_directory().path(), &primary_settings()).await;
    let refused = ask(server.address, &["VOTE 1 1 2"]).await;
    assert!(refused[0].starts_with("ERR FAILOVER_OFF "), "{refused:?}");
    server.stop().await;
}

/// Writes once, and returns the answer.
async fn try_write(address: SocketAddr, series: &str, timestamp: i64) -> String {
    let request = format!("WRITE {series} {timestamp} 1.5");
    ask(address, &[&request]).await.remove(0)
}

/// What the replica and the witness say about failover from a moment on, each change with the time since then, so that
/// a takeover that is late says where the time went.
struct Timeline {
    done: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<String>,
}

impl Timeline {
    fn start(replica: &Server, witness: &Server, since: Instant) -> Self {
        let (replica, witness) = (
            Arc::clone(replica.hub.as_ref().unwrap()),
            Arc::clone(witness.hub.as_ref().unwrap()),
        );
        let done = Arc::new(AtomicBool::new(false));
        let ended = Arc::clone(&done);
        let thread = std::thread::spawn(move || {
            let (mut lines, mut last) = (String::new(), [String::new(), String::new()]);
            while !ended.load(Ordering::Relaxed) {
                let shown = |hub: &Hub| {
                    let report = hub.report().failover.unwrap();
                    format!(
                        "{:?} term {} primary {:?} wins {} hears primary {} refused {:?} dropped {}",
                        hub.role(),
                        report.term,
                        report.primary,
                        report.wins,
                        report.hears_primary,
                        report.refused,
                        report.dropped
                    )
                };
                for (index, (name, hub)) in [("replica", &replica), ("witness", &witness)]
                    .into_iter()
                    .enumerate()
                {
                    let now = shown(hub);
                    if now != last[index] {
                        let _ =
                            writeln!(lines, "{:>6} ms {name}: {now}", since.elapsed().as_millis());
                        last[index] = now;
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            lines
        });
        Self { done, thread }
    }

    fn stop(self) -> String {
        self.done.store(true, Ordering::Relaxed);
        self.thread.join().unwrap()
    }
}

/// A replica's voter starts as soon as the replica knows its stream, and not at the next check once a second, since every
/// lease that it counts begins then.
#[tokio::test]
async fn a_voter_starts_as_soon_as_the_replica_knows_its_stream() {
    let listeners = [bind_voter().await, bind_voter().await, bind_voter().await];
    let addresses = listeners
        .each_ref()
        .map(|listener| listener.local_addr().unwrap());
    let directory = data_directory();
    let settings = voters_settings(super::FailoverMode::On, true, &addresses, 1);
    let prepared = prepare(directory.path(), &settings).unwrap().unwrap();
    let mut options = EngineOptions::default();
    set_engine_options(Some(&prepared), directory.path(), &settings, &mut options).unwrap();
    let engine = Arc::new(Engine::open_with_options(directory.path(), options).unwrap());
    let hub = Hub::start(prepared, &engine);
    let (_stop, mut shutdown) = tokio::sync::watch::channel(false);
    let waiting = tokio::spawn({
        let hub = Arc::clone(&hub);
        async move {
            super::failover::wait_for_stream(&hub, &mut shutdown)
                .await
                .is_some()
        }
    });
    // Past the first check, which comes at once.
    sleep(Duration::from_millis(100)).await;
    assert!(!waiting.is_finished(), "the voter started without a stream");
    hub.lock_state().stream = StreamId::from_bytes([7; 16]);
    let started = tokio::time::timeout(Duration::from_millis(500), waiting).await;
    assert!(
        started
            .expect("the voter waited for its next check")
            .unwrap(),
        "the voter stopped"
    );
}

/// Waits until a write to `address` is confirmed, and returns how long that took.
async fn wait_for_write(address: SocketAddr, series: &str, timestamp: i64) -> Duration {
    let started = Instant::now();
    loop {
        let answer = try_write(address, series, timestamp).await;
        if answer == "OK" {
            return started.elapsed();
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "no write was confirmed: {answer}"
        );
        sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_takes_over_once_the_primary_is_gone_and_the_old_one_steps_aside() {
    let mode = super::FailoverMode::On;
    let Voters {
        servers: [primary, replica, witness],
        addresses,
        directories,
    } = start_voters_in(mode, true).await;
    // Writes wait for a lease, then go through.
    wait_for_write(primary.address, "cpu", 1).await;
    write(primary.address, "cpu", 2..=3).await;
    wait_until("the replica has every write", || {
        replica.timestamps("cpu") == [1, 2, 3]
    })
    .await;
    // A voter counts the lease from when it last heard the primary, or from its own start, which for a replica comes
    // after its first copy. So the takeover is measured from when both voters know the primary.
    wait_until("the voters hear the primary", || {
        [&replica, &witness].iter().all(|server| {
            let report = failover_of(server);
            report.primary == Some(addresses[0].to_string()) && report.hears_primary
        })
    })
    .await;
    primary.stop().await;
    let stopped = Instant::now();
    let timeline = Timeline::start(&replica, &witness, stopped);
    wait_until("the replica becomes the primary", || {
        replica.hub.as_ref().unwrap().role() == Role::Primary
    })
    .await;
    let taken_over = wait_for_write(replica.address, "cpu", 4).await;
    let timeline = timeline.stop();
    // The lease of 1 s, the voters' extra second and a random wait of up to half a second, then two rounds of votes,
    // storing the term, a lease and the write: about 2.75 s, with room for a busy machine. RFC 0026 promises less than
    // 7 s with a lease of 4 s.
    assert!(
        stopped.elapsed() < Duration::from_secs(5),
        "the first write was confirmed after {:?}, {taken_over:?} after the promotion:\n{timeline}",
        stopped.elapsed()
    );
    assert_eq!(replica.timestamps("cpu"), [1, 2, 3, 4]);
    wait_until("the witness takes the replica for the primary", || {
        failover_of(&witness).primary == Some(addresses[1].to_string())
    })
    .await;

    // The old primary comes back with its disk, learns of the new term, and refuses writes from then on.
    let listener = bind_again(addresses[0]).await;
    let settings = voters_settings(mode, true, &addresses, 0);
    let old = Server::start_on(
        listener,
        directories[0].path(),
        &settings,
        EngineOptions::default(),
    );
    let answer = try_write(old.address, "cpu", 5).await;
    assert!(
        answer.starts_with("ERR NO_MAJORITY ") || answer.starts_with("ERR REPLACED "),
        "{answer}"
    );
    wait_until("the old primary steps aside", || {
        old.hub.as_ref().unwrap().role() == Role::Replaced
    })
    .await;
    let answer = try_write(old.address, "cpu", 5).await;
    assert!(answer.starts_with("ERR REPLACED "), "{answer}");
    assert!(answer.contains(&addresses[1].to_string()), "{answer}");
    assert_replaced_names_no_primary(old.address).await;
    write(replica.address, "cpu", 5..=6).await;
    old.stop().await;
    // Also after a restart.
    let listener = bind_again(addresses[0]).await;
    let old = Server::start_on(
        listener,
        directories[0].path(),
        &settings,
        EngineOptions::default(),
    );
    assert_eq!(old.hub.as_ref().unwrap().role(), Role::Replaced);
    old.stop().await;
    replica.stop().await;
    witness.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_other_replica_follows_the_new_primary() {
    let Voters {
        servers: [primary, first, second],
        addresses,
        directories: _directories,
    } = start_voters_in(super::FailoverMode::On, false).await;
    wait_for_write(primary.address, "cpu", 1).await;
    wait_until("both replicas have the write", || {
        first.timestamps("cpu") == [1] && second.timestamps("cpu") == [1]
    })
    .await;
    primary.stop().await;
    let replicas = [&first, &second];
    wait_until("a replica becomes the primary", || {
        replicas
            .iter()
            .any(|server| server.hub.as_ref().unwrap().role() == Role::Primary)
    })
    .await;
    let (winner, other) = if first.hub.as_ref().unwrap().role() == Role::Primary {
        (&first, &second)
    } else {
        (&second, &first)
    };
    wait_for_write(winner.address, "cpu", 2).await;
    wait_until("the other replica follows the new primary", || {
        other.timestamps("cpu") == [1, 2]
    })
    .await;
    let address = winner.address.to_string();
    let refused = ask(other.address, &["WRITE cpu 3 1"]).await;
    assert!(
        refused[0].starts_with("ERR READ_ONLY ") && refused[0].contains(&address),
        "{refused:?}"
    );
    let _ = addresses;
    first.stop().await;
    second.stop().await;
}

/// A primary whose disk hangs would still get leases, so it asks for none once writes have waited for
/// `failover_stall_ms`, and a replica takes over.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_takes_over_from_a_primary_whose_disk_hangs() {
    let Voters {
        servers: [primary, replica, witness],
        addresses,
        directories: _directories,
    } = start_voters_in(super::FailoverMode::On, true).await;
    wait_for_write(primary.address, "cpu", 1).await;
    wait_until("the replica has the write", || {
        replica.timestamps("cpu") == [1]
    })
    .await;

    let voting = primary.hub.as_ref().unwrap().voting.as_ref().unwrap();
    *voting.hung_since.lock().unwrap() = Some(Instant::now());
    let hung = Instant::now();
    wait_until("the replica becomes the primary", || {
        replica.hub.as_ref().unwrap().role() == Role::Primary
    })
    .await;
    // The stall of 1 s, the lease of 1 s, the voters' extra second, and a random wait of at most 0.5 s, with room for a
    // busy machine.
    assert!(
        hung.elapsed() < Duration::from_secs(5),
        "{:?}",
        hung.elapsed()
    );
    wait_for_write(replica.address, "cpu", 2).await;
    let failing = failover_of(&primary).failing.unwrap_or_default();
    assert!(
        failing.contains("the disk has kept writes waiting"),
        "{failing}"
    );
    // The old primary refuses writes, and steps aside once it learns of the new primary.
    wait_until("the old primary steps aside", || {
        primary.hub.as_ref().unwrap().role() == Role::Replaced
    })
    .await;
    let answer = try_write(primary.address, "cpu", 3).await;
    assert!(answer.starts_with("ERR REPLACED "), "{answer}");
    assert!(answer.contains(&addresses[1].to_string()), "{answer}");
    // A disk that answers again doesn't make it stand, since it isn't a replica, and gets it no lease in its old term.
    *voting.hung_since.lock().unwrap() = None;
    write(replica.address, "cpu", 3..=4).await;
    sleep(Duration::from_secs(2)).await;
    assert_eq!(replica.hub.as_ref().unwrap().role(), Role::Primary);
    assert!(voting.lease_refusal().is_some());
    let answer = try_write(primary.address, "cpu", 5).await;
    assert!(answer.starts_with("ERR REPLACED "), "{answer}");
    primary.stop().await;
    replica.stop().await;
    witness.stop().await;
}

/// `REPLICA PROMOTE FORCE` doesn't override a lease: while the primary still reaches the replica, the replica doesn't
/// win, and the answer says why and what `ALONE` would do.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_forced_promotion_doesnt_override_a_lease() {
    let Voters {
        servers: [primary, replica, witness],
        addresses: _,
        directories: _directories,
    } = start_voters_in(super::FailoverMode::On, true).await;
    wait_for_write(primary.address, "cpu", 1).await;
    wait_until("the replica has the write", || {
        replica.timestamps("cpu") == [1]
    })
    .await;
    let answer = ask(replica.address, &["REPLICA PROMOTE FORCE"])
        .await
        .remove(0);
    assert!(answer.starts_with("ERR PROMOTE_FAILED "), "{answer}");
    assert!(
        answer.contains("FORCE doesn't override a lease"),
        "{answer}"
    );
    assert!(answer.contains("REPLICA PROMOTE ALONE"), "{answer}");
    assert_eq!(primary.hub.as_ref().unwrap().role(), Role::Primary);
    assert_eq!(replica.hub.as_ref().unwrap().role(), Role::Replica);
    write(primary.address, "cpu", 2..=2).await;
    primary.stop().await;
    replica.stop().await;
    witness.stop().await;
}

/// A primary whose clock jumps ahead, as after a suspend, confirms no write from then on until it has a lease again,
/// which a majority confirmed after the jump. Nobody else takes over meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_whose_clock_jumps_ahead_confirms_nothing_until_it_has_a_lease_again() {
    let Voters {
        servers: [primary, replica, witness],
        addresses: _,
        directories: _directories,
    } = start_voters_in(super::FailoverMode::On, true).await;
    wait_for_write(primary.address, "cpu", 1).await;
    let hub = Arc::clone(primary.hub.as_ref().unwrap());
    let term = failover_of(&primary).term;
    let voting = hub.voting.as_ref().unwrap();
    // Longer than the lease and the extra second.
    voting.clock_ahead_ms.store(10_000, Ordering::Relaxed);
    // A write would be refused now. Its next round, within a tick, wins it a lease again.
    assert!(hub.lease_refusal().is_some());
    wait_for_write(primary.address, "cpu", 2).await;
    assert_eq!(hub.role(), Role::Primary);
    assert_eq!(failover_of(&primary).term, term);
    assert_eq!(replica.hub.as_ref().unwrap().role(), Role::Replica);
    drop(hub);
    primary.stop().await;
    replica.stop().await;
    witness.stop().await;
}

/// Voters whose clocks jump ahead, as if far more time had passed, keep the promise that they gave the primary: they vote
/// for nobody for a lease and the extra second after the jump. Otherwise they would elect the replica at once, while the
/// primary might still hold its lease by its own clock, and both would confirm writes. The primary stops here, so that
/// its rounds don't renew the promises meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn voters_whose_clocks_jump_ahead_keep_their_promise() {
    let Voters {
        servers: [primary, replica, witness],
        addresses: _,
        directories: _directories,
    } = start_voters_in(super::FailoverMode::On, true).await;
    wait_for_write(primary.address, "cpu", 1).await;
    wait_until("the replica has the write", || {
        replica.timestamps("cpu") == [1]
    })
    .await;
    // Its voter starts once it has a copy, and promises the primary once it hears its rounds.
    wait_until("the replica's voter hears the primary", || {
        failover_of(&replica).hears_primary
    })
    .await;
    primary.stop().await;
    let jumped = Instant::now();
    for server in [&witness, &replica] {
        let voting = server.hub.as_ref().unwrap().voting.as_ref().unwrap();
        voting.clock_ahead_ms.store(30_000, Ordering::Relaxed);
    }
    // It stands at once, and votes for itself only once its promise is over, as the witness does.
    let address = replica.address;
    let promote = tokio::spawn(async move { ask(address, &["REPLICA PROMOTE FORCE"]).await });
    while !failover_of(&replica).is_primary {
        sleep(Duration::from_millis(10)).await;
    }
    // The lease of 1 second and the extra second, less a tick of the voters. Without waiting, they elect it within half
    // a second.
    let elected = jumped.elapsed();
    assert!(elected >= Duration::from_millis(1_900), "{elected:?}");
    let answer = promote.await.unwrap().remove(0);
    assert_eq!(answer, "OK");
    replica.stop().await;
    witness.stop().await;
}

/// A change other than a write of points is confirmed only if the lease still holds once it is carried out, and the
/// answer says that it may have been.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_is_confirmed_only_with_a_lease() {
    let Voters {
        servers: [primary, replica, witness],
        addresses: _,
        directories: _directories,
    } = start_voters_in(super::FailoverMode::On, true).await;
    wait_for_write(primary.address, "cpu", 1).await;
    let voting = primary.hub.as_ref().unwrap().voting.as_ref().unwrap();
    // The lease holds when the request arrives, and is over when it is answered.
    wait_for_a_long_lease(&primary).await;
    *voting.lease_checks_left.lock().unwrap() = Some(1);
    // `TS.CREATE other`, as clients of Redis send it.
    let create = "*2\r\n$9\r\nTS.CREATE\r\n$5\r\nother\r";
    let answer = ask(primary.address, &[create]).await.remove(0);
    assert!(answer.contains("NO_MAJORITY "), "{answer}");
    assert!(answer.contains("may have been carried out"), "{answer}");
    wait_for_a_long_lease(&primary).await;
    *voting.lease_checks_left.lock().unwrap() = Some(1);
    let answer = ask(primary.address, &["DELETE cpu 1 1"]).await.remove(0);
    assert!(answer.starts_with("ERR NO_MAJORITY "), "{answer}");
    *voting.lease_checks_left.lock().unwrap() = None;
    // Both were carried out here, as the answers say they may have been.
    assert!(primary.timestamps("cpu").is_empty());
    wait_for_a_long_lease(&primary).await;
    let again = ask(primary.address, &[create]).await.remove(0);
    assert!(again.contains("already exists"), "{again}");
    // Writing a point again with its time changes nothing.
    write(primary.address, "cpu", 1..=1).await;
    write(primary.address, "cpu", 1..=1).await;
    assert_eq!(primary.timestamps("cpu"), [1]);
    primary.stop().await;
    replica.stop().await;
    witness.stop().await;
}

/// Three voters, of which the primary has confirmed writes 1 to 3, and the replica compared its clock with the
/// primary's.
async fn voters_ready_to_promote() -> Voters {
    voters_ready_to_promote_with_lease(1_000).await
}

/// Like [`voters_ready_to_promote`], with a lease of `lease_ms` instead of 1 s.
async fn voters_ready_to_promote_with_lease(lease_ms: u64) -> Voters {
    let voters = start_voters_with_lease(super::FailoverMode::On, true, lease_ms).await;
    let [primary, replica, _] = &voters.servers;
    wait_for_write(primary.address, "cpu", 1).await;
    write(primary.address, "cpu", 2..=3).await;
    let hub = replica.hub.as_ref().unwrap();
    wait_until("the replica hears from its primary", || {
        hub.fit() == Fit::Fits
    })
    .await;
    voters
}

/// Makes the replica's disk seem to hang, so that it may not stand, though it still stores what arrives.
async fn hang(server: &Server) {
    let voting = server.hub.as_ref().unwrap().voting.as_ref().unwrap();
    *voting.hung_since.lock().unwrap() = Instant::now().checked_sub(Duration::from_secs(5));
    wait_until("the replica may not stand", || {
        failover_of(server)
            .failing
            .is_some_and(|failing| failing.contains("doesn't take writes or stand"))
    })
    .await;
}

/// Sends `REPLICA PROMOTE` without waiting for the answer.
async fn ask_to_promote(server: &Server) -> TcpStream {
    let mut stream = TcpStream::connect(server.address).await.unwrap();
    stream.write_all(b"REPLICA PROMOTE\n").await.unwrap();
    stream
}

/// A planned promotion that the voters don't finish: the replica gets the last change, and the primary gives up its
/// lease, but nobody elects the replica. Once the replica can't win anymore, the primary goes on by itself, and the
/// replica follows it again, with nothing lost or stored twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_goes_on_after_a_handover_that_nobody_finished() {
    let Voters {
        servers: [primary, replica, witness],
        addresses: _,
        directories: _directories,
    } = voters_ready_to_promote().await;
    hang(&replica).await;
    let asked = Instant::now();
    let answer = ask(replica.address, &["REPLICA PROMOTE"]).await.remove(0);
    assert!(answer.starts_with("ERR PROMOTE_FAILED "), "{answer}");
    wait_for_write(primary.address, "cpu", 4).await;
    // Twice the lease and the extra second after the release, and the replica's wait for its election.
    let went_on = asked.elapsed();
    assert!(went_on < Duration::from_secs(10), "{went_on:?}");
    assert_eq!(primary.hub.as_ref().unwrap().role(), Role::Primary);
    let voting = replica.hub.as_ref().unwrap().voting.as_ref().unwrap();
    *voting.hung_since.lock().unwrap() = None;
    write(primary.address, "cpu", 5..=6).await;
    wait_until("the replica follows with every write once", || {
        replica.timestamps("cpu") == [1, 2, 3, 4, 5, 6]
    })
    .await;
    assert_eq!(replica.hub.as_ref().unwrap().role(), Role::Replica);
    primary.stop().await;
    replica.stop().await;
    witness.stop().await;
}

/// The replica leaves once the primary gave up its lease: the primary refuses writes until the replica can't win
/// anymore, then goes on by itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_goes_on_when_the_replica_leaves_after_the_last_change() {
    let Voters {
        servers: [primary, replica, witness],
        addresses: _,
        directories: _directories,
    } = voters_ready_to_promote().await;
    hang(&replica).await;
    let promoting = ask_to_promote(&replica).await;
    let hub = Arc::clone(primary.hub.as_ref().unwrap());
    wait_until("the primary gives up its lease", || {
        hub.role() == Role::HandingOver && hub.lease_refusal().is_some()
    })
    .await;
    drop(promoting);
    replica.stop().await;
    let answer = try_write(primary.address, "cpu", 4).await;
    assert!(answer.starts_with("ERR "), "{answer}");
    let went_on = wait_for_write(primary.address, "cpu", 4).await;
    assert!(went_on < Duration::from_secs(10), "{went_on:?}");
    assert_eq!(hub.role(), Role::Primary);
    drop(hub);
    primary.stop().await;
    witness.stop().await;
}

/// The replica leaves before it confirmed the last change: the primary never gave up its lease, so nobody can have
/// taken over, and it accepts writes again at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_goes_on_at_once_when_the_replica_leaves_before_the_last_change() {
    // A lease of 4 s: had the primary given it up at the handover, the replica could win until the voters' lease ended.
    // Their last round can be up to half a second older than the handover, and they wait a second longer, so the primary
    // couldn't go on within 4.5 s of the handover. Going on within 4 s of asking can only be at once, also on a slow
    // machine.
    let Voters {
        servers: [primary, replica, witness],
        addresses: _,
        directories: _directories,
    } = voters_ready_to_promote_with_lease(4_000).await;
    let replica_hub = replica.hub.as_ref().unwrap();
    replica_hub.store_paused.store(true, Ordering::Relaxed);
    write(primary.address, "cpu", 4..=5).await;
    let asked = Instant::now();
    let promoting = ask_to_promote(&replica).await;
    let hub = Arc::clone(primary.hub.as_ref().unwrap());
    wait_until("the primary hands over", || hub.role() == Role::HandingOver).await;
    drop(promoting);
    // The store that waits holds the engine until the disk answers.
    let slow = Arc::clone(replica.hub.as_ref().unwrap());
    tokio::spawn(async move {
        sleep(Duration::from_millis(500)).await;
        slow.store_paused.store(false, Ordering::Relaxed);
    });
    replica.stop().await;
    wait_for_write(primary.address, "cpu", 6).await;
    let went_on = asked.elapsed();
    assert!(went_on < Duration::from_secs(4), "{went_on:?}");
    assert!(hub.lease_refusal().is_none());
    assert_eq!(hub.role(), Role::Primary);
    drop(hub);
    primary.stop().await;
    witness.stop().await;
}

/// A replica whose disk is slow while it stores what its primary sends still stops: only the store that waits holds
/// the engine, until the disk answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_whose_disk_is_slow_still_stops() {
    let Voters {
        servers: [primary, replica, witness],
        addresses: _,
        directories: _directories,
    } = voters_ready_to_promote().await;
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    hub.store_paused.store(true, Ordering::Relaxed);
    write(primary.address, "cpu", 4..=5).await;
    hang(&replica).await;
    let Server {
        engine,
        stop,
        task,
        hub: server_hub,
        ..
    } = replica;
    let _ = stop.send(());
    tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("the replica didn't stop while its disk was slow")
        .unwrap();
    hub.store_paused.store(false, Ordering::Relaxed);
    drop((hub, server_hub));
    wait_until("the store ends once the disk answers", || {
        Arc::strong_count(&engine) == 1
    })
    .await;
    primary.stop().await;
    witness.stop().await;
}

/// A replica that joins again while it still stores what arrived stores it first, so that it reads where to begin
/// after it, and stores nothing twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_that_joins_again_stores_nothing_twice() {
    let primary_directory = data_directory();
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    let address = primary.address;
    write(address, "cpu", 1..=3).await;
    let replica_directory = data_directory();
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    wait_until("the replica has the first points", || {
        replica.timestamps("cpu") == [1, 2, 3]
    })
    .await;
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    hub.store_paused.store(true, Ordering::Relaxed);
    write(address, "cpu", 4..=6).await;
    // The replica has them, and stores the first while the others wait, fewer than its queue holds.
    sleep(Duration::from_millis(500)).await;
    // The connection ends while the replica still stores, and the primary is back before the disk answers.
    primary.stop().await;
    let listener = TcpListener::bind(address).await.unwrap();
    let primary = Server::start_on(
        listener,
        primary_directory.path(),
        &primary_settings(),
        EngineOptions::default(),
    );
    sleep(Duration::from_millis(1_500)).await;
    hub.store_paused.store(false, Ordering::Relaxed);
    drop(hub);
    wait_until("the replica has every point", || {
        replica.timestamps("cpu").len() >= 6
    })
    .await;
    sleep(Duration::from_millis(500)).await;
    assert_eq!(replica.timestamps("cpu"), (1..=6).collect::<Vec<_>>());
    assert_eq!(
        replica.engine.replication_position(),
        primary.engine.replication_position()
    );
    replica.stop().await;
    primary.stop().await;
}

/// A replica never calculates the values of a rollup, not even right after its start. They would take the places of its
/// primary's next changes, and the primary would refuse it from then on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_with_a_rollup_goes_on_after_each_start() {
    let primary_directory = data_directory();
    let primary = Server::start_with(
        primary_directory.path(),
        &primary_settings(),
        small_segments(),
    )
    .await;
    let settings = replica_settings(&primary);
    let answers = ask(primary.address, &["ROLLUP SET cpu EVERY 1m"]).await;
    assert!(answers[0].starts_with("OK"), "{answers:?}");
    let replica_directory = data_directory();
    let mut replica =
        Server::start_with(replica_directory.path(), &settings, small_segments()).await;
    for start in 0..6 {
        let requests: Vec<_> = (0..10)
            .map(|minute| format!("WRITE cpu {} 1.5", (start * 10 + minute) * 60_000))
            .collect();
        let requests: Vec<_> = requests.iter().map(String::as_str).collect();
        for answer in ask(primary.address, &requests).await {
            assert_eq!(answer, "OK");
        }
        wait_until("the replica has every change", || {
            let failure = primary_failure(&replica).unwrap_or_default();
            assert!(!failure.contains("DIVERGED"), "start {start}: {failure}");
            replica.engine.replication_position() == primary.engine.replication_position()
                && replica.timestamps("cpu").len() == primary.timestamps("cpu").len()
        })
        .await;
        assert_eq!(replica.points("cpu"), primary.points("cpu"));
        replica.stop().await;
        replica = Server::start_with(replica_directory.path(), &settings, small_segments()).await;
    }
    replica.stop().await;
    primary.stop().await;
}

/// Earlier builds could calculate values on a replica right after its start. Its primary refuses it since then, and the
/// changelog says how it follows again: with an empty data directory in place of the old one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_with_values_of_its_own_follows_again_with_an_empty_directory() {
    let (primary_directory, parent) = (data_directory(), data_directory());
    // It keeps its points in memory, so it doesn't calculate the values too: they could be the same as the replica's, at
    // the same position, and then nothing would be wrong with the replica.
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    let settings = replica_settings(&primary);
    let answers = ask(primary.address, &["ROLLUP SET cpu EVERY 1m"]).await;
    assert!(answers[0].starts_with("OK"), "{answers:?}");
    let requests: Vec<_> = (0..20)
        .map(|minute| format!("WRITE cpu {} {minute}", minute * 60_000))
        .collect();
    let requests: Vec<_> = requests.iter().map(String::as_str).collect();
    for answer in ask(primary.address, &requests).await {
        assert_eq!(answer, "OK");
    }
    let directory = parent.path().join("nova");
    std::fs::create_dir(&directory).unwrap();
    let replica = Server::start_with(&directory, &settings, small_segments()).await;
    let has_everything = |replica: &Server| {
        replica.engine.replication_position() == primary.engine.replication_position()
            && replica.points("cpu") == primary.points("cpu")
            && replica.points("cpu:1m:sum") == primary.points("cpu:1m:sum")
    };
    wait_until("the replica has every change", || has_everything(&replica)).await;
    replica.stop().await;

    // As in an earlier build, the engine takes itself for a primary.
    let prepared = prepare(&directory, &settings).unwrap().unwrap();
    let mut options = small_segments();
    prepared.set_options(&mut options);
    assert!(options.is_following);
    options.is_following = false;
    let engine = Engine::open_with_options(&directory, options).unwrap();
    let own = primary.engine.replication_position();
    wait_until("values of its own", || engine.replication_position() > own).await;
    let other = own.unwrap() + 1;
    let own = engine.change_checksum(other).unwrap();
    drop((engine, prepared));
    write(primary.address, "cpu", 1_999_999..=1_999_999).await;
    let others = primary.engine.change_checksum(other).unwrap();
    assert!(own.is_some() && others.is_some() && own != others);

    // A replica that is refused sets its changes aside and gets a copy by itself, and then ends to put it in place. Its
    // copy waits here, so that it is still there to ask.
    let replica = Server::start_holding_copies(&directory, &settings, small_segments(), 6).await;
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    wait_until("the copy waits", || {
        hub.copy_reached.load(Ordering::Relaxed) == 6
    })
    .await;
    assert!(
        primary_failure(&replica).is_some_and(|failure| failure.contains("DIVERGED")),
        "{:?}",
        primary_failure(&replica)
    );
    drop(hub);
    let shown = &ask(replica.address, &["REPLICA"]).await[0];
    assert!(
        shown.contains("failure=") && shown.contains("DIVERGED"),
        "{shown}"
    );
    write(primary.address, "cpu", 2_000_000..=2_000_003).await;

    // The steps of the changelog.
    replica.stop().await;
    std::fs::rename(&directory, parent.path().join("nova-old")).unwrap();
    std::fs::create_dir(&directory).unwrap();
    let mut replica = Server::start_with(&directory, &settings, small_segments()).await;
    let started = Instant::now();
    // A copy and a restart take about 17 s on an idle machine, and much longer on a busy one.
    while !has_everything(&replica) {
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "it doesn't follow again"
        );
        // The process starts itself again once it has a copy.
        if replica.hub.as_ref().unwrap().has_copy() {
            replica.stop().await;
            replica = Server::start_with(&directory, &settings, small_segments()).await;
        }
        sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(primary_failure(&replica), None);
    assert_eq!(replica.timestamps("cpu").len(), 25);
    replica.stop().await;
    primary.stop().await;
}

/// A replica whose disk is slow, so that more changes wait than its queue holds, and that is forced to take over
/// during a planned promotion, never takes over without changes that the primary confirmed: the primary keeps its
/// lease until the replica has the last change.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_forced_during_a_handover_lacks_nothing() {
    let Voters {
        servers: [primary, replica, witness],
        addresses: _,
        directories: _directories,
    } = voters_ready_to_promote().await;
    let replica_hub = Arc::clone(replica.hub.as_ref().unwrap());
    replica_hub.store_delay_ms.store(300, Ordering::Relaxed);
    let last = 43;
    for timestamp in 4..=last {
        write(primary.address, "cpu", timestamp..=timestamp).await;
    }
    let planned = ask_to_promote(&replica).await;
    let primary_hub = Arc::clone(primary.hub.as_ref().unwrap());
    let started = Instant::now();
    while primary_hub.role() != Role::HandingOver && started.elapsed() < Duration::from_secs(3) {
        sleep(Duration::from_millis(10)).await;
    }
    let forced = ask(replica.address, &["REPLICA PROMOTE FORCE"])
        .await
        .remove(0);
    replica_hub.store_delay_ms.store(0, Ordering::Relaxed);
    // The planned promotion ends one way or the other once the replica stored what it got.
    let mut planned = BufReader::new(planned);
    let mut answer = String::new();
    let _ = tokio::time::timeout(Duration::from_secs(20), planned.read_line(&mut answer)).await;
    // Whichever server takes writes at the end has every write that the primary confirmed.
    let taker = if replica_hub.role() == Role::Primary {
        &replica
    } else {
        &primary
    };
    let went_on = wait_for_write(taker.address, "cpu", last + 1).await;
    assert!(went_on < Duration::from_secs(15), "{went_on:?}");
    assert_eq!(
        taker.timestamps("cpu"),
        (1..=last + 1).collect::<Vec<_>>(),
        "FORCE answered {forced}, PROMOTE answered {answer}"
    );
    drop((replica_hub, primary_hub));
    replica.stop().await;
    primary.stop().await;
    witness.stop().await;
}

/// A handover that the replica finished isn't taken for one that it left: the old primary neither goes on nor asks
/// for a lease again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_handover_isnt_ended_as_a_failed_one() {
    let Voters {
        servers: [primary, replica, witness],
        addresses: _,
        directories: _directories,
    } = voters_ready_to_promote().await;
    assert_eq!(ask(replica.address, &["REPLICA PROMOTE"]).await, ["OK"]);
    let hub = Arc::clone(primary.hub.as_ref().unwrap());
    wait_until("the old primary steps aside", || {
        hub.role() == Role::Replaced
    })
    .await;
    // The connection to the new primary has ended by now, or ends soon after.
    sleep(Duration::from_millis(500)).await;
    assert_eq!(hub.handovers_failed.load(Ordering::Relaxed), 0);
    assert_eq!(hub.role(), Role::Replaced);
    drop(hub);
    primary.stop().await;
    replica.stop().await;
    witness.stop().await;
}

/// The address that `hub` stored for the server that replaced it.
fn stored_address(hub: &Hub) -> String {
    let bytes = std::fs::read(&hub.path).unwrap();
    nova_replication::ReplicationState::decode(&bytes)
        .unwrap()
        .address
}

/// If the replica says that it took over before the voters do, the old primary first knows it only by its name. The
/// voters' word then gives it the address, and a word of an older term changes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_old_primary_names_its_successor_when_the_replica_tells_it_first() {
    let Voters {
        servers: [primary, replica, witness],
        addresses,
        directories: _directories,
    } = voters_ready_to_promote().await;
    let hub = Arc::clone(primary.hub.as_ref().unwrap());
    hub.test.holds_voters_word.store(true, Ordering::Relaxed);
    assert_eq!(ask(replica.address, &["REPLICA PROMOTE"]).await, ["OK"]);
    wait_until("the replica's word arrives", || {
        hub.role() == Role::Replaced
    })
    .await;
    let named = hub.primary_address();
    assert_ne!(named, addresses[1].to_string());
    hub.test.holds_voters_word.store(false, Ordering::Relaxed);
    let successor = addresses[1].to_string();
    wait_until("the voters' word arrives", || {
        hub.primary_address() == successor
    })
    .await;
    assert_eq!(stored_address(&hub), successor);
    let answer = try_write(primary.address, "cpu", 4).await;
    assert!(answer.contains(&successor), "{answer}");
    let term = hub.lock_state().terms.last().number;
    assert!(
        !hub.become_replaced_by_voters("192.0.2.1:7001", term - 1)
            .unwrap()
    );
    assert_eq!(hub.primary_address(), successor);
    assert_eq!(stored_address(&hub), successor);
    assert_eq!(hub.handovers_failed.load(Ordering::Relaxed), 0);
    drop(hub);
    primary.stop().await;
    replica.stop().await;
    witness.stop().await;
}

/// If the voters say first who took over, the replica's word that follows keeps their address.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_old_primary_names_its_successor_when_the_voters_tell_it_first() {
    let Voters {
        servers: [primary, replica, witness],
        addresses,
        directories: _directories,
    } = voters_ready_to_promote().await;
    let hub = Arc::clone(primary.hub.as_ref().unwrap());
    hub.test.holds_replicas_word.store(true, Ordering::Relaxed);
    assert_eq!(ask(replica.address, &["REPLICA PROMOTE"]).await, ["OK"]);
    let successor = addresses[1].to_string();
    wait_until("the voters' word arrives", || {
        hub.role() == Role::Replaced && hub.primary_address() == successor
    })
    .await;
    assert_eq!(hub.test.replicas_words.load(Ordering::Relaxed), 0);
    hub.test.holds_replicas_word.store(false, Ordering::Relaxed);
    wait_until("the replica's word arrives", || {
        hub.test.replicas_words.load(Ordering::Relaxed) == 1
    })
    .await;
    assert_eq!(hub.primary_address(), successor);
    assert_eq!(stored_address(&hub), successor);
    assert_eq!(hub.handovers_failed.load(Ordering::Relaxed), 0);
    drop(hub);
    primary.stop().await;
    replica.stop().await;
    witness.stop().await;
}

/// A replica that the voters elected, but that can't become the primary, gives up its lease, so that the voters can
/// elect it or another again, in a planned promotion and in a forced one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_that_cant_take_over_gives_up_its_lease() {
    for force in [false, true] {
        let Voters {
            servers: [primary, replica, witness],
            addresses: _,
            directories: _directories,
        } = voters_ready_to_promote().await;
        let hub = Arc::clone(replica.hub.as_ref().unwrap());
        hub.promotion_fails.store(true, Ordering::Relaxed);
        let primary = if force {
            // Without its primary, a replica only has what it got before. A planned promotion fetches the rest itself.
            wait_until("the replica has every write", || {
                replica.timestamps("cpu") == [1, 2, 3]
            })
            .await;
            primary.stop().await;
            None
        } else {
            Some(primary)
        };
        let command = if force {
            "REPLICA PROMOTE FORCE"
        } else {
            "REPLICA PROMOTE"
        };
        let answer = ask(replica.address, &[command]).await.remove(0);
        assert!(answer.starts_with("ERR PROMOTE_FAILED "), "{answer}");
        assert!(
            answer.contains("a test makes the promotion fail"),
            "{answer}"
        );
        hub.promotion_fails.store(false, Ordering::Relaxed);
        drop(hub);
        // Elected again, it takes over by itself.
        let took_over = wait_for_write(replica.address, "cpu", 4).await;
        assert!(
            took_over < Duration::from_secs(15),
            "force {force}: {took_over:?}"
        );
        assert_eq!(replica.timestamps("cpu"), [1, 2, 3, 4], "force {force}");
        replica.stop().await;
        if let Some(primary) = primary {
            primary.stop().await;
        }
        witness.stop().await;
    }
}

/// A server that handed over takes over only in the term right after its history's, in which it can lack nothing
/// that another primary confirmed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_that_handed_over_takes_over_only_in_the_next_term() {
    let directory = data_directory();
    let primary = Server::start(directory.path(), &primary_settings()).await;
    write(primary.address, "cpu", 1..=1).await;
    let hub = Arc::clone(primary.hub.as_ref().unwrap());
    let handing_over = Arc::clone(&hub);
    let last = tokio::task::spawn_blocking(move || handing_over.begin_handover())
        .await
        .unwrap()
        .unwrap();
    assert!(last.is_some());
    let term = hub.lock_state().terms.last().number;
    let id = TermId::random().unwrap();
    let refused = hub.elect(term + 2, id).await.unwrap_err();
    assert!(
        format!("{refused}").contains(&format!("only in term {}", term + 1)),
        "{refused}"
    );
    assert_eq!(hub.role(), Role::HandingOver);
    hub.elect(term + 1, id).await.unwrap();
    assert_eq!(hub.role(), Role::Primary);
    drop(hub);
    write(primary.address, "cpu", 2..=2).await;
    primary.stop().await;
}

/// A primary that restarts while it hands over, and whose replica is gone, takes the next term with the witness, and
/// accepts writes again by itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_restarted_while_handing_over_takes_the_next_term() {
    let Voters {
        servers: [primary, replica, witness],
        addresses,
        directories,
    } = voters_ready_to_promote().await;
    replica.stop().await;
    let term = failover_of(&primary).term;
    let hub = Arc::clone(primary.hub.as_ref().unwrap());
    let handing_over = Arc::clone(&hub);
    let last = tokio::task::spawn_blocking(move || handing_over.begin_handover())
        .await
        .unwrap()
        .unwrap();
    assert!(last.is_some());
    hub.release_lease();
    drop(hub);
    primary.stop().await;
    // On its address, which the others know.
    let settings = voters_settings(super::FailoverMode::On, true, &addresses, 0);
    let listener = TcpListener::bind(addresses[0]).await.unwrap();
    let again = Server::start_on(
        listener,
        directories[0].path(),
        &settings,
        EngineOptions::default(),
    );
    assert_eq!(again.hub.as_ref().unwrap().role(), Role::HandingOver);
    let went_on = wait_for_write(again.address, "cpu", 4).await;
    assert!(went_on < Duration::from_secs(10), "{went_on:?}");
    assert_eq!(failover_of(&again).term, term + 1);
    assert_eq!(again.timestamps("cpu"), [1, 2, 3, 4]);
    again.stop().await;
    witness.stop().await;
}

/// A primary whose disk answers again before a replica took over gets a lease again, and confirms writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_whose_disk_answers_again_confirms_writes_again() {
    let Voters {
        servers: [primary, replica, witness],
        addresses: _,
        directories: _directories,
    } = start_voters_in(super::FailoverMode::On, true).await;
    wait_for_write(primary.address, "cpu", 1).await;
    // Nobody can take over.
    replica.stop().await;
    let voting = primary.hub.as_ref().unwrap().voting.as_ref().unwrap();
    *voting.hung_since.lock().unwrap() = Some(Instant::now());
    wait_until("the primary holds no lease", || {
        voting.lease_refusal().is_some()
    })
    .await;
    let answer = try_write(primary.address, "cpu", 2).await;
    assert!(answer.starts_with("ERR NO_MAJORITY "), "{answer}");
    *voting.hung_since.lock().unwrap() = None;
    wait_for_write(primary.address, "cpu", 3).await;
    assert_eq!(primary.hub.as_ref().unwrap().role(), Role::Primary);
    primary.stop().await;
    witness.stop().await;
}

/// With failover on, `REPLICA PROMOTE` asks the voters: the primary hands over its last changes and gives up its lease,
/// and the voters elect the replica at once. Nothing is lost, and the old primary steps aside.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replica_promote_goes_through_the_voters() {
    // A lease of 4 s: the voters' last round can be up to half a second old, so waiting for the lease to end would
    // take at least 4.5 s with their extra second, and a promotion within 4 s can only be a handover, also on a slow
    // machine.
    let Voters {
        servers: [primary, replica, witness],
        addresses,
        directories: _directories,
    } = start_voters_with_lease(super::FailoverMode::On, true, 4_000).await;
    wait_for_write(primary.address, "cpu", 1).await;
    write(primary.address, "cpu", 2..=3).await;
    // Until the replica has heard from its primary, a promotion says that the clocks weren't compared.
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    wait_until("the replica hears from its primary", || {
        hub.fit() == Fit::Fits
    })
    .await;
    drop(hub);
    let asked = Instant::now();
    let answers = ask(replica.address, &["REPLICA PROMOTE"]).await;
    let took = asked.elapsed();
    let steps = handover_steps(&[&primary, &replica, &witness]);
    let shown = show_steps(&steps, asked);
    assert_eq!(answers, ["OK"], "{took:?} {answers:?}\n{shown}");
    // A slow disk can make each step take long, so the steps say whether it waited for the lease, not the seconds.
    if let Err(why) = stood_before_the_lease_ended(&steps, 0, 1, Duration::from_secs(4)) {
        panic!("{why}, after {took:?}:\n{shown}");
    }
    if took > Duration::from_secs(2) {
        eprintln!("the promotion took {took:?}:\n{shown}");
    }
    assert_eq!(replica.hub.as_ref().unwrap().role(), Role::Primary);
    assert_eq!(replica.timestamps("cpu"), [1, 2, 3]);
    wait_for_write(replica.address, "cpu", 4).await;
    // The replica names itself if it tells the old primary before the voters do, so this waits for the address.
    wait_until("the old primary names the new one", || {
        let hub = primary.hub.as_ref().unwrap();
        hub.role() == Role::Replaced && hub.primary_address() == addresses[1].to_string()
    })
    .await;
    let answer = try_write(primary.address, "cpu", 5).await;
    assert!(answer.starts_with("ERR REPLACED "), "{answer}");
    assert!(answer.contains(&addresses[1].to_string()), "{answer}");
    wait_until("the witness takes the replica for the primary", || {
        failover_of(&witness).primary == Some(addresses[1].to_string())
    })
    .await;
    // Only a replica can ask.
    let refused = ask(primary.address, &["REPLICA PROMOTE FORCE"]).await;
    assert!(refused[0].starts_with("ERR FAILOVER_ON "), "{refused:?}");
    // The old primary lost nothing, so it can follow the new one. The new one can't follow anybody while it votes.
    let rejoin = format!("REPLICA OF {}", addresses[1]);
    assert_eq!(ask(primary.address, &[&rejoin]).await, ["OK"]);
    wait_until("the old primary has the new write", || {
        primary.timestamps("cpu") == [1, 2, 3, 4]
    })
    .await;
    let refused = ask(replica.address, &[&format!("REPLICA OF {}", addresses[0])]).await;
    assert!(refused[0].starts_with("ERR FAILOVER_ON "), "{refused:?}");
    primary.stop().await;
    replica.stop().await;
    witness.stop().await;
}

/// The steps of a handover that the servers noted, in the order of their times.
fn handover_steps(servers: &[&Server]) -> Vec<(Instant, String)> {
    let mut steps: Vec<(Instant, String)> = servers
        .iter()
        .flat_map(|server| {
            let hub = server.hub.as_ref().unwrap();
            hub.test.steps.lock().unwrap().clone()
        })
        .collect();
    steps.sort_by_key(|(at, _)| *at);
    steps
}

/// The steps, one to a line, with their times counted from `since`.
fn show_steps(steps: &[(Instant, String)], since: Instant) -> String {
    let mut text = String::new();
    for (at, step) in steps {
        let after = at.saturating_duration_since(since).as_secs_f64() * 1000.0;
        let before = since.saturating_duration_since(*at).as_secs_f64() * 1000.0;
        let _ = writeln!(text, "{:>9.1} ms  {step}", after - before);
    }
    text
}

/// Says whether the voter `new` asked for votes before the lease of the voter `old` could have ended: its first `ASK`
/// after `old` gave up its lease, less than `lease` after the last round that `old` sent. Voters wait for a lease and
/// an extra second after the last round that they heard, so a replica that waited for the lease asks later than that.
fn stood_before_the_lease_ended(
    steps: &[(Instant, String)],
    old: usize,
    new: usize,
    lease: Duration,
) -> Result<(), String> {
    let first = |prefix: &str, from: Instant| {
        steps
            .iter()
            .find(|(at, step)| *at >= from && step.starts_with(prefix))
            .map(|(at, _)| *at)
    };
    let start = steps.first().map(|(at, _)| *at).ok_or("no steps")?;
    let released = first(&format!("voter {old}: releases"), start)
        .ok_or_else(|| format!("voter {old} never gave up its lease"))?;
    let round = format!("voter {old}: sends round ");
    let last_round = steps
        .iter()
        .filter(|(at, step)| *at <= released && step.starts_with(&round))
        .map(|(at, _)| *at)
        .next_back()
        .ok_or_else(|| format!("voter {old} sent no round"))?;
    let asked = first(&format!("voter {new}: sends Ask"), released)
        .ok_or_else(|| format!("voter {new} never asked for votes"))?;
    if asked >= last_round + lease {
        return Err(format!(
            "voter {new} asked for votes {:?} after the last round of voter {old}, when its lease could have ended",
            asked - last_round
        ));
    }
    Ok(())
}

/// A primary whose disk is slow takes long to note that it hands over. Its voter goes on meanwhile: it never waits for
/// the state that is being written, so it doesn't stop sending rounds, and doesn't take the pause for a clock that
/// jumped, after which it would vote for nobody for a lease. The replica stands as soon as the primary gives up its
/// lease.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_disk_at_a_handover_doesnt_stop_the_old_primarys_voter() {
    let Voters {
        servers: [primary, replica, witness],
        addresses: _,
        directories: _directories,
    } = start_voters_with_lease(super::FailoverMode::On, true, 4_000).await;
    wait_for_write(primary.address, "cpu", 1).await;
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    wait_until("the replica hears from its primary", || {
        hub.fit() == Fit::Fits
    })
    .await;
    drop(hub);
    // Longer than a voter may pause before it takes the pause for a clock that jumped.
    let hub = primary.hub.as_ref().unwrap();
    hub.test.save_delay_ms.store(2_500, Ordering::Relaxed);
    let asked = Instant::now();
    let answers = ask(replica.address, &["REPLICA PROMOTE"]).await;
    let steps = handover_steps(&[&primary, &replica, &witness]);
    let shown = show_steps(&steps, asked);
    assert_eq!(answers, ["OK"], "{shown}");
    if let Err(why) = stood_before_the_lease_ended(&steps, 0, 1, Duration::from_secs(4)) {
        panic!("{why}:\n{shown}");
    }
    // The old primary's voter sent rounds every half second while its server noted the handover.
    let begun = steps
        .iter()
        .find(|(_, step)| step.starts_with("primary: TAKEOVER"))
        .map(|(at, _)| *at)
        .unwrap();
    let mut times: Vec<Instant> = steps
        .iter()
        .filter(|(at, step)| {
            *at >= begun
                && (step.starts_with("voter 0: sends round ")
                    || step.starts_with("voter 0: releases"))
        })
        .map(|(at, _)| *at)
        .collect();
    times.insert(0, begun);
    let longest = times
        .windows(2)
        .map(|pair| pair[1] - pair[0])
        .max()
        .unwrap();
    assert!(
        longest < Duration::from_millis(1_500),
        "the old primary's voter stopped for {longest:?}:\n{shown}"
    );
    assert_eq!(replica.hub.as_ref().unwrap().role(), Role::Primary);
    primary.stop().await;
    replica.stop().await;
    witness.stop().await;
}

/// A replica asks for votes with every change that it stored, also if no tick told its voter of them yet: the old
/// primary, which has them too, would refuse it otherwise. With the witness gone, the replica needs that vote.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_asks_with_every_change_that_it_stored() {
    let Voters {
        servers: [primary, replica, witness],
        addresses: _,
        directories: _directories,
    } = voters_ready_to_promote().await;
    let voting = replica.hub.as_ref().unwrap().voting.as_ref().unwrap();
    // The voter starts once the replica has data, with what it has then.
    wait_until("the replica's voter runs", || {
        voting.history_refreshes.load(Ordering::Relaxed) > 0
    })
    .await;
    // This waits for a tick that refreshes meanwhile.
    *voting.ticks_keep_history.lock().unwrap() = true;
    write(primary.address, "cpu", 4..=5).await;
    wait_until("the replica has the new writes", || {
        replica.timestamps("cpu") == [1, 2, 3, 4, 5]
    })
    .await;
    // The old primary's voter knows of the writes once it brought its history up to date after them.
    let primary_voting = primary.hub.as_ref().unwrap().voting.as_ref().unwrap();
    let refreshed = primary_voting.history_refreshes.load(Ordering::Relaxed);
    wait_until("the primary's voter knows of the writes", || {
        primary_voting.history_refreshes.load(Ordering::Relaxed) >= refreshed + 2
    })
    .await;
    witness.stop().await;
    let answers = ask(replica.address, &["REPLICA PROMOTE"]).await;
    assert_eq!(answers, ["OK"]);
    assert_eq!(replica.hub.as_ref().unwrap().role(), Role::Primary);
    assert_eq!(replica.timestamps("cpu"), [1, 2, 3, 4, 5]);
    primary.stop().await;
    replica.stop().await;
}

/// `REPLICA PROMOTE FORCE` asks the voters too, once the primary is gone, and doesn't wait for the lag limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replica_promote_force_asks_the_voters_when_the_primary_is_gone() {
    let Voters {
        servers: [primary, replica, witness],
        addresses: _,
        directories: _directories,
    } = start_voters_in(super::FailoverMode::On, true).await;
    wait_for_write(primary.address, "cpu", 1).await;
    wait_until("the replica has the write", || {
        replica.timestamps("cpu") == [1]
    })
    .await;
    primary.stop().await;
    let answers = ask(replica.address, &["REPLICA PROMOTE FORCE"]).await;
    assert_eq!(answers, ["OK"]);
    assert_eq!(replica.hub.as_ref().unwrap().role(), Role::Primary);
    wait_for_write(replica.address, "cpu", 2).await;
    replica.stop().await;
    witness.stop().await;
}

/// With two of three voters gone, no majority is left, and `REPLICA PROMOTE` can't win. `REPLICA PROMOTE ALONE` makes
/// the replica the primary without votes, and keeps failover off on it, also after a restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replica_promote_alone_needs_no_voters_and_keeps_failover_off() {
    let Voters {
        servers: [primary, replica, witness],
        addresses,
        directories,
    } = start_voters_in(super::FailoverMode::On, true).await;
    wait_for_write(primary.address, "cpu", 1).await;
    wait_until("the replica has the write", || {
        replica.timestamps("cpu") == [1]
    })
    .await;
    primary.stop().await;
    witness.stop().await;
    let refused = ask(replica.address, &["REPLICA PROMOTE FORCE"]).await;
    assert!(refused[0].starts_with("ERR PROMOTE_FAILED "), "{refused:?}");
    assert_eq!(replica.hub.as_ref().unwrap().role(), Role::Replica);
    let answers = ask(replica.address, &["REPLICA PROMOTE ALONE", "REPLICA"]).await;
    assert_eq!(answers[0], "OK");
    assert!(answers[1].contains(" failover=off "), "{answers:?}");
    assert_eq!(replica.hub.as_ref().unwrap().role(), Role::Primary);
    write(replica.address, "cpu", 2..=3).await;
    assert!(
        directories[1]
            .path()
            .join(super::failover::OFF_FILE_NAME)
            .exists()
    );
    replica.stop().await;
    // After a restart, it doesn't vote, and needs no lease to accept writes.
    let settings = voters_settings(super::FailoverMode::On, true, &addresses, 1);
    let again = Server::start(directories[1].path(), &settings).await;
    assert_eq!(again.hub.as_ref().unwrap().role(), Role::Primary);
    write(again.address, "cpu", 4..=4).await;
    assert_eq!(again.timestamps("cpu"), [1, 2, 3, 4]);
    let refused = ask(again.address, &["VOTE 2 2 1"]).await;
    assert!(refused[0].starts_with("ERR FAILOVER_OFF "), "{refused:?}");
    again.stop().await;
}

/// A primary that lost a majority of the voters refuses writes, until `REPLICA PROMOTE ALONE` turns failover off on it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replica_promote_alone_lets_a_primary_without_a_majority_write() {
    let Voters {
        servers: [primary, replica, witness],
        addresses: _,
        directories: _directories,
    } = start_voters_in(super::FailoverMode::On, true).await;
    wait_for_write(primary.address, "cpu", 1).await;
    replica.stop().await;
    witness.stop().await;
    wait_until("the primary's lease runs out", || {
        primary.hub.as_ref().unwrap().lease_refusal().is_some()
    })
    .await;
    let answer = try_write(primary.address, "cpu", 2).await;
    assert!(answer.starts_with("ERR NO_MAJORITY "), "{answer}");
    assert_eq!(
        ask(primary.address, &["REPLICA PROMOTE ALONE"]).await,
        ["OK"]
    );
    write(primary.address, "cpu", 3..=3).await;
    let refused = ask(primary.address, &["REPLICA PROMOTE ALONE"]).await;
    assert!(refused[0].starts_with("ERR NOT_REPLICA "), "{refused:?}");
    primary.stop().await;
}

/// After a planned promotion, `REPLICA OF` makes the old primary a replica of the new one: it shares every change, so
/// it goes on where it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replica_of_makes_a_replaced_primary_follow_the_new_one() {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    write(primary.address, "cpu", 1..=3).await;
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    wait_until("the replica is up to date", || {
        replica.timestamps("cpu").len() == 3
    })
    .await;
    assert_eq!(ask(replica.address, &["REPLICA PROMOTE"]).await, ["OK"]);
    let old = primary.hub.as_ref().unwrap();
    wait_until("the old primary hears it", || old.role() == Role::Replaced).await;
    write(replica.address, "cpu", 4..=5).await;
    assert_replaced_names_no_primary(primary.address).await;

    let answers = ask(
        primary.address,
        &[
            &format!("REPLICA OF {}", replica.address),
            "WRITE cpu 9 1.5",
        ],
    )
    .await;
    assert_eq!(answers[0], "OK");
    assert!(answers[1].starts_with("ERR READ_ONLY "), "{answers:?}");
    assert_eq!(old.role(), Role::Replica);
    // From now on, clients of Redis find the new primary here.
    let (_, info) = shown_to_redis(primary.address).await;
    let port = format!("master_port:{}", replica.address.port());
    assert!(info.contains(&port), "{port} in {info:?}");
    wait_until("the old primary has the new writes", || {
        primary.timestamps("cpu") == [1, 2, 3, 4, 5]
    })
    .await;
    write(replica.address, "cpu", 6..=6).await;
    wait_until("it keeps following", || {
        primary.timestamps("cpu").len() == 6
    })
    .await;
    // Asking again changes nothing, and the new primary can't follow itself.
    let again = format!("REPLICA OF {}", replica.address);
    assert_eq!(ask(primary.address, &[&again]).await, ["OK"]);
    let refused = ask(
        replica.address,
        &[&format!("REPLICA OF {}", replica.address)],
    )
    .await;
    assert!(
        refused[0].starts_with("ERR PRIMARY_UNREACHABLE "),
        "{refused:?}"
    );
    assert_eq!(replica.hub.as_ref().unwrap().role(), Role::Primary);
    write(replica.address, "cpu", 7..=7).await;
    primary.stop().await;
    replica.stop().await;
}

/// An old primary that wrote after the replica was promoted has changes that the new one lacks. `REPLICA OF` sets them
/// aside in a file of their own, says how many there are, and gets a new copy.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replica_of_sets_aside_what_only_an_old_primary_had() {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    write(primary.address, "cpu", 1..=2).await;
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    wait_until("the replica is up to date", || {
        replica.timestamps("cpu").len() == 2
    })
    .await;
    // The replica is cut off, the old primary goes on, and the replica is promoted while the old primary is away.
    let settings = replica_settings(&primary);
    replica.stop().await;
    write(primary.address, "cpu", 3..=5).await;
    primary.stop().await;
    let replica = Server::start(replica_directory.path(), &settings).await;
    // It hasn't heard from a primary since it started, and says so.
    let answer = &ask(replica.address, &["REPLICA PROMOTE FORCE"]).await[0];
    assert!(
        answer.starts_with("OK this server hasn't heard from a primary"),
        "{answer}"
    );
    write(replica.address, "cpu", 10..=10).await;
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    assert_eq!(primary.timestamps("cpu"), [1, 2, 3, 4, 5]);

    // A server that refuses to be followed leaves it as it was.
    let refused = ask(primary.address, &["REPLICA OF 127.0.0.1:1"]).await;
    assert!(
        refused[0].starts_with("ERR PRIMARY_UNREACHABLE "),
        "{refused:?}"
    );
    write(primary.address, "cpu", 6..=6).await;
    let answers = ask(
        primary.address,
        &[
            &format!("REPLICA OF {}", replica.address),
            "WRITE cpu 9 1.5",
        ],
    )
    .await;
    assert!(
        answers[0].starts_with("OK this server had 4 changes with 4 points from "),
        "{answers:?}"
    );
    assert!(answers[0].contains(" after position 2 "), "{answers:?}");
    assert!(answers[1].starts_with("ERR READ_ONLY "), "{answers:?}");
    let old = Arc::clone(primary.hub.as_ref().unwrap());
    assert_eq!(old.role(), Role::Replica);
    let replaced = primary_directory
        .path()
        .join(super::aside::REPLACED_DIRECTORY);
    let files: Vec<_> = std::fs::read_dir(&replaced)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let mut listed = Vec::new();
    super::aside::print_changes(&files[0], &mut listed).unwrap();
    let commands: Vec<_> = String::from_utf8(listed)
        .unwrap()
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(str::to_owned)
        .collect();
    assert_eq!(
        commands,
        [
            "WRITE cpu 3 1.5",
            "WRITE cpu 4 1.5",
            "WRITE cpu 5 1.5",
            "WRITE cpu 6 1.5"
        ]
    );

    // It asks for a copy instead of following from where it is, can't be promoted or stand meanwhile, and puts the
    // copy in place at its next start.
    assert!(old.lacks_data());
    wait_until("the old primary received a copy", || old.has_copy()).await;
    drop(old);
    primary.stop().await;
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    assert_eq!(primary.hub.as_ref().unwrap().role(), Role::Replica);
    assert!(
        !primary_directory
            .path()
            .join(super::rejoin::COPY_WANTED_NAME)
            .exists()
    );
    assert_eq!(std::fs::read_dir(&replaced).unwrap().count(), 1);
    write(replica.address, "cpu", 11..=11).await;
    wait_until("the old primary has the data of the new one", || {
        primary.timestamps("cpu") == [1, 2, 10, 11]
    })
    .await;
    primary.stop().await;
    replica.stop().await;
}

/// The other way around: the primary of the newer term is told to follow the old one. What only it has is set aside, as
/// for an old primary, and the answer says how much.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replica_of_sets_aside_what_only_the_primary_of_a_newer_term_had() {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    write(primary.address, "cpu", 1..=2).await;
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    wait_until("the replica is up to date", || {
        replica.timestamps("cpu").len() == 2
    })
    .await;
    let settings = replica_settings(&primary);
    replica.stop().await;
    write(primary.address, "cpu", 3..=5).await;
    primary.stop().await;
    let newer = Server::start(replica_directory.path(), &settings).await;
    let answer = &ask(newer.address, &["REPLICA PROMOTE FORCE"]).await[0];
    assert!(answer.starts_with("OK "), "{answer}");
    write(newer.address, "cpu", 10..=11).await;
    let older = Server::start(primary_directory.path(), &primary_settings()).await;
    assert_eq!(older.timestamps("cpu"), [1, 2, 3, 4, 5]);
    assert_eq!(older.hub.as_ref().unwrap().role(), Role::Primary);

    let answers = ask(
        newer.address,
        &[&format!("REPLICA OF {}", older.address), "WRITE cpu 12 1.5"],
    )
    .await;
    assert!(
        answers[0].starts_with("OK this server had 2 changes with 2 points from "),
        "{answers:?}"
    );
    assert!(answers[0].contains(" after position 2 "), "{answers:?}");
    assert!(answers[1].starts_with("ERR READ_ONLY "), "{answers:?}");
    let hub = Arc::clone(newer.hub.as_ref().unwrap());
    assert_eq!(hub.role(), Role::Replica);
    let replaced = replica_directory
        .path()
        .join(super::aside::REPLACED_DIRECTORY);
    let files: Vec<_> = std::fs::read_dir(&replaced)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let mut listed = Vec::new();
    super::aside::print_changes(&files[0], &mut listed).unwrap();
    let commands: Vec<_> = String::from_utf8(listed)
        .unwrap()
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(str::to_owned)
        .collect();
    assert_eq!(commands, ["WRITE cpu 10 1.5", "WRITE cpu 11 1.5"]);

    // It takes the data of the older term at its next start, and keeps the file.
    wait_until("the server of the newer term received a copy", || {
        hub.has_copy()
    })
    .await;
    drop(hub);
    newer.stop().await;
    let newer = Server::start(replica_directory.path(), &settings).await;
    assert_eq!(newer.hub.as_ref().unwrap().role(), Role::Replica);
    assert_eq!(std::fs::read_dir(&replaced).unwrap().count(), 1);
    wait_until("it has the data of the older term", || {
        newer.timestamps("cpu") == [1, 2, 3, 4, 5]
    })
    .await;
    newer.stop().await;
    older.stop().await;
}

/// Settings of a primary that keeps no logs for replicas.
fn without_logs() -> ReplicationSettings {
    ReplicationSettings {
        log_bytes: Some(0),
        ..primary_settings()
    }
}

/// Small segments, so that logs are soon replaced, and old ones go once their points are in segments.
fn small_segments() -> EngineOptions {
    let mut options = EngineOptions::default();
    options.limits.memory.segment_points = 2;
    options
}

/// Starts the server of `directory` again, and waits until its last change is in none of its logs: a start moves what
/// the logs have to segments, and a server that keeps no logs for replicas deletes them then.
async fn start_without_last_change(directory: &Path, settings: &ReplicationSettings) -> Server {
    let server = Server::start_with(directory, settings, small_segments()).await;
    wait_until("the last change is in no log", || {
        // The server moves and deletes old logs meanwhile. The engine looks again for one that went right before it
        // was read.
        let last = server.engine.durable_position().unwrap().unwrap();
        server.engine.find_change(last - 1).unwrap().is_none()
    })
    .await;
    server
}

/// A server whose last change is in none of its logs still says where it is when it joins. With changes that the new
/// primary lacks, which its logs don't have either, `REPLICA OF` refuses with `CHANGES_LOST` and changes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replica_of_refuses_with_changes_lost_when_the_last_change_left_the_logs() {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let primary =
        Server::start_with(primary_directory.path(), &without_logs(), small_segments()).await;
    // The replica follows from the start, since the primary keeps no logs for one that comes later.
    let settings = replica_settings(&primary);
    let replica = Server::start(replica_directory.path(), &settings).await;
    write(primary.address, "cpu", 1..=2).await;
    wait_until("the replica is up to date", || {
        replica.timestamps("cpu").len() == 2
    })
    .await;
    replica.stop().await;
    write(primary.address, "cpu", 3..=8).await;
    primary.stop().await;
    let replica = Server::start(replica_directory.path(), &settings).await;
    let answer = &ask(replica.address, &["REPLICA PROMOTE FORCE"]).await[0];
    assert!(answer.starts_with("OK "), "{answer}");
    write(replica.address, "cpu", 10..=10).await;

    let primary = start_without_last_change(primary_directory.path(), &without_logs()).await;
    let answer = &ask(
        primary.address,
        &[&format!("REPLICA OF {}", replica.address)],
    )
    .await[0];
    assert!(answer.starts_with("ERR CHANGES_LOST "), "{answer}");
    assert_eq!(primary.hub.as_ref().unwrap().role(), Role::Primary);
    assert_eq!(primary.timestamps("cpu"), [1, 2, 3, 4, 5, 6, 7, 8]);
    write(primary.address, "cpu", 9..=9).await;
    for name in [
        super::aside::REPLACED_DIRECTORY,
        super::rejoin::COPY_WANTED_NAME,
    ] {
        assert!(!primary_directory.path().join(name).exists(), "{name}");
    }
    primary.stop().await;
    replica.stop().await;
}

/// A replica with a change of its own at a position of its primary is refused, also if it keeps no logs for replicas and
/// the change is in none of its logs anymore. In the same term, only the checksum of the last change shows it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_with_a_change_of_its_own_is_refused_without_its_logs() {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    let settings = ReplicationSettings {
        log_bytes: Some(0),
        ..replica_settings(&primary)
    };
    let replica = Server::start_with(replica_directory.path(), &settings, small_segments()).await;
    write(primary.address, "cpu", 1..=3).await;
    wait_until("the replica is up to date", || {
        replica.timestamps("cpu") == [1, 2, 3]
    })
    .await;
    replica.stop().await;

    let open = || {
        let prepared = prepare(replica_directory.path(), &settings)
            .unwrap()
            .unwrap();
        let mut options = small_segments();
        prepared.set_options(&mut options);
        let engine = Engine::open_with_options(replica_directory.path(), options).unwrap();
        (engine, prepared)
    };
    let (engine, prepared) = open();
    engine
        .write("cpu".parse().unwrap(), &Point::new(100, 1.5))
        .unwrap();
    assert_eq!(engine.durable_position().unwrap(), Some(4));
    drop((engine, prepared));
    // A start moves what the logs have to segments.
    let (engine, prepared) = open();
    wait_until("the change is in no log", || {
        engine.find_change(3).unwrap().is_none()
    })
    .await;
    assert_eq!(engine.durable_position().unwrap(), Some(4));
    drop((engine, prepared));

    write(primary.address, "cpu", 4..=5).await;
    // The copy that a refused replica gets would take the refusal from the report.
    let replica =
        Server::start_holding_copies(replica_directory.path(), &settings, small_segments(), 6)
            .await;
    wait_until("the primary refuses it", || {
        primary_failure(&replica).is_some_and(|failure| failure.contains("DIVERGED"))
    })
    .await;
    assert_eq!(replica.timestamps("cpu"), [1, 2, 3, 100]);
    replica.stop().await;
    primary.stop().await;
}

/// How the primary of [`a_replica_right_before_the_oldest_log`] loses the log with the replica's last change.
#[derive(Clone, Copy, PartialEq)]
enum Loses {
    /// It keeps no logs for replicas, and starts again.
    AtItsStart,
    /// It keeps the newest ones up to a limit, as it does without a setting, and goes over it.
    AtItsLimit,
}

/// A replica that stopped right before the oldest log of its primary goes on from there if its last change is the
/// primary's, and is refused if it is one of its own. The primary has that change in no log anymore, but later ones.
async fn a_replica_right_before_the_oldest_log(loses: Loses, has_its_own: bool) {
    // Room for four logs, which begin with 4 KiB each. The default is this limit too, only larger.
    const LIMIT: u64 = 20_000;
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let at_start = without_logs();
    let at_limit = ReplicationSettings {
        log_bytes: Some(LIMIT),
        ..primary_settings()
    };
    let primary_settings = match loses {
        Loses::AtItsStart => &at_start,
        Loses::AtItsLimit => &at_limit,
    };
    let primary =
        Server::start_with(primary_directory.path(), primary_settings, small_segments()).await;
    let address = primary.address;
    let settings = replica_settings(&primary);
    let replica = Server::start(replica_directory.path(), &settings).await;
    write(address, "cpu", 1..=3).await;
    if !has_its_own {
        write(address, "cpu", 4..=4).await;
    }
    wait_until("the replica is up to date", || {
        replica.timestamps("cpu") == primary.timestamps("cpu")
    })
    .await;
    replica.stop().await;
    if has_its_own {
        write(address, "cpu", 4..=4).await;
        let prepared = prepare(replica_directory.path(), &settings)
            .unwrap()
            .unwrap();
        let mut options = EngineOptions::default();
        prepared.set_options(&mut options);
        let engine = Engine::open_with_options(replica_directory.path(), options).unwrap();
        let own = Point::new(100, 1.5);
        engine.write("cpu".parse().unwrap(), &own).unwrap();
        assert_eq!(engine.durable_position().unwrap(), Some(4));
        drop((engine, prepared));
    }

    let mut last = 4;
    let primary = match loses {
        Loses::AtItsStart => {
            primary.stop().await;
            let primary =
                start_without_last_change(primary_directory.path(), primary_settings).await;
            primary.stop().await;
            // On the address that the replica knows.
            let listener = bind_again(address).await;
            Server::start_on(
                listener,
                primary_directory.path(),
                primary_settings,
                EngineOptions::default(),
            )
        }
        Loses::AtItsLimit => {
            // The primary is done with old logs before each point, so that it deletes only one at a time.
            let is_done = || {
                let names = std::fs::read_dir(primary_directory.path()).unwrap();
                let names = names.map(|entry| entry.unwrap().file_name());
                // The first one, `nova.wal`, only says that others follow.
                let is_log =
                    |name: &std::ffi::OsString| name.to_string_lossy().starts_with("nova-");
                names.filter(is_log).count() == 1 && primary.engine.kept_log_bytes() <= LIMIT
            };
            while primary.engine.find_change(3).unwrap().is_some() {
                assert!(last < 1_000, "the primary deletes no logs");
                last += 1;
                write(address, "cpu", last..=last).await;
                wait_until("the primary is done with old logs", is_done).await;
            }
            primary
        }
    };
    if loses == Loses::AtItsStart {
        last += 1;
        write(address, "cpu", last..=last).await;
    } else {
        assert!(primary.engine.kept_log_bytes() > 0, "it keeps no logs");
    }
    assert!(primary.engine.find_change(3).unwrap().is_none());
    assert!(primary.engine.find_change(4).unwrap().is_some());

    // The copy that a refused replica gets would take the refusal from the report.
    let (directory, options) = (replica_directory.path(), EngineOptions::default());
    let replica = Server::start_holding_copies(directory, &settings, options, 6).await;
    if has_its_own {
        wait_until("the primary refuses it", || {
            primary_failure(&replica).is_some_and(|failure| failure.contains("DIVERGED"))
        })
        .await;
        assert_eq!(replica.timestamps("cpu"), [1, 2, 3, 100]);
    } else {
        wait_until("it goes on from where it was", || {
            replica.timestamps("cpu") == (1..=last).collect::<Vec<_>>()
        })
        .await;
        assert!(!replica.hub.as_ref().unwrap().has_copy());
    }
    replica.stop().await;
    primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_right_before_the_oldest_log_goes_on() {
    a_replica_right_before_the_oldest_log(Loses::AtItsStart, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_with_its_own_change_right_before_the_oldest_log_is_refused() {
    a_replica_right_before_the_oldest_log(Loses::AtItsStart, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_right_before_the_oldest_log_within_the_limit_goes_on() {
    a_replica_right_before_the_oldest_log(Loses::AtItsLimit, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_with_its_own_change_right_before_the_oldest_log_within_the_limit_is_refused() {
    a_replica_right_before_the_oldest_log(Loses::AtItsLimit, true).await;
}

/// What a server said about replicas that went on without a comparison: the position, and who lacked the checksum.
fn uncompared(server: &Server) -> Vec<(u64, String)> {
    let hub = server.hub.as_ref().unwrap();
    hub.test.uncompared.lock().unwrap().clone()
}

/// What a server has of the checksum of its last change once the log with it is gone.
#[derive(Clone, Copy)]
enum Note {
    /// No note, as after an upgrade.
    Missing,
    /// That of an earlier change, as after a loss of power between the end of the log and its note on a full disk.
    Older,
}

impl Note {
    fn leave(self, directory: &Path) {
        let path = directory.join("LAST_CHANGE");
        let mut note = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        if matches!(self, Self::Older) {
            // The position comes after eight letters and the stream, and the checksum of the note at the end.
            assert_eq!(note[24..32], 4_u64.to_le_bytes());
            note[24..32].copy_from_slice(&3_u64.to_le_bytes());
            let (contents, checksum) = note.split_last_chunk_mut::<4>().unwrap();
            *checksum = crc32fast::hash(contents).to_le_bytes();
            std::fs::write(&path, note).unwrap();
        }
    }
}

/// A replica goes on if one side has neither the last change nor a note of it. The primary says so, once, and the replica
/// if it is the one that lacks it.
async fn a_replica_goes_on_without_a_comparison(primary_lacks_it: bool, note: Note) {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let (keeps, keeps_none) = (primary_settings(), without_logs());
    let primary_settings = if primary_lacks_it {
        &keeps_none
    } else {
        &keeps
    };
    let primary =
        Server::start_with(primary_directory.path(), primary_settings, small_segments()).await;
    let address = primary.address;
    let mut settings = replica_settings(&primary);
    settings.log_bytes = (!primary_lacks_it).then_some(0);
    let replica = Server::start_with(replica_directory.path(), &settings, small_segments()).await;
    write(address, "cpu", 1..=4).await;
    wait_until("the replica is up to date", || {
        replica.timestamps("cpu") == [1, 2, 3, 4]
    })
    .await;
    replica.stop().await;

    let primary = if primary_lacks_it {
        primary.stop().await;
        let primary = start_without_last_change(primary_directory.path(), primary_settings).await;
        primary.stop().await;
        note.leave(primary_directory.path());
        let listener = bind_again(address).await;
        let options = EngineOptions::default();
        Server::start_on(
            listener,
            primary_directory.path(),
            primary_settings,
            options,
        )
    } else {
        let replica = start_without_last_change(replica_directory.path(), &settings).await;
        replica.stop().await;
        note.leave(replica_directory.path());
        primary
    };
    assert_eq!(uncompared(&primary), []);

    let replica = Server::start(replica_directory.path(), &settings).await;
    wait_until("the replica joins", || !uncompared(&primary).is_empty()).await;
    write(address, "cpu", 5..=5).await;
    wait_until("the replica goes on", || {
        replica.timestamps("cpu") == [1, 2, 3, 4, 5]
    })
    .await;
    // The primary sends something every second.
    sleep(Duration::from_millis(2_500)).await;
    let expected = |lacks: &str| vec![(4, lacks.to_owned())];
    if primary_lacks_it {
        assert_eq!(uncompared(&primary), expected("this server"));
        assert_eq!(uncompared(&replica), []);
    } else {
        assert_eq!(uncompared(&primary), expected("the replica"));
        assert_eq!(uncompared(&replica), expected("this server"));
    }
    assert_eq!(primary_failure(&replica), None);
    replica.stop().await;
    primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_goes_on_if_its_primary_lacks_the_checksum() {
    a_replica_goes_on_without_a_comparison(true, Note::Missing).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_does_not_take_an_older_note_for_the_last_change() {
    a_replica_goes_on_without_a_comparison(true, Note::Older).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_that_lacks_the_checksum_goes_on() {
    a_replica_goes_on_without_a_comparison(false, Note::Missing).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_does_not_take_an_older_note_for_its_last_change() {
    a_replica_goes_on_without_a_comparison(false, Note::Older).await;
}

/// The data of a replica that was promoted can begin with a copy, whose last change is in none of its logs. The copy
/// said what its checksum is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_that_began_with_a_copy_compares_its_last_change() {
    let (first_directory, directory) = (data_directory(), data_directory());
    let first = Server::start_with(first_directory.path(), &without_logs(), small_segments()).await;
    write(first.address, "cpu", 1..=4).await;
    let expected = first.engine.change_checksum(4).unwrap().unwrap();
    let address = first.address;
    first.stop().await;
    let first = start_without_last_change(first_directory.path(), &without_logs()).await;
    first.stop().await;
    let first = Server::start_on(
        bind_again(address).await,
        first_directory.path(),
        &without_logs(),
        EngineOptions::default(),
    );
    let settings = replica_settings(&first);
    let server = Server::start(directory.path(), &settings).await;
    let hub = Arc::clone(server.hub.as_ref().unwrap());
    wait_until("the replica received a copy", || hub.has_copy()).await;
    drop(hub);
    server.stop().await;
    let server = Server::start(directory.path(), &settings).await;
    wait_until("the replica follows", || {
        server.timestamps("cpu") == [1, 2, 3, 4] && primary_failure(&server).is_none()
    })
    .await;
    let hub = server.hub.as_ref().unwrap();
    let promoted = Instant::now();
    // It is refused until the replica has heard from its primary.
    while hub.role() != Role::Primary {
        let answer = ask(server.address, &["REPLICA PROMOTE"]).await;
        assert!(promoted.elapsed() < Duration::from_secs(20), "{answer:?}");
        sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(server.engine.change_checksum(4).unwrap(), None);

    let join = |checksum| {
        let state = hub.lock_state();
        let position = nova_replication::Position::new(4);
        let term = state.terms.term_of(position);
        nova_replication::JoinRequest {
            server: nova_replication::ServerId::from_bytes([9; 16]),
            name: "another".to_owned(),
            stream: state.stream,
            last: Some(nova_replication::LastChange {
                term: term.number,
                term_id: term.id,
                position,
                checksum,
            }),
            newest_record: NEWEST_RECORD,
            wants_copy: false,
        }
    };
    let answer = hub.decide_now(&join(expected)).unwrap();
    assert!(matches!(
        answer,
        super::Answer::Continue {
            lacks_checksum: None,
            ..
        }
    ));
    let answer = hub.decide_now(&join(expected ^ 1)).unwrap();
    assert!(matches!(
        answer,
        super::Answer::Refuse(nova_replication::Refusal::Diverged)
    ));
    server.stop().await;
    first.stop().await;
}

/// After a planned promotion, an old primary whose last change is in none of its logs follows the new one: from where
/// it is if the new primary has the logs after that, or else with a copy. It isn't taken for a new replica.
async fn replica_of_follows_without_the_last_change_in_a_log(new_keeps_logs: bool) {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let primary =
        Server::start_with(primary_directory.path(), &without_logs(), small_segments()).await;
    let (settings, options) = if new_keeps_logs {
        (replica_settings(&primary), EngineOptions::default())
    } else {
        let settings = ReplicationSettings {
            log_bytes: Some(0),
            ..replica_settings(&primary)
        };
        (settings, small_segments())
    };
    // The replica follows from the start, since the primary keeps no logs for one that comes later.
    let replica = Server::start_with(replica_directory.path(), &settings, options).await;
    write(primary.address, "cpu", 1..=3).await;
    wait_until("the replica is up to date", || {
        replica.timestamps("cpu").len() == 3
    })
    .await;
    assert_eq!(ask(replica.address, &["REPLICA PROMOTE"]).await, ["OK"]);
    let old = Arc::clone(primary.hub.as_ref().unwrap());
    wait_until("the old primary hears it", || old.role() == Role::Replaced).await;
    drop(old);
    primary.stop().await;
    write(replica.address, "cpu", 4..=7).await;
    if !new_keeps_logs {
        wait_until("the new primary's logs lack the changes after 3", || {
            replica.engine.find_change(3).unwrap().is_none()
        })
        .await;
    }

    let primary = start_without_last_change(primary_directory.path(), &without_logs()).await;
    let old = Arc::clone(primary.hub.as_ref().unwrap());
    assert_eq!(old.role(), Role::Replaced);
    let answer = ask(
        primary.address,
        &[&format!("REPLICA OF {}", replica.address)],
    )
    .await;
    assert_eq!(answer, ["OK"]);
    let primary = if new_keeps_logs {
        wait_until("the old primary follows from where it is", || {
            primary.timestamps("cpu") == [1, 2, 3, 4, 5, 6, 7]
        })
        .await;
        assert!(!old.has_copy());
        drop(old);
        primary
    } else {
        wait_until("the old primary received a copy", || old.has_copy()).await;
        drop(old);
        primary.stop().await;
        Server::start_with(primary_directory.path(), &without_logs(), small_segments()).await
    };
    assert_eq!(primary.hub.as_ref().unwrap().role(), Role::Replica);
    for name in [
        super::aside::REPLACED_DIRECTORY,
        super::rejoin::COPY_WANTED_NAME,
    ] {
        assert!(!primary_directory.path().join(name).exists(), "{name}");
    }
    write(replica.address, "cpu", 8..=8).await;
    wait_until("it keeps following", || {
        primary.timestamps("cpu") == [1, 2, 3, 4, 5, 6, 7, 8]
    })
    .await;
    primary.stop().await;
    replica.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replica_of_continues_when_the_last_change_left_the_logs() {
    replica_of_follows_without_the_last_change_in_a_log(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replica_of_gets_a_copy_when_the_last_change_left_the_logs_of_both() {
    replica_of_follows_without_the_last_change_in_a_log(false).await;
}

// What a client sees on a replica: each test backs one statement of docs/COMMANDS.md#what-a-client-sees-on-a-replica.

/// Sends one command over RESP, and returns the first line of the answer.
async fn ask_redis(address: SocketAddr, words: &[&str]) -> String {
    let mut request = format!("*{}\r\n", words.len());
    for word in words {
        let _ = write!(request, "${}\r\n{word}\r\n", word.len());
    }
    let stream = TcpStream::connect(address).await.unwrap();
    let (reader, mut writer) = stream.into_split();
    writer.write_all(request.as_bytes()).await.unwrap();
    let mut lines = BufReader::new(reader).lines();
    lines.next_line().await.unwrap().unwrap()
}

/// "The primary shows a write at once": each confirmed write is in a read on another connection right after.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_primary_shows_a_confirmed_write_on_every_connection() {
    let directory = data_directory();
    let primary = Server::start(directory.path(), &primary_settings()).await;
    for timestamp in 1..=50 {
        assert_eq!(try_write(primary.address, "cpu", timestamp).await, "OK");
        let answer = ask(primary.address, &["RANGE cpu 0 100"]).await.remove(0);
        assert!(
            answer.starts_with(&format!("POINTS {timestamp} ")),
            "{answer}"
        );
    }
    primary.stop().await;
}

/// "A replica shows changes in the order in which the primary made them": however far it is, it has all writes up to
/// some point, and none after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_shows_changes_in_the_order_of_the_primary() {
    const WRITES: i64 = 300;
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    wait_until("the replica follows its primary", || {
        hub.report()
            .primary
            .is_some_and(|primary| primary.connected)
    })
    .await;
    drop(hub);

    let address = primary.address;
    let writer = tokio::spawn(async move { write(address, "cpu", 1..=WRITES).await });
    let started = Instant::now();
    let mut seen = Vec::new();
    loop {
        let timestamps = replica.timestamps("cpu");
        let expected: Vec<i64> = (1..).take(timestamps.len()).collect();
        assert_eq!(timestamps, expected, "a gap after {seen:?}");
        seen = timestamps;
        if seen.len() == usize::try_from(WRITES).unwrap() {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "waited for all writes"
        );
        tokio::task::yield_now().await;
    }
    writer.await.unwrap();
    replica.stop().await;
    primary.stop().await;
}

/// "A replica without its primary still answers reads, from what it has": it lacks writes that the primary confirmed
/// while it was away, says that it isn't connected, and isn't ready with `max_replica_lag_ms`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_without_its_primary_answers_from_what_it_has() {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    write(primary.address, "cpu", 1..=5).await;
    let settings = ReplicationSettings {
        max_lag_ms: 3_000,
        ..replica_settings(&primary)
    };
    let replica = Server::start(replica_directory.path(), &settings).await;
    wait_until("the replica has the first points", || {
        replica.timestamps("cpu").len() == 5
    })
    .await;
    replica.stop().await;
    write(primary.address, "cpu", 6..=8).await;
    primary.stop().await;

    let replica = Server::start(replica_directory.path(), &settings).await;
    let answers = ask(replica.address, &["RANGE cpu 0 100", "REPLICA"]).await;
    assert!(answers[0].starts_with("POINTS 5 "), "{}", answers[0]);
    assert!(answers[1].contains(" connected=false"), "{}", answers[1]);
    assert!(replica.monitor.readiness().is_err());
    assert!(!answers[0].contains("INCOMPLETE"), "{}", answers[0]);
    replica.stop().await;
}

/// Passes what a replica sends to its primary at `target`, and what comes back unless `is_held` is true.
async fn hold_back(target: SocketAddr, is_held: Arc<AtomicBool>) -> (SocketAddr, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        while let Ok((replica, _)) = listener.accept().await {
            let primary = TcpStream::connect(target).await.unwrap();
            let (mut from_replica, mut to_replica) = replica.into_split();
            let (mut from_primary, mut to_primary) = primary.into_split();
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut from_replica, &mut to_primary).await;
            });
            let is_held = Arc::clone(&is_held);
            tokio::spawn(async move {
                let mut bytes = vec![0; 4096];
                while let Ok(count @ 1..) = from_primary.read(&mut bytes).await {
                    while is_held.load(Ordering::Relaxed) {
                        sleep(Duration::from_millis(5)).await;
                    }
                    if to_replica.write_all(&bytes[..count]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    (address, task)
}

/// "A replica shows it a little later": until it has a change, a read answers without it and doesn't say so. The
/// primary says how many changes it is behind, and both say for how long.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_that_is_behind_answers_without_the_change_and_both_say_how_far() {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    write(primary.address, "cpu", 1..=5).await;
    let is_held = Arc::new(AtomicBool::new(false));
    let (proxy, task) = hold_back(primary.address, Arc::clone(&is_held)).await;
    let settings = ReplicationSettings {
        replica_of: Some(proxy.to_string()),
        ..replica_settings(&primary)
    };
    let replica = Server::start(replica_directory.path(), &settings).await;
    let (replica_hub, primary_hub) = (
        Arc::clone(replica.hub.as_ref().unwrap()),
        Arc::clone(primary.hub.as_ref().unwrap()),
    );
    wait_until("both sides know that the replica is up to date", || {
        let caught_up = replica_hub.report().primary.unwrap().behind_changes == Some(0);
        let replicas = primary_hub.report().replicas;
        caught_up && replicas.len() == 1 && replicas[0].behind_changes == 0
    })
    .await;

    is_held.store(true, Ordering::Relaxed);
    write(primary.address, "cpu", 6..=8).await;
    let answer = ask(replica.address, &["RANGE cpu 0 100"]).await.remove(0);
    assert!(answer.starts_with("POINTS 5 "), "{answer}");
    assert!(!answer.contains("INCOMPLETE"), "{answer}");
    assert_eq!(primary_hub.report().replicas[0].behind_changes, 3);
    let metrics = primary.monitor.exposition();
    let line = "nova_replica_lag_changes{replica=\"test\"} 3";
    assert!(metrics.contains(line), "{line} in:\n{metrics}");
    // The replica hasn't heard of the changes, but its distance in time grows.
    let behind_ms = || replica_hub.report().primary.unwrap().behind_ms.unwrap();
    wait_until("the replica is 2 seconds behind", || behind_ms() >= 2_000).await;
    wait_until("the primary says a second too", || {
        primary_hub.report().replicas[0].behind_ms >= 1_000
    })
    .await;
    let answer = ask(replica.address, &["REPLICA"]).await.remove(0);
    assert!(answer.contains("behind_ms="), "{answer}");
    assert!(replica.monitor.describe().contains("behind_ms: "));
    let metrics = replica.monitor.exposition();
    let seconds = metrics
        .lines()
        .find_map(|line| line.strip_prefix("nova_replica_lag_seconds "))
        .unwrap();
    assert!(seconds.parse::<f64>().unwrap() >= 2.0, "{seconds}");

    is_held.store(false, Ordering::Relaxed);
    wait_until("the replica has the changes", || {
        replica.timestamps("cpu").len() == 8
    })
    .await;
    wait_until("the distance is small again", || {
        behind_ms() < 2_000 && primary_hub.report().replicas[0].behind_changes == 0
    })
    .await;
    drop((replica_hub, primary_hub));
    replica.stop().await;
    primary.stop().await;
    task.abort();
}

/// "While nothing is written, an up-to-date replica is 0 to 1 second behind. The primary shows 0 for it."
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_up_to_date_replica_is_at_most_a_second_behind_while_nothing_is_written() {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    write(primary.address, "cpu", 1..=5).await;
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    let (replica_hub, primary_hub) = (
        Arc::clone(replica.hub.as_ref().unwrap()),
        Arc::clone(primary.hub.as_ref().unwrap()),
    );
    wait_until("both sides know that the replica is up to date", || {
        let caught_up = replica_hub.report().primary.unwrap().behind_changes == Some(0);
        let replicas = primary_hub.report().replicas;
        caught_up && replicas.len() == 1 && replicas[0].behind_changes == 0
    })
    .await;
    // Over several messages of the primary, with a margin for a slow machine.
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(3_500) {
        let behind = replica_hub.report().primary.unwrap().behind_ms.unwrap();
        assert!(behind <= 1_800, "the replica says {behind} ms");
        assert_eq!(primary_hub.report().replicas[0].behind_ms, 0);
        sleep(Duration::from_millis(50)).await;
    }
    drop((replica_hub, primary_hub));
    replica.stop().await;
    primary.stop().await;
}

/// Over Redis: a replica refuses writes with `READONLY` and names its primary, and "Nova has nothing like Redis's `WAIT`
/// yet".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn over_redis_a_replica_refuses_writes_and_there_is_no_wait() {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    let answer = ask_redis(replica.address, &["TS.ADD", "cpu", "1", "1.5"]).await;
    let expected = format!(
        "-READONLY this server is a replica; write to {}",
        primary.address
    );
    assert_eq!(answer, expected);
    for words in [
        &["WAIT", "1", "0"][..],
        &["ROLE"][..],
        &["REPLICAOF", "a", "1"][..],
    ] {
        let answer = ask_redis(primary.address, words).await;
        let expected = format!("-ERR unknown command '{}'", words[0]);
        assert!(answer.starts_with(&expected), "{answer}");
    }
    replica.stop().await;
    primary.stop().await;
}

/// Sends one command over RESP 2, and returns the lines of the answer up to the one that `last` begins.
async fn redis_lines(address: SocketAddr, words: &[&str], last: &str) -> Vec<String> {
    let mut request = format!("*{}\r\n", words.len());
    for word in words {
        let _ = write!(request, "${}\r\n{word}\r\n", word.len());
    }
    let stream = TcpStream::connect(address).await.unwrap();
    let (reader, mut writer) = stream.into_split();
    writer.write_all(request.as_bytes()).await.unwrap();
    let mut lines = BufReader::new(reader).lines();
    let mut answer = Vec::new();
    while let Some(line) = lines.next_line().await.unwrap() {
        let is_last = line.starts_with(last);
        answer.push(line);
        if is_last {
            break;
        }
    }
    answer
}

/// Clients of Redis, such as Lettuce, find the primary from a replica with `INFO replication`, and `HELLO` says the role.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clients_of_redis_see_the_role_and_the_primary() {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    write(primary.address, "cpu", 1..=3).await;
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    let hub = Arc::clone(primary.hub.as_ref().unwrap());
    wait_until("the primary knows its replica", || {
        hub.replicas()
            .first()
            .is_some_and(|replica| replica.confirmed.get() == 3)
    })
    .await;
    drop(hub);

    let info = redis_lines(
        replica.address,
        &["INFO", "replication"],
        "master_repl_offset",
    )
    .await;
    let port = primary.address.port();
    for line in [
        "# Replication".to_owned(),
        "role:slave".to_owned(),
        "master_host:127.0.0.1".to_owned(),
        format!("master_port:{port}"),
        "master_link_status:up".to_owned(),
        "master_sync_in_progress:0".to_owned(),
        "slave_repl_offset:3".to_owned(),
        "slave_read_only:1".to_owned(),
        "connected_slaves:0".to_owned(),
        "master_repl_offset:3".to_owned(),
    ] {
        assert!(info.contains(&line), "{line} in {info:?}");
    }
    let info = redis_lines(primary.address, &["INFO"], "master_repl_offset").await;
    for line in ["role:master", "connected_slaves:1", "master_repl_offset:3"] {
        assert!(info.iter().any(|shown| shown == line), "{line} in {info:?}");
    }
    assert!(!info.iter().any(|shown| shown.starts_with("master_host")));

    for (server, role) in [(&replica, "replica"), (&primary, "master")] {
        let hello = redis_lines(server.address, &["HELLO", "2"], "modules").await;
        let at = hello.iter().position(|line| line == "role").unwrap();
        assert_eq!(hello[at + 2], role, "{hello:?}");
    }
    replica.stop().await;
    primary.stop().await;
}

/// Returns the role that `HELLO` shows, and the lines of the section `# Replication` of `INFO`.
async fn shown_to_redis(address: SocketAddr) -> (Option<String>, Vec<String>) {
    let hello = redis_lines(address, &["HELLO", "2"], "modules").await;
    let role = hello
        .iter()
        .position(|line| line == "role")
        .map(|at| hello[at + 2].clone());
    let info = redis_lines(address, &["INFO", "replication"], "master_repl_offset").await;
    let start = info.iter().position(|line| line == "# Replication");
    (
        role,
        info[start.expect("a section # Replication")..].to_vec(),
    )
}

/// Checks that a server that was replaced shows itself as a replica to clients of Redis, and names no primary: after a
/// promotion by hand it only knows the name of the replica that took over.
async fn assert_replaced_names_no_primary(address: SocketAddr) {
    let (role, info) = shown_to_redis(address).await;
    assert_eq!(role.as_deref(), Some("replica"));
    assert_eq!(info[1], "role:slave", "{info:?}");
    assert!(
        info.iter().any(|line| line == "master_link_status:down"),
        "{info:?}"
    );
    assert!(
        !info
            .iter()
            .any(|line| line.starts_with("master_host") || line.starts_with("master_port")),
        "{info:?}"
    );
}

/// Starts three voters with failover on, a lease of 1 s, and a limit of `max_lag_ms` on the age of a replica's data.
/// The primary has a write, and the replica at place 1 has it too.
async fn start_voters_with_limit(with_witness: bool, max_lag_ms: u64) -> Voters {
    let listeners = [bind_voter().await, bind_voter().await, bind_voter().await];
    let addresses = listeners
        .each_ref()
        .map(|listener| listener.local_addr().unwrap());
    let directories = [data_directory(), data_directory(), data_directory()];
    let mut index = 0;
    let servers = listeners.map(|listener| {
        let mut settings =
            voters_settings(super::FailoverMode::On, with_witness, &addresses, index);
        settings.failover.max_lag_ms = max_lag_ms;
        let directory = directories[index].path();
        index += 1;
        Server::start_on(listener, directory, &settings, EngineOptions::default())
    });
    wait_for_write(servers[0].address, "cpu", 1).await;
    wait_until("the replica has the write", || {
        servers[1].timestamps("cpu") == [1] && servers[1].hub.as_ref().unwrap().fit() == Fit::Fits
    })
    .await;
    Voters {
        servers,
        addresses,
        directories,
    }
}

/// Makes each of the voters `servers` ignore the messages of the voters at `places`, as a cut network, or listen to
/// everyone again with no places.
fn deafen(servers: &[&Server], places: &[usize]) {
    for server in servers {
        let voting = server.hub.as_ref().unwrap().voting.as_ref().unwrap();
        *voting.deaf_to.lock().unwrap() = places.to_vec();
    }
}

/// Cuts the replica at place 1 off from the primary on both links, while the primary goes on with the third voter, for
/// 4 s. Returns the writes that the replica has, and the last one that the primary confirmed.
async fn cut_off_replica(voters: &Voters) -> (Vec<i64>, i64) {
    let [primary, replica, _] = &voters.servers;
    replica
        .hub
        .as_ref()
        .unwrap()
        .cut_from_primary
        .store(true, Ordering::Relaxed);
    deafen(&[replica], &[0]);
    deafen(&[primary], &[1]);
    // The connection ends at the next message from the primary, which says how far it is every second.
    sleep(Duration::from_millis(1_500)).await;
    let had = replica.timestamps("cpu");
    let cut = Instant::now();
    let mut timestamp = 2;
    while cut.elapsed() < Duration::from_secs(4) {
        write_confirmed(primary.address, "cpu", timestamp).await;
        timestamp += 1;
        sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(replica.timestamps("cpu"), had);
    (had, timestamp - 1)
}

/// Writes a point at `timestamp` until the primary confirms it. A primary whose disk keeps writes waiting for
/// `failover_stall_ms`, 1 s in these tests, lets its lease run out and refuses with `NO_MAJORITY` until the disk answers
/// again, which on a busy machine happens. Writing the same point again changes nothing.
async fn write_confirmed(address: SocketAddr, series: &str, timestamp: i64) {
    let request = format!("WRITE {series} {timestamp} 1.5");
    let started = Instant::now();
    loop {
        let answer = ask(address, &[&request]).await.remove(0);
        if answer == "OK" {
            return;
        }
        assert!(
            answer.starts_with("ERR NO_MAJORITY") && started.elapsed() < Duration::from_secs(60),
            "{answer}"
        );
        sleep(Duration::from_millis(50)).await;
    }
}

/// A replica cut off from the primary on both links doesn't take over by itself once the primary is gone, if the
/// primary went on with the witness for longer than `max_failover_lag_ms` meanwhile: the witness heard from the
/// primary so long after the replica last did that the replica lacks too many of the writes that it confirmed. The
/// replica says why in `REPLICA` and `/status`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_cut_off_long_ago_doesnt_take_over_by_itself() {
    let voters = start_voters_with_limit(true, 1_000).await;
    let (had, last) = cut_off_replica(&voters).await;
    let Voters {
        servers: [primary, replica, witness],
        addresses,
        directories: _directories,
        ..
    } = voters;
    primary.stop().await;
    let stopped = Instant::now();
    let refused = format!("failover_refused=OLD_DATA@{}", addresses[2]);
    let mut answer = String::new();
    while stopped.elapsed() < Duration::from_secs(8) && !answer.contains(&refused) {
        sleep(Duration::from_millis(100)).await;
        answer = ask(replica.address, &["REPLICA"]).await.remove(0);
    }
    assert!(answer.contains(&refused), "{answer}");
    assert_eq!(
        failover_of(&replica).refused,
        [(addresses[2].to_string(), "OLD_DATA")]
    );
    // Without FORCE, a replica that can't reach its primary isn't promoted, and the answer says to use FORCE.
    let answer = ask(replica.address, &["REPLICA PROMOTE"]).await.remove(0);
    assert!(
        answer.starts_with("ERR ") && answer.contains("REPLICA PROMOTE FORCE"),
        "{answer}"
    );
    sleep(Duration::from_secs(1)).await;
    assert_eq!(
        replica.hub.as_ref().unwrap().role(),
        Role::Replica,
        "the replica took over without the writes {} to {last} that the primary confirmed after it was cut off",
        had.len() + 1,
    );
    replica.stop().await;
    witness.stop().await;
}

/// A replica that has every write takes over once the witness is back, though the witness was cut off from everyone
/// for longer than `max_failover_lag_ms`, from the moment that the primary stopped: the witness heard nothing from the
/// primary after the replica did. With the default limit of 10 s, this is the witness gone for 30 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_up_to_date_replica_takes_over_once_the_witness_is_back() {
    let Voters {
        servers: [primary, replica, witness],
        directories: _directories,
        ..
    } = start_voters_with_limit(true, 1_000).await;
    deafen(&[&witness], &[0, 1]);
    deafen(&[&primary, &replica], &[2]);
    primary.stop().await;
    sleep(Duration::from_secs(5)).await;
    deafen(&[&replica, &witness], &[]);
    let back = Instant::now();
    wait_until("the replica takes over", || {
        replica.hub.as_ref().unwrap().role() == Role::Primary
    })
    .await;
    eprintln!(
        "the replica took over {:?} after the witness was back",
        back.elapsed()
    );
    assert_eq!(replica.timestamps("cpu"), [1]);
    let metrics = replica.monitor.exposition();
    for line in [
        "\nnova_failovers_total 1\n",
        "\nnova_failover_messages_dropped_total ",
        "\nnova_max_failover_lag_seconds ",
        "\nnova_replicas 0\n",
    ] {
        assert!(metrics.contains(line), "{line} in:\n{metrics}");
    }
    assert!(!metrics.contains("_total_total"), "{metrics}");
    replica.stop().await;
    witness.stop().await;
}

/// A voter that has just restarted heard from no primary since, so it can't tell how old a replica's data is, and
/// says yes: the replica that was cut off takes over, without the writes that the primary confirmed meanwhile, as
/// before this check. A voter that heard from the primary after its restart judges again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_voter_that_just_restarted_cant_judge_the_age_of_the_data() {
    let voters = start_voters_with_limit(true, 1_000).await;
    let (had, _) = cut_off_replica(&voters).await;
    let Voters {
        servers: [primary, replica, witness],
        addresses,
        directories,
    } = voters;
    // The primary is gone first, so that the witness hears nothing from it after its restart.
    primary.stop().await;
    witness.stop().await;
    let settings = voters_settings(super::FailoverMode::On, true, &addresses, 2);
    let witness = Server::start_on(
        bind_again(addresses[2]).await,
        directories[2].path(),
        &settings,
        EngineOptions::default(),
    );
    wait_until("the replica takes over", || {
        replica.hub.as_ref().unwrap().role() == Role::Primary
    })
    .await;
    assert_eq!(replica.timestamps("cpu"), had);
    replica.stop().await;
    witness.stop().await;
}

/// With three servers with data, the replica that the primary went on with takes over, not the one cut off long
/// before, and no confirmed write is lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_three_data_servers_the_replica_that_has_the_writes_takes_over() {
    let voters = start_voters_with_limit(false, 1_000).await;
    let (_, last) = cut_off_replica(&voters).await;
    let Voters {
        servers: [primary, stale, replica],
        directories: _directories,
        ..
    } = voters;
    wait_until("the other replica has every write", || {
        replica.timestamps("cpu").len() == usize::try_from(last).unwrap()
    })
    .await;
    primary.stop().await;
    wait_until("the other replica takes over", || {
        replica.hub.as_ref().unwrap().role() == Role::Primary
    })
    .await;
    assert_eq!(stale.hub.as_ref().unwrap().role(), Role::Replica);
    let expected: Vec<i64> = (1..=last).collect();
    assert_eq!(replica.timestamps("cpu"), expected);
    stale.stop().await;
    replica.stop().await;
}

/// A server that was a replica, was promoted, and later hands over, goes on by itself when the new replica leaves:
/// what it heard as a replica, long before, says nothing about what it has now, so the voters don't judge it by that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_promoted_replica_that_hands_over_goes_on_when_the_other_leaves() {
    let Voters {
        servers: [old, promoted, witness],
        addresses,
        directories: _directories,
    } = start_voters_with_limit(true, 1_000).await;
    let answer = ask(promoted.address, &["REPLICA PROMOTE"]).await.remove(0);
    assert!(answer.starts_with("OK"), "{answer}");
    wait_until("the old primary steps aside", || {
        old.hub.as_ref().unwrap().role() == Role::Replaced
    })
    .await;
    let rejoin = format!("REPLICA OF {}", addresses[1]);
    assert_eq!(ask(old.address, &[&rejoin]).await, ["OK"]);
    write(promoted.address, "cpu", 2..=3).await;
    wait_until("the old primary follows", || {
        old.timestamps("cpu") == [1, 2, 3] && old.hub.as_ref().unwrap().fit() == Fit::Fits
    })
    .await;
    // Longer than the limit, and the time that a replica may wait for its primary, after its last contact as a replica.
    sleep(Duration::from_secs(3)).await;
    hang(&old).await;
    let promoting = ask_to_promote(&old).await;
    let hub = Arc::clone(promoted.hub.as_ref().unwrap());
    wait_until("it gives up its lease", || {
        hub.role() == Role::HandingOver && hub.lease_refusal().is_some()
    })
    .await;
    drop(promoting);
    old.stop().await;
    let went_on = wait_for_write(promoted.address, "cpu", 4).await;
    assert!(went_on < Duration::from_secs(10), "{went_on:?}");
    assert_eq!(hub.role(), Role::Primary);
    drop(hub);
    promoted.stop().await;
    witness.stop().await;
}

/// With the smallest limit, a replica that has every change still takes over from an idle primary, whenever within a
/// second the primary stops: it hears where the primary is once a second, and the voters more often.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_up_to_date_replica_takes_over_with_the_smallest_limit() {
    for offset in [0, 250, 500, 750] {
        let Voters {
            servers: [primary, replica, witness],
            directories: _directories,
            ..
        } = start_voters_with_limit(true, 1).await;
        sleep(Duration::from_millis(1_000 + offset)).await;
        primary.stop().await;
        let started = Instant::now();
        while replica.hub.as_ref().unwrap().role() != Role::Primary {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "offset {offset} ms: {:?}",
                failover_of(&replica).refused
            );
            sleep(Duration::from_millis(20)).await;
        }
        replica.stop().await;
        witness.stop().await;
    }
}

// A person promotes a replica that gets a new copy, with the data that it has: RFC 0021, "An old primary comes back".

/// An old primary that confirmed writes 3 to 6 while a replica with only 1 and 2 was promoted and wrote 10, and that
/// follows the new primary with `REPLICA OF`: it set its four changes aside, and gets a copy of the new primary's data.
struct Rejoining {
    old_directory: TempDir,
    _new_directory: TempDir,
    old: Server,
    new: Server,
}

/// Starts [`Rejoining`]. Its copy is held at `hold_at` (see [`Hub::copy_held_at`]), or doesn't begin if `cut`.
async fn rejoining(hold_at: u8, cut: bool) -> Rejoining {
    let (old_directory, new_directory) = (data_directory(), data_directory());
    let old = Server::start(old_directory.path(), &primary_settings()).await;
    write(old.address, "cpu", 1..=2).await;
    let new = Server::start(new_directory.path(), &replica_settings(&old)).await;
    wait_until("the replica is up to date", || {
        new.timestamps("cpu").len() == 2
    })
    .await;
    let settings = replica_settings(&old);
    new.stop().await;
    write(old.address, "cpu", 3..=6).await;
    old.stop().await;
    let new = Server::start(new_directory.path(), &settings).await;
    let answer = &ask(new.address, &["REPLICA PROMOTE FORCE"]).await[0];
    assert!(answer.starts_with("OK"), "{answer}");
    write(new.address, "cpu", 10..=10).await;

    let old = Server::start(old_directory.path(), &primary_settings()).await;
    let hub = Arc::clone(old.hub.as_ref().unwrap());
    hub.copy_held_at.store(hold_at, Ordering::Relaxed);
    hub.cut_from_primary.store(cut, Ordering::Relaxed);
    let answer = &ask(old.address, &[&format!("REPLICA OF {}", new.address)]).await[0];
    assert!(
        answer.starts_with("OK this server had 4 changes with 4 points from "),
        "{answer}"
    );
    assert!(hub.lacks_data());
    if hold_at != 0 {
        wait_until("the copy is where it is held", || {
            hub.copy_reached.load(Ordering::Relaxed) == hold_at
        })
        .await;
    }
    Rejoining {
        old_directory,
        _new_directory: new_directory,
        old,
        new,
    }
}

/// The names of the files in `replaced`, in order.
fn set_aside_files(directory: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(directory.join(super::aside::REPLACED_DIRECTORY))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Checks that the old primary of [`Rejoining`] goes on as the primary with all of its own data, and that the copy and
/// the file that asked for it are gone. Its changes that were set aside are marked restored.
async fn check_goes_on_with_old_data(directory: &Path, old: &Server) {
    assert_eq!(old.hub.as_ref().unwrap().role(), Role::Primary);
    wait_until("what the copy left is deleted", || {
        !directory.join(super::copy::PARTIAL_NAME).exists()
            && !directory.join(super::copy::INCOMING_NAME).exists()
    })
    .await;
    assert!(!directory.join(super::rejoin::COPY_WANTED_NAME).exists());
    let files = set_aside_files(directory);
    assert!(
        files.len() == 1 && files[0].ends_with(".restored"),
        "{files:?}"
    );
    assert!(!old.hub.as_ref().unwrap().lacks_data());
    assert_eq!(old.timestamps("cpu"), [1, 2, 3, 4, 5, 6]);
}

/// `REPLICA PROMOTE FORCE` while the copy is received, and just before it is complete: the old primary goes on with
/// its own data, also after a restart, and the answer says what it lacks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_forced_while_it_receives_a_copy_goes_on_with_its_old_data() {
    // At the copy's first part, and once every part is written, before the copy is renamed.
    for hold_at in [3, 1] {
        let Rejoining {
            old_directory,
            _new_directory,
            old,
            new,
        } = rejoining(hold_at, false).await;
        let answer = &ask(old.address, &["REPLICA PROMOTE FORCE"]).await[0];
        let expected = format!(
            "OK this server goes on with its own data, up to position 6 of term 1. It lacks what {} confirmed after \
             position 2, in term 2, up to at least position 3, 1 change, at ",
            new.address
        );
        assert!(answer.starts_with(&expected), "{answer}");
        assert!(
            answer.contains(&format!(
                ". {} keeps those changes, and sets them aside when it follows this server",
                new.address
            )),
            "{answer}"
        );
        // The copy goes on until it sees that the server is the primary.
        let hub = Arc::clone(old.hub.as_ref().unwrap());
        hub.copy_held_at.store(0, Ordering::Relaxed);
        check_goes_on_with_old_data(old_directory.path(), &old).await;
        assert!(!hub.has_copy());
        drop(hub);
        write(old.address, "cpu", 7..=7).await;
        old.stop().await;
        let old = Server::start(old_directory.path(), &primary_settings()).await;
        assert_eq!(old.hub.as_ref().unwrap().role(), Role::Primary);
        assert_eq!(old.timestamps("cpu"), [1, 2, 3, 4, 5, 6, 7]);
        old.stop().await;
        new.stop().await;
    }
}

/// A promotion that holds the old data keeps a complete copy from being renamed, and the copy goes on once it ends
/// without a promotion. A copy that was renamed goes in place: the replica can't be promoted with its old data then.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_complete_copy_goes_in_place_unless_a_promotion_holds_the_old_data() {
    let Rejoining {
        old_directory,
        _new_directory,
        old,
        new,
    } = rejoining(1, false).await;
    let hub = Arc::clone(old.hub.as_ref().unwrap());
    let held = hub.hold_old_data().unwrap();
    // A second promotion waits for none.
    let refused = &ask(old.address, &["REPLICA PROMOTE FORCE"]).await[0];
    assert!(
        refused.starts_with("ERR PROMOTE_FAILED a promotion is under way already"),
        "{refused}"
    );
    hub.copy_held_at.store(2, Ordering::Relaxed);
    sleep(Duration::from_millis(300)).await;
    let incoming = old_directory.path().join(super::copy::INCOMING_NAME);
    assert!(!incoming.exists());
    assert_eq!(hub.copy_reached.load(Ordering::Relaxed), 1);
    // The promotion didn't happen.
    drop(held);
    wait_until("the copy is renamed", || {
        hub.copy_reached.load(Ordering::Relaxed) == 2
    })
    .await;
    assert!(incoming.exists());
    for promotion in ["REPLICA PROMOTE FORCE", "REPLICA PROMOTE ALONE"] {
        let refused = &ask(old.address, &[promotion]).await[0];
        assert!(
            refused.starts_with("ERR COPY_INCOMPLETE the copy from the primary is complete"),
            "{refused}"
        );
    }
    assert_eq!(hub.role(), Role::Replica);
    hub.copy_held_at.store(0, Ordering::Relaxed);
    wait_until("the copy is ready", || hub.has_copy()).await;
    drop(hub);
    let monitor = Arc::clone(&old.monitor);
    old.stop().await;
    let old = Server::start_again(old_directory.path(), &primary_settings(), monitor).await;
    assert_eq!(old.hub.as_ref().unwrap().role(), Role::Replica);
    assert_eq!(old.timestamps("cpu"), [1, 2, 10]);
    let files = set_aside_files(old_directory.path());
    assert!(
        files.len() == 1 && files[0].ends_with(".changes"),
        "{files:?}"
    );
    old.stop().await;
    new.stop().await;
}

/// A server that crashes at any step of a promotion with its old data is, at its next start, either a replica that
/// waits for a copy, with its changes still set aside, or the primary with its old data and nothing of a copy left.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_crash_during_a_promotion_with_the_old_data_leaves_one_of_two_states() {
    for point in 1..=4 {
        let Rejoining {
            old_directory,
            _new_directory,
            old,
            new,
        } = rejoining(0, true).await;
        let directory = old_directory.path();
        // What a copy that a crash interrupted left.
        let partial = directory.join(super::copy::PARTIAL_NAME).join("copy");
        std::fs::create_dir_all(&partial).unwrap();
        std::fs::write(partial.join("part"), b"part").unwrap();
        let hub = Arc::clone(old.hub.as_ref().unwrap());
        hub.promotion_crashes_after.store(point, Ordering::Relaxed);
        let answer = &ask(old.address, &["REPLICA PROMOTE FORCE"]).await[0];
        assert!(
            answer.starts_with("ERR PROMOTE_FAILED ") && answer.contains(super::promote::CRASH),
            "{point}: {answer}"
        );
        drop(hub);
        old.stop().await;
        let old = Server::start(directory, &primary_settings()).await;
        if point == 1 {
            // Nothing changed: it gets its copy as before.
            assert_eq!(old.hub.as_ref().unwrap().role(), Role::Replica);
            assert!(directory.join(super::rejoin::COPY_WANTED_NAME).exists());
            let files = set_aside_files(directory);
            assert!(
                files.len() == 1 && files[0].ends_with(".changes"),
                "{files:?}"
            );
        } else {
            check_goes_on_with_old_data(directory, &old).await;
            write(old.address, "cpu", 7..=7).await;
        }
        old.stop().await;
        new.stop().await;
    }
}

/// With failover on, a replica that waits for a copy doesn't stand by itself. A person's `REPLICA PROMOTE FORCE` has
/// the voters elect it with its old data, and the primary that it was copying from comes back, sets its own changes
/// aside, and follows it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_voters_elect_a_forced_replica_with_its_old_data_and_the_other_follows_it() {
    let mode = super::FailoverMode::On;
    let Voters {
        servers: [first, second, witness],
        addresses,
        directories,
    } = start_voters_in(mode, true).await;
    wait_for_write(first.address, "cpu", 1).await;
    write(first.address, "cpu", 2..=3).await;
    wait_until("the replica has every write", || {
        second.timestamps("cpu") == [1, 2, 3]
    })
    .await;
    // The second server stops receiving changes, and the first confirms three that it lacks.
    second
        .hub
        .as_ref()
        .unwrap()
        .cut_from_primary
        .store(true, Ordering::Relaxed);
    sleep(Duration::from_millis(1_500)).await;
    write(first.address, "cpu", 4..=6).await;
    first.stop().await;
    wait_until("the second server takes over", || {
        second.hub.as_ref().unwrap().role() == Role::Primary
    })
    .await;
    wait_for_write(second.address, "cpu", 7).await;
    assert_eq!(second.timestamps("cpu"), [1, 2, 3, 7]);

    // The first comes back, steps aside, and follows the second: it sets 4 to 6 aside and gets a copy, held midway.
    let first_settings = voters_settings(mode, true, &addresses, 0);
    let first = Server::start_on(
        bind_again(addresses[0]).await,
        directories[0].path(),
        &first_settings,
        EngineOptions::default(),
    );
    let hub = Arc::clone(first.hub.as_ref().unwrap());
    wait_until("the first steps aside", || hub.role() == Role::Replaced).await;
    hub.copy_held_at.store(3, Ordering::Relaxed);
    let answer = &ask(first.address, &[&format!("REPLICA OF {}", addresses[1])]).await[0];
    assert!(
        answer.starts_with("OK this server had 3 changes with 3 points from "),
        "{answer}"
    );
    wait_until("the copy has begun", || {
        hub.copy_reached.load(Ordering::Relaxed) == 3
    })
    .await;

    // The second is gone. The first doesn't stand by itself while it waits for its copy.
    second.stop().await;
    sleep(Duration::from_secs(4)).await;
    assert_eq!(hub.role(), Role::Replica);
    let answer = &ask(first.address, &["REPLICA PROMOTE FORCE"]).await[0];
    let expected = format!(
        "OK this server goes on with its own data, up to position 6 of term 1. It lacks what {} confirmed after \
         position 3, in term 2, up to at least position 4, 1 change, at ",
        addresses[1]
    );
    assert!(answer.starts_with(&expected), "{answer}");
    hub.copy_held_at.store(0, Ordering::Relaxed);
    let term = failover_of(&first).term;
    assert!(term >= 3, "{term}");
    drop(hub);
    check_goes_on_with_old_data(directories[0].path(), &first).await;
    wait_for_write(first.address, "cpu", 8).await;

    // The second comes back in its older term, steps aside, and follows the first: it sets 7 aside and gets a copy.
    let second_settings = voters_settings(mode, true, &addresses, 1);
    let second = Server::start_on(
        bind_again(addresses[1]).await,
        directories[1].path(),
        &second_settings,
        EngineOptions::default(),
    );
    let hub = Arc::clone(second.hub.as_ref().unwrap());
    wait_until("the second steps aside", || hub.role() == Role::Replaced).await;
    let answer = &ask(second.address, &[&format!("REPLICA OF {}", addresses[0])]).await[0];
    assert!(
        answer.starts_with("OK this server had 1 change with 1 point from "),
        "{answer}"
    );
    assert!(answer.contains(" after position 3 "), "{answer}");
    wait_until("the second received a copy", || hub.has_copy()).await;
    drop(hub);
    let monitor = Arc::clone(&second.monitor);
    second.stop().await;
    let listener = bind_again(addresses[1]).await;
    let second = Server::start_watched(
        listener,
        directories[1].path(),
        &second_settings,
        EngineOptions::default(),
        monitor,
        None,
    );
    assert_eq!(second.hub.as_ref().unwrap().role(), Role::Replica);
    wait_until("the second has the first's data", || {
        second.timestamps("cpu") == [1, 2, 3, 4, 5, 6, 8]
    })
    .await;
    second.stop().await;
    first.stop().await;
    witness.stop().await;
}

/// The file that asks for a copy keeps every name that it has, and names only files of changes in `replaced`. A file
/// that is marked restored never replaces another.
#[tokio::test]
async fn copy_wanted_keeps_its_names_and_renames_only_files_of_changes() {
    let directory = data_directory();
    let (_engine, hub) = idle_replica(directory.path());
    let directory = directory.path();
    let (first, second) = ("1-20261216T104500Z.changes", "1-20261216T104500Z-2.changes");
    hub.ask_for_copy(&[first]).unwrap();
    hub.ask_for_copy(&[]).unwrap();
    hub.ask_for_copy(&[second]).unwrap();
    assert!(hub.lacks_data());
    let wanted = directory.join(super::rejoin::COPY_WANTED_NAME);
    assert_eq!(
        std::fs::read_to_string(&wanted).unwrap(),
        format!("{first}\n{second}\n")
    );
    // Lines that aren't such a name are ignored, also one that a crash tore.
    let mut names = std::fs::read_to_string(&wanted).unwrap();
    names.push_str("../VOTES\nreplaced/x.changes\n1-20261216T1045");
    std::fs::write(&wanted, names).unwrap();
    let replaced = directory.join(super::aside::REPLACED_DIRECTORY);
    std::fs::create_dir_all(&replaced).unwrap();
    for (name, content) in [
        (first, "first"),
        (second, "second"),
        ("1-20261216T104500Z.restored", "restored before"),
    ] {
        std::fs::write(replaced.join(name), content).unwrap();
    }
    std::fs::write(directory.join("VOTES"), "votes").unwrap();

    super::rejoin::forget_copy(directory, &mut |_| Ok(())).unwrap();
    assert!(!wanted.exists());
    assert!(directory.join("VOTES").exists());
    let read = |name: &str| std::fs::read_to_string(replaced.join(name)).unwrap();
    assert_eq!(
        set_aside_files(directory),
        [
            "1-20261216T104500Z-2-2.restored",
            "1-20261216T104500Z-2.restored",
            "1-20261216T104500Z.restored",
        ]
    );
    assert_eq!(read("1-20261216T104500Z.restored"), "restored before");
    assert_eq!(read("1-20261216T104500Z-2.restored"), "first");
    assert_eq!(read("1-20261216T104500Z-2-2.restored"), "second");
}

/// A replica that is only behind, and gets a copy for that, goes on with its old data when a person forces it, and the
/// answer says how many changes it lacks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_that_is_only_behind_goes_on_with_its_old_data() {
    let primary_directory = data_directory();
    let settings = ReplicationSettings {
        log_bytes: Some(0),
        ..primary_settings()
    };
    let small_segments = || {
        let mut options = EngineOptions::default();
        options.limits.memory.segment_points = 2;
        options
    };
    let primary = Server::start_with(primary_directory.path(), &settings, small_segments()).await;
    // The replica follows from the first change, since the primary keeps no logs for a replica that isn't there.
    let replica_directory = data_directory();
    let following = replica_settings(&primary);
    let replica = Server::start(replica_directory.path(), &following).await;
    wait_until("the replica is connected", || {
        replica.hub.as_ref().unwrap().following().connected
    })
    .await;
    write(primary.address, "cpu", 1..=2).await;
    wait_until("the replica is up to date", || {
        replica.timestamps("cpu").len() == 2
    })
    .await;
    replica.stop().await;
    write(primary.address, "cpu", 3..=9).await;
    wait_until(
        "the changes that the replica lacks are gone from the logs",
        || primary.engine.find_change(2).unwrap().is_none(),
    )
    .await;
    // The primary is away while the replica starts, so that the copy is held from its beginning.
    let address = primary.address;
    primary.stop().await;
    let replica = Server::start(replica_directory.path(), &following).await;
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    hub.copy_held_at.store(3, Ordering::Relaxed);
    let primary = Server::start_on(
        bind_again(address).await,
        primary_directory.path(),
        &settings,
        small_segments(),
    );
    wait_until("the copy has begun", || {
        hub.copy_reached.load(Ordering::Relaxed) == 3
    })
    .await;
    assert!(!hub.lacks_data());
    let answer = &ask(replica.address, &["REPLICA PROMOTE FORCE"]).await[0];
    let expected = format!(
        "OK this server goes on with its own data, up to position 2 of term 1. It lacks what {address} confirmed after \
         position 2, in term 1, up to at least position 9, 7 changes, at "
    );
    assert!(answer.starts_with(&expected), "{answer}");
    hub.copy_held_at.store(0, Ordering::Relaxed);
    assert_eq!(hub.role(), Role::Primary);
    drop(hub);
    wait_until("the copy is deleted", || {
        !replica_directory
            .path()
            .join(super::copy::PARTIAL_NAME)
            .exists()
    })
    .await;
    assert_eq!(replica.timestamps("cpu"), [1, 2]);
    replica.stop().await;
    primary.stop().await;
}

/// A replica that asks for a copy with nothing set aside, as one that can't store a change does, goes on with its old
/// data when a person forces it, and can't say how much it lacks before the copy begins.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_that_asks_for_a_copy_with_nothing_set_aside_goes_on_with_its_old_data() {
    let primary_directory = data_directory();
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    let address = primary.address;
    write(address, "cpu", 1..=3).await;
    let replica_directory = data_directory();
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    wait_until("the replica is up to date", || {
        replica.timestamps("cpu").len() == 3
    })
    .await;
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    hub.cut_from_primary.store(true, Ordering::Relaxed);
    hub.ask_for_copy(&[]).unwrap();
    assert!(hub.lacks_data());
    let answer = &ask(replica.address, &["REPLICA PROMOTE"]).await[0];
    assert!(answer.starts_with("ERR COPY_INCOMPLETE "), "{answer}");
    let answer = &ask(replica.address, &["REPLICA PROMOTE FORCE"]).await[0];
    let expected = format!(
        "OK this server goes on with its own data, up to position 3 of term 1. It lacks what {address} confirmed after \
         this server's last change, or after their histories split, and can't say how much"
    );
    assert!(answer.starts_with(&expected), "{answer}");
    assert_eq!(hub.role(), Role::Primary);
    assert!(
        !replica_directory
            .path()
            .join(super::rejoin::COPY_WANTED_NAME)
            .exists()
    );
    drop(hub);
    write(replica.address, "cpu", 4..=4).await;
    replica.stop().await;
    primary.stop().await;
}

/// A complete copy that waited while a person's promotion with the old data failed goes in place by itself, also
/// though the promotion ended the receiving of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_copy_that_completes_after_a_promotion_failed_goes_in_place_by_itself() {
    let Rejoining {
        old_directory,
        _new_directory,
        old,
        new,
    } = rejoining(1, false).await;
    let hub = Arc::clone(old.hub.as_ref().unwrap());
    hub.promotion_fails.store(true, Ordering::Relaxed);
    let answer = &ask(old.address, &["REPLICA PROMOTE FORCE"]).await[0];
    assert!(
        answer.contains("a test makes the promotion fail"),
        "{answer}"
    );
    hub.promotion_fails.store(false, Ordering::Relaxed);
    assert_eq!(hub.role(), Role::Replica);
    hub.copy_held_at.store(0, Ordering::Relaxed);
    wait_until("the copy is ready", || hub.has_copy()).await;
    assert!(
        old_directory
            .path()
            .join(super::copy::INCOMING_NAME)
            .exists()
    );
    drop(hub);
    let monitor = Arc::clone(&old.monitor);
    old.stop().await;
    let old = Server::start_again(old_directory.path(), &primary_settings(), monitor).await;
    assert_eq!(old.timestamps("cpu"), [1, 2, 10]);
    old.stop().await;
    new.stop().await;
}

/// A copy that fails for lack of room leaves nothing behind, and a person can then promote the replica with its old
/// data. A promotion without `FORCE` says that this exists.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_copy_that_fails_for_lack_of_room_leaves_nothing_behind() {
    let Rejoining {
        old_directory,
        _new_directory,
        old,
        new,
    } = rejoining(3, false).await;
    let hub = Arc::clone(old.hub.as_ref().unwrap());
    hub.copy_disk_full.store(true, Ordering::Relaxed);
    hub.copy_held_at.store(0, Ordering::Relaxed);
    let partial = old_directory.path().join(super::copy::PARTIAL_NAME);
    wait_until("the copy failed, and left nothing", || {
        hub.following()
            .failure
            .is_some_and(|failure| failure.contains("failed to write"))
            && !partial.exists()
    })
    .await;
    assert_eq!(hub.role(), Role::Replica);
    let refused = &ask(old.address, &["REPLICA PROMOTE"]).await[0];
    assert!(
        refused.starts_with(
            "ERR COPY_INCOMPLETE this replica doesn't have the data of its primary yet, so it can't be promoted. \
             REPLICA PROMOTE FORCE promotes it with the data that it has, and says what it lacks"
        ),
        "{refused}"
    );
    let answer = &ask(old.address, &["REPLICA PROMOTE FORCE"]).await[0];
    assert!(
        answer.starts_with("OK this server goes on with its own data"),
        "{answer}"
    );
    hub.copy_disk_full.store(false, Ordering::Relaxed);
    drop(hub);
    check_goes_on_with_old_data(old_directory.path(), &old).await;
    old.stop().await;
    new.stop().await;
}

/// A line of the file asking for a copy that isn't text is ignored like any other that names no file of changes, and
/// files of changes that can't be renamed don't keep a server from starting: the file stays, for the next start.
#[cfg(unix)]
#[tokio::test]
async fn what_a_copy_left_that_cant_be_read_or_renamed_doesnt_stop_a_start() {
    use std::os::unix::fs::PermissionsExt;
    let directory = data_directory();
    let (_engine, hub) = idle_replica(directory.path());
    let directory = directory.path();
    let wanted = directory.join(super::rejoin::COPY_WANTED_NAME);
    let replaced = directory.join(super::aside::REPLACED_DIRECTORY);
    std::fs::create_dir_all(&replaced).unwrap();
    let (first, second) = ("1-20261216T104500Z.changes", "1-20261216T104500Z-2.changes");
    for name in [first, second] {
        std::fs::write(replaced.join(name), name).unwrap();
    }
    // A damaged file still takes names.
    std::fs::write(&wanted, [0xff, 0xfe, b'\n', 0xc3]).unwrap();
    hub.ask_for_copy(&[first]).unwrap();
    assert!(!super::rejoin::wants_copy(directory, Role::Primary).unwrap());
    assert!(!wanted.exists());
    assert_eq!(
        set_aside_files(directory),
        [
            "1-20261216T104500Z-2.changes",
            "1-20261216T104500Z.restored"
        ]
    );

    hub.ask_for_copy(&[second]).unwrap();
    std::fs::set_permissions(&replaced, std::fs::Permissions::from_mode(0o555)).unwrap();
    // Someone who may write every directory can't test this.
    let can_rename = std::fs::write(replaced.join("test"), "").is_ok();
    let started = super::rejoin::wants_copy(directory, Role::Primary);
    std::fs::set_permissions(&replaced, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!started.unwrap());
    if !can_rename {
        assert!(wanted.exists());
        assert!(
            set_aside_files(directory).contains(&second.to_owned()),
            "{:?}",
            set_aside_files(directory)
        );
        // The next start renames it.
        assert!(!super::rejoin::wants_copy(directory, Role::Primary).unwrap());
    }
    assert!(!wanted.exists());
    assert!(
        !set_aside_files(directory).contains(&second.to_owned()),
        "{:?}",
        set_aside_files(directory)
    );
}

// An old primary that the voters replaced follows the new primary by itself: RFC 0021, "An old primary comes back".

/// Lets a replaced server follow the primary that the voters chose by itself, which tests hold by default.
fn let_rejoin(server: &Server) {
    let hub = server.hub.as_ref().unwrap();
    hub.rejoin_held.store(false, Ordering::Relaxed);
    hub.rejoin_to.send_modify(|_| {});
}

/// Where the three voters of a test listen, and their data directories.
struct Places {
    addresses: [SocketAddr; 3],
    directories: [TempDir; 3],
    /// Whether place 2 has a witness, or a third data server.
    with_witness: bool,
}

impl Places {
    /// The settings of the voter at `index`, with automatic failover and a witness at place 2.
    fn settings(&self, index: usize) -> ReplicationSettings {
        voters_settings(
            super::FailoverMode::On,
            self.with_witness,
            &self.addresses,
            index,
        )
    }

    fn directory(&self, index: usize) -> &Path {
        self.directories[index].path()
    }

    /// Starts the voter at `index` again, as the process does once a copy is complete, and lets a replaced server
    /// follow the new primary by itself.
    async fn restart(&self, server: Server, index: usize) -> Server {
        self.restart_with(
            server,
            index,
            &self.settings(index),
            EngineOptions::default(),
        )
        .await
    }

    /// Does what [`Places::restart`] does, with other settings.
    async fn restart_with(
        &self,
        server: Server,
        index: usize,
        settings: &ReplicationSettings,
        options: EngineOptions,
    ) -> Server {
        let monitor = Arc::clone(&server.monitor);
        server.stop().await;
        let started = Server::start_watched(
            bind_again(self.addresses[index]).await,
            self.directory(index),
            settings,
            options,
            monitor,
            None,
        );
        let_rejoin(&started);
        started
    }

    /// Waits until the server at `index` has a complete copy, and starts it again to put the copy in place.
    async fn put_copy_in_place(&self, server: Server, index: usize) -> Server {
        wait_until("the copy is complete", || {
            server.hub.as_ref().unwrap().has_copy()
        })
        .await;
        self.restart(server, index).await
    }
}

/// Voters with a witness, after a takeover that left the old primary with changes of its own: it confirmed writes 4
/// to `last` while the replica was cut off, then stopped, and the replica took over and wrote 10. The old primary was
/// started again and stepped aside, and follows the new primary by itself once a test lets it.
struct Comeback {
    old: Server,
    new: Server,
    witness: Server,
    places: Places,
}

/// Starts [`Comeback`]. The old primary keeps `log_bytes` of logs for replicas, and runs with `options`.
async fn comeback(last: i64, log_bytes: Option<u64>, options: fn() -> EngineOptions) -> Comeback {
    let listeners = [bind_voter().await, bind_voter().await, bind_voter().await];
    let places = Places {
        addresses: listeners
            .each_ref()
            .map(|listener| listener.local_addr().unwrap()),
        directories: [data_directory(), data_directory(), data_directory()],
        with_witness: true,
    };
    let settings = |index: usize| {
        let mut settings = places.settings(index);
        if index == 0 {
            settings.log_bytes = log_bytes;
        }
        settings
    };
    let mut index = 0;
    let [primary, new, witness] = listeners.map(|listener| {
        let options = if index == 0 {
            options()
        } else {
            EngineOptions::default()
        };
        let started =
            Server::start_on(listener, places.directory(index), &settings(index), options);
        index += 1;
        started
    });
    wait_for_write(primary.address, "cpu", 1).await;
    write(primary.address, "cpu", 2..=3).await;
    wait_until("the replica has every write", || {
        new.timestamps("cpu") == [1, 2, 3]
    })
    .await;
    // The connection ends at the next message from the primary, which says how far it is every second.
    let hub = Arc::clone(new.hub.as_ref().unwrap());
    hub.cut_from_primary.store(true, Ordering::Relaxed);
    sleep(Duration::from_millis(1_500)).await;
    write(primary.address, "cpu", 4..=last).await;
    assert_eq!(new.timestamps("cpu"), [1, 2, 3]);
    primary.stop().await;
    wait_until("the replica takes over", || hub.role() == Role::Primary).await;
    drop(hub);
    wait_for_write(new.address, "cpu", 10).await;
    let old = Server::start_on(
        bind_again(places.addresses[0]).await,
        places.directory(0),
        &settings(0),
        options(),
    );
    wait_until("the old primary steps aside", || {
        old.hub.as_ref().unwrap().role() == Role::Replaced
    })
    .await;
    Comeback {
        old,
        new,
        witness,
        places,
    }
}

/// The changes in each file in `replaced` of `directory`: the file's name, the position after which they come, and
/// how many there are.
fn set_aside_ranges(directory: &Path) -> Vec<(String, u64, u64)> {
    set_aside_files(directory)
        .into_iter()
        .map(|name| {
            let path = directory.join(super::aside::REPLACED_DIRECTORY).join(&name);
            let summary = super::aside::print_changes(&path, &mut std::io::sink()).unwrap();
            (name, summary.after, summary.changes)
        })
        .collect()
}

/// Checks that the old primary of [`Comeback`] follows the new primary with the new primary's data, and that its own
/// changes, 4 to 6, are in one file in `replaced`, and nowhere else.
async fn check_follows_new_primary(places: &Places, old: &Server, new: &Server) {
    let hub = old.hub.as_ref().unwrap();
    wait_until("the old primary follows the new one", || {
        hub.role() == Role::Replica
            && !hub.lacks_data()
            && old.timestamps("cpu") == new.timestamps("cpu")
    })
    .await;
    assert_eq!(old.timestamps("cpu"), [1, 2, 3, 10]);
    let ranges = set_aside_ranges(places.directory(0));
    assert!(
        ranges.len() == 1
            && ranges[0].0.ends_with(".changes")
            && (ranges[0].1, ranges[0].2) == (3, 3),
        "{ranges:?}"
    );
    assert!(
        !places
            .directory(0)
            .join(super::rejoin::COPY_WANTED_NAME)
            .exists()
    );
}

/// An old primary that the voters replaced, with changes of its own, follows the new primary by itself, also when it
/// was replaced before it was started again: it sets its changes aside, gets a copy, and follows from there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replaced_primary_follows_the_new_one_by_itself_also_after_a_restart() {
    let Comeback {
        old,
        new,
        witness,
        places,
    } = comeback(6, None, EngineOptions::default).await;
    // Replaced when it starts, it follows once the voters name the new primary.
    let old = places.restart(old, 0).await;
    let old = places.put_copy_in_place(old, 0).await;
    check_follows_new_primary(&places, &old, &new).await;
    let shown = &ask(old.address, &["REPLICA"]).await[0];
    assert!(shown.contains(" replaced_changes=1"), "{shown}");
    let status: Vec<_> = old.hub.as_ref().unwrap().report().describe();
    assert!(
        status
            .iter()
            .any(|(name, value)| name == "replaced_changes" && value.starts_with("1 files, ")),
        "{status:?}"
    );
    write(new.address, "cpu", 11..=11).await;
    wait_until("the old primary has the next write", || {
        old.timestamps("cpu") == [1, 2, 3, 10, 11]
    })
    .await;
    old.stop().await;
    new.stop().await;
    witness.stop().await;
}

/// A server that crashes while it sets its changes aside to follow the new primary is, at its next start, still a
/// replaced server, with its data, and no file marked restored. It follows the new primary then, with one file of
/// its changes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_crash_while_a_replaced_primary_sets_its_changes_aside_leaves_one_file() {
    // Once the file is written, and once the file that asks for a copy is.
    for point in [1, 2] {
        let Comeback {
            old,
            new,
            witness,
            places,
        } = comeback(6, None, EngineOptions::default).await;
        let hub = Arc::clone(old.hub.as_ref().unwrap());
        hub.rejoin_crashes_after.store(point, Ordering::Relaxed);
        let_rejoin(&old);
        wait_until("the set-aside crashed", || {
            hub.report()
                .rejoin_failing
                .is_some_and(|failing| failing.text.contains("a test crashes the rejoin here"))
        })
        .await;
        drop(hub);
        let directory = places.directory(0);
        // A file that a crash left while it was written goes at the start.
        let unfinished = directory
            .join(super::aside::REPLACED_DIRECTORY)
            .join("6-x.new");
        std::fs::write(&unfinished, "part").unwrap();
        let monitor = Arc::clone(&old.monitor);
        old.stop().await;
        let old = Server::start_watched(
            bind_again(places.addresses[0]).await,
            directory,
            &places.settings(0),
            EngineOptions::default(),
            monitor,
            None,
        );
        assert_eq!(old.hub.as_ref().unwrap().role(), Role::Replaced);
        assert!(!unfinished.exists());
        assert_eq!(
            directory.join(super::rejoin::COPY_WANTED_NAME).exists(),
            point == 2
        );
        let files = set_aside_files(directory);
        assert!(
            files.len() == 1 && files[0].ends_with(".changes"),
            "{files:?}"
        );
        assert_eq!(old.timestamps("cpu"), [1, 2, 3, 4, 5, 6]);
        let_rejoin(&old);
        let old = places.put_copy_in_place(old, 0).await;
        check_follows_new_primary(&places, &old, &new).await;
        old.stop().await;
        new.stop().await;
        witness.stop().await;
    }
}

/// A crash once a replaced server asked for a copy, and a restart: it keeps the file that asks for the copy, which names
/// its file of changes. A person who then makes it the primary with its data has that file marked restored, so that
/// nobody sends those changes twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replaced_primary_made_the_primary_after_a_crash_marks_its_file_restored() {
    let Comeback {
        old,
        new,
        witness,
        places,
    } = comeback(6, None, EngineOptions::default).await;
    let hub = Arc::clone(old.hub.as_ref().unwrap());
    hub.rejoin_crashes_after.store(2, Ordering::Relaxed);
    let_rejoin(&old);
    wait_until("the set-aside crashed", || {
        hub.report()
            .rejoin_failing
            .is_some_and(|failing| failing.text.contains("a test crashes the rejoin here"))
    })
    .await;
    drop(hub);
    // No other server accepts writes, so a person makes the old primary the primary again.
    new.stop().await;
    let monitor = Arc::clone(&old.monitor);
    old.stop().await;
    let directory = places.directory(0);
    let old = Server::start_watched(
        bind_again(places.addresses[0]).await,
        directory,
        &places.settings(0),
        EngineOptions::default(),
        monitor,
        None,
    );
    let hub = Arc::clone(old.hub.as_ref().unwrap());
    assert_eq!(hub.role(), Role::Replaced);
    assert!(directory.join(super::rejoin::COPY_WANTED_NAME).exists());
    let answer = &ask(old.address, &["REPLICA PROMOTE ALONE"]).await[0];
    assert!(answer.starts_with("OK"), "{answer}");
    assert_eq!(hub.role(), Role::Primary);
    let files = set_aside_files(directory);
    assert!(
        files.len() == 1 && files[0].ends_with(".restored"),
        "{files:?}"
    );
    assert!(!directory.join(super::rejoin::COPY_WANTED_NAME).exists());
    assert_eq!(old.timestamps("cpu"), [1, 2, 3, 4, 5, 6]);
    write(old.address, "cpu", 7..=7).await;
    drop(hub);
    old.stop().await;
    witness.stop().await;
}

/// A primary keeps the file that asks for a copy when it can't mark a file restored. Once it is replaced, and its
/// history fits the new primary, it follows from where it is: the leftover file asks for no copy, also after a restart,
/// and doesn't keep the server from standing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_leftover_request_for_a_copy_asks_for_none_once_the_history_fits() {
    let listeners = [bind_voter().await, bind_voter().await, bind_voter().await];
    let places = Places {
        addresses: listeners
            .each_ref()
            .map(|listener| listener.local_addr().unwrap()),
        directories: [data_directory(), data_directory(), data_directory()],
        with_witness: true,
    };
    let mut index = 0;
    let [old, new, witness] = listeners.map(|listener| {
        let started = Server::start_on(
            listener,
            places.directory(index),
            &places.settings(index),
            EngineOptions::default(),
        );
        index += 1;
        started
    });
    wait_for_write(old.address, "cpu", 1).await;
    write(old.address, "cpu", 2..=3).await;
    let new_hub = Arc::clone(new.hub.as_ref().unwrap());
    wait_until("the replica has every write", || {
        new.timestamps("cpu") == [1, 2, 3] && new_hub.fit() == Fit::Fits
    })
    .await;
    drop(new_hub);
    // What a rename that failed leaves: a file of changes that the data has, and the file that names it.
    let directory = places.directory(0);
    let replaced = directory.join(super::aside::REPLACED_DIRECTORY);
    std::fs::create_dir(&replaced).unwrap();
    std::fs::write(replaced.join("1-20261216T104500Z.changes"), "changes").unwrap();
    std::fs::write(
        directory.join(super::rejoin::COPY_WANTED_NAME),
        "1-20261216T104500Z.changes\n",
    )
    .unwrap();
    assert_eq!(ask(new.address, &["REPLICA PROMOTE"]).await, ["OK"]);
    let hub = Arc::clone(old.hub.as_ref().unwrap());
    wait_until("the old primary steps aside", || {
        hub.role() == Role::Replaced
    })
    .await;
    let_rejoin(&old);
    write(new.address, "cpu", 4..=4).await;
    wait_until("the old primary follows from where it is", || {
        hub.role() == Role::Replica && old.timestamps("cpu") == [1, 2, 3, 4]
    })
    .await;
    assert!(!hub.has_copy());
    assert!(!hub.lacks_data());
    assert!(!directory.join(super::rejoin::COPY_WANTED_NAME).exists());
    assert_eq!(set_aside_files(directory), ["1-20261216T104500Z.restored"]);
    drop(hub);
    let old = places.restart(old, 0).await;
    let hub = Arc::clone(old.hub.as_ref().unwrap());
    assert_eq!(hub.role(), Role::Replica);
    assert!(!hub.lacks_data());
    write(new.address, "cpu", 5..=5).await;
    wait_until("it keeps following", || {
        old.timestamps("cpu") == [1, 2, 3, 4, 5]
    })
    .await;
    assert!(!hub.has_copy());
    drop(hub);
    old.stop().await;
    new.stop().await;
    witness.stop().await;
}

/// The same server can take over again after the old primary was the primary in between. Each takeover has a term of its
/// own, so the old primary follows the new one by itself every time, without a copy or a restart in between.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_old_primary_follows_by_itself_after_each_of_several_handovers() {
    let listeners = [bind_voter().await, bind_voter().await, bind_voter().await];
    let places = Places {
        addresses: listeners
            .each_ref()
            .map(|listener| listener.local_addr().unwrap()),
        directories: [data_directory(), data_directory(), data_directory()],
        with_witness: true,
    };
    let mut index = 0;
    let [first, second, witness] = listeners.map(|listener| {
        let started = Server::start_on(
            listener,
            places.directory(index),
            &places.settings(index),
            EngineOptions::default(),
        );
        index += 1;
        started
    });
    let servers = [&first, &second];
    let hubs = servers.map(|server| Arc::clone(server.hub.as_ref().unwrap()));
    for hub in &hubs {
        hub.rejoin_held.store(false, Ordering::Relaxed);
    }
    wait_for_write(first.address, "cpu", 1).await;
    let mut written = vec![1];
    for handover in 0..3 {
        let (old, new) = (handover % 2, 1 - handover % 2);
        wait_until("the replica has every write and may stand", || {
            servers[new].timestamps("cpu") == written && hubs[new].fit() == Fit::Fits
        })
        .await;
        let answer = ask(servers[new].address, &["REPLICA PROMOTE"]).await;
        assert_eq!(answer, ["OK"], "handover {handover}");
        let address = places.addresses[new].to_string();
        wait_until("the old primary follows the new one by itself", || {
            hubs[old].role() == Role::Replica && hubs[old].primary_address() == address
        })
        .await;
        let timestamp = written.last().unwrap() + 1;
        write(servers[new].address, "cpu", timestamp..=timestamp).await;
        written.push(timestamp);
        wait_until("the old primary has the new write", || {
            servers[old].timestamps("cpu") == written
        })
        .await;
        // The count of copies in `REPLICA` is the process's, which other tests share.
        assert!(
            hubs.iter().all(|hub| !hub.has_copy()),
            "handover {handover}"
        );
    }
    drop(hubs);
    first.stop().await;
    second.stop().await;
    witness.stop().await;
}

/// A replaced server that waits to set its changes aside again, after the disk had no room for them, follows at once
/// the server that a person names with `REPLICA OF` meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replica_of_ends_the_wait_after_a_full_disk_in_a_rejoin() {
    let Comeback {
        old,
        new,
        witness,
        places,
    } = comeback(6, None, EngineOptions::default).await;
    let hub = Arc::clone(old.hub.as_ref().unwrap());
    hub.aside_disk_full.store(true, Ordering::Relaxed);
    let_rejoin(&old);
    // The pause doubles from a second after each attempt.
    let mut next_try_ms = 0;
    wait_until("it waits at least 6 s before it tries again", || {
        let failing = hub.report().rejoin_failing;
        next_try_ms = failing
            .filter(|failing| failing.code == "DISK_FULL")
            .and_then(|failing| failing.next_try_ms)
            .unwrap_or(0);
        next_try_ms >= super::primary::now_ms() + 6_000
    })
    .await;
    assert_eq!(hub.role(), Role::Replaced);
    hub.aside_disk_full.store(false, Ordering::Relaxed);
    let follow = format!("REPLICA OF {}", places.addresses[1]);
    let answer = ask(old.address, &[&follow]).await.remove(0);
    assert!(answer.starts_with("OK"), "{answer}");
    // Had it slept on, it would still have this note then. The report leaves it out once the server is a replica.
    wait_until("it ends its wait", || {
        hub.rejoin_failing.lock().unwrap().is_none()
    })
    .await;
    assert!(super::primary::now_ms() < next_try_ms);
    // How long this takes depends on the disk.
    wait_until("it gets a copy", || hub.has_copy()).await;
    assert!(hub.report().rejoin_failing.is_none());
    drop(hub);
    old.stop().await;
    new.stop().await;
    witness.stop().await;
}

/// A replaced server whose logs lack the changes that only it had stays replaced, for a person, and says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replaced_primary_that_lost_its_changes_waits_for_a_person() {
    let Comeback {
        old,
        new,
        witness,
        places: _places,
    } = comeback(16, Some(0), small_segments).await;
    wait_until(
        "the changes after position 3 are gone from the logs",
        || old.engine.find_change(3).unwrap().is_none(),
    )
    .await;
    let_rejoin(&old);
    let hub = Arc::clone(old.hub.as_ref().unwrap());
    wait_until("it gives up", || {
        hub.report()
            .rejoin_failing
            .is_some_and(|failing| failing.code == "CHANGES_LOST" && failing.next_try_ms.is_none())
    })
    .await;
    let shown = &ask(old.address, &["REPLICA"]).await[0];
    assert!(shown.contains(" rejoin_failing=CHANGES_LOST"), "{shown}");
    assert!(!shown.contains("rejoin_next_try_ms"), "{shown}");
    let status = hub.report().describe();
    assert!(
        status.iter().any(|(name, value)| name == "rejoin_failing"
            && value.starts_with("CHANGES_LOST ")
            && value.ends_with("Only a person can go on")),
        "{status:?}"
    );
    sleep(Duration::from_secs(2)).await;
    assert_eq!(hub.role(), Role::Replaced);
    drop(hub);
    old.stop().await;
    new.stop().await;
    witness.stop().await;
}

/// A copy that the disk has no room for isn't written. The replica says how much it needs and when it asks again, and
/// asks at once when the disk has room.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_copy_waits_for_room_on_the_disk() {
    let Comeback {
        old,
        new,
        witness,
        places,
    } = comeback(6, None, EngineOptions::default).await;
    let hub = Arc::clone(old.hub.as_ref().unwrap());
    *hub.free_bytes.lock().unwrap() = Some(1);
    let_rejoin(&old);
    wait_until("the copy waits for room", || {
        hub.report().primary.is_some_and(|primary| {
            primary
                .room
                .is_some_and(|room| room.free == 1 && room.next_try_ms.is_some())
        })
    })
    .await;
    let partial = places.directory(0).join(super::copy::PARTIAL_NAME);
    assert!(!partial.exists());
    let shown = &ask(old.address, &["REPLICA"]).await[0];
    assert!(
        shown.contains(" copy_needs_bytes=")
            && shown.contains(" copy_free_bytes=1 ")
            && shown.contains(" copy_next_try_ms="),
        "{shown}"
    );
    let status = hub.report().describe();
    assert!(
        status.iter().any(|(name, _)| name == "copy_waits_for_room"),
        "{status:?}"
    );
    // Much sooner than the minute that it waits otherwise.
    *hub.free_bytes.lock().unwrap() = None;
    let asked = Instant::now();
    wait_until("the copy is complete", || hub.has_copy()).await;
    assert!(
        asked.elapsed() < Duration::from_secs(10),
        "{:?}",
        asked.elapsed()
    );
    drop(hub);
    let old = places.restart(old, 0).await;
    check_follows_new_primary(&places, &old, &new).await;
    old.stop().await;
    new.stop().await;
    witness.stop().await;
}

/// Returns the bytes of the files of a copy that arrived, and those of its segments.
fn copy_bytes(directory: &Path) -> (u64, u64) {
    let (mut all, mut segments) = (0, 0);
    let mut directories = vec![directory.join(super::copy::INCOMING_NAME).join("copy")];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(&directory).unwrap() {
            let entry = entry.unwrap();
            let metadata = entry.metadata().unwrap();
            if metadata.is_dir() {
                directories.push(entry.path());
                continue;
            }
            all += metadata.len();
            if entry.path().extension().is_some_and(|kind| kind == "seg") {
                segments += metadata.len();
            }
        }
    }
    (all, segments)
}

/// A copy whose segments its check restores as links needs room for itself and for its small files once more, not for
/// two copies, and gets in place on a disk with no more room than that. After a copy failed its check because the disk
/// was full, the next one needs room for two, so that the same copy doesn't come again and again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_copy_needs_room_for_its_segments_only_once() {
    for room_failed in [false, true] {
        let Comeback {
            old,
            new,
            witness,
            places,
        } = comeback(6, None, EngineOptions::default).await;
        // Enough series that the segments, and not the small files, are most of the copy.
        let requests: Vec<_> = (0..500)
            .map(|series| format!("WRITE s{series} 1 {series}.5"))
            .collect();
        let requests: Vec<_> = requests.iter().map(String::as_str).collect();
        assert!(
            ask(new.address, &requests)
                .await
                .iter()
                .all(|answer| answer == "OK")
        );
        let hub = Arc::clone(old.hub.as_ref().unwrap());
        let failed = places.directory(0).join(super::copy::ROOM_FAILED_NAME);
        if room_failed {
            std::fs::write(&failed, b"").unwrap();
        }
        *hub.free_bytes.lock().unwrap() = Some(1);
        let_rejoin(&old);
        let mut needed = 0;
        wait_until("the copy waits for room", || {
            let room = hub.report().primary.and_then(|primary| primary.room);
            room.is_some_and(|room| {
                needed = room.needed;
                room.free == 1
            })
        })
        .await;
        // Just the room that it says.
        *hub.free_bytes.lock().unwrap() = Some(needed);
        wait_until("the copy is complete", || hub.has_copy()).await;
        let (all, segments) = copy_bytes(places.directory(0));
        let min_free = hub.min_free_bytes();
        let small = all - segments;
        assert!(segments > small, "{segments} {small}");
        if room_failed {
            assert_eq!(needed, 2 * all + min_free);
        } else {
            assert_eq!(needed, all + small + min_free, "{all} {small} {min_free}");
            // A disk with room for 1.3 copies is enough.
            assert!(10 * (all + small) <= 13 * all, "{all} {small}");
        }
        drop(hub);
        let old = places.restart(old, 0).await;
        check_follows_new_primary(&places, &old, &new).await;
        assert!(!failed.exists());
        assert!(
            !places
                .directory(0)
                .join(super::copy::INCOMING_NAME)
                .exists()
        );
        old.stop().await;
        new.stop().await;
        witness.stop().await;
    }
}

/// A replica that keeps no room free checks a copy with that setting, not with the default, which keeps 5% of the disk
/// free. Otherwise a copy that the disk has room for twice fails its check, and the same copy comes again and again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_copy_is_checked_with_the_room_that_the_replica_keeps_free() {
    let no_minimum = || EngineOptions {
        disk: nova_engine::DiskLimits {
            warn_free_bytes: Some(0),
            min_free_bytes: Some(0),
        },
        ..EngineOptions::default()
    };
    let Comeback {
        old,
        new,
        witness,
        places,
    } = comeback(6, None, no_minimum).await;
    let directory = places.directory(0).to_owned();
    let hub = Arc::clone(old.hub.as_ref().unwrap());
    assert_eq!(hub.min_free_bytes(), 0);
    // A disk of 1 GiB, of which the default keeps 51 MiB free, with room for many copies, but not for that.
    let free = 8 << 20;
    let space = nova_engine::DiskSpace {
        free_bytes: free,
        size_bytes: 1 << 30,
    };
    nova_storage::pretend_disk_space(&directory, Some(space));
    let_rejoin(&old);
    wait_until("the copy is complete", || hub.has_copy()).await;
    drop(hub);
    let mut settings = places.settings(0);
    settings.disk = no_minimum().disk;
    let old = places.restart_with(old, 0, &settings, no_minimum()).await;
    let hub = Arc::clone(old.hub.as_ref().unwrap());
    let failed = directory.join(super::copy::ROOM_FAILED_NAME);
    wait_until("the copy is in place, or comes again", || {
        hub.has_copy() || hub.role() == Role::Replica && !hub.lacks_data() && !failed.exists()
    })
    .await;
    assert!(!hub.has_copy(), "the same copy came again");
    assert!(!failed.exists(), "the copy failed its check for room");
    drop(hub);
    check_follows_new_primary(&places, &old, &new).await;
    nova_storage::pretend_disk_space(&directory, None);
    old.stop().await;
    new.stop().await;
    witness.stop().await;
}

/// A copy fails its check because the disk is full, although there was room for it when it came, as when something else
/// fills the disk for a while. The next one comes as soon as the disk has room for it and its check, also with a little
/// less room than when the copy failed. Only if copies keep failing that way does the replica wait, longer each time,
/// and then it tries again without more room.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_copy_that_failed_for_room_comes_again_at_once_and_then_after_growing_pauses() {
    let Comeback {
        mut old,
        new,
        witness,
        places,
    } = comeback(6, None, EngineOptions::default).await;
    // Only the check of a copy keeps all of the disk free: the room that the replica counts on doesn't.
    let mut full = places.settings(0);
    full.disk.min_free_bytes = Some(1 << 50);
    let hub = Arc::clone(old.hub.as_ref().unwrap());
    let free = hub.free_bytes().unwrap();
    let_rejoin(&old);
    wait_until("the copy is complete", || hub.has_copy()).await;
    drop(hub);
    let first_wait = super::bad_copy::FIRST_WAIT;
    for failed in 1..=3_u32 {
        old = places
            .restart_with(old, 0, &full, EngineOptions::default())
            .await;
        let started = Instant::now();
        let hub = Arc::clone(old.hub.as_ref().unwrap());
        // A little less room than when the copy failed, which is all the more room it ever gets.
        *hub.free_bytes.lock().unwrap() = Some(free - (u64::from(failed) << 20));
        let waiting = hub
            .bad_copies_waiting()
            .map(|(bad, _)| (bad.copies, bad.wait_ms));
        let wait = match failed {
            1 => Duration::ZERO,
            _ => first_wait * (1 << (failed - 2)),
        };
        if failed == 1 {
            assert_eq!(waiting, None);
        } else {
            let wait_ms = u64::try_from(wait.as_millis()).unwrap();
            assert_eq!(waiting, Some((failed, wait_ms)));
        }
        wait_until("another copy comes", || hub.has_copy()).await;
        assert!(
            started.elapsed() >= wait,
            "{failed}: {:?}",
            started.elapsed()
        );
        drop(hub);
    }
    // With room for its check, the last one goes in place.
    let old = places.restart(old, 0).await;
    check_follows_new_primary(&places, &old, &new).await;
    assert!(
        !places
            .directory(0)
            .join(super::copy::ROOM_FAILED_NAME)
            .exists()
    );
    assert_eq!(old.hub.as_ref().unwrap().bad_copies_waiting(), None);
    old.stop().await;
    new.stop().await;
    witness.stop().await;
}

/// The new primary dies while the old one gets a copy from it. Nobody can take over by itself, since the old primary
/// lacks data, but a person can promote the old primary with its own data.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rejoin_whose_new_primary_dies_during_the_copy_can_go_on_with_the_old_data() {
    let Comeback {
        old,
        new,
        witness,
        places,
    } = comeback(6, None, EngineOptions::default).await;
    let hub = Arc::clone(old.hub.as_ref().unwrap());
    hub.copy_held_at.store(3, Ordering::Relaxed);
    let_rejoin(&old);
    wait_until("the copy has begun", || {
        hub.copy_reached.load(Ordering::Relaxed) == 3
    })
    .await;
    new.stop().await;
    sleep(Duration::from_secs(3)).await;
    assert_eq!(hub.role(), Role::Replica);
    assert!(hub.lacks_data());
    let answer = &ask(old.address, &["REPLICA PROMOTE FORCE"]).await[0];
    assert!(
        answer.starts_with("OK this server goes on with its own data, up to position 6 of term 1."),
        "{answer}"
    );
    hub.copy_held_at.store(0, Ordering::Relaxed);
    assert_eq!(hub.role(), Role::Primary);
    drop(hub);
    wait_until("what the copy left is deleted", || {
        !places.directory(0).join(super::copy::PARTIAL_NAME).exists()
    })
    .await;
    let files = set_aside_files(places.directory(0));
    assert!(
        files.len() == 1 && files[0].ends_with(".restored"),
        "{files:?}"
    );
    assert_eq!(old.timestamps("cpu"), [1, 2, 3, 4, 5, 6]);
    old.stop().await;
    witness.stop().await;
}

/// Two takeovers in a row, back and forth, each after the old primary confirmed writes that the other lacked: each
/// server follows the other by itself afterwards, with one file of its own changes, and no confirmed write is lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_takeovers_back_and_forth_leave_one_file_each_and_lose_nothing() {
    let Comeback {
        old: first,
        new: second,
        witness,
        places,
    } = comeback(6, None, EngineOptions::default).await;
    let_rejoin(&first);
    let first = places.put_copy_in_place(first, 0).await;
    check_follows_new_primary(&places, &first, &second).await;

    // The same again, the other way: the second confirms 20 to 22, which the first lacks, and the first takes over.
    // Only a replica that fits its primary stands.
    let hub = Arc::clone(first.hub.as_ref().unwrap());
    wait_until("the first fits the second", || hub.fit() == Fit::Fits).await;
    hub.cut_from_primary.store(true, Ordering::Relaxed);
    sleep(Duration::from_millis(1_500)).await;
    write(second.address, "cpu", 20..=22).await;
    assert_eq!(first.timestamps("cpu"), [1, 2, 3, 10]);
    second.stop().await;
    wait_until("the first takes over again", || hub.role() == Role::Primary).await;
    drop(hub);
    wait_for_write(first.address, "cpu", 30).await;
    let second = Server::start_on(
        bind_again(places.addresses[1]).await,
        places.directory(1),
        &places.settings(1),
        EngineOptions::default(),
    );
    let_rejoin(&second);
    let second = places.put_copy_in_place(second, 1).await;
    let hub = second.hub.as_ref().unwrap();
    wait_until("the second follows the first", || {
        hub.role() == Role::Replica
            && !hub.lacks_data()
            && second.timestamps("cpu") == [1, 2, 3, 10, 30]
    })
    .await;
    // Each confirmed write is in the data, or in one file of the server that confirmed it.
    assert_eq!(first.timestamps("cpu"), [1, 2, 3, 10, 30]);
    let first_files = set_aside_ranges(places.directory(0));
    assert!(
        first_files.len() == 1 && (first_files[0].1, first_files[0].2) == (3, 3),
        "{first_files:?}"
    );
    let second_files = set_aside_ranges(places.directory(1));
    assert!(
        second_files.len() == 1 && (second_files[0].1, second_files[0].2) == (4, 3),
        "{second_files:?}"
    );
    first.stop().await;
    second.stop().await;
    witness.stop().await;
}

/// Three data servers: the first is the primary, confirms 4 to 6 that neither replica has, and is stopped. Returns the
/// places, the replica that took over, the other one, which follows it, and the index of the one that took over.
async fn three_after_a_takeover() -> (Places, Server, Server, usize) {
    let listeners = [bind_voter().await, bind_voter().await, bind_voter().await];
    let places = Places {
        addresses: listeners
            .each_ref()
            .map(|listener| listener.local_addr().unwrap()),
        directories: [data_directory(), data_directory(), data_directory()],
        with_witness: false,
    };
    let mut index = 0;
    let [primary, first, second] = listeners.map(|listener| {
        let started = Server::start_on(
            listener,
            places.directory(index),
            &places.settings(index),
            EngineOptions::default(),
        );
        index += 1;
        started
    });
    wait_for_write(primary.address, "cpu", 1).await;
    write(primary.address, "cpu", 2..=3).await;
    wait_until("the replicas have every write", || {
        [&first, &second]
            .iter()
            .all(|replica| replica.timestamps("cpu") == [1, 2, 3])
    })
    .await;
    // The primary confirms 4 to 6 while both replicas are cut off from its changes, but still vote.
    for replica in [&first, &second] {
        let hub = replica.hub.as_ref().unwrap();
        hub.cut_from_primary.store(true, Ordering::Relaxed);
    }
    sleep(Duration::from_millis(1_500)).await;
    write(primary.address, "cpu", 4..=6).await;
    primary.stop().await;
    wait_until("a replica takes over", || {
        [&first, &second]
            .iter()
            .any(|replica| replica.hub.as_ref().unwrap().role() == Role::Primary)
    })
    .await;
    let (new, other, new_index) = if first.hub.as_ref().unwrap().role() == Role::Primary {
        (first, second, 1)
    } else {
        (second, first, 2)
    };
    let other_hub = Arc::clone(other.hub.as_ref().unwrap());
    other_hub.cut_from_primary.store(false, Ordering::Relaxed);
    wait_for_write(new.address, "cpu", 10).await;
    wait_until("the other replica follows the new primary", || {
        other.timestamps("cpu") == [1, 2, 3, 10] && other_hub.fit() == Fit::Fits
    })
    .await;

    (places, new, other, new_index)
}

/// With three data servers, the voters choose another primary while the old primary gets a copy from the first new
/// one. The old primary gets its copy from the one that the voters chose last, and keeps one file of its changes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rejoin_follows_the_primary_that_the_voters_choose_during_the_copy() {
    let (places, new, other, new_index) = three_after_a_takeover().await;
    let other_index = 3 - new_index;
    let other_hub = Arc::clone(other.hub.as_ref().unwrap());
    // The old primary steps aside, and its copy from the new primary is held at its first part.
    let old = Server::start_on(
        bind_again(places.addresses[0]).await,
        places.directory(0),
        &places.settings(0),
        EngineOptions::default(),
    );
    let hub = Arc::clone(old.hub.as_ref().unwrap());
    wait_until("the old primary steps aside", || {
        hub.role() == Role::Replaced
    })
    .await;
    hub.copy_held_at.store(3, Ordering::Relaxed);
    let_rejoin(&old);
    wait_until("the copy has begun", || {
        hub.copy_reached.load(Ordering::Relaxed) == 3
    })
    .await;
    assert_eq!(
        hub.primary_address(),
        places.addresses[new_index].to_string()
    );
    // The new primary goes, and the voters choose the other replica.
    new.stop().await;
    wait_until("the other replica takes over", || {
        other_hub.role() == Role::Primary
    })
    .await;
    wait_until("the old primary follows it", || {
        hub.primary_address() == places.addresses[other_index].to_string()
    })
    .await;
    hub.copy_held_at.store(0, Ordering::Relaxed);
    wait_for_write(other.address, "cpu", 20).await;
    drop(hub);
    let old = places.put_copy_in_place(old, 0).await;
    let hub = old.hub.as_ref().unwrap();
    wait_until(
        "the old primary has the data of the one that the voters chose last",
        || hub.role() == Role::Replica && old.timestamps("cpu") == [1, 2, 3, 10, 20],
    )
    .await;
    let ranges = set_aside_ranges(places.directory(0));
    assert!(
        ranges.len() == 1 && (ranges[0].1, ranges[0].2) == (3, 3),
        "{ranges:?}"
    );
    drop(other_hub);
    old.stop().await;
    other.stop().await;
}

// How replication starts in cases that are easy to get wrong: data that was there before, a backup, writes that go on,
// a promotion, logs that are gone, damage that a backup kept, and a directory with other data. A replica that reports
// the right position can still lack points, so each test compares every point with its value.

/// The series of these tests: a plain one, and one with labels.
const START_SERIES: [&str; 2] = ["cpu", r#"mem{host="a b",zone="1"}"#];

/// A value that follows from the timestamp, so that a wrong value shows as well as a missing point.
fn value_at(timestamp: i64) -> f64 {
    f64::from(i32::try_from(timestamp).unwrap()) * 0.5 + 0.25
}

/// Writes the timestamps to every series of [`START_SERIES`], with values that follow from them.
async fn write_values(address: SocketAddr, timestamps: std::ops::RangeInclusive<i64>) {
    let requests: Vec<_> = timestamps
        .flat_map(|timestamp| {
            START_SERIES
                .iter()
                .map(move |series| format!("WRITE {series} {timestamp} {}", value_at(timestamp)))
        })
        .collect();
    let requests: Vec<_> = requests.iter().map(String::as_str).collect();
    for answer in ask(address, &requests).await {
        assert_eq!(answer, "OK");
    }
}

/// Every point of every series of [`START_SERIES`].
fn all_points(server: &Server) -> Vec<Vec<(i64, f64)>> {
    START_SERIES
        .iter()
        .map(|series| server.points(series))
        .collect()
}

/// The points that [`write_values`] writes for these timestamps.
fn expected_points(timestamps: &[std::ops::RangeInclusive<i64>]) -> Vec<Vec<(i64, f64)>> {
    let one: Vec<_> = timestamps
        .iter()
        .flat_map(Clone::clone)
        .map(|timestamp| (timestamp, value_at(timestamp)))
        .collect();
    vec![one; START_SERIES.len()]
}

/// Starts a replica of `primary` in `directory`, and starts it again whenever it received a copy, which goes in place
/// at its next start, until it has exactly the points of the primary. Says how they differ if it doesn't.
async fn follow_until_same(primary: &Server, directory: &Path, when: &str) -> Server {
    let settings = replica_settings(primary);
    let mut replica = Server::start(directory, &settings).await;
    let started = Instant::now();
    loop {
        let (expected, found) = (all_points(primary), all_points(&replica));
        if expected == found {
            return replica;
        }
        if replica.hub.as_ref().unwrap().has_copy() {
            replica.stop().await;
            replica = Server::start(directory, &settings).await;
            continue;
        }
        if started.elapsed() > Duration::from_secs(20) {
            let counts =
                |points: &[Vec<(i64, f64)>]| points.iter().map(Vec::len).collect::<Vec<_>>();
            let shown = (
                ask(primary.address, &["REPLICA"]).await,
                ask(replica.address, &["REPLICA"]).await,
            );
            panic!(
                "{when}: the replica has {:?} points, the primary {:?}. Failure: {:?}\n{shown:?}\nprimary: \
                 {expected:?}\nreplica: {found:?}",
                counts(&found),
                counts(&expected),
                primary_failure(&replica),
            );
        }
        sleep(Duration::from_millis(20)).await;
    }
}

/// Waits until a replica that follows already has exactly the points of the primary.
async fn wait_for_same_points(primary: &Server, replica: &Server, when: &str) {
    let started = Instant::now();
    while all_points(primary) != all_points(replica) {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "{when}: {:?}\nprimary: {:?}\nreplica: {:?}",
            primary_failure(replica),
            all_points(primary),
            all_points(replica)
        );
        sleep(Duration::from_millis(20)).await;
    }
}

/// A backup of a primary is restored and made the primary. Its old replica has points that came after the backup, and
/// is refused rather than mixing them with the restored ones. A new replica gets every point of the restored primary.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restored_backup_as_primary_gives_its_replicas_exactly_its_points() {
    let places = data_directory();
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    write_values(primary.address, 1..=10).await;
    wait_for_same_points(&primary, &replica, "before the backup").await;
    let backup = primary
        .engine
        .back_up(&backups_directory(places.path()), None)
        .unwrap();
    write_values(primary.address, 11..=20).await;
    wait_for_same_points(&primary, &replica, "after the backup").await;
    primary.stop().await;
    replica.stop().await;

    let restored_directory = places.path().join("restored");
    nova_engine::restore(
        &backup.path,
        &restored_directory,
        nova_engine::RestoreOptions::default(),
    )
    .unwrap();
    let restored = Server::start(&restored_directory, &primary_settings()).await;
    assert_eq!(all_points(&restored), expected_points(&[1..=10]));
    write_values(restored.address, 21..=25).await;

    // The restored primary starts a stream of its own, so its old replica, which has points from after the backup, is
    // refused and says why. It keeps what it had, and nothing of the restored primary is mixed in.
    let old_replica = Server::start(replica_directory.path(), &replica_settings(&restored)).await;
    let rejoin = format!("REPLICA OF {}", restored.address);
    let answer = ask(old_replica.address, &[&rejoin]).await;
    assert!(
        answer[0].starts_with("ERR PRIMARY_UNREACHABLE ") && answer[0].contains("OTHER_STREAM"),
        "{answer:?}"
    );
    write_values(restored.address, 26..=27).await;
    sleep(Duration::from_millis(500)).await;
    assert_eq!(all_points(&old_replica), expected_points(&[1..=20]));
    old_replica.stop().await;

    let new_directory = data_directory();
    let new_replica = follow_until_same(
        &restored,
        new_directory.path(),
        "a new replica of the restored primary",
    )
    .await;
    new_replica.stop().await;
    restored.stop().await;
}

/// Replication is turned on for a server with data, and a replica joins while writes go on: it ends with every point,
/// from before replication, during the copy, and after.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_that_joins_while_writes_go_on_gets_every_point() {
    let primary_directory = data_directory();
    let alone = Server::start(primary_directory.path(), &ReplicationSettings::default()).await;
    write_values(alone.address, 1..=200).await;
    alone.stop().await;
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    let address = primary.address;
    let writer = tokio::spawn(async move {
        for first in (201..=1_200).step_by(20) {
            write_values(address, first..=first + 19).await;
        }
    });
    let replica_directory = data_directory();
    let mut replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    // A copy goes in place at the next start.
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    wait_until("the replica received a copy", || hub.has_copy()).await;
    drop(hub);
    replica.stop().await;
    replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    writer.await.unwrap();
    assert_eq!(all_points(&primary), expected_points(&[1..=1_200]));
    wait_for_same_points(&primary, &replica, "after the writes").await;
    replica.stop().await;
    primary.stop().await;
}

/// A replica that got the data from before replication by a copy is promoted. A new replica of it gets all of it too,
/// and so does one after it started again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_replica_of_a_promoted_replica_gets_every_point() {
    let primary_directory = data_directory();
    let alone = Server::start(primary_directory.path(), &ReplicationSettings::default()).await;
    write_values(alone.address, 1..=5).await;
    alone.stop().await;
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    write_values(primary.address, 6..=8).await;
    let replica_directory = data_directory();
    let mut replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    wait_until("the replica received a copy", || hub.has_copy()).await;
    drop(hub);
    replica.stop().await;
    replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    wait_for_same_points(&primary, &replica, "before the promotion").await;
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    wait_until("the replica hears from its primary", || {
        hub.fit() == Fit::Fits
    })
    .await;
    drop(hub);

    assert_eq!(ask(replica.address, &["REPLICA PROMOTE"]).await, ["OK"]);
    primary.stop().await;
    write_values(replica.address, 9..=10).await;
    let promoted = replica;
    assert_eq!(all_points(&promoted), expected_points(&[1..=10]));

    let new_directory = data_directory();
    let new_replica = follow_until_same(&promoted, new_directory.path(), "a new replica").await;
    write_values(promoted.address, 11..=12).await;
    wait_for_same_points(&promoted, &new_replica, "after more writes").await;
    new_replica.stop().await;
    promoted.stop().await;
}

/// A primary that keeps no logs for replicas starts again once all of its logs are gone. A new replica gets every
/// point, and so does one that followed before and was away meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replicas_of_a_primary_whose_logs_are_all_gone_get_every_point() {
    let primary_directory = data_directory();
    let settings = ReplicationSettings {
        log_bytes: Some(0),
        ..primary_settings()
    };
    let mut options = EngineOptions::default();
    options.limits.memory.segment_points = 2;
    let primary = Server::start_with(primary_directory.path(), &settings, options).await;
    let away_directory = data_directory();
    let away = Server::start(away_directory.path(), &replica_settings(&primary)).await;
    write_values(primary.address, 1..=3).await;
    wait_for_same_points(&primary, &away, "the replica that goes away").await;
    away.stop().await;
    write_values(primary.address, 4..=9).await;
    wait_until("the first changes are gone from the logs", || {
        primary.engine.find_change(0).unwrap().is_none()
    })
    .await;
    let address = primary.address;
    primary.stop().await;
    let primary = Server::start_on(
        bind_again(address).await,
        primary_directory.path(),
        &settings,
        options,
    );
    write_values(primary.address, 10..=10).await;
    assert_eq!(all_points(&primary), expected_points(&[1..=10]));

    for (name, directory) in [("new", data_directory()), ("away", away_directory)] {
        let replica = follow_until_same(&primary, directory.path(), name).await;
        replica.stop().await;
    }
    primary.stop().await;
}

/// A primary restored from a backup that kept a damaged block has notes of the points that it lacks. A replica gets
/// the same notes with its copy, so that it says the same about them, and the same points.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_of_a_primary_with_lost_blocks_has_the_same_notes() {
    let places = data_directory();
    let original = data_directory();
    let mut options = EngineOptions::default();
    options.limits.memory.segment_points = 64;
    let server =
        Server::start_with(original.path(), &ReplicationSettings::default(), options).await;
    write_values(server.address, 1..=400).await;
    wait_until("points are in segments", || {
        segment_files(original.path()).len() >= 2
    })
    .await;
    server.stop().await;
    // The disk damages a block of the first series of a segment, where the format says the block is.
    let damaged = &segment_files(original.path())[0];
    let position = {
        let segment = nova_storage::Segment::open(damaged).unwrap();
        let series = segment.series().next().unwrap();
        let block = series.blocks(i64::MIN, i64::MAX).next().unwrap();
        usize::try_from(block.file_range().start).unwrap()
    };
    let mut bytes = std::fs::read(damaged).unwrap();
    bytes[position] ^= 1;
    std::fs::write(damaged, bytes).unwrap();
    let server =
        Server::start_with(original.path(), &ReplicationSettings::default(), options).await;
    let backup = server
        .engine
        .back_up(&backups_directory(places.path()), None)
        .unwrap();
    server.stop().await;
    let restored_directory = places.path().join("restored");
    let report = nova_engine::restore(
        &backup.path,
        &restored_directory,
        nova_engine::RestoreOptions::default(),
    )
    .unwrap();
    assert_eq!(report.backup.damaged_blocks(), 1, "{report:?}");

    // The restored primary has the damaged block as it was. A read finds it, and a note follows some seconds later.
    let primary = Server::start(&restored_directory, &primary_settings()).await;
    let questions = [
        format!("QUERY {} 0 1000", START_SERIES[0]),
        format!("QUERY {} 0 1000 COUNT", START_SERIES[0]),
    ];
    let questions: Vec<_> = questions.iter().map(String::as_str).collect();
    let first = ask(primary.address, &questions).await;
    assert!(first[0].contains(" INCOMPLETE 1 cpu "), "{}", first[0]);
    // The notes, without the generation of the file, which each server counts by itself.
    let notes = |directory: &Path| {
        nova_storage::load_gaps(directory)
            .ok()
            .map(|(_, notes)| notes)
            .filter(|notes| !notes.is_empty())
    };
    wait_until("the primary notes the lost block", || {
        notes(&restored_directory).is_some()
    })
    .await;
    write_values(primary.address, 401..=402).await;
    let replica_directory = data_directory();
    let replica = follow_until_same(&primary, replica_directory.path(), "a replica").await;
    assert_eq!(
        notes(replica_directory.path()),
        notes(&restored_directory),
        "the notes of lost blocks"
    );
    let answers = (
        ask(primary.address, &questions).await,
        ask(replica.address, &questions).await,
    );
    assert_eq!(answers.0, answers.1);
    assert!(
        answers.1[0].contains(" INCOMPLETE 1 cpu "),
        "{}",
        answers.1[0]
    );
    replica.stop().await;
    primary.stop().await;
}

/// A directory for backups in `places`.
fn backups_directory(places: &Path) -> std::path::PathBuf {
    let directory = places.join("backups");
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

/// The segment files of a database, oldest first.
fn segment_files(directory: &Path) -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir(directory.join("segments")) else {
        return Vec::new();
    };
    let mut found: Vec<_> = entries
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "seg"))
        .collect();
    found.sort();
    found
}

/// A server that was the primary of other data is started with the settings of a replica. What its file `REPLICATION`
/// says counts after the first start, so it stays the primary of its own data, says so in `REPLICA` and in its log, and
/// takes nothing from the other primary. Its data and the other's are never mixed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_former_primary_of_other_data_never_mixes_it_with_another_primary() {
    let (first_directory, other_directory) = (data_directory(), data_directory());
    let primary = Server::start(first_directory.path(), &primary_settings()).await;
    write_values(primary.address, 1..=5).await;
    let other = Server::start(other_directory.path(), &primary_settings()).await;
    write_values(other.address, 100..=105).await;
    other.stop().await;

    let other = Server::start(other_directory.path(), &replica_settings(&primary)).await;
    write_values(primary.address, 6..=7).await;
    // Long enough for a replica to have followed.
    sleep(Duration::from_secs(2)).await;
    assert_eq!(other.hub.as_ref().unwrap().role(), Role::Primary);
    let shown = ask(other.address, &["REPLICA"]).await;
    assert!(shown[0].starts_with("REPLICA role=primary "), "{shown:?}");
    // The status says so, as information, and that nothing has to be done, without a command that would turn the pair
    // around. The guide says what to do if it should be a replica.
    let report = other.hub.as_ref().unwrap().report();
    let differs = report
        .replica_of
        .clone()
        .expect("the status says that replica_of differs");
    let named = primary.address.to_string();
    assert!(
        differs.contains(&format!(
            "replica_of names {named}, but this server is a primary"
        )) && differs.contains("nothing has to be done then")
            && differs.ends_with("see docs/guides/pairs.md")
            && !differs.contains("REPLICA OF"),
        "{differs}"
    );
    assert!(
        report
            .describe()
            .iter()
            .any(|(name, _)| name == "replica_of_setting")
    );
    assert_eq!(primary.hub.as_ref().unwrap().report().replica_of, None);
    assert_eq!(all_points(&other), expected_points(&[100..=105]));
    assert_eq!(all_points(&primary), expected_points(&[1..=7]));
    other.stop().await;
    primary.stop().await;
}

/// The segments in a directory of segments that have a copy of their index, in order.
fn segments_with_index(segments: &Path) -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir(segments) else {
        return Vec::new();
    };
    let mut found: Vec<_> = entries
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| {
            path.extension().is_some_and(|extension| extension == "seg")
                && path.with_extension("index").exists()
        })
        .collect();
    found.sort();
    found
}

/// A primary and a replica that both have `cpu` at 1 to 8 in small segments, and then each lost a segment: the replica
/// its newest, and the primary its oldest if `primary_loses`. Both run again, the primary on its address.
struct LostSegment {
    primary_directory: TempDir,
    replica_directory: TempDir,
    primary: Server,
    replica: Server,
}

async fn lost_segment(primary_loses: bool) -> LostSegment {
    let primary_directory = data_directory();
    let primary = Server::start_with(
        primary_directory.path(),
        &primary_settings(),
        small_segments(),
    )
    .await;
    write(primary.address, "cpu", 1..=8).await;
    let replica_directory = data_directory();
    let replica = Server::start_with(
        replica_directory.path(),
        &replica_settings(&primary),
        small_segments(),
    )
    .await;
    wait_until("the replica has every point", || {
        replica.timestamps("cpu").len() == 8
    })
    .await;
    let segments = |directory: &TempDir| directory.path().join("segments");
    wait_until("both have segments with copies of their indexes", || {
        segments_with_index(&segments(&replica_directory)).len() >= 3
            && segments_with_index(&segments(&primary_directory)).len() >= 3
    })
    .await;
    replica.stop().await;
    let replica_lost = segments_with_index(&segments(&replica_directory));
    std::fs::remove_file(replica_lost.last().unwrap()).unwrap();
    let address = primary.address;
    let primary = if primary_loses {
        primary.stop().await;
        let primary_lost = segments_with_index(&segments(&primary_directory));
        std::fs::remove_file(&primary_lost[0]).unwrap();
        let listener = bind_again(address).await;
        Server::start_on(
            listener,
            primary_directory.path(),
            &primary_settings(),
            small_segments(),
        )
    } else {
        primary
    };
    let replica = Server::start_with(
        replica_directory.path(),
        &replica_settings(&primary),
        small_segments(),
    )
    .await;
    assert_eq!(replica.engine.status().unusable_segments, 1);
    LostSegment {
        primary_directory,
        replica_directory,
        primary,
        replica,
    }
}

/// Has the replica of [`LostSegment`] ask for a copy, as it does once a segment has failed for an hour.
fn ask_for_lost_copy(hub: &Hub) {
    let now = super::refused::now_ms();
    let hour_ago = i64::try_from(now).unwrap() - 60 * 60 * 1000;
    hub.look_at_lost(Some(hour_ago), now);
    assert!(hub.asks_for_lost());
}

/// A replica that can't read a segment asks for a new copy, keeps its data until the copy is complete, and stands in
/// elections meanwhile. Once the copy is in place, it has every point again, and follows the primary.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_that_cant_read_a_segment_gets_a_new_copy() {
    let LostSegment {
        primary_directory: _primary_directory,
        replica_directory,
        primary,
        replica,
    } = lost_segment(false).await;
    let kept = replica.timestamps("cpu");
    assert!(kept.len() < 8, "{kept:?}");
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    // Not before it has failed for an hour.
    let now = super::refused::now_ms();
    hub.look_at_lost(Some(i64::try_from(now).unwrap() - 60_000), now);
    assert!(!hub.asks_for_lost());
    hub.copy_held_at.store(3, Ordering::Relaxed);
    ask_for_lost_copy(&hub);
    assert!(!hub.lacks_data());
    let lost = super::lost::LostCopy::read(replica_directory.path()).unwrap();
    assert!(lost.is_asked);
    // Not again while it is asked for.
    hub.look_at_lost(
        Some(i64::try_from(now).unwrap() - 60 * 60 * 1000),
        now + 1000,
    );
    assert_eq!(
        super::lost::LostCopy::read(replica_directory.path()).unwrap(),
        lost
    );
    wait_until("the copy begins", || {
        hub.copy_reached.load(Ordering::Relaxed) == 3
    })
    .await;
    assert_eq!(replica.timestamps("cpu"), kept);
    // A copy that comes takes the place of the data, so how many changes the replica is behind says nothing then.
    let answer = ask(replica.address, &["REPLICA"]).await.remove(0);
    assert!(
        answer.contains(" copy_received_bytes=0 copy_bytes=")
            && !answer.contains(" behind_changes="),
        "{answer}"
    );
    let status = hub.report().describe();
    assert!(
        status
            .iter()
            .any(|(name, value)| name == "copy_receiving" && value.starts_with("0 of "))
            && !status.iter().any(|(name, _)| name == "behind_changes"),
        "{status:?}"
    );
    let metrics = replica.monitor.exposition();
    assert!(
        metrics.contains("nova_replication_copy_received_bytes 0")
            && metrics.contains("nova_replication_copy_bytes ")
            && !metrics
                .lines()
                .any(|line| line.starts_with("nova_replica_lag_changes")),
        "{metrics}"
    );
    hub.copy_held_at.store(0, Ordering::Relaxed);
    wait_until("the copy is ready", || hub.has_copy()).await;
    drop(hub);
    let monitor = Arc::clone(&replica.monitor);
    replica.stop().await;
    let replica = Server::start_again(
        replica_directory.path(),
        &replica_settings(&primary),
        monitor,
    )
    .await;
    assert_eq!(replica.timestamps("cpu"), (1..=8).collect::<Vec<_>>());
    assert_eq!(replica.engine.status().unusable_segments, 0);
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    assert!(!hub.asks_for_lost());
    let after = super::lost::LostCopy::read(replica_directory.path()).unwrap();
    assert_eq!(
        after,
        super::lost::LostCopy {
            is_asked: false,
            ..lost
        }
    );
    drop(hub);
    write(primary.address, "cpu", 9..=9).await;
    wait_until("the replica follows the primary", || {
        replica.timestamps("cpu").len() == 9
    })
    .await;
    let answer = ask(replica.address, &["REPLICA"]).await.remove(0);
    assert!(
        answer.contains(" behind_changes=") && !answer.contains(" copy_bytes="),
        "{answer}"
    );
    replica.stop().await;
    primary.stop().await;
}

/// A copy whose notes say that it lacks points which the replica still has would take them. The replica drops it before
/// its segments come, keeps its own data, follows the primary again, and asks again only after a week.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_keeps_its_data_when_the_copy_lacks_other_points() {
    let LostSegment {
        primary_directory: _primary_directory,
        replica_directory,
        primary,
        replica,
    } = lost_segment(true).await;
    let kept = replica.timestamps("cpu");
    let on_primary = primary.timestamps("cpu");
    let only_here: Vec<_> = kept
        .iter()
        .filter(|timestamp| !on_primary.contains(timestamp))
        .copied()
        .collect();
    assert!(!only_here.is_empty(), "{kept:?} {on_primary:?}");
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    let asked_at = super::refused::now_ms();
    ask_for_lost_copy(&hub);
    wait_until("the replica drops the copy", || !hub.asks_for_lost()).await;
    let lost = super::lost::LostCopy::read(replica_directory.path()).unwrap();
    assert!(!lost.is_asked);
    assert!(
        lost.next_ms >= asked_at + 7 * 24 * 60 * 60 * 1000,
        "{lost:?}"
    );
    assert!(!hub.has_copy());
    drop(hub);
    for name in [super::copy::PARTIAL_NAME, super::copy::INCOMING_NAME] {
        let path = replica_directory.path().join(name);
        wait_until("what the copy left is gone", || !path.exists()).await;
    }
    assert_eq!(replica.timestamps("cpu"), kept);
    write(primary.address, "cpu", 9..=9).await;
    wait_until("the replica follows the primary again", || {
        replica.timestamps("cpu").contains(&9)
    })
    .await;
    let now = replica.timestamps("cpu");
    assert!(only_here.iter().all(|timestamp| now.contains(timestamp)));
    replica.stop().await;
    primary.stop().await;
}

/// A replica that receives a copy only because it can't read a segment can be promoted meanwhile: it goes on with its
/// own data, and the copy ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_is_promoted_while_a_copy_for_a_lost_segment_runs() {
    let LostSegment {
        primary_directory: _primary_directory,
        replica_directory,
        primary,
        replica,
    } = lost_segment(false).await;
    let kept = replica.timestamps("cpu");
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    hub.copy_held_at.store(3, Ordering::Relaxed);
    ask_for_lost_copy(&hub);
    wait_until("the copy begins", || {
        hub.copy_reached.load(Ordering::Relaxed) == 3
    })
    .await;
    let answer = &ask(replica.address, &["REPLICA PROMOTE"]).await[0];
    assert!(answer.starts_with("OK "), "{answer}");
    assert_eq!(hub.role(), Role::Primary);
    assert!(!hub.asks_for_lost());
    assert!(
        !super::lost::LostCopy::read(replica_directory.path())
            .unwrap()
            .is_asked
    );
    hub.copy_held_at.store(0, Ordering::Relaxed);
    let partial = replica_directory.path().join(super::copy::PARTIAL_NAME);
    wait_until("what the copy left is gone", || !partial.exists()).await;
    assert!(!hub.has_copy());
    drop(hub);
    assert_eq!(replica.timestamps("cpu"), kept);
    write(replica.address, "cpu", 20..=20).await;
    replica.stop().await;
    primary.stop().await;
}

/// A replica that receives a copy because a segment can't be read follows nothing meanwhile, but the primary's writes
/// don't wait for it: the replica's voter goes on confirming the lease. If the primary is gone after it confirmed writes
/// for longer than `max_failover_lag_ms`, the voters don't let the replica take over by itself: the witness heard from
/// the primary so long after the replica last did that the replica lacks too many confirmed writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_getting_a_copy_for_a_lost_segment_doesnt_take_over_without_writes() {
    let voters = start_voters_with_limit(true, 1_000).await;
    let Voters {
        servers: [primary, replica, witness],
        addresses,
        directories: _directories,
        ..
    } = voters;
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    hub.copy_held_at.store(3, Ordering::Relaxed);
    ask_for_lost_copy(&hub);
    wait_until("the copy begins", || {
        hub.copy_reached.load(Ordering::Relaxed) == 3
    })
    .await;
    assert!(!hub.lacks_data());
    // Each write is confirmed while the copy runs.
    let copying = Instant::now();
    let mut timestamp = 2;
    while copying.elapsed() < Duration::from_secs(4) {
        write(primary.address, "cpu", timestamp..=timestamp).await;
        timestamp += 1;
        sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(replica.timestamps("cpu"), [1]);
    primary.stop().await;
    let stopped = Instant::now();
    // The witness refuses, and so does the replica's own voter.
    let refused = format!("OLD_DATA@{}", addresses[2]);
    let mut answer = String::new();
    while stopped.elapsed() < Duration::from_secs(8) && !answer.contains(&refused) {
        sleep(Duration::from_millis(100)).await;
        answer = ask(replica.address, &["REPLICA"]).await.remove(0);
    }
    assert!(answer.contains(&refused), "{answer}");
    assert!(
        failover_of(&replica)
            .refused
            .contains(&(addresses[2].to_string(), "OLD_DATA")),
        "{answer}"
    );
    sleep(Duration::from_secs(1)).await;
    assert_eq!(
        hub.role(),
        Role::Replica,
        "the replica took over without the writes 2 to {} that the primary confirmed during the copy",
        timestamp - 1
    );
    hub.copy_held_at.store(0, Ordering::Relaxed);
    drop(hub);
    replica.stop().await;
    witness.stop().await;
}

/// A start that finds `REPLICATION` and `VOTES` as a killed start may have left them, in place but with their directory
/// not yet synchronized, synchronizes them before it uses them, without writing them again. So nothing that the server
/// acts on can go with a loss of power, and a restart on a full disk needs no room for them.
#[test]
fn a_start_makes_what_it_read_durable_without_writing_it_again() {
    use std::os::unix::fs::MetadataExt as _;

    use nova_replication::{
        STATE_FILE_NAME, StreamId,
        failover::{VOTES_FILE_NAME, VotersChecksum, Votes},
    };

    let directory = data_directory();
    let voters: Vec<SocketAddr> = ["127.0.0.1:7001", "127.0.0.1:7002", "127.0.0.1:7003"]
        .map(|address| address.parse().unwrap())
        .into();
    let settings = voter_settings(primary_settings(), &voters, voters[0]);
    prepare(directory.path(), &settings).unwrap();
    let state = directory.path().join(STATE_FILE_NAME);
    let vote_file = directory.path().join(VOTES_FILE_NAME);
    let checksum = VotersChecksum::of(&voters.iter().map(ToString::to_string).collect::<Vec<_>>());
    std::fs::write(&vote_file, Votes::new(StreamId::NONE, checksum, 3).encode()).unwrap();
    let file = |path: &Path| std::fs::metadata(path).unwrap().ino();
    let before = file(&state);
    super::MADE_DURABLE.with_borrow_mut(Vec::clear);

    prepare(directory.path(), &settings).unwrap();
    let made = super::MADE_DURABLE.with_borrow(Clone::clone);
    assert!(made.contains(&state), "{made:?}");
    assert!(made.contains(&vote_file), "{made:?}");
    assert_eq!(file(&state), before, "REPLICATION was written again");
}

/// A copy that the replica needs lacks points that the replica has, by the copy's notes. The replica sets
/// them aside in a file of its own, which is complete before the copy goes in place, and only once the disk has room
/// for the file beside the copy. Then the copy goes in place, and the replica follows the primary again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_sets_aside_the_points_that_a_needed_copy_lacks() {
    let LostSegment {
        primary_directory: _primary_directory,
        replica_directory,
        primary,
        replica,
    } = lost_segment(true).await;
    let kept = replica.timestamps("cpu");
    let on_primary = primary.timestamps("cpu");
    let only_here: Vec<_> = kept
        .iter()
        .filter(|timestamp| !on_primary.contains(timestamp))
        .copied()
        .collect();
    assert!(!only_here.is_empty(), "{kept:?} {on_primary:?}");
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    hub.copy_held_at.store(4, Ordering::Relaxed);
    // A copy that the replica needs, as after its own changes were set aside.
    hub.ask_for_copy(&[]).unwrap();
    hub.retarget.send_modify(|count| *count += 1);
    wait_until("the replica knows what the copy lacks", || {
        hub.copy_reached.load(Ordering::Relaxed) == 4
    })
    .await;
    // No room for the file beside the copy: the replica drops the copy, keeps its data, and waits for room.
    *hub.free_bytes.lock().unwrap() = Some(0);
    hub.copy_held_at.store(5, Ordering::Relaxed);
    wait_until("the replica waits for room", || {
        hub.report()
            .primary
            .is_some_and(|primary| primary.room.is_some_and(|room| room.free > 0))
    })
    .await;
    let room = hub.report().primary.unwrap().room.unwrap();
    let status = hub.report().describe();
    assert!(
        status.iter().any(|(name, _)| name == "copy_waits_for_room"),
        "{status:?}"
    );
    let replaced = replica_directory
        .path()
        .join(super::aside::REPLACED_DIRECTORY);
    assert_eq!(super::aside::newest_lacked(&replaced), None);
    assert!(!hub.has_copy());
    assert_eq!(replica.timestamps("cpu"), kept);
    *hub.free_bytes.lock().unwrap() = None;
    wait_until("the points are set aside", || {
        hub.copy_reached.load(Ordering::Relaxed) == 5
    })
    .await;
    // The file is complete before the copy is.
    let file = super::aside::newest_lacked(&replaced).unwrap();
    assert!(!hub.has_copy());
    assert!(
        !replica_directory
            .path()
            .join(super::copy::INCOMING_NAME)
            .exists()
    );
    let mut listed = Vec::new();
    let summary = super::aside::print_changes(&file, &mut listed).unwrap();
    let listed = String::from_utf8(listed).unwrap();
    for timestamp in &only_here {
        let line = format!("WRITE cpu {timestamp} 1.5");
        assert!(listed.lines().any(|listed| listed == line), "{listed}");
    }
    assert!(summary.points >= only_here.len() as u64, "{summary:?}");
    // What it waited for was room for the copy and the file.
    let file_bytes = std::fs::metadata(&file).unwrap().len();
    assert!(room.needed >= room.free + file_bytes, "{room:?}");
    let name = file.file_name().unwrap().to_str().unwrap().to_owned();
    let answer = ask(replica.address, &["REPLICA"]).await.remove(0);
    assert!(
        answer.contains(&format!("copy_lacked=replaced/{name}")),
        "{answer}"
    );
    // Reading and writing the points can take long. The replica needs the connection no more by then: it outlasts how
    // long either side waits for the other, and the same copy goes on, without a new one.
    sleep(super::REPLICA_SILENCE + Duration::from_secs(5)).await;
    hub.copy_held_at.store(3, Ordering::Relaxed);
    wait_until("the copy is ready", || hub.has_copy()).await;
    // The last step of the same copy, after its rename: a new one would have stopped at its first.
    assert_eq!(hub.copy_reached.load(Ordering::Relaxed), 2);
    hub.copy_held_at.store(0, Ordering::Relaxed);
    drop(hub);
    let monitor = Arc::clone(&replica.monitor);
    replica.stop().await;
    let replica = Server::start_again(
        replica_directory.path(),
        &replica_settings(&primary),
        monitor,
    )
    .await;
    assert_eq!(replica.timestamps("cpu"), on_primary);
    // The file outlives the copy, and the status still names it.
    assert_eq!(super::aside::newest_lacked(&replaced), Some(file));
    let answer = ask(replica.address, &["REPLICA"]).await.remove(0);
    assert!(
        answer.contains(&format!("copy_lacked=replaced/{name}")),
        "{answer}"
    );
    write(primary.address, "cpu", 9..=9).await;
    wait_until("the replica follows the primary again", || {
        replica.timestamps("cpu").contains(&9)
    })
    .await;
    replica.stop().await;
    primary.stop().await;
}

/// Copies every file under `from` to `to`.
fn copy_directory(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_directory(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// A replica whose history split from that of its primary is refused with DIVERGED. It sets the changes that only it
/// has aside, says so in `REPLICA`, gets a new copy, follows the primary again, and its changes are in the file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_whose_history_split_sets_its_changes_aside_and_follows_again() {
    let primary_directory = data_directory();
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    let address = primary.address;
    write(address, "cpu", 1..=2).await;
    let replica_directory = data_directory();
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    wait_until("the replica has every point", || {
        replica.timestamps("cpu").len() == 2
    })
    .await;
    primary.stop().await;
    let before = data_directory();
    copy_directory(primary_directory.path(), before.path());
    let start = |directory: &Path, listener| {
        Server::start_on(
            listener,
            directory,
            &primary_settings(),
            EngineOptions::default(),
        )
    };
    let primary = start(primary_directory.path(), bind_again(address).await);
    write(address, "cpu", 3..=3).await;
    wait_until("the replica has the last point", || {
        replica.timestamps("cpu").len() == 3
    })
    .await;
    primary.stop().await;
    // While the count of set-asides can't be stored, nothing is set aside, and no copy is asked for.
    let count = replica_directory
        .path()
        .join(super::diverged::DIVERGED_NAME);
    std::fs::create_dir(&count).unwrap();
    // The primary goes on from its data as it was before its last write, which the replica has.
    let primary = start(before.path(), bind_again(address).await);
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    wait_until("the replica says that it can't store the count", || {
        hub.report()
            .primary
            .and_then(|primary| primary.failure)
            .is_some_and(|failure| failure.contains("only once it can store when it did"))
    })
    .await;
    let replaced = replica_directory
        .path()
        .join(super::aside::REPLACED_DIRECTORY);
    assert!(!replaced.exists() || set_aside_files(replica_directory.path()).is_empty());
    assert!(!hub.wants_copy.load(Ordering::Relaxed));
    std::fs::remove_dir(&count).unwrap();
    hub.copy_held_at.store(1, Ordering::Relaxed);
    wait_until("the replica set its changes aside and gets a copy", || {
        hub.copy_reached.load(Ordering::Relaxed) == 1
    })
    .await;
    let answer = ask(replica.address, &["REPLICA"]).await.remove(0);
    let files = set_aside_files(replica_directory.path());
    assert_eq!(files.len(), 1, "{files:?}");
    assert!(
        answer.contains(&format!("replaced/{}", files[0])),
        "{answer}"
    );
    let diverged = super::diverged::Diverged::read(replica_directory.path())
        .unwrap()
        .unwrap();
    assert_eq!(
        (diverged.set_asides, diverged.file.as_deref()),
        (1, Some(files[0].as_str()))
    );
    hub.copy_held_at.store(0, Ordering::Relaxed);
    wait_until("the copy is ready", || hub.has_copy()).await;
    drop(hub);
    let monitor = Arc::clone(&replica.monitor);
    replica.stop().await;
    let replica = Server::start_again(
        replica_directory.path(),
        &replica_settings(&primary),
        monitor,
    )
    .await;
    assert_eq!(replica.timestamps("cpu"), [1, 2]);
    write(address, "cpu", 4..=4).await;
    wait_until("the replica follows the primary again", || {
        replica.timestamps("cpu") == [1, 2, 4]
    })
    .await;
    // The count outlives the copy, so that the next set-aside waits a day.
    assert_eq!(
        super::diverged::Diverged::read(replica_directory.path()).unwrap(),
        Some(diverged)
    );
    let mut listed = Vec::new();
    let path = replica_directory
        .path()
        .join(super::aside::REPLACED_DIRECTORY)
        .join(&files[0]);
    super::aside::print_changes(&path, &mut listed).unwrap();
    let listed = String::from_utf8(listed).unwrap();
    assert!(
        listed.lines().any(|line| line == "WRITE cpu 3 1.5"),
        "{listed}"
    );
    replica.stop().await;
    primary.stop().await;
}

/// A replica that its primary refuses with DIVERGED has points of a segment which the primary has lost. It sets
/// its own changes aside, and the points that the copy lacks too, before the copy goes in place.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_replica_keeps_the_points_that_its_primary_lost() {
    let primary_directory = data_directory();
    let primary = Server::start_with(
        primary_directory.path(),
        &primary_settings(),
        small_segments(),
    )
    .await;
    let address = primary.address;
    write(address, "cpu", 1..=8).await;
    let replica_directory = data_directory();
    let replica = Server::start_with(
        replica_directory.path(),
        &replica_settings(&primary),
        small_segments(),
    )
    .await;
    wait_until("the replica has every point", || {
        replica.timestamps("cpu").len() == 8
    })
    .await;
    let segments = primary_directory.path().join("segments");
    wait_until(
        "the primary has segments with copies of their indexes",
        || segments_with_index(&segments).len() >= 3,
    )
    .await;
    primary.stop().await;
    let before = data_directory();
    copy_directory(primary_directory.path(), before.path());
    let start = |directory: &Path, listener| {
        Server::start_on(listener, directory, &primary_settings(), small_segments())
    };
    let primary = start(primary_directory.path(), bind_again(address).await);
    write(address, "cpu", 9..=9).await;
    wait_until("the replica has the last point", || {
        replica.timestamps("cpu").len() == 9
    })
    .await;
    primary.stop().await;
    // The primary goes on from its data before its last write, and has lost its oldest segment.
    let lost = segments_with_index(&before.path().join("segments"));
    std::fs::remove_file(&lost[0]).unwrap();
    let primary = start(before.path(), bind_again(address).await);
    let on_primary = primary.timestamps("cpu");
    let only_here: Vec<i64> = (1..=8)
        .filter(|timestamp| !on_primary.contains(timestamp))
        .collect();
    assert!(!only_here.is_empty(), "{on_primary:?}");
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    wait_until("the copy is ready", || hub.has_copy()).await;
    // Its own change, and the points that the copy lacks, each in a file of its own.
    let changes = set_aside_files(replica_directory.path());
    let replaced = replica_directory
        .path()
        .join(super::aside::REPLACED_DIRECTORY);
    let lacked = super::aside::newest_lacked(&replaced).unwrap();
    let listed = |path: &Path| {
        let mut listed = Vec::new();
        super::aside::print_changes(path, &mut listed).unwrap();
        String::from_utf8(listed).unwrap()
    };
    let own = changes
        .iter()
        .filter(|name| !name.starts_with(super::aside::LACKED_PREFIX))
        .map(|name| listed(&replaced.join(name)))
        .collect::<String>();
    assert!(own.lines().any(|line| line == "WRITE cpu 9 1.5"), "{own}");
    let lacked_points = listed(&lacked);
    for timestamp in &only_here {
        let line = format!("WRITE cpu {timestamp} 1.5");
        assert!(
            lacked_points.lines().any(|listed| listed == line),
            "{lacked_points}"
        );
    }
    drop(hub);
    let monitor = Arc::clone(&replica.monitor);
    replica.stop().await;
    let replica = Server::start_again(
        replica_directory.path(),
        &replica_settings(&primary),
        monitor,
    )
    .await;
    assert_eq!(replica.timestamps("cpu"), on_primary);
    write(address, "cpu", 10..=10).await;
    wait_until("the replica follows the primary again", || {
        replica.timestamps("cpu").contains(&10)
    })
    .await;
    replica.stop().await;
    primary.stop().await;
}

/// Addresses that no primary can have, or that would change what `INFO`, `REPLICA`, or the log show.
const NO_ADDRESSES: [&str; 11] = [
    "",
    "primary",
    ":7422",
    "[]:7422",
    "primary:port",
    "primary:70000",
    "pri mary:7422",
    "primary:7422\r\nrole:master",
    "primary=1:7422",
    "\u{1b}[2J:7422",
    "pri\u{2028}mary:7422",
];

/// Names of containers and services, and IPv6 addresses with a zone, can be followed.
#[test]
fn an_address_has_a_host_and_a_port_and_nothing_that_changes_what_is_shown() {
    for address in [
        "127.0.0.1:7422",
        "nova_primary:7422",
        "nova-primary.svc.cluster.local:7422",
        "[::1]:7422",
        "[fe80::1%eth0]:7422",
    ] {
        super::check_address(address).unwrap();
    }
    for address in NO_ADDRESSES {
        let error = super::check_address(address).unwrap_err().to_string();
        assert!(
            !error.contains(|character: char| character.is_control() || character == '\u{2028}'),
            "{error}"
        );
        assert!(
            error.contains("can't be the address of a primary"),
            "{error}"
        );
    }
}

/// `replica_of` counts only until the role is stored, so an address that can't be followed is refused before, and a
/// later start with a right one works without changing a file by hand.
#[tokio::test]
async fn a_replica_of_that_cant_be_followed_stores_nothing() {
    let directory = data_directory();
    for address in NO_ADDRESSES {
        let settings = ReplicationSettings {
            replica_of: Some(address.to_owned()),
            ..ReplicationSettings::default()
        };
        let error = format!("{:#}", prepare(directory.path(), &settings).err().unwrap());
        assert!(error.starts_with("replica_of names the primary"), "{error}");
        let stored: Vec<_> = std::fs::read_dir(directory.path()).unwrap().collect();
        assert!(stored.is_empty(), "{address:?}");
    }
    let (_engine, hub) = idle_replica(directory.path());
    assert_eq!(hub.role(), Role::Replica);
    assert_eq!(hub.primary_address(), "127.0.0.1:9");
}

/// A replica whose file names a primary that no address can be, as one from before the check may, starts as the
/// replica that it is, follows nobody, and says how to go on. It never accepts writes.
#[tokio::test]
async fn a_stored_primary_that_cant_be_followed_leaves_a_replica_that_follows_nobody() {
    let directory = data_directory();
    let settings = ReplicationSettings {
        replica_of: Some("127.0.0.1:9".to_owned()),
        ..ReplicationSettings::default()
    };
    drop(prepare(directory.path(), &settings).unwrap().unwrap());
    let path = directory.path().join(nova_replication::STATE_FILE_NAME);
    let mut state = super::read_state(&path).unwrap().unwrap();
    state.address = "primary:7422\r\nrole:master".to_owned();
    super::save(&path, &state).unwrap();
    let before = std::fs::read(&path).unwrap();

    let (_engine, hub) = idle_replica(directory.path());
    assert_eq!(hub.role(), Role::Replica);
    assert!(hub.follow_options().is_none());
    assert_eq!(hub.primary_address(), "");
    let refusal = hub.refuse_changes().unwrap();
    assert_eq!(refusal.code, "READ_ONLY");
    let report = hub.report();
    let failure = report.primary.as_ref().unwrap().failure.clone().unwrap();
    assert!(failure.contains("REPLICA OF names one"), "{failure}");
    assert!(
        failure.contains("primary:7422\\r\\nrole:master"),
        "{failure}"
    );
    let info = super::report::redis_info(Some(&hub)).unwrap();
    assert!(
        !info.contains("master_host") && !info.contains("role:master"),
        "{info}"
    );
    let shown = super::promote::show(&report);
    assert!(!shown.contains(['\r', '\n']), "{shown}");
    assert!(shown.contains("primary= "), "{shown}");
    // `REPLICA OF` is the way on, and the file stays as it was until then.
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let refused = hub.follow_other("pri mary:7422").await.unwrap_err();
    assert_eq!(refused.code, "INVALID_ARGUMENT");
    assert_eq!(std::fs::read(&path).unwrap(), before);
}
