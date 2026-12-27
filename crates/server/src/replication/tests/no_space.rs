//! The start of replication on a disk without space: each synchronization of a start that has something to write fails
//! as on a full disk, one after the other, once or from then on until the start has gone on or refused. A start has to
//! go on with its data, or refuse for one of a few reasons, and after that everything goes on without another start.
//!
//! The start here is what the server does for replication: it reads and writes `REPLICATION`, puts a copy from the
//! primary in place, opens the engine, and starts the hub. A start that fails because the disk is full is done again
//! from the beginning once there is room, as the server does. The rest of the server's start is the test of the real
//! program on a full disk, and so is a disk that refuses to create or write a file, see [`nova_wal::no_space`].

use std::{
    fmt::Write as _,
    fs,
    net::SocketAddr,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicI64, Ordering},
    },
};

use nova_engine::{Engine, EngineOptions};
use nova_types::{Point, SeriesKey};
use nova_wal::no_space::{Fault, NoSpace};
use tempfile::TempDir;
use tokio::{net::TcpListener, sync::oneshot, time::sleep};

use super::{
    Server, data_directory, primary_settings, replica_settings, voter_settings_in, wait_until,
    write,
};
use crate::{
    Access, Monitor, ServerLimits, Users,
    replication::{FailoverMode, Hub, ReplicationSettings, prepare, set_engine_options},
    serve_replicated,
};

/// The timestamp of the next point that a check writes. A primary that runs through a test keeps all of them, so each is
/// newer than the one before.
static NEXT_WRITE: AtomicI64 = AtomicI64::new(1_000);

fn key(name: &str) -> SeriesKey {
    name.parse().unwrap()
}

/// Does what the server does for replication when it starts, and serves. Returns why it refused, if it did.
///
/// The server writes its own files, such as `REPLICATION` and `COPIED`, with [`std::fs::File::sync_all`], which the
/// watch doesn't see, so those can't fail here. What they changed counts as durable before the engine opens, as it is
/// by then.
async fn start(
    directory: &Path,
    settings: &ReplicationSettings,
    no_space: &NoSpace,
) -> Result<(Server, Arc<Mutex<Option<String>>>), String> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let prepared = prepare(directory, settings).map_err(|error| format!("{error:#}"))?;
    no_space.take_as_durable();
    let mut options = EngineOptions::default();
    set_engine_options(prepared.as_ref(), directory, settings, &mut options)
        .map_err(|error| format!("{error:#}"))?;
    let engine =
        Engine::open_with_options(directory, options).map_err(|error| error.to_string())?;
    let engine = Arc::new(engine);
    let hub = prepared.map(|prepared| Hub::start(prepared, &engine));
    let address = listener.local_addr().unwrap();
    let monitor = Arc::new(Monitor::default());
    let access = Access::new(&Users::new(None)).unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    // How serving ended, if it failed.
    let ended = Arc::new(Mutex::new(None));
    let task = tokio::spawn({
        let engine = Arc::clone(&engine);
        let hub = hub.clone();
        let monitor = Arc::clone(&monitor);
        let ended = Arc::clone(&ended);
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
            if let Err(error) = served.await {
                *ended.lock().unwrap() = Some(format!("{error:#}"));
            }
        }
    });
    let server = Server {
        address,
        engine,
        hub,
        monitor,
        stop,
        task,
    };
    Ok((server, ended))
}

fn copy_all(from: &Path, to: &Path) {
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            fs::create_dir(&target).unwrap();
            copy_all(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// What a start has to find, and how it goes on.
struct Template {
    directory: TempDir,
    settings: ReplicationSettings,
    /// The primary that a replica follows, which runs through the whole test, and its directory.
    primary: Option<Server>,
    _primary_directory: Option<TempDir>,
}

impl Template {
    /// A primary with points in segments and in the log, from an earlier start.
    async fn primary(settings: ReplicationSettings) -> Self {
        let directory = data_directory();
        let server = Server::start(directory.path(), &settings).await;
        write(server.address, "cpu", 1..=6).await;
        server.engine.move_logs_to_segments().unwrap();
        write(server.address, "cpu", 7..=8).await;
        server.stop().await;
        Self {
            directory,
            settings,
            primary: None,
            _primary_directory: None,
        }
    }

    /// A replica with points of its own, from following its primary, and a complete copy of the primary that it puts
    /// in place at its next start.
    async fn replica_with_copy() -> Self {
        let primary_directory = data_directory();
        let primary = Server::start(primary_directory.path(), &primary_settings()).await;
        write(primary.address, "cpu", 1..=6).await;
        let directory = data_directory();
        let settings = replica_settings(&primary);
        let replica = Server::start(directory.path(), &settings).await;
        wait_until("the replica follows", || {
            replica.timestamps("cpu").len() == 6
        })
        .await;
        let hub = Arc::clone(replica.hub.as_ref().unwrap());
        hub.store_fails
            .store(1, std::sync::atomic::Ordering::Relaxed);
        write(primary.address, "cpu", 7..=8).await;
        wait_until("the replica received a copy", || hub.has_copy()).await;
        drop(hub);
        replica.stop().await;
        Self {
            directory,
            settings,
            primary: Some(primary),
            _primary_directory: Some(primary_directory),
        }
    }

    fn expected(&self) -> Vec<i64> {
        match &self.primary {
            Some(primary) => primary.timestamps("cpu"),
            None => (1..=8).collect(),
        }
    }
}

/// What became of a start on a disk without space.
enum Outcome {
    Fine,
    Refused(String),
    Wrong(String),
    /// A replica has a new copy, and waits to be started again for it.
    Restart,
}

/// Starts in a copy of the template on a disk that has no space as `fault` says. Returns the outcome, what failed
/// first, and how many synchronizations needed space before the start was over.
async fn start_once(template: &Template, fault: Fault) -> (Outcome, Option<String>, usize) {
    let directory = data_directory();
    copy_all(template.directory.path(), directory.path());
    let (no_space, watch) = NoSpace::watch(directory.path(), fault);
    let mut started = start(directory.path(), &template.settings, &no_space).await;
    // A full disk stays full until the start has gone on or waits for room. Then there is room again, and what the
    // server does from then on isn't counted.
    let count = no_space.count();
    no_space.stop();
    // The server waits while the disk has no room, and starts again from the beginning once it has, as `main` does.
    let mut waited = None;
    if let Err(error) = &started
        && error.contains("no storage space")
    {
        waited = Some(error.clone());
        started = start(directory.path(), &template.settings, &no_space).await;
    }
    let outcome = match started {
        Err(error) => match waited {
            Some(first) => Outcome::Refused(format!("{error}, after waiting for room on: {first}")),
            None => Outcome::Refused(error),
        },
        Ok((server, ended)) => go_on(template, directory.path(), &no_space, server, ended).await,
    };
    drop(watch);
    (outcome, all_failures(&no_space), count)
}

/// Checks a server that started, and starts it again as `main` does once a replica has a new copy. Then stops it, and
/// looks at what the next start finds.
async fn go_on(
    template: &Template,
    directory: &Path,
    no_space: &NoSpace,
    mut server: Server,
    mut ended: Arc<Mutex<Option<String>>>,
) -> Outcome {
    let mut restarts = 0;
    let (outcome, timestamp) = loop {
        let timestamp = NEXT_WRITE.fetch_add(1, Ordering::Relaxed);
        match check(template, &server, timestamp).await {
            Outcome::Restart if restarts < 3 => {
                restarts += 1;
                server.stop().await;
                if let Some(error) = ended.lock().unwrap().take() {
                    return Outcome::Wrong(format!(
                        "the replica failed when it stopped for its new copy: {error}"
                    ));
                }
                match start(directory, &template.settings, no_space).await {
                    Ok((next, next_ended)) => (server, ended) = (next, next_ended),
                    Err(error) => {
                        return Outcome::Refused(format!("the start for a new copy: {error}"));
                    }
                }
            }
            Outcome::Restart => {
                let text = "the replica got a new copy again and again";
                break (Outcome::Wrong(text.to_owned()), timestamp);
            }
            outcome => break (outcome, timestamp),
        }
    };
    server.stop().await;
    let stopped = ended.lock().unwrap().take();
    if !matches!(outcome, Outcome::Fine) {
        return outcome;
    }
    // Every point that was confirmed is there after the next start.
    let mut expected = template.expected();
    if template.primary.is_none() {
        expected.push(timestamp);
    }
    let stop_note = stopped
        .as_ref()
        .map(|error| format!(", after the stop failed with: {error}"))
        .unwrap_or_default();
    let found = match start(directory, &template.settings, no_space).await {
        Ok((server, _)) => {
            let found = server.timestamps("cpu");
            server.stop().await;
            found
        }
        Err(error) => return Outcome::Wrong(format!("the next start refused: {error}{stop_note}")),
    };
    let missing: Vec<_> = expected
        .iter()
        .filter(|point| !found.contains(point))
        .collect();
    if !missing.is_empty() {
        return Outcome::Wrong(format!(
            "after the next start, {missing:?} are missing{stop_note}"
        ));
    }
    if let Some(error) = stopped {
        return Outcome::Wrong(format!(
            "the stop failed although the disk had room again, and the next start found every point: {error}"
        ));
    }
    // A replica sets its own changes aside once, however often it tries.
    let replaced = directory.join(crate::replication::aside::REPLACED_DIRECTORY);
    let set_aside = fs::read_dir(&replaced).map_or(0, Iterator::count);
    if set_aside > 1 {
        return Outcome::Wrong(format!(
            "{set_aside} files are set aside in {}",
            replaced.display()
        ));
    }
    Outcome::Fine
}

/// Waits up to 20 s for something, and says whether it came.
async fn comes(mut is_done: impl FnMut() -> bool) -> bool {
    for _ in 0..2_000 {
        if is_done() {
            return true;
        }
        sleep(std::time::Duration::from_millis(10)).await;
    }
    false
}

/// Checks that a server went on with its data, or a replica with its primary's, and takes new points.
async fn check(template: &Template, server: &Server, timestamp: i64) -> Outcome {
    // What replication says about itself, for a replica that doesn't go on.
    let report = || {
        let report = server.hub.as_ref().map(|hub| hub.report());
        format!("{report:?}")
    };
    let has_copy = || server.hub.as_ref().is_some_and(|hub| hub.has_copy());
    let expected = template.expected();
    if !comes(|| server.timestamps("cpu") == expected || has_copy()).await {
        return Outcome::Wrong(format!(
            "the points after 20 s are {:?}, not {expected:?}; {}",
            server.timestamps("cpu"),
            report()
        ));
    }
    if has_copy() {
        return Outcome::Restart;
    }
    let Some(primary) = &template.primary else {
        let point = Point::new(timestamp, 1.0);
        if !comes(|| server.engine.write(key("cpu"), &point).is_ok()).await {
            return Outcome::Wrong("writes are still refused after 20 s".to_owned());
        }
        return Outcome::Fine;
    };
    // What the primary takes reaches the replica.
    write(primary.address, "cpu", timestamp..=timestamp).await;
    if !comes(|| server.timestamps("cpu").last() == Some(&timestamp) || has_copy()).await {
        return Outcome::Wrong(format!(
            "the replica doesn't get new points: it has {:?}; {}",
            server.timestamps("cpu"),
            report()
        ));
    }
    if has_copy() {
        return Outcome::Restart;
    }
    Outcome::Fine
}

/// Starts with each synchronization failing as `fault` says, and returns what went wrong, one line each.
async fn failures(name: &str, template: &Template, fault: fn(usize) -> Fault) -> Vec<String> {
    let (outcome, _, mut count) = start_once(template, Fault::Never).await;
    assert!(
        matches!(outcome, Outcome::Fine),
        "{name}: a start without failures"
    );
    let kind = format!("{:?}", fault(0)).replace("(0)", "");
    let mut found = Vec::new();
    let mut number = 0;
    // To look at one case alone, with the server's log: NOVA_NO_SPACE_ONLY=3 NOVA_TEST_LOG=info.
    let only = std::env::var("NOVA_NO_SPACE_ONLY")
        .ok()
        .and_then(|number| number.parse::<usize>().ok());
    if std::env::var_os("NOVA_TEST_LOG").is_some() {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_env("NOVA_TEST_LOG"))
            .with_test_writer()
            .try_init();
    }
    // A start can make more durable after a failure, or less.
    while number < count {
        if only.is_some_and(|only| only != number) {
            number += 1;
            continue;
        }
        let (outcome, failed, seen) = start_once(template, fault(number)).await;
        count = count.max(seen);
        let failed = failed.unwrap_or_else(|| format!("nothing (only {seen} this time)"));
        match outcome {
            Outcome::Fine => {}
            Outcome::Refused(error) => {
                found.push(format!(
                    "{name} {kind} #{number}: refused: {error}; failed: {failed}"
                ));
            }
            Outcome::Wrong(error) => {
                found.push(format!(
                    "{name} {kind} #{number}: {error}; failed: {failed}"
                ));
            }
            Outcome::Restart => unreachable!("a restart is done in go_on"),
        }
        number += 1;
    }
    let mut text = format!(
        "{name} {kind}: {count} synchronizations, {} went wrong",
        found.len()
    );
    for line in &found {
        let _ = write!(text, "\n  {line}");
    }
    println!("{text}");
    found
}

/// Returns an address that nothing listens on now.
fn free_address() -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
}

/// The first start with replication on data without it writes `REPLICATION` and the first log with positions. A start
/// that fails because the disk is full is done again once there is room, as the server does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_first_start_with_replication_waits_for_room() {
    let mut template = Template::primary(ReplicationSettings::default()).await;
    template.settings = primary_settings();
    let mut found = failures("first", &template, Fault::Once).await;
    found.extend(failures("first", &template, Fault::From).await);
    assert!(found.is_empty(), "{found:#?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_starts_without_space_for_a_file() {
    let template = Template::primary(primary_settings()).await;
    let mut found = failures("primary", &template, Fault::Once).await;
    found.extend(failures("primary", &template, Fault::From).await);
    assert!(found.is_empty(), "{found:#?}");
}

/// The voter only watches, so that a primary whose other voters are never there goes on taking writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_with_failover_starts_without_space_for_a_file() {
    let own = free_address();
    let voters = [own, free_address(), free_address()];
    let settings = voter_settings_in(FailoverMode::Observe, primary_settings(), &voters, own);
    let template = Template::primary(settings).await;
    let mut found = failures("voting primary", &template, Fault::Once).await;
    found.extend(failures("voting primary", &template, Fault::From).await);
    assert!(found.is_empty(), "{found:#?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_with_a_copy_starts_without_space_for_a_file() {
    let mut template = Template::replica_with_copy().await;
    let mut found = failures("replica", &template, Fault::Once).await;
    found.extend(failures("replica", &template, Fault::From).await);
    if let Some(primary) = template.primary.take() {
        primary.stop().await;
    }
    assert!(found.is_empty(), "{found:#?}");
}

/// Returns every synchronization that failed, in order, or nothing if none did. The first is often of the background
/// thread, and what refused comes later, while the disk stays full.
fn all_failures(no_space: &NoSpace) -> Option<String> {
    let failures = no_space.failures();
    (!failures.is_empty()).then(|| failures.join("; then "))
}
