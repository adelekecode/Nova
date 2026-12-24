//! Automatic failover with real processes (RFC 0026): a primary that is killed, and one that freezes and comes back.
//! Writes go on in a loop throughout. The old primary then follows the new one by itself, and sets aside the changes
//! that only it had. Every confirmed write must be on the new primary or in a file that the old one set aside, and the
//! old primary must not have confirmed a write that was sent after the new one confirmed its first.
#![cfg(unix)]

mod support;

use std::{
    collections::BTreeSet,
    io::{BufRead, BufReader, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use support::ServerProcess;
use tempfile::{TempDir, tempdir};

/// How long the primary's lease lasts, so that the tests take seconds.
const LEASE_MS: u64 = 1_000;
/// The goal of RFC 0026 for the time from losing the primary until a write is confirmed again.
const GOAL: Duration = Duration::from_secs(7);

/// The address of the voters. Their ports have to be chosen before they start, and are free for a moment then, and
/// again while a stopped server is away. Most other tests bind 127.0.0.1, so IPv6's loopback address is used, which
/// has ports of its own. Without IPv6, it is 127.0.0.1, where another test can take such a port.
fn loopback() -> IpAddr {
    if TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).is_ok() {
        Ipv6Addr::LOCALHOST.into()
    } else {
        Ipv4Addr::LOCALHOST.into()
    }
}

fn free_address(ip: IpAddr) -> SocketAddr {
    TcpListener::bind((ip, 0)).unwrap().local_addr().unwrap()
}

/// The tests here run one after another, so that one can't take a port that the other freed. cargo-nextest runs them
/// apart too, as `.config/nextest.toml` says.
fn one_at_a_time() -> MutexGuard<'static, ()> {
    static RUNNING: Mutex<()> = Mutex::new(());
    RUNNING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A primary, a replica, and a witness, which vote in this order.
struct Cluster {
    addresses: [String; 3],
    directories: [TempDir; 3],
}

impl Cluster {
    fn new() -> Self {
        let ip = loopback();
        Self {
            addresses: [0, 1, 2].map(|_| free_address(ip).to_string()),
            directories: [0, 1, 2].map(|_| tempdir().unwrap()),
        }
    }

    /// Starts the voter at `index`, and returns it once it accepts connections.
    fn start(&self, index: usize) -> (ServerProcess, SocketAddr) {
        let voters = self
            .addresses
            .iter()
            .map(|address| format!("\"{address}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let role = match index {
            0 => "replication = true\n".to_owned(),
            1 => format!(
                "replica_of = \"{}\"\nreplica_name = \"replica\"\n",
                self.addresses[0]
            ),
            _ => "witness = true\n".to_owned(),
        };
        let settings = format!(
            "{role}failover = \"on\"\nvoters = [{voters}]\nfailover_lease_ms = {LEASE_MS}\n"
        );
        let directory = self.directories[index].path();
        let file = directory.join("nova.toml");
        std::fs::write(&file, settings).unwrap();
        let data = directory.join("data");
        let mut server = ServerProcess::spawn_with(
            &data,
            &[
                "--listen",
                &self.addresses[index],
                "--config",
                file.to_str().unwrap(),
            ],
        );
        let address = server.wait_until_ready();
        (server, address)
    }
}

fn request(address: SocketAddr, command: &str) -> Option<String> {
    let mut stream = TcpStream::connect(address).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    stream.write_all(format!("{command}\n").as_bytes()).ok()?;
    let mut answer = String::new();
    BufReader::new(stream).read_line(&mut answer).ok()?;
    Some(answer.trim_end().to_owned())
}

fn timestamps(address: SocketAddr) -> BTreeSet<i64> {
    try_timestamps(address).unwrap()
}

/// Returns the timestamps of `cpu`, unless the server doesn't answer, as while it puts a copy in place.
fn try_timestamps(address: SocketAddr) -> Option<BTreeSet<i64>> {
    let answer = request(address, &format!("RANGE cpu {} {}", i64::MIN, i64::MAX))?;
    let body = answer
        .strip_prefix("POINTS ")
        .and_then(|rest| rest.split_once(' '))
        .map_or("", |(_, body)| body);
    Some(
        body.split(';')
            .filter(|point| !point.is_empty())
            .map(|point| point.split_once(' ').unwrap().0.parse().unwrap())
            .collect(),
    )
}

/// Waits until the old primary at `address` follows the new one by itself, with the new one's data `on_new`, and
/// returns the timestamps of the writes in the files of changes that it set aside, in the data directory `data`.
fn follows_and_set_aside(
    address: SocketAddr,
    on_new: &BTreeSet<i64>,
    data: &std::path::Path,
) -> BTreeSet<i64> {
    wait_until(
        "the old primary follows the new one",
        Duration::from_secs(60),
        || {
            request(address, "REPLICA").is_some_and(|answer| answer.contains("role=replica "))
                && try_timestamps(address).as_ref() == Some(on_new)
        },
    );
    let Ok(files) = std::fs::read_dir(data.join("replaced")) else {
        return BTreeSet::new();
    };
    let mut set_aside = BTreeSet::new();
    for file in files {
        let path = file.unwrap().path();
        if path
            .extension()
            .is_none_or(|extension| extension != "changes")
        {
            continue;
        }
        let listed = std::process::Command::new(env!("CARGO_BIN_EXE_nova-server"))
            .arg("changes")
            .arg(&path)
            .output()
            .unwrap();
        assert!(listed.status.success(), "{listed:?}");
        let text = String::from_utf8(listed.stdout).unwrap();
        set_aside.extend(text.lines().filter_map(|line| {
            let mut words = line.strip_prefix("WRITE cpu ")?.split(' ');
            words.next()?.parse::<i64>().ok()
        }));
    }
    set_aside
}

/// A write that a server confirmed: its timestamp, when it was sent, and when the answer came.
#[derive(Clone, Copy, Debug)]
struct Confirmed {
    timestamp: i64,
    sent: Instant,
    answered: Instant,
}

/// Writes to one server in a loop, each write on one connection that it keeps while it can.
struct Writer {
    confirmed: Arc<Mutex<Vec<Confirmed>>>,
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl Writer {
    fn start(address: SocketAddr, first: i64) -> Self {
        let confirmed = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (list, stopping) = (Arc::clone(&confirmed), Arc::clone(&stop));
        let thread = thread::spawn(move || {
            let mut timestamp = first;
            let mut connection: Option<(TcpStream, BufReader<TcpStream>)> = None;
            while !stopping.load(SeqCst) {
                if connection.is_none() {
                    connection = TcpStream::connect(address).ok().map(|stream| {
                        stream
                            .set_read_timeout(Some(Duration::from_secs(1)))
                            .unwrap();
                        let reader = BufReader::new(stream.try_clone().unwrap());
                        (stream, reader)
                    });
                }
                let Some((stream, reader)) = &mut connection else {
                    thread::sleep(Duration::from_millis(20));
                    continue;
                };
                let sent = Instant::now();
                let mut answer = String::new();
                let answered = stream
                    .write_all(format!("WRITE cpu {timestamp} 1.5\n").as_bytes())
                    .is_ok()
                    && reader.read_line(&mut answer).is_ok_and(|read| read > 0);
                if !answered {
                    // A write that got no answer may still be confirmed later, so its timestamp isn't used again.
                    connection = None;
                } else if answer.trim_end() == "OK" {
                    list.lock().unwrap().push(Confirmed {
                        timestamp,
                        sent,
                        answered: Instant::now(),
                    });
                } else {
                    thread::sleep(Duration::from_millis(20));
                }
                timestamp += 1;
            }
        });
        Self {
            confirmed,
            stop,
            thread,
        }
    }

    fn confirmed(&self) -> Vec<Confirmed> {
        self.confirmed.lock().unwrap().clone()
    }

    fn first_confirmed(&self) -> Option<Confirmed> {
        self.confirmed.lock().unwrap().first().copied()
    }

    fn stop(self) -> Vec<Confirmed> {
        self.stop.store(true, SeqCst);
        self.thread.join().unwrap();
        Arc::try_unwrap(self.confirmed)
            .unwrap()
            .into_inner()
            .unwrap()
    }
}

fn wait_until(what: &str, limit: Duration, mut is_done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !is_done() {
        assert!(started.elapsed() < limit, "waited for: {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

/// Checks that every confirmed write is on the new primary, or else in the old one's data, and says how many are only
/// there.
fn check_nothing_confirmed_is_lost(
    old: &[Confirmed],
    new: &[Confirmed],
    on_new: &BTreeSet<i64>,
    on_old: &BTreeSet<i64>,
) -> usize {
    for write in new {
        assert!(
            on_new.contains(&write.timestamp),
            "the new primary lost {write:?}"
        );
    }
    let mut only_old = 0;
    for write in old {
        if !on_new.contains(&write.timestamp) {
            assert!(on_old.contains(&write.timestamp), "both lost {write:?}");
            only_old += 1;
        }
    }
    only_old
}

#[test]
fn confirmed_writes_survive_when_the_primary_is_killed() {
    let _alone = one_at_a_time();
    let cluster = Cluster::new();
    let (mut primary, primary_address) = cluster.start(0);
    let (_replica, replica_address) = cluster.start(1);
    let (_witness, _) = cluster.start(2);
    let to_primary = Writer::start(primary_address, 1_000_000);
    let to_replica = Writer::start(replica_address, 2_000_000);
    wait_until(
        "the primary confirms writes",
        Duration::from_secs(10),
        || to_primary.confirmed().len() > 20,
    );
    wait_until("the replica follows", Duration::from_secs(10), || {
        !timestamps(replica_address).is_empty()
    });
    thread::sleep(Duration::from_millis(500));

    primary.kill();
    let killed = Instant::now();
    wait_until(
        "the replica confirms a write",
        Duration::from_secs(20),
        || to_replica.first_confirmed().is_some(),
    );
    let taken_over = to_replica.first_confirmed().unwrap().answered - killed;
    eprintln!("the first write after the primary was killed was confirmed after {taken_over:?}");
    assert!(taken_over < GOAL, "{taken_over:?}");
    thread::sleep(Duration::from_millis(500));
    let old = to_primary.stop();
    let new = to_replica.stop();

    let on_new = timestamps(replica_address);
    // The old primary comes back as replaced, with what it had, and follows the new one by itself. What only it had is
    // in the file that it set aside then.
    let (_old, old_address) = cluster.start(0);
    let set_aside = follows_and_set_aside(
        old_address,
        &on_new,
        &cluster.directories[0].path().join("data"),
    );
    let only_old = check_nothing_confirmed_is_lost(&old, &new, &on_new, &set_aside);
    eprintln!(
        "{} writes confirmed by the old primary, {only_old} of them only in the file that it set aside",
        old.len()
    );
    // A replica gets only what the primary synchronized, so this is about one synchronization at most.
    if let Some(oldest) = old
        .iter()
        .filter(|write| !on_new.contains(&write.timestamp))
        .map(|write| write.answered)
        .min()
    {
        eprintln!(
            "the oldest of them was confirmed {:?} before the kill",
            killed.saturating_duration_since(oldest)
        );
    }
}

#[test]
fn a_frozen_primary_confirms_nothing_once_a_replica_took_over() {
    let _alone = one_at_a_time();
    let cluster = Cluster::new();
    let (primary, primary_address) = cluster.start(0);
    let (_replica, replica_address) = cluster.start(1);
    let (_witness, _) = cluster.start(2);
    let to_primary = Writer::start(primary_address, 1_000_000);
    let to_replica = Writer::start(replica_address, 2_000_000);
    wait_until(
        "the primary confirms writes",
        Duration::from_secs(10),
        || to_primary.confirmed().len() > 20,
    );
    wait_until("the replica follows", Duration::from_secs(10), || {
        !timestamps(replica_address).is_empty()
    });

    // As if cut off: it neither sends nor answers, and doesn't know that time passes.
    primary.signal("-STOP");
    let frozen = Instant::now();
    wait_until(
        "the replica confirms a write",
        Duration::from_secs(20),
        || to_replica.first_confirmed().is_some(),
    );
    let taken_over = to_replica.first_confirmed().unwrap();
    eprintln!(
        "a frozen primary was replaced after {:?}",
        taken_over.answered - frozen
    );
    assert!(taken_over.answered - frozen < GOAL);
    thread::sleep(Duration::from_secs(1));
    primary.signal("-CONT");
    // It wakes with writes that waited, and goes on getting more.
    thread::sleep(Duration::from_secs(2));
    let old = to_primary.stop();
    let new = to_replica.stop();

    let split = old
        .iter()
        .filter(|write| write.sent > taken_over.answered)
        .collect::<Vec<_>>();
    assert!(
        split.is_empty(),
        "the old primary confirmed writes sent after the new one confirmed its first: {split:?}"
    );
    let on_new = timestamps(replica_address);
    let set_aside = follows_and_set_aside(
        primary_address,
        &on_new,
        &cluster.directories[0].path().join("data"),
    );
    let only_old = check_nothing_confirmed_is_lost(&old, &new, &on_new, &set_aside);
    eprintln!(
        "{} writes confirmed by the old primary, {only_old} of them only in the file that it set aside",
        old.len()
    );
    let answer = request(primary_address, "WRITE cpu 1 1.5").unwrap();
    assert!(answer.starts_with("ERR READ_ONLY "), "{answer}");
}
