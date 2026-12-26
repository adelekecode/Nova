//! A server whose clock jumps, as when a person or a time service sets it: forward, it hides points until the clock is
//! right again but deletes none that are recent compared with the newest point; back, it goes on accepting writes,
//! deleting what has expired by its clock, and confirming writes with its lease, which counts on a clock that can't be
//! set. Each test checks what clients see and what is stored.
//!
//! The server's clock is set with libfaketime, which only the process that loads it sees, so that nothing else on the
//! machine changes. Only its wall clock jumps, as a real one does. These tests run where `NOVA_FAULTS` is set, as in
//! the weekly workflow, which installs libfaketime. A removal pass of a real server comes every minute, so they take a
//! few minutes.
#![cfg(unix)]

mod support;

use std::{
    collections::BTreeSet,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use support::ServerProcess;
use tempfile::{TempDir, tempdir};

/// How long a removal pass of a real server can take to come, with some to spare.
const REMOVAL_PATIENCE: Duration = Duration::from_secs(150);
const HOUR_MS: i64 = 60 * 60 * 1000;

/// The library that sets the server's clock, or `None` where these tests don't run.
fn faketime() -> Option<PathBuf> {
    if std::env::var_os("NOVA_FAULTS").is_none() {
        eprintln!(
            "skipped: set NOVA_FAULTS, and install libfaketime, to set the clock of a server"
        );
        return None;
    }
    let candidates = [
        "/usr/lib/x86_64-linux-gnu/faketime/libfaketimeMT.so.1",
        "/usr/lib/aarch64-linux-gnu/faketime/libfaketimeMT.so.1",
        "/usr/lib/faketime/libfaketimeMT.so.1",
        "/usr/local/lib/faketime/libfaketimeMT.so.1",
    ];
    let found = candidates
        .iter()
        .map(PathBuf::from)
        .find(|path| path.exists());
    Some(found.expect("NOVA_FAULTS is set, but libfaketime isn't installed"))
}

/// A server whose clock follows the file `clock` in its directory: `+0` for the right time, or an offset such as
/// `+365d` or `-1d` from it.
struct Server {
    process: ServerProcess,
    address: SocketAddr,
    status: SocketAddr,
    clock: PathBuf,
}

impl Server {
    fn start(library: &Path, directory: &TempDir, settings: &str, arguments: &[&str]) -> Self {
        let clock = directory.path().join("clock");
        if !clock.exists() {
            fs::write(&clock, "+0").unwrap();
        }
        let file = directory.path().join("nova.toml");
        fs::write(&file, settings).unwrap();
        // Read again at every look at the clock, and only the wall clock: a real clock that is set doesn't move the one
        // that measures durations.
        let limits = format!(
            "export LD_PRELOAD='{}' FAKETIME_TIMESTAMP_FILE='{}' FAKETIME_NO_CACHE=1 DONT_FAKE_MONOTONIC=1",
            library.display(),
            clock.display()
        );
        let mut all = vec![
            "--config",
            file.to_str().unwrap(),
            "--status-listen",
            "127.0.0.1:0",
        ];
        all.extend_from_slice(arguments);
        let mut process =
            ServerProcess::spawn_limited(&limits, &directory.path().join("data"), &all);
        let status = process.wait_for_status_address();
        let address = process.wait_until_ready();
        Self {
            process,
            address,
            status,
            clock,
        }
    }

    fn set_clock(&self, offset: &str) {
        fs::write(&self.clock, offset).unwrap();
    }

    fn metric(&self, name: &str) -> u64 {
        let text = get(self.status, "/metrics");
        let line = text
            .lines()
            .find(|line| line.split_whitespace().next() == Some(name))
            .unwrap_or_else(|| panic!("no {name} in the metrics"));
        line.split_whitespace().nth(1).unwrap().parse().unwrap()
    }

    /// Waits until a removal pass has removed `count` expired points in all.
    fn wait_for_expired(&self, count: u64) {
        let started = Instant::now();
        while self.metric("nova_points_expired_total") < count {
            assert!(
                started.elapsed() < REMOVAL_PATIENCE,
                "no removal pass removed {count} expired points"
            );
            thread::sleep(Duration::from_millis(200));
        }
        assert_eq!(self.metric("nova_points_expired_total"), count);
    }

    fn stop(mut self) {
        self.process.kill();
    }
}

/// Expires after an hour, deletes a second after the clock was set, and moves points to small segments, since only
/// points on disk are removed.
const SETTINGS: &str = "retention = \"1h\"\nexpiry_delay_ms = 1000\nmax_segment_points = 2\n";

fn request(address: SocketAddr, command: &str) -> String {
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream.write_all(format!("{command}\n").as_bytes()).unwrap();
    let mut answer = String::new();
    BufReader::new(stream).read_line(&mut answer).unwrap();
    answer.trim_end().to_owned()
}

fn get(address: SocketAddr, path: &str) -> String {
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    response
}

fn write(address: SocketAddr, timestamps: &[i64]) {
    for timestamp in timestamps {
        assert_eq!(
            request(address, &format!("WRITE cpu {timestamp} 1.5")),
            "OK"
        );
    }
}

fn timestamps(address: SocketAddr) -> BTreeSet<i64> {
    let answer = request(address, &format!("RANGE cpu {} {}", i64::MIN, i64::MAX));
    let body = answer
        .strip_prefix("POINTS ")
        .and_then(|rest| rest.split_once(' '))
        .map_or("", |(_, body)| body);
    body.split(';')
        .filter(|point| !point.is_empty())
        .map(|point| point.split_once(' ').unwrap().0.parse().unwrap())
        .collect()
}

/// The right time, by the clock of the tests, which nothing sets.
fn now_ms() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    i64::try_from(since.as_millis()).unwrap()
}

/// A clock a year ahead hides every point while it is wrong, but deletes only what is old compared with the newest
/// point. Once it is right again, every recent point is there, also those written meanwhile, and after a restart.
#[test]
fn a_clock_that_jumps_forward_deletes_no_recent_point() {
    let Some(library) = faketime() else { return };
    let directory = tempdir().unwrap();
    let server = Server::start(&library, &directory, SETTINGS, &[]);
    // Before anything is written, so that every removal pass comes with the wrong clock.
    server.set_clock("+365d");
    let now = now_ms();
    // Expired by any clock, to show when a removal pass has come. They fill a segment, since one that also has points
    // to keep is only written again once half of it has expired.
    let canaries = [now - 3 * HOUR_MS, now - 2 * HOUR_MS];
    let recent = [
        now - 50 * 60_000,
        now - 40 * 60_000,
        now - 30 * 60_000,
        now - 20 * 60_000,
        now - 10 * 60_000,
    ];
    // From a client whose clock is right: accepted, and hidden while the server's clock is wrong.
    write(server.address, &canaries);
    write(server.address, &recent);
    write(server.address, &[now]);
    assert_eq!(timestamps(server.address), BTreeSet::new());
    // The pass that removes the canaries decides about the others too, with the same limit.
    server.wait_for_expired(2);

    server.set_clock("+0");
    let mut kept: BTreeSet<_> = recent.into_iter().collect();
    kept.insert(now);
    assert_eq!(timestamps(server.address), kept);
    server.stop();
    let server = Server::start(&library, &directory, SETTINGS, &[]);
    assert_eq!(timestamps(server.address), kept);
    server.stop();
}

/// A clock a day behind goes on accepting writes, and deleting what has expired by its own clock once the delay after
/// the jump is over. A point that it deleted stays gone when the clock goes further back, while one that it only hid
/// would be visible again.
#[test]
fn a_clock_that_jumps_back_goes_on_writing_and_deleting() {
    let Some(library) = faketime() else { return };
    let directory = tempdir().unwrap();
    let server = Server::start(&library, &directory, SETTINGS, &[]);
    server.set_clock("-1d");
    let now = now_ms();
    // Expired even by a clock that is a day behind, and enough to fill a segment.
    let old = [now - 30 * HOUR_MS, now - 29 * HOUR_MS];
    let recent = [now - 40 * 60_000, now - 30 * 60_000, now - 20 * 60_000];
    let later = [now + 1, now + 2, now + 3];
    write(server.address, &old);
    write(server.address, &recent);
    write(server.address, &later);
    server.wait_for_expired(2);

    // Two days further back, the limit hides nothing that is left.
    server.set_clock("-3d");
    let mut kept: BTreeSet<_> = recent.into_iter().collect();
    kept.extend(later);
    assert_eq!(timestamps(server.address), kept);
    server.set_clock("+0");
    assert_eq!(timestamps(server.address), kept);
    assert_eq!(server.metric("nova_points_expired_total"), 2);
    server.stop();
}

/// The voters of automatic failover, each with a clock of its own.
struct Voters {
    servers: Vec<Server>,
    _directories: Vec<TempDir>,
}

impl Voters {
    /// A primary, a replica, and a witness, with a lease of one second.
    fn start(library: &Path) -> Self {
        let addresses: Vec<SocketAddr> = (0..3)
            .map(|_| {
                TcpListener::bind("127.0.0.1:0")
                    .unwrap()
                    .local_addr()
                    .unwrap()
            })
            .collect();
        let voters = addresses
            .iter()
            .map(|address| format!("\"{address}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let directories: Vec<TempDir> = (0..3).map(|_| tempdir().unwrap()).collect();
        let servers = (0..3)
            .map(|index| {
                let role = match index {
                    0 => "replication = true\n".to_owned(),
                    1 => format!(
                        "replica_of = \"{}\"\nreplica_name = \"replica\"\n",
                        addresses[0]
                    ),
                    _ => "witness = true\n".to_owned(),
                };
                let settings = format!(
                    "{role}failover = \"on\"\nvoters = [{voters}]\nfailover_lease_ms = 1000\n"
                );
                let listen = addresses[index].to_string();
                Server::start(
                    library,
                    &directories[index],
                    &settings,
                    &["--listen", &listen],
                )
            })
            .collect();
        Self {
            servers,
            _directories: directories,
        }
    }

    fn term(&self, index: usize) -> String {
        let answer = request(self.servers[index].address, "REPLICA");
        answer
            .split_whitespace()
            .find_map(|field| field.strip_prefix("failover_term="))
            .unwrap_or("none")
            .to_owned()
    }
}

/// The primary's lease counts on a clock that can't be set, so its clock jumping back and forth changes nothing: it
/// confirms every write, nobody else takes over, and the replica, whose clock jumps too, has every write.
#[test]
fn clocks_that_jump_keep_the_primary_and_its_replica_going() {
    let Some(library) = faketime() else { return };
    let voters = Voters::start(&library);
    let (primary, replica) = (&voters.servers[0], &voters.servers[1]);
    let started = Instant::now();
    while request(primary.address, "WRITE cpu 1 1.5") != "OK" {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the primary confirms no write"
        );
        thread::sleep(Duration::from_millis(100));
    }
    let term = voters.term(0);
    let mut written = vec![1];
    for (step, offset) in ["-1h", "+1h", "-1d", "+0"].iter().enumerate() {
        primary.set_clock(offset);
        replica.set_clock(if step % 2 == 0 { "+2h" } else { "+0" });
        // Three leases long.
        for _ in 0..30 {
            let timestamp = written.last().unwrap() + 1;
            assert_eq!(
                request(primary.address, &format!("WRITE cpu {timestamp} 1.5")),
                "OK",
                "after the clock was set to {offset}"
            );
            written.push(timestamp);
            thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(voters.term(0), term, "after the clock was set to {offset}");
        assert_eq!(voters.term(1), term, "after the clock was set to {offset}");
    }
    let expected: BTreeSet<_> = written.into_iter().collect();
    let started = Instant::now();
    while timestamps(replica.address) != expected {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the replica lacks writes"
        );
        thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(timestamps(primary.address), expected);
    for server in voters.servers {
        server.stop();
    }
}
