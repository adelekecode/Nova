//! TCP server runtime for Nova.

mod commands;
mod concurrency;
mod config;
mod connection;
pub mod heaps;
#[cfg(feature = "http")]
mod http;
#[cfg(not(feature = "http"))]
#[path = "without_http.rs"]
mod http;
mod logins;
mod monitor;
mod new_series;
mod password;
mod pressure;
mod problems;
mod queries;
mod redis;
mod slots;
mod status;
mod timeseries;
mod writer;

use std::{
    future::Future,
    io::IsTerminal,
    net::SocketAddr,
    path::Path,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use anyhow::Context;
pub use concurrency::{ConcurrentQueries, start_runtime};
pub use config::{ServerConfig, add_options, load_config};
use connection::Unsent;
use logins::{Logins, Origin};
pub use monitor::Monitor;
use new_series::NewSeries;
use nova_engine::Engine;
use nova_query::Limits;
pub use password::{PASSWORD_VARIABLE, Password, check_exposure, is_reachable, read_password};
use queries::Queries;
use slots::Slots;
pub use status::serve_status;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
    task::{self, JoinSet},
    time::{sleep, timeout},
};
use tracing::{info, warn};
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

/// How long to wait after failing to accept a connection.
const ACCEPT_RETRY: Duration = Duration::from_millis(500);

/// Shared engine handle used by the server's connection tasks.
pub type SharedEngine = Arc<Engine>;

/// Maximum accepted request line length, in bytes.
pub const MAX_REQUEST_BYTES: usize = 256 * 1024;
/// Maximum number of concurrently active TCP connections.
pub const MAX_CONNECTIONS: usize = 1024;
/// Default for [`ServerLimits::max_waiting_bytes`].
pub const MAX_WAITING_BYTES: usize = 128 * 1024 * 1024;
/// How long a client can be idle before its connection can be closed to make room for another, in
/// milliseconds.
pub const CLIENT_IDLE_TIMEOUT_MS: u64 = 60_000;
/// Maximum time shutdown waits for active connections to finish, in milliseconds.
pub const SHUTDOWN_GRACE_MS: u64 = 5_000;

/// How many series one address can create per second once it has created many at once.
pub const MAX_NEW_SERIES_PER_SECOND: usize = 1_000;

/// Runtime limits for the TCP server.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ServerLimits {
    /// Maximum number of concurrently active TCP connections.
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
    /// How many series one address can create per second once it has created 100,000 at once. Its writes that
    /// create more have to wait. There is no limit if this is 0.
    pub max_new_series_per_second: usize,
    /// What a single query may use.
    pub query: Limits,
    /// How much memory answers that wait for clients may take together, without the first 64 KiB of each. Bodies
    /// of requests over HTTP may take half as much together, and their points as much. Nova lowers it on machines
    /// with little memory.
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
            max_new_series_per_second: MAX_NEW_SERIES_PER_SECOND,
            query: Limits::default(),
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

/// Where to accept requests over HTTP.
#[derive(Debug)]
pub struct HttpAddress {
    /// The address. It must not be that for the other protocols.
    pub listener: TcpListener,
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
    serve(listener, None, engine, limits, password, monitor, shutdown).await
}

/// Does the same as [`serve_monitored`], and also accepts requests over HTTP if there is an address for them.
///
/// # Errors
///
/// Returns an error in the same cases, or if this was built without the feature `http` and there is such an address.
pub async fn serve(
    listener: TcpListener,
    http: Option<HttpAddress>,
    engine: SharedEngine,
    limits: ServerLimits,
    password: Option<&Password>,
    monitor: Arc<Monitor>,
    shutdown: impl Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<()> {
    check_http(http.is_some())?;
    // From here on, the number stays the same.
    let limits = ServerLimits {
        max_concurrent_queries: Some(limits.concurrent_queries().number),
        ..limits
    };
    monitor.has_http.store(http.is_some(), Ordering::Relaxed);
    tokio::pin!(shutdown);
    let shared = http.as_ref().map(|http| {
        http::Http::new(
            http.max_body_bytes,
            http.allow_any_host,
            limits.max_waiting_bytes,
        )
    });
    let (shutdown_sender, shutdown_receiver) = watch::channel(false);
    let mut connections = JoinSet::new();
    let logins = password.map(Logins::new).transpose()?.map(Arc::new);
    let slots = Slots::new(
        limits.max_connections,
        limits.client_idle_timeout,
        logins.is_some(),
    );
    let needs_login = logins.is_some();
    let (services, write_task) = Services::start(&engine, limits, logins, &monitor);
    monitor.start(&engine, limits, needs_login);
    let address = listener
        .local_addr()
        .context("failed to read the listening address")?;
    if let Some(http) = &http {
        let address = http
            .listener
            .local_addr()
            .context("failed to read the address for HTTP")?;
        info!(http_address = %address, "Nova accepts requests over HTTP");
    }
    // Programs wait for this line, and then expect an answer, also from the status address.
    info!(%address, "Nova is ready");

    loop {
        tokio::select! {
            (mut stream, peer, is_http) = accept_any(&listener, http.as_ref()) => {
                drain_finished_connections(&mut connections);
                let Some(slot) = slots.enter(Origin::new(peer.ip())) else {
                    monitor.metrics.count_connection_error("TOO_MANY_CONNECTIONS");
                    let rejected = if is_http {
                        http::reject(&mut stream).await
                    } else {
                        connection::reject(&mut stream).await
                    };
                    if let Err(error) = rejected {
                        warn!(%peer, %error, "failed to reject connection");
                    }
                    continue;
                };
                let shared = shared.clone().filter(|_| is_http);
                let services = services.clone();
                let stop = shutdown_receiver.clone();
                connections.spawn(async move {
                    let (reader, writer) = stream.into_split();
                    let result = if let Some(http) = &shared {
                        // Otherwise, connections with the other protocols would take as much memory.
                        let serve = http::serve(reader, writer, http, &services, stop, limits, &slot);
                        Box::pin(serve).await
                    } else {
                        connection::serve(reader, writer, &services, stop, limits, &slot).await
                    };
                    (peer, result)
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
    let _ = shutdown_sender.send(true);
    let drained = timeout(limits.shutdown_grace, async {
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
    /// How many series each address can still create without waiting.
    new_series: Arc<NewSeries>,
    /// Set if clients have to log in.
    logins: Option<Arc<Logins>>,
    /// Watches memory as long as there are services.
    _pressure: Arc<Stopped>,
}

/// Stops a task once it is dropped.
struct Stopped(task::JoinHandle<()>);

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
    ) -> (Self, task::JoinHandle<()>) {
        let new_series = Arc::new(NewSeries::new(limits.max_new_series_per_second));
        let (queue, write_task) = WriteQueue::start(
            Arc::clone(engine),
            Arc::clone(monitor),
            Arc::clone(&new_series),
        );
        let unsent = Arc::new(Unsent::new(limits.max_waiting_bytes));
        let queries = Queries::new(
            Arc::clone(engine),
            limits.concurrent_queries().number,
            limits.query,
            Arc::clone(monitor),
        )
        .with_answers(Arc::clone(&unsent), limits.client_idle_timeout);
        let watch = task::spawn(pressure::watch(pressure::Parts {
            engine: Arc::clone(engine),
            queries: queries.clone(),
            unsent: Arc::clone(&unsent),
            monitor: Arc::clone(monitor),
        }));
        let services = Self {
            engine: Arc::clone(engine),
            queue,
            queries,
            monitor: Arc::clone(monitor),
            _pressure: Arc::new(Stopped(watch)),
            unsent,
            new_series,
            logins,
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
            Ok(accepted) => return accepted,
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

/// Waits for the next connection, and returns whether it uses HTTP.
async fn accept_any(
    listener: &TcpListener,
    http: Option<&HttpAddress>,
) -> (TcpStream, SocketAddr, bool) {
    let Some(http) = http else {
        let (stream, peer) = accept(listener).await;
        return (stream, peer, false);
    };
    tokio::select! {
        (stream, peer) = accept(listener) => (stream, peer, false),
        (stream, peer) = accept(&http.listener) => (stream, peer, true),
    }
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
