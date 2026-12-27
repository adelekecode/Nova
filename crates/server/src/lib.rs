//! TCP server runtime for Nova.

mod admin;
mod backups;
mod basic;
mod changes;
mod commands;
mod concurrency;
mod config;
mod connection;
mod features;
mod given_up;
pub mod heaps;
mod hosts;
#[cfg(feature = "http")]
mod http;
#[cfg(not(feature = "http"))]
#[path = "without_http.rs"]
mod http;
mod incoming;
mod logins;
mod monitor;
mod open_files;
mod password;
mod pressure;
mod problems;
mod queries;
mod redis;
mod reload;
mod replication;
mod rollups;
mod slots;
mod status;
#[cfg(test)]
mod testing;
mod timeseries;
#[cfg(feature = "tls")]
mod tls;
#[cfg(not(feature = "tls"))]
#[path = "without_tls.rs"]
mod tls;
mod users;
mod waiting;
mod writer;

use std::{future::Future, io::IsTerminal, net::SocketAddr, path::Path, sync::Arc, time::Duration};

pub use admin::{AuditSettings, check_audit_file, record_offline};
use anyhow::Context;
pub use backups::check_backup_directory;
use changes::Changes;
pub use concurrency::{ConcurrentQueries, start_runtime};
pub use config::{OFF, ServerConfig, add_options, load_config};
use connection::Unsent;
use incoming::Incoming;
pub use logins::Access;
use logins::Logins;
pub use monitor::Monitor;
use monitor::{ClientLimits, ShownAddresses};
use nova_engine::Engine;
use nova_query::Limits;
pub use password::{PASSWORD_VARIABLE, Password, check_exposure, is_reachable, read_password};
pub use queries::IncompleteAnswers;
use queries::Queries;
pub use reload::Files;
pub use replication::{
    FailoverMode, FailoverSettings, Hub, Prepared, ReplicationSettings, Voters,
    aside::print_changes, prepare as prepare_replication, primary_of, set_engine_options,
};
use slots::{Slot, Slots};
pub use status::{StatusAddress, serve_status};
pub use tls::Certificate;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream},
    sync::watch,
    task::{self, JoinSet},
    time::{sleep, timeout},
};
use tracing::{info, warn};
pub use users::{Right, Users, describe_user};
use writer::WriteQueue;

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Short git commit hash captured by `build.rs`, or `"unknown"` outside a git checkout.
const GIT_SHA: &str = env!("NOVA_BUILD_GIT_SHA");
/// `rustc` version used to compile this binary, captured by `build.rs`.
const RUSTC_VERSION: &str = env!("NOVA_BUILD_RUSTC_VERSION");
/// `"debug"` or `"release"`, based on the active Cargo profile.
const PROFILE: &str = if cfg!(debug_assertions) {
    "debug"
} else {
    "release"
};

/// How long a client has to log in, and before that to agree on how to encrypt the connection. Waiting because of
/// wrong passwords doesn't count.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(10);
/// The first byte of every encrypted connection. No request of any other protocol here starts with it.
const TLS_FIRST_BYTE: u8 = 0x16;

/// How long to wait after failing to accept a connection.
const ACCEPT_RETRY: Duration = Duration::from_millis(500);

/// Shared engine handle used by the server's connection tasks.
pub type SharedEngine = Arc<Engine>;

/// Maximum accepted request line length, in bytes.
pub const MAX_REQUEST_BYTES: usize = 256 * 1024;
/// Maximum number of concurrently active TCP connections. Redis allows as many clients by default.
pub const MAX_CONNECTIONS: usize = 10_000;
/// Default for [`ServerLimits::max_waiting_bytes`].
pub const MAX_WAITING_BYTES: usize = 128 * 1024 * 1024;
/// How long a client can be idle before its connection can be closed to make room for another, in
/// milliseconds.
pub const CLIENT_IDLE_TIMEOUT_MS: u64 = 60_000;
/// Maximum time shutdown waits for active connections to finish, in milliseconds.
pub const SHUTDOWN_GRACE_MS: u64 = 5_000;

/// Runtime limits for the TCP server.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ServerLimits {
    /// Maximum number of concurrently active TCP connections. Nova allows fewer if the system doesn't let it open a
    /// file for each of them.
    pub max_connections: usize,
    /// Maximum accepted request line length, in bytes.
    pub max_request_bytes: usize,
    /// How long a connection can wait for its next request before it has to make room if there are too
    /// many, and maximum time for which a client can accept no bytes of an answer.
    pub client_idle_timeout: Duration,
    /// Maximum time shutdown waits for active connections before closing them.
    pub shutdown_grace: Duration,
    /// Maximum number of queries that run at the same time, which is at least one. Others wait for
    /// up to the time limit of a query. If it isn't set, [`ServerLimits::concurrent_queries`] chooses it.
    pub max_concurrent_queries: Option<usize>,
    /// What a single query may use.
    pub query: Limits,
    /// What a query answers if points that it needs can't be read.
    pub incomplete_answers: IncompleteAnswers,
    /// How much memory answers that wait for clients may take together, without the first 64 KiB of each. Requests
    /// over HTTP may take as much again, for their bodies, their points, and the series that they named. Nova lowers
    /// it on machines with little memory.
    pub max_waiting_bytes: usize,
}

impl Default for ServerLimits {
    fn default() -> Self {
        Self {
            max_connections: MAX_CONNECTIONS,
            max_request_bytes: MAX_REQUEST_BYTES,
            client_idle_timeout: Duration::from_millis(CLIENT_IDLE_TIMEOUT_MS),
            shutdown_grace: Duration::from_millis(SHUTDOWN_GRACE_MS),
            max_concurrent_queries: None,
            query: Limits::default(),
            incomplete_answers: IncompleteAnswers::default(),
            max_waiting_bytes: MAX_WAITING_BYTES,
        }
    }
}

/// Prints a Redis-style startup banner to the terminal.
///
/// Padding is applied to the plain text first and only then wrapped in ANSI color codes, since
/// escape sequences count toward a naive `{:<width}` fill and would otherwise throw off column
/// alignment whenever color is enabled.
pub fn print_banner(listen: &str, data_dir: &Path) {
    let color = std::io::stdout().is_terminal();
    let colorize = |code: &str, text: &str| -> String {
        if color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_owned()
        }
    };

    let art_lines: [&str; 9] = [
        "",
        "",
        r"        \   |   /",
        r"          \ | /",
        r"  ---------(*)---------",
        r"          / | \",
        r"        /   |   \",
        "",
        "",
    ];
    let info_lines = [
        format!("Nova {VERSION}"),
        "A Redis-inspired time-series database".to_owned(),
        String::new(),
        format!("Address    {listen}"),
        format!("PID        {}", std::process::id()),
        format!("Data dir   {}", data_dir.display()),
        format!("Build      {GIT_SHA} ({PROFILE})"),
        "Mode       standalone".to_owned(),
        String::new(),
    ];

    println!();
    for (index, (left, right)) in art_lines.iter().zip(info_lines.iter()).enumerate() {
        let padded_left = format!("{left:<34}");
        let styled_left = colorize("36", &padded_left);
        let styled_right = if index == 0 {
            colorize("1", right)
        } else {
            right.clone()
        };
        println!("{styled_left}{styled_right}");
    }
    println!("Ready to accept connections");
    println!();
}

/// Accepts TCP connections until the supplied shutdown future resolves.
///
/// # Errors
///
/// Returns an error if the shutdown future reports one, or if the engine cannot be flushed.
pub async fn serve_until_shutdown(
    listener: TcpListener,
    engine: SharedEngine,
    shutdown: impl Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<()> {
    serve_with_limits_until_shutdown(listener, engine, ServerLimits::default(), shutdown).await
}

/// Accepts TCP connections with explicit runtime limits until the supplied shutdown future
/// resolves.
///
/// Connections still active after [`ServerLimits::shutdown_grace`] are closed, so a client that
/// stops reading cannot block shutdown.
///
/// # Errors
///
/// Returns an error if the shutdown future reports one, or if the engine cannot be flushed.
pub async fn serve_with_limits_until_shutdown(
    listener: TcpListener,
    engine: SharedEngine,
    limits: ServerLimits,
    shutdown: impl Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<()> {
    serve_monitored(listener, engine, limits, None, Arc::default(), shutdown).await
}

/// Where to accept connections. At least one of the first two is needed.
#[derive(Debug, Default)]
pub struct Addresses {
    /// For connections that aren't encrypted.
    pub plain: Option<TcpListener>,
    /// For those that are, with Nova's own protocol and that of Redis.
    pub encrypted: Option<(TcpListener, Certificate)>,
    /// For HTTP.
    pub http: Option<HttpAddress>,
}

impl From<TcpListener> for Addresses {
    fn from(listener: TcpListener) -> Self {
        Self {
            plain: Some(listener),
            ..Self::default()
        }
    }
}

/// Where to accept requests over HTTP.
#[derive(Debug)]
pub struct HttpAddress {
    /// The address. It must not be that for the other protocols.
    pub listener: TcpListener,
    /// Set if connections to it have to be encrypted.
    pub certificate: Option<Certificate>,
    /// Most bytes of a request that writes points.
    pub max_body_bytes: usize,
    /// Whether requests can be meant for a host with any name although there is no password. A web page could then use
    /// a name of its own for this machine, and make the browsers of its visitors read all data.
    pub allow_any_host: bool,
}

/// Does the same as [`serve_with_limits_until_shutdown`], and reports what happens to a monitor. If there is
/// a password, clients need it.
///
/// # Errors
///
/// Returns an error if the shutdown future reports one, if the engine cannot be flushed, if the address of
/// the listener cannot be read, or if the system has no random numbers.
pub async fn serve_monitored(
    listener: TcpListener,
    engine: SharedEngine,
    limits: ServerLimits,
    password: Option<&Password>,
    monitor: Arc<Monitor>,
    shutdown: impl Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<()> {
    let access = Access::new(&Users::new(password))?;
    serve(listener.into(), engine, limits, access, monitor, shutdown).await
}

/// Does the same as [`serve_monitored`], but with several users, and at all addresses that are given.
///
/// # Errors
///
/// Returns an error in the same cases, if there is no address for Nova's own protocol, or if this was built without the
/// feature `http` and there is an address for that.
pub async fn serve(
    addresses: Addresses,
    engine: SharedEngine,
    limits: ServerLimits,
    access: Access,
    monitor: Arc<Monitor>,
    shutdown: impl Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<()> {
    serve_replicated(addresses, engine, limits, access, monitor, None, shutdown).await
}

/// Does the same as [`serve`], and sends changes to replicas or follows a primary, as `replication` says. Also stops
/// once a replica received a copy of the whole database from its primary, which goes in place of its data when it
/// starts again: see [`Hub::starts_again`].
///
/// # Errors
///
/// Returns an error in the same cases as [`serve`].
pub async fn serve_replicated(
    addresses: Addresses,
    engine: SharedEngine,
    limits: ServerLimits,
    Access(logins): Access,
    monitor: Arc<Monitor>,
    replication: Option<Arc<Hub>>,
    shutdown: impl Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<()> {
    let Addresses {
        plain,
        encrypted,
        http,
    } = addresses;
    check_http(http.is_some())?;
    // From here on, the numbers stay the same.
    let limits = fixed(limits);
    let main = show_addresses(plain.as_ref(), encrypted.as_ref(), http.as_ref(), &monitor)?;
    let mut shutdown = std::pin::pin!(until_copied(shutdown, replication.clone()));
    let shared = shared_http(http.as_ref(), &limits);
    let (shutdown_sender, shutdown_receiver) = watch::channel(false);
    let mut connections = JoinSet::new();
    let slots = places(&limits, logins.is_some());
    let (services, write_task) = Services::start(
        &engine,
        limits,
        logins.clone(),
        &monitor,
        replication.clone(),
    );
    monitor.watch_clients(client_limits(&services, &slots, shared.as_ref()));
    monitor.start(&engine, limits, logins, replication.as_ref());
    let _replication_tasks = replication
        .clone()
        .map(|hub| start_replication_tasks(hub, &shutdown_receiver));
    // Programs wait for this line, and then expect an answer, also from the status address.
    info!(address = %main, "Nova is ready");

    let doors = Door::all(plain.as_ref(), encrypted.as_ref(), http.as_ref());
    loop {
        tokio::select! {
            (mut stream, peer, door) = accept_any(&doors) => {
                drain_finished_connections(&mut connections);
                let Some(slot) = slots.enter(peer.ip()) else {
                    monitor.metrics.count_connection_error("TOO_MANY_CONNECTIONS");
                    let rejected = match door {
                        // Saying why would cost more than most connections do.
                        Door { certificate: Some(_), .. } => Ok(()),
                        Door { is_http: true, .. } => http::reject(&mut stream).await,
                        Door { .. } => connection::reject(&mut stream).await,
                    };
                    if let Err(error) = rejected {
                        warn!(%peer, %error, "failed to reject connection");
                    }
                    continue;
                };
                let certificate = door.certificate.cloned();
                let language = if door.is_http { Language::Http } else { Language::Nova };
                let shared = shared.clone().filter(|_| door.is_http);
                let services = services.clone();
                let stop = shutdown_receiver.clone();
                connections.spawn(async move {
                    let http = shared.as_ref();
                    let Some(certificate) = certificate else {
                        let halves = stream.into_split();
                        return (peer, serve_one(halves, http, &services, stop, limits, &slot).await);
                    };
                    let accept = tls::accept(
                        stream,
                        &certificate,
                        language,
                        &services,
                        &slot,
                        stop.clone(),
                    );
                    let Some(stream) = Box::pin(accept).await else {
                        return (peer, Ok(()));
                    };
                    let halves = tokio::io::split(stream);
                    let serve = serve_one(halves, http, &services, stop, limits, &slot);
                    // Otherwise, connections that aren't encrypted would take as much memory.
                    (peer, Box::pin(serve).await)
                });
            }
            Some(connection) = connections.join_next(), if !connections.is_empty() => {
                log_connection_result(connection);
            }
            signal = &mut shutdown => {
                signal?;
                info!("Nova is shutting down");
                break;
            }
        }
    }

    monitor.stop();
    // The process can't end before, and that could take hours.
    engine.stop_backups();
    let _ = shutdown_sender.send(true);
    services.changes.stop();
    shut_down(
        connections,
        limits.shutdown_grace,
        services,
        write_task,
        &engine,
    )
    .await?;
    // A replica serves again once its copy is in place. Until then it is starting, and nothing is wrong with it.
    if replication.is_some_and(|hub| hub.starts_again()) {
        monitor.start_again();
    }
    Ok(())
}

/// Waits for the signal to shut down, or until a replica received a copy from its primary, which goes in place of
/// its data when it starts again.
async fn until_copied(
    shutdown: impl Future<Output = anyhow::Result<()>>,
    replication: Option<Arc<Hub>>,
) -> anyhow::Result<()> {
    let Some(hub) = replication else {
        return shutdown.await;
    };
    tokio::select! {
        signal = shutdown => {
            hub.note_stop();
            signal
        }
        () = hub.wait_for_copy() => {
            info!("the copy from the primary goes in place of the data when Nova starts again");
            Ok(())
        }
    }
}

/// Decides the numbers of the limits that depend on the machine.
fn fixed(limits: ServerLimits) -> ServerLimits {
    let queries = limits.concurrent_queries().number;
    ServerLimits {
        max_concurrent_queries: Some(queries),
        max_connections: open_files::make_room(limits.max_connections, queries),
        ..limits
    }
}

/// Returns the limits that all clients share, for the monitor.
#[cfg_attr(not(feature = "http"), allow(unused_variables))]
fn client_limits(
    services: &Services,
    slots: &Arc<Slots>,
    http: Option<&http::Http>,
) -> ClientLimits {
    ClientLimits {
        answers: Arc::clone(&services.unsent),
        incoming: Arc::clone(&services.incoming),
        slots: Arc::clone(slots),
        #[cfg(feature = "http")]
        requests: http.map(|http| http.memory().clone()),
    }
}

/// Returns the places for connections.
fn places(limits: &ServerLimits, needs_login: bool) -> Arc<Slots> {
    Slots::new(
        limits.max_connections,
        limits.client_idle_timeout,
        needs_login,
    )
}

/// Returns what all connections over HTTP share, if there is an address for them.
fn shared_http(http: Option<&HttpAddress>, limits: &ServerLimits) -> Option<http::Http> {
    http.map(|http| {
        http::Http::new(
            http.max_body_bytes,
            http.allow_any_host,
            limits.max_waiting_bytes,
        )
    })
}

/// Tells the monitor and the log where connections are accepted. Returns the address that stands for the server.
fn show_addresses(
    plain: Option<&TcpListener>,
    encrypted: Option<&(TcpListener, Certificate)>,
    http: Option<&HttpAddress>,
    monitor: &Monitor,
) -> anyhow::Result<SocketAddr> {
    let mut main = None;
    for listener in plain
        .into_iter()
        .chain(encrypted.map(|(listener, _)| listener))
    {
        let address = listener.local_addr();
        main = main.or(Some(
            address.context("failed to read the listening address")?,
        ));
    }
    let main = main.context("there is no address to listen on")?;
    monitor.show_addresses(ShownAddresses {
        is_plain: plain.is_some(),
        is_encrypted: encrypted.is_some(),
        http: http.map(|http| http.certificate.is_some()),
        certificate: encrypted
            .map(|(_, certificate)| certificate)
            .or_else(|| http?.certificate.as_ref())
            .cloned(),
    });
    if let Some(http) = http {
        let address = http
            .listener
            .local_addr()
            .context("failed to read the address for HTTP")?;
        info!(http_address = %address, "Nova accepts requests over HTTP");
    }
    if let Some((listener, _)) = encrypted {
        let address = listener
            .local_addr()
            .context("failed to read the address for encrypted connections")?;
        info!(tls_address = %address, "Nova accepts encrypted connections");
    }
    Ok(main)
}

/// Gives connections until `grace` is over to finish, then lets the writer finish, and makes everything durable.
async fn shut_down(
    mut connections: JoinSet<(SocketAddr, anyhow::Result<()>)>,
    grace: Duration,
    services: Services,
    write_task: task::JoinHandle<()>,
    engine: &Engine,
) -> anyhow::Result<()> {
    let drained = timeout(grace, async {
        while let Some(connection) = connections.join_next().await {
            log_connection_result(connection);
        }
    })
    .await;
    if drained.is_err() {
        warn!(
            connections = connections.len(),
            "closing connections that did not finish before the shutdown deadline"
        );
        connections.shutdown().await;
    }

    // With every connection gone, dropping the last queue handle lets the writer finish and stop.
    drop(services);
    write_task.await.context("write task failed")?;
    engine
        .flush()
        .context("failed to flush Nova engine during shutdown")?;
    info!("Nova shutdown complete");
    Ok(())
}

/// What connections need to execute commands.
#[derive(Clone)]
struct Services {
    engine: SharedEngine,
    queue: WriteQueue,
    queries: Queries,
    monitor: Arc<Monitor>,
    /// Answers that wait for clients.
    unsent: Arc<Unsent>,
    /// Requests that have only partly arrived.
    incoming: Arc<Incoming>,
    /// The turns of commands that change what the database keeps.
    changes: Arc<Changes>,
    /// Set if clients have to log in.
    logins: Option<Arc<Logins>>,
    /// Set if replication is on.
    replication: Option<Arc<replication::Hub>>,
    /// Watches memory as long as there are services.
    _pressure: Arc<Stopped>,
    /// Records the segments that the engine gives up.
    _given_up: Arc<Stopped>,
    /// Makes the views of users that may only use some metrics again when the rules or the users change.
    _views: Option<Arc<Stopped>>,
}

/// Stops a task once it is dropped.
struct Stopped(task::JoinHandle<()>);

/// Starts what replication does next to the connections: following a primary, and measuring the kept logs. Each is a
/// task of its own, which ends with the server.
fn start_replication_tasks(hub: Arc<Hub>, shutdown: &watch::Receiver<bool>) -> [Stopped; 4] {
    let measuring = replication::measure(Arc::clone(&hub), shutdown.clone());
    let voting = replication::vote(Arc::clone(&hub), shutdown.clone());
    let announcing = replication::announce(Arc::clone(&hub), shutdown.clone());
    let following = replication::follow(hub, shutdown.clone());
    [
        Stopped(task::spawn(measuring)),
        Stopped(task::spawn(voting)),
        Stopped(task::spawn(announcing)),
        Stopped(task::spawn(following)),
    ]
}

impl Drop for Stopped {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Services {
    /// Also returns the task that stores writes, which ends once nobody has these services anymore.
    fn start(
        engine: &SharedEngine,
        limits: ServerLimits,
        logins: Option<Arc<Logins>>,
        monitor: &Arc<Monitor>,
        replication: Option<Arc<Hub>>,
    ) -> (Self, task::JoinHandle<()>) {
        let (queue, write_task) = WriteQueue::start(Arc::clone(engine), Arc::clone(monitor));
        let unsent = Arc::new(Unsent::new(limits.max_waiting_bytes));
        let queries = Queries::new(
            Arc::clone(engine),
            limits.concurrent_queries().number,
            limits.query,
            Arc::clone(monitor),
        )
        .with_answers(Arc::clone(&unsent), limits.client_idle_timeout)
        .with_incomplete_answers(limits.incomplete_answers);
        let watch = task::spawn(pressure::watch(pressure::Parts {
            engine: Arc::clone(engine),
            queries: queries.clone(),
            unsent: Arc::clone(&unsent),
            monitor: Arc::clone(monitor),
        }));
        let views = logins.as_ref().map(|logins| {
            let watch = Arc::clone(logins).watch_views(Arc::clone(engine));
            Arc::new(Stopped(task::spawn(watch)))
        });
        let services = Self {
            engine: Arc::clone(engine),
            queue,
            queries,
            monitor: Arc::clone(monitor),
            _pressure: Arc::new(Stopped(watch)),
            _given_up: Arc::new(Stopped(task::spawn(given_up::record(
                Arc::clone(engine),
                Arc::clone(monitor),
                replication.clone(),
            )))),
            _views: views,
            unsent,
            incoming: Arc::new(Incoming::new(limits.max_waiting_bytes)),
            changes: Arc::new(Changes::new(limits.max_waiting_bytes)),
            logins,
            replication,
        };
        (services, write_task)
    }
}

/// Waits for the next connection, however many attempts fail.
///
/// Some failures only concern one connection. Others, such as running out of file handles, end when
/// other connections do. Neither is a reason to stop serving those that exist.
async fn accept(listener: &TcpListener) -> (TcpStream, SocketAddr) {
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                // Answers leave as soon as they are written. Otherwise, one written while the one before isn't
                // acknowledged waits for that, which a client sending many commands at once delays by up to 40 ms.
                if let Err(error) = stream.set_nodelay(true) {
                    warn!(%peer, %error, "answers to this connection may be delayed");
                }
                return (stream, peer);
            }
            Err(error) => {
                warn!(%error, "failed to accept a connection");
                sleep(ACCEPT_RETRY).await;
            }
        }
    }
}

/// Reads a text in every way in which a request over HTTP can have one. This is only for fuzzing.
#[cfg(feature = "http")]
#[doc(hidden)]
pub fn fuzz_http(text: &str) {
    http::read_everything(text);
}

#[doc(hidden)]
pub use connection::fuzz_requests;
#[doc(hidden)]
pub use status::fuzz_head;
#[doc(hidden)]
pub use users::{fuzz_matches_pattern, fuzz_users_file};

/// What clients speak at one of the addresses.
#[derive(Clone, Copy)]
enum Language {
    /// Nova's own protocol, or that of Redis.
    Nova,
    Http,
    /// HTTP too, but at the address that only tells how the server is.
    Status,
}

/// One of the addresses, and what connections to it have to be like.
#[derive(Clone, Copy)]
struct Door<'a> {
    listener: &'a TcpListener,
    certificate: Option<&'a Certificate>,
    is_http: bool,
}

impl<'a> Door<'a> {
    /// Returns those of the addresses that are there.
    fn all(
        plain: Option<&'a TcpListener>,
        encrypted: Option<&'a (TcpListener, Certificate)>,
        http: Option<&'a HttpAddress>,
    ) -> [Option<Self>; 3] {
        [
            plain.map(|listener| Self {
                listener,
                certificate: None,
                is_http: false,
            }),
            encrypted.map(|(listener, certificate)| Self {
                listener,
                certificate: Some(certificate),
                is_http: false,
            }),
            http.map(|http| Self {
                listener: &http.listener,
                certificate: http.certificate.as_ref(),
                is_http: true,
            }),
        ]
    }
}

/// Waits for the next connection to any of the addresses.
async fn accept_any<'a>(doors: &'a [Option<Door<'a>>; 3]) -> (TcpStream, SocketAddr, Door<'a>) {
    let knock = async |door: &Option<Door<'a>>| match door {
        Some(door) => {
            let (stream, peer) = accept(door.listener).await;
            (stream, peer, *door)
        }
        None => std::future::pending().await,
    };
    let [first, second, third] = doors;
    tokio::select! {
        accepted = knock(first) => accepted,
        accepted = knock(second) => accepted,
        accepted = knock(third) => accepted,
    }
}

/// Serves a connection, whatever it is made of.
async fn serve_one(
    (reader, writer): (impl AsyncRead + Unpin, impl AsyncWrite + Unpin),
    http: Option<&http::Http>,
    services: &Services,
    stop: watch::Receiver<bool>,
    limits: ServerLimits,
    slot: &Slot,
) -> anyhow::Result<()> {
    let Some(http) = http else {
        return connection::serve(reader, writer, services, stop, limits, slot).await;
    };
    // Otherwise, connections with the other protocols would take as much memory.
    Box::pin(http::serve(
        reader, writer, http, services, stop, limits, slot,
    ))
    .await
}

/// Fails if HTTP is wanted and this program was built without it.
///
/// # Errors
///
/// Returns an error that says what can be done.
pub fn check_http(is_wanted: bool) -> anyhow::Result<()> {
    anyhow::ensure!(
        !is_wanted || cfg!(feature = "http"),
        "http_listen can't be used: this program was built without HTTP. Use one that was built with the feature `http`"
    );
    Ok(())
}

fn drain_finished_connections(connections: &mut JoinSet<(SocketAddr, anyhow::Result<()>)>) {
    while let Some(connection) = connections.try_join_next() {
        log_connection_result(connection);
    }
}

fn log_connection_result(connection: Result<(SocketAddr, anyhow::Result<()>), task::JoinError>) {
    match connection {
        Ok((_, Ok(()))) => {}
        Ok((peer, Err(error))) => warn!(%peer, %error, "connection failed"),
        Err(error) => warn!(%error, "connection task failed"),
    }
}

#[cfg(test)]
mod tests {
    use tokio::net::{TcpListener, TcpStream};

    #[tokio::test]
    async fn answers_leave_without_waiting_for_the_one_before() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (stream, _) = super::accept(&listener).await;
        assert!(stream.nodelay().unwrap());
    }
}
