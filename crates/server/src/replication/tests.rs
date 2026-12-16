//! Primaries and replicas in one process, connected over TCP.

use std::{
    net::SocketAddr,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use nova_engine::{Engine, EngineOptions};
use nova_replication::Role;
use nova_types::SeriesKey;
use tempfile::{TempDir, tempdir};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::JoinHandle,
    time::sleep,
};

use super::{Hub, ReplicationSettings, prepare};
use crate::{Access, Monitor, ServerLimits, Users, serve_replicated};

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
        let prepared = prepare(directory, settings).unwrap();
        let options = EngineOptions {
            replication: prepared.as_ref().and_then(super::Prepared::engine_options),
            ..options
        };
        let engine = Arc::new(Engine::open_with_options(directory, options).unwrap());
        let hub = prepared.map(|prepared| Hub::start(prepared, &engine));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let access = Access::new(&Users::new(None)).unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let monitor = Arc::new(Monitor::default());
        let task = tokio::spawn({
            let engine = Arc::clone(&engine);
            let hub = hub.clone();
            let monitor = Arc::clone(&monitor);
            async move {
                let shutdown = async {
                    let _ = stopped.await;
                    Ok(())
                };
                let limits = ServerLimits::default();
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
    let answers = ask(primary.address, &["REPLICATE 2 3"]).await;
    assert!(
        answers[0].starts_with("ERR REPLICATION_VERSION "),
        "{}",
        answers[0]
    );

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
    replica.stop().await;
    assert!(
        replica_directory
            .path()
            .join(super::copy::INCOMING_NAME)
            .exists()
    );

    // At its next start, the copy takes the place of its data, and it follows from where the copy ends.
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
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
    wait_until(
        "the replica has the points of the copy and after it",
        || replica.timestamps("cpu") == [1, 2, 3, 4, 5, 6, 7],
    )
    .await;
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
    let copies = primary_directory
        .path()
        .join(nova_engine::COPIES_DIRECTORY_NAME);
    wait_until("the primary deleted the copy", || {
        let names = std::fs::read_dir(&copies)
            .unwrap()
            .map(|entry| entry.unwrap().file_name());
        !names
            .into_iter()
            .any(|name| name.to_string_lossy().starts_with("copy-"))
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
