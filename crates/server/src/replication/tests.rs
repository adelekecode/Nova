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
use crate::{Access, ServerLimits, Users, serve_replicated};

struct Server {
    address: SocketAddr,
    engine: Arc<Engine>,
    hub: Option<Arc<Hub>>,
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl Server {
    async fn start(directory: &Path, settings: &ReplicationSettings) -> Self {
        let prepared = prepare(directory, settings).unwrap();
        let options = EngineOptions {
            replication: prepared.as_ref().and_then(super::Prepared::engine_options),
            ..EngineOptions::default()
        };
        let engine = Arc::new(Engine::open_with_options(directory, options).unwrap());
        let hub = prepared.map(|prepared| Hub::start(prepared, &engine));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let access = Access::new(&Users::new(None)).unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn({
            let engine = Arc::clone(&engine);
            let hub = hub.clone();
            async move {
                let shutdown = async {
                    let _ = stopped.await;
                    Ok(())
                };
                let limits = ServerLimits::default();
                let monitor = Arc::default();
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
            stop,
            task,
        }
    }

    async fn stop(self) {
        let _ = self.stop.send(());
        self.task.await.unwrap();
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
