//! TCP server runtime for Nova.

mod monitor;
mod queries;
mod status;
mod writer;

use std::{
    fmt::{self, Display},
    future::Future,
    io::{self, ErrorKind, IsTerminal},
    net::SocketAddr,
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, anyhow, ensure};
pub use monitor::Monitor;
use monitor::RequestKind;
use nova_engine::{Durability, Engine, EngineError, EngineOptions, PreparedWrite};
use nova_protocol::{Command, RetentionCommand, RetentionList, parse, write_retention_list};
use nova_query::Limits;
use nova_types::{Point, Retention, SeriesKey};
use queries::{Answer, Queries};
use serde::{Deserialize, Deserializer, de::Error as _};
pub use status::serve_status;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader},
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
pub const MAX_REQUEST_BYTES: usize = 8 * 1024;
/// Maximum number of concurrently active TCP connections.
pub const MAX_CONNECTIONS: usize = 1024;
/// Maximum time a client can stay connected without completing a request line, in milliseconds.
pub const CLIENT_IDLE_TIMEOUT_MS: u64 = 60_000;
/// Maximum time shutdown waits for active connections to finish, in milliseconds.
pub const SHUTDOWN_GRACE_MS: u64 = 5_000;

/// Maximum number of queries that run at the same time.
pub const MAX_CONCURRENT_QUERIES: usize = 4;

/// Runtime limits for the TCP server.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ServerLimits {
    /// Maximum number of concurrently active TCP connections.
    pub max_connections: usize,
    /// Maximum accepted request line length, in bytes.
    pub max_request_bytes: usize,
    /// Maximum time a client can stay connected without completing a request line, or without
    /// accepting any bytes of a pending response.
    pub client_idle_timeout: Duration,
    /// Maximum time shutdown waits for active connections before closing them.
    pub shutdown_grace: Duration,
    /// Maximum number of queries that run at the same time, which is at least one. Others wait for
    /// up to the time limit of a query.
    pub max_concurrent_queries: usize,
    /// What a single query may use.
    pub query: Limits,
}

/// Complete runtime configuration for `nova-server`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServerConfig {
    /// Address on which Nova accepts TCP connections.
    pub listen: String,
    /// Directory containing durable Nova data.
    pub data_dir: PathBuf,
    /// Address on which Nova answers HTTP requests for its health and metrics, if any.
    pub status_listen: Option<String>,
    /// Whether to suppress the startup banner.
    pub no_banner: bool,
    /// TCP runtime limits.
    pub limits: ServerLimits,
    /// Limits on the series that clients can create and on memory, when writes are acknowledged, and how
    /// long points are kept.
    pub engine: EngineOptions,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:7422".to_owned(),
            data_dir: PathBuf::from("./nova-data"),
            status_listen: None,
            no_banner: false,
            limits: ServerLimits::default(),
            engine: EngineOptions::default(),
        }
    }
}

/// Optional configuration overrides from CLI arguments or environment variables.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ServerConfigOverrides {
    /// Override for [`ServerConfig::listen`].
    pub listen: Option<String>,
    /// Override for [`ServerConfig::data_dir`].
    pub data_dir: Option<PathBuf>,
    /// Override for [`ServerConfig::status_listen`].
    pub status_listen: Option<String>,
    /// Override for [`ServerConfig::no_banner`].
    pub no_banner: Option<bool>,
    /// Override for [`EngineOptions::durability`].
    pub durability: Option<Durability>,
    /// Override for [`EngineOptions::max_unsynced`], in milliseconds.
    pub max_unsynced_ms: Option<u64>,
    /// Override for [`EngineOptions::retention`].
    pub retention: Option<Retention>,
    /// Override for [`EngineOptions::expiry_delay`], in milliseconds.
    pub expiry_delay_ms: Option<u64>,
    /// Override for [`ServerLimits::max_connections`].
    pub max_connections: Option<usize>,
    /// Override for [`ServerLimits::max_request_bytes`].
    pub max_request_bytes: Option<usize>,
    /// Override for [`ServerLimits::client_idle_timeout`], in milliseconds.
    pub client_idle_timeout_ms: Option<u64>,
    /// Override for [`nova_engine::IndexLimits::series`].
    pub max_series: Option<usize>,
    /// Override for [`nova_engine::IndexLimits::series_per_metric`].
    pub max_series_per_metric: Option<usize>,
    /// Override for [`nova_engine::IndexLimits::values_per_label`].
    pub max_values_per_label: Option<usize>,
    /// Override for [`nova_engine::MemoryLimits::total_bytes`].
    pub max_memory_bytes: Option<usize>,
    /// Override for [`nova_engine::MemoryLimits::segment_points`].
    pub max_segment_points: Option<usize>,
    /// Override for [`nova_engine::MemoryLimits::segment_bytes`].
    pub max_segment_bytes: Option<usize>,
    /// Override for [`ServerLimits::max_concurrent_queries`].
    pub max_concurrent_queries: Option<usize>,
    /// Override for [`nova_query::Limits::max_series`].
    pub max_query_series: Option<usize>,
    /// Override for [`nova_query::Limits::max_points_scanned`].
    pub max_query_scanned_points: Option<u64>,
    /// Override for [`nova_query::Limits::max_result_points`].
    pub max_query_result_points: Option<u64>,
    /// Override for [`nova_query::Limits::max_memory_bytes`].
    pub max_query_memory_bytes: Option<u64>,
    /// Override for [`nova_query::Limits::timeout`], in milliseconds.
    pub query_timeout_ms: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    listen: Option<String>,
    data_dir: Option<PathBuf>,
    status_listen: Option<String>,
    no_banner: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_text")]
    durability: Option<Durability>,
    max_unsynced_ms: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_text")]
    retention: Option<Retention>,
    expiry_delay_ms: Option<u64>,
    max_connections: Option<usize>,
    max_request_bytes: Option<usize>,
    client_idle_timeout_ms: Option<u64>,
    max_series: Option<usize>,
    max_series_per_metric: Option<usize>,
    max_values_per_label: Option<usize>,
    max_memory_bytes: Option<usize>,
    max_segment_points: Option<usize>,
    max_segment_bytes: Option<usize>,
    max_concurrent_queries: Option<usize>,
    max_query_series: Option<usize>,
    max_query_scanned_points: Option<u64>,
    max_query_result_points: Option<u64>,
    max_query_memory_bytes: Option<u64>,
    query_timeout_ms: Option<u64>,
}

fn deserialize_text<'de, T: FromStr<Err: Display>, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    let text = String::deserialize(deserializer)?;
    text.parse().map(Some).map_err(D::Error::custom)
}

impl From<ConfigFile> for ServerConfigOverrides {
    fn from(value: ConfigFile) -> Self {
        Self {
            listen: value.listen,
            data_dir: value.data_dir,
            status_listen: value.status_listen,
            no_banner: value.no_banner,
            durability: value.durability,
            max_unsynced_ms: value.max_unsynced_ms,
            retention: value.retention,
            expiry_delay_ms: value.expiry_delay_ms,
            max_connections: value.max_connections,
            max_request_bytes: value.max_request_bytes,
            client_idle_timeout_ms: value.client_idle_timeout_ms,
            max_series: value.max_series,
            max_series_per_metric: value.max_series_per_metric,
            max_values_per_label: value.max_values_per_label,
            max_memory_bytes: value.max_memory_bytes,
            max_segment_points: value.max_segment_points,
            max_segment_bytes: value.max_segment_bytes,
            max_concurrent_queries: value.max_concurrent_queries,
            max_query_series: value.max_query_series,
            max_query_scanned_points: value.max_query_scanned_points,
            max_query_result_points: value.max_query_result_points,
            max_query_memory_bytes: value.max_query_memory_bytes,
            query_timeout_ms: value.query_timeout_ms,
        }
    }
}

impl Default for ServerLimits {
    fn default() -> Self {
        Self {
            max_connections: MAX_CONNECTIONS,
            max_request_bytes: MAX_REQUEST_BYTES,
            client_idle_timeout: Duration::from_millis(CLIENT_IDLE_TIMEOUT_MS),
            shutdown_grace: Duration::from_millis(SHUTDOWN_GRACE_MS),
            max_concurrent_queries: MAX_CONCURRENT_QUERIES,
            query: Limits::default(),
        }
    }
}

/// Loads server configuration using `defaults < config file < environment < CLI` precedence.
///
/// # Errors
///
/// Returns an error if the config file cannot be read or parsed, or if an environment override has
/// an invalid value.
pub fn load_server_config(
    config_path: Option<&Path>,
    cli: ServerConfigOverrides,
) -> anyhow::Result<ServerConfig> {
    let file = config_path
        .map(read_config_file)
        .transpose()?
        .unwrap_or_default();
    let env = server_config_overrides_from_env()?;
    let config = resolve_server_config(file.into(), env, cli);
    ensure!(
        !config.engine.max_unsynced.is_zero(),
        "max_unsynced_ms must be at least 1; use the durability group to lose nothing"
    );
    Ok(config)
}

fn read_config_file(path: &Path) -> anyhow::Result<ConfigFile> {
    let contents = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read config file {}", path.display()))?;
    toml::from_str(&contents)
        .with_context(|| format!("failed to parse config file {}", path.display()))
}

fn server_config_overrides_from_env() -> anyhow::Result<ServerConfigOverrides> {
    Ok(ServerConfigOverrides {
        listen: std::env::var("NOVA_LISTEN").ok(),
        data_dir: std::env::var_os("NOVA_DATA_DIR").map(PathBuf::from),
        status_listen: std::env::var("NOVA_STATUS_LISTEN").ok(),
        no_banner: parse_optional_bool_env("NOVA_NO_BANNER")?,
        durability: std::env::var("NOVA_DURABILITY")
            .ok()
            .map(|name| name.parse().context("NOVA_DURABILITY is invalid"))
            .transpose()?,
        max_unsynced_ms: parse_optional_u64_env("NOVA_MAX_UNSYNCED_MS")?,
        retention: std::env::var("NOVA_RETENTION")
            .ok()
            .map(|limit| limit.parse().context("NOVA_RETENTION is invalid"))
            .transpose()?,
        expiry_delay_ms: parse_optional_u64_env("NOVA_EXPIRY_DELAY_MS")?,
        max_connections: parse_optional_usize_env("NOVA_MAX_CONNECTIONS")?,
        max_request_bytes: parse_optional_usize_env("NOVA_MAX_REQUEST_BYTES")?,
        client_idle_timeout_ms: parse_optional_u64_env("NOVA_CLIENT_IDLE_TIMEOUT_MS")?,
        max_series: parse_optional_usize_env("NOVA_MAX_SERIES")?,
        max_series_per_metric: parse_optional_usize_env("NOVA_MAX_SERIES_PER_METRIC")?,
        max_values_per_label: parse_optional_usize_env("NOVA_MAX_VALUES_PER_LABEL")?,
        max_memory_bytes: parse_optional_usize_env("NOVA_MAX_MEMORY_BYTES")?,
        max_segment_points: parse_optional_usize_env("NOVA_MAX_SEGMENT_POINTS")?,
        max_segment_bytes: parse_optional_usize_env("NOVA_MAX_SEGMENT_BYTES")?,
        max_concurrent_queries: parse_optional_usize_env("NOVA_MAX_CONCURRENT_QUERIES")?,
        max_query_series: parse_optional_usize_env("NOVA_MAX_QUERY_SERIES")?,
        max_query_scanned_points: parse_optional_u64_env("NOVA_MAX_QUERY_SCANNED_POINTS")?,
        max_query_result_points: parse_optional_u64_env("NOVA_MAX_QUERY_RESULT_POINTS")?,
        max_query_memory_bytes: parse_optional_u64_env("NOVA_MAX_QUERY_MEMORY_BYTES")?,
        query_timeout_ms: parse_optional_u64_env("NOVA_QUERY_TIMEOUT_MS")?,
    })
}

fn parse_optional_u64_env(name: &str) -> anyhow::Result<Option<u64>> {
    std::env::var(name)
        .ok()
        .map(|value| {
            value
                .parse()
                .with_context(|| format!("{name} must be a non-negative integer"))
        })
        .transpose()
}

fn parse_optional_usize_env(name: &str) -> anyhow::Result<Option<usize>> {
    std::env::var(name)
        .ok()
        .map(|value| {
            value
                .parse()
                .with_context(|| format!("{name} must be a non-negative integer"))
        })
        .transpose()
}

fn parse_optional_bool_env(name: &str) -> anyhow::Result<Option<bool>> {
    std::env::var(name)
        .ok()
        .map(|value| parse_bool(name, &value))
        .transpose()
}

fn parse_bool(name: &str, value: &str) -> anyhow::Result<bool> {
    match value.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(anyhow!(
            "{name} must be one of true, false, 1, 0, yes, no, on, or off"
        )),
    }
}

fn resolve_server_config(
    file: ServerConfigOverrides,
    env: ServerConfigOverrides,
    cli: ServerConfigOverrides,
) -> ServerConfig {
    let mut config = ServerConfig::default();
    apply_overrides(&mut config, file);
    apply_overrides(&mut config, env);
    apply_overrides(&mut config, cli);
    config
}

fn apply_overrides(config: &mut ServerConfig, overrides: ServerConfigOverrides) {
    if let Some(listen) = overrides.listen {
        config.listen = listen;
    }
    if let Some(data_dir) = overrides.data_dir {
        config.data_dir = data_dir;
    }
    if let Some(status_listen) = overrides.status_listen {
        config.status_listen = Some(status_listen);
    }
    if let Some(no_banner) = overrides.no_banner {
        config.no_banner = no_banner;
    }
    if let Some(durability) = overrides.durability {
        config.engine.durability = durability;
    }
    if let Some(max_unsynced_ms) = overrides.max_unsynced_ms {
        config.engine.max_unsynced = Duration::from_millis(max_unsynced_ms);
    }
    if let Some(retention) = overrides.retention {
        config.engine.retention = retention;
    }
    if let Some(expiry_delay_ms) = overrides.expiry_delay_ms {
        config.engine.expiry_delay = Duration::from_millis(expiry_delay_ms);
    }
    if let Some(max_connections) = overrides.max_connections {
        config.limits.max_connections = max_connections;
    }
    if let Some(max_request_bytes) = overrides.max_request_bytes {
        config.limits.max_request_bytes = max_request_bytes;
    }
    if let Some(client_idle_timeout_ms) = overrides.client_idle_timeout_ms {
        config.limits.client_idle_timeout = Duration::from_millis(client_idle_timeout_ms);
    }
    if let Some(max_series) = overrides.max_series {
        config.engine.limits.series.series = max_series;
    }
    if let Some(max_series_per_metric) = overrides.max_series_per_metric {
        config.engine.limits.series.series_per_metric = max_series_per_metric;
    }
    if let Some(max_values_per_label) = overrides.max_values_per_label {
        config.engine.limits.series.values_per_label = max_values_per_label;
    }
    if let Some(max_memory_bytes) = overrides.max_memory_bytes {
        config.engine.limits.memory.total_bytes = max_memory_bytes;
    }
    if let Some(max_segment_points) = overrides.max_segment_points {
        config.engine.limits.memory.segment_points = max_segment_points;
    }
    if let Some(max_segment_bytes) = overrides.max_segment_bytes {
        config.engine.limits.memory.segment_bytes = max_segment_bytes;
    }
    if let Some(max_concurrent_queries) = overrides.max_concurrent_queries {
        config.limits.max_concurrent_queries = max_concurrent_queries;
    }
    if let Some(max_query_series) = overrides.max_query_series {
        config.limits.query.max_series = max_query_series;
    }
    if let Some(max_query_scanned_points) = overrides.max_query_scanned_points {
        config.limits.query.max_points_scanned = max_query_scanned_points;
    }
    if let Some(max_query_result_points) = overrides.max_query_result_points {
        config.limits.query.max_result_points = max_query_result_points;
    }
    if let Some(max_query_memory_bytes) = overrides.max_query_memory_bytes {
        config.limits.query.max_memory_bytes = max_query_memory_bytes;
    }
    if let Some(query_timeout_ms) = overrides.query_timeout_ms {
        config.limits.query.timeout = Duration::from_millis(query_timeout_ms);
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
        format!("Port       {listen}"),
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
    serve_monitored(listener, engine, limits, Arc::default(), shutdown).await
}

/// Does the same as [`serve_with_limits_until_shutdown`], and reports what happens to a monitor.
///
/// # Errors
///
/// Returns an error if the shutdown future reports one, or if the engine cannot be flushed.
pub async fn serve_monitored(
    listener: TcpListener,
    engine: SharedEngine,
    limits: ServerLimits,
    monitor: Arc<Monitor>,
    shutdown: impl Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<()> {
    tokio::pin!(shutdown);
    let (shutdown_sender, shutdown_receiver) = watch::channel(false);
    let mut connections = JoinSet::new();
    let (queue, write_task) = WriteQueue::start(Arc::clone(&engine), Arc::clone(&monitor));
    monitor.start(&engine, limits);
    let services = Services {
        engine: Arc::clone(&engine),
        queue,
        queries: Queries::new(
            Arc::clone(&engine),
            limits.max_concurrent_queries,
            limits.query,
            Arc::clone(&monitor),
        ),
        monitor: Arc::clone(&monitor),
    };

    loop {
        tokio::select! {
            (mut stream, peer) = accept(&listener) => {
                drain_finished_connections(&mut connections);
                if connections.len() >= limits.max_connections {
                    monitor.metrics.count_connection_error("TOO_MANY_CONNECTIONS");
                    if let Err(error) = reject_connection(&mut stream).await {
                        warn!(%peer, %error, "failed to reject connection");
                    }
                    continue;
                }
                let services = services.clone();
                let shutdown_receiver = shutdown_receiver.clone();
                let max_request_bytes = limits.max_request_bytes;
                let client_idle_timeout = limits.client_idle_timeout;
                connections.spawn(async move {
                    (
                        peer,
                        handle_connection(
                            stream,
                            services,
                            shutdown_receiver,
                            max_request_bytes,
                            client_idle_timeout,
                        ).await,
                    )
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

fn drain_finished_connections(connections: &mut JoinSet<(SocketAddr, anyhow::Result<()>)>) {
    while let Some(connection) = connections.try_join_next() {
        log_connection_result(connection);
    }
}

async fn reject_connection(stream: &mut TcpStream) -> anyhow::Result<()> {
    stream
        .write_all(b"ERR TOO_MANY_CONNECTIONS maximum connection limit reached\n")
        .await?;
    stream.shutdown().await?;
    Ok(())
}

fn log_connection_result(connection: Result<(SocketAddr, anyhow::Result<()>), task::JoinError>) {
    match connection {
        Ok((_, Ok(()))) => {}
        Ok((peer, Err(error))) => warn!(%peer, %error, "connection failed"),
        Err(error) => warn!(%error, "connection task failed"),
    }
}

async fn handle_connection(
    stream: TcpStream,
    services: Services,
    mut shutdown: watch::Receiver<bool>,
    max_request_bytes: usize,
    client_idle_timeout: Duration,
) -> anyhow::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let monitor = Arc::clone(&services.monitor);
    let _connected = monitor.metrics.connections.enter();
    monitor.metrics.connections_accepted.increment();

    loop {
        tokio::select! {
            line = timeout(client_idle_timeout, read_line_limited(&mut reader, max_request_bytes)) => {
                match line {
                    Ok(Ok(ReadLine::Line(line))) => {
                        let mut response = execute_monitored(&line, &services).await;
                        response.push('\n');
                        write_response(&mut writer, response.as_bytes(), client_idle_timeout)
                            .await?;
                    }
                    Ok(Ok(ReadLine::TooLarge)) => {
                        monitor.metrics.count_connection_error("REQUEST_TOO_LARGE");
                        writer
                            .write_all(
                                format!(
                                    "ERR REQUEST_TOO_LARGE request exceeds maximum of {max_request_bytes} bytes\n"
                                )
                                .as_bytes(),
                            )
                            .await?;
                        writer.shutdown().await?;
                        return Ok(());
                    }
                    Ok(Ok(ReadLine::Eof)) => return Ok(()),
                    Ok(Err(error)) => return Err(error.into()),
                    Err(_) => {
                        monitor.metrics.count_connection_error("IDLE_TIMEOUT");
                        writer
                            .write_all(
                                format!(
                                    "ERR IDLE_TIMEOUT connection idle for more than {} ms\n",
                                    client_idle_timeout.as_millis()
                                )
                                .as_bytes(),
                            )
                            .await?;
                        writer.shutdown().await?;
                        return Ok(());
                    }
                }
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    writer.shutdown().await?;
                    return Ok(());
                }
            }
        }
    }
}

/// Writes a whole response, failing if the client accepts no bytes for `stall_timeout`.
///
/// The timeout restarts whenever the client makes progress, so a slow reader of a large response
/// is not cut off.
async fn write_response(
    writer: &mut (impl AsyncWrite + Unpin),
    mut response: &[u8],
    stall_timeout: Duration,
) -> anyhow::Result<()> {
    while !response.is_empty() {
        let written = timeout(stall_timeout, writer.write(response))
            .await
            .map_err(|_| {
                anyhow!(
                    "client accepted no response data for {} ms",
                    stall_timeout.as_millis()
                )
            })??;
        if written == 0 {
            return Err(io::Error::from(ErrorKind::WriteZero).into());
        }
        response = &response[written..];
    }
    Ok(())
}

enum ReadLine {
    Line(String),
    Eof,
    TooLarge,
}

async fn read_line_limited(
    reader: &mut (impl AsyncBufRead + Unpin),
    max_bytes: usize,
) -> io::Result<ReadLine> {
    let mut line = Vec::new();

    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if line.is_empty() {
                return Ok(ReadLine::Eof);
            }
            return decode_line(line);
        }

        let take = available
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(available.len(), |position| position + 1);

        if line.len() + take > max_bytes {
            return Ok(ReadLine::TooLarge);
        }

        let ends_line = available[..take].ends_with(b"\n");
        line.extend_from_slice(&available[..take]);
        reader.consume(take);

        if ends_line {
            if line.ends_with(b"\n") {
                line.pop();
            }
            if line.ends_with(b"\r") {
                line.pop();
            }
            return decode_line(line);
        }
    }
}

fn decode_line(line: Vec<u8>) -> io::Result<ReadLine> {
    String::from_utf8(line)
        .map(ReadLine::Line)
        .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))
}

/// An error response, shown as `ERR <CODE> <message>`.
#[derive(Debug)]
struct Refusal {
    /// A stable, machine-readable identifier. See each crate's `code()` method.
    code: &'static str,
    /// The human-readable [`Display`] text.
    message: String,
}

impl Refusal {
    fn new(code: &'static str, message: impl Display) -> Self {
        Self {
            code,
            message: message.to_string(),
        }
    }
}

impl Display for Refusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "ERR {} {}", self.code, self.message)
    }
}

/// Executes a request and records how long that took and whether it failed.
async fn execute_monitored(input: &str, services: &Services) -> String {
    let started = Instant::now();
    let command = parse(input);
    let kind = RequestKind::from(&command);
    let metrics = &services.monitor.metrics;
    let request = metrics.request(kind);
    let result = {
        let _running = request.running.enter();
        match command {
            Ok(command) => execute(command, services).await,
            Err(error) => Err(Refusal::new(error.code(), error)),
        }
    };
    request.duration.record(started.elapsed());
    result.unwrap_or_else(|refusal| {
        metrics.count_error(kind, refusal.code);
        refusal.to_string()
    })
}

async fn execute(command: Command, services: &Services) -> Result<String, Refusal> {
    let Services {
        engine,
        queue,
        queries,
        ..
    } = services;
    match command {
        Command::Ping => Ok("PONG".to_owned()),
        Command::Write {
            series,
            timestamp,
            value,
        } => {
            let write = PreparedWrite::point(series, Point::new(timestamp, value));
            commit(write, queue).await
        }
        Command::Batch { writes } => {
            let write = PreparedWrite::batch(
                writes
                    .into_iter()
                    .map(|write| (write.series, Point::new(write.timestamp, write.value))),
            );
            commit(write, queue).await
        }
        Command::Range { series, start, end } => {
            let points = read_range(engine, &series, start, end)
                .await
                .map_err(|error| Refusal::new(error.code(), error))?;
            let body = points
                .iter()
                .map(|point| format!("{} {}", point.timestamp, point.value))
                .collect::<Vec<_>>()
                .join(";");
            Ok(format!("POINTS {} {body}", points.len()))
        }
        Command::Query(query) => queries.answer(query, Answer::Result).await,
        Command::Explain(query) => queries.answer(query, Answer::Explanation).await,
        Command::Retention(command) => execute_retention(command, engine).await,
        Command::Info => {
            let status = engine.status();
            Ok(format!(
                "INFO version={VERSION} git={GIT_SHA} rustc={RUSTC_VERSION} profile={PROFILE} durability={} retention={} retention_rules={} metrics={} series={} memory_bytes={} segments={} points={}",
                engine.durability(),
                engine.default_retention(),
                engine.retention_rules().len(),
                status.metrics,
                status.series,
                status.memory_bytes,
                status.disk_segments,
                status.points
            ))
        }
    }
}

async fn execute_retention(
    command: RetentionCommand,
    engine: &SharedEngine,
) -> Result<String, Refusal> {
    if command == RetentionCommand::List {
        let rules = engine.retention_rules().into_iter();
        return Ok(write_retention_list(&RetentionList {
            default: engine.default_retention(),
            rules: rules.map(|rule| (rule.selector, rule.retention)).collect(),
        }));
    }
    let engine = Arc::clone(engine);
    // Rules are stored before they apply, which blocks on the disk.
    let is_known = task::spawn_blocking(move || match command {
        RetentionCommand::List => Ok(true),
        RetentionCommand::Set {
            selector,
            retention,
        } => engine.set_retention(selector, retention).map(|()| true),
        RetentionCommand::Remove { selector } => engine.remove_retention(selector),
    })
    .await
    .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
    .map_err(|error| Refusal::new(error.code(), error))?;
    if is_known {
        Ok("OK".to_owned())
    } else {
        Err(Refusal::new(
            "UNKNOWN_RULE",
            "there is no retention rule with exactly these conditions",
        ))
    }
}

/// Reads a range, on a thread where blocking on the disk doesn't hold up connections if it needs to.
async fn read_range(
    engine: &Engine,
    series: &SeriesKey,
    start: i64,
    end: i64,
) -> Result<Vec<Point>, EngineError> {
    let read = engine.start_range(series, start, end)?;
    if !read.needs_disk() {
        return read.finish();
    }
    task::spawn_blocking(move || read.finish())
        .await
        .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
}

/// Waits until a write is acknowledged. A write that could not be prepared is refused on its own, so it
/// never affects the other writes it would have been grouped with.
async fn commit(
    write: Result<PreparedWrite, EngineError>,
    queue: &WriteQueue,
) -> Result<String, Refusal> {
    let write = write.map_err(|error| Refusal::new(error.code(), error))?;
    queue
        .commit(write)
        .await
        .map_err(|error| Refusal::new(error.code(), error))?;
    Ok("OK".to_owned())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use nova_engine::{Durability, EngineLimits, IndexLimits, MemoryLimits};
    use nova_query::Limits;
    use nova_types::Retention;

    use super::{
        EngineOptions, ServerConfig, ServerConfigOverrides, ServerLimits, load_server_config,
        read_config_file, resolve_server_config,
    };

    #[test]
    #[expect(clippy::too_many_lines, reason = "it lists every setting")]
    fn resolves_config_with_documented_precedence() {
        let config = resolve_server_config(
            ServerConfigOverrides {
                listen: Some("127.0.0.1:7000".to_owned()),
                data_dir: Some(PathBuf::from("/config")),
                status_listen: Some("127.0.0.1:7001".to_owned()),
                no_banner: Some(true),
                durability: Some(Durability::Always),
                max_unsynced_ms: Some(1),
                retention: Some(Retention::from_millis(1)),
                expiry_delay_ms: Some(1),
                max_connections: Some(10),
                max_request_bytes: Some(100),
                client_idle_timeout_ms: Some(1_000),
                max_series: Some(1),
                max_series_per_metric: Some(2),
                max_values_per_label: Some(3),
                max_memory_bytes: Some(1),
                max_segment_points: Some(2),
                max_segment_bytes: Some(3),
                max_concurrent_queries: Some(1),
                max_query_series: Some(2),
                max_query_scanned_points: Some(3),
                max_query_result_points: Some(4),
                max_query_memory_bytes: Some(5),
                query_timeout_ms: Some(6),
            },
            ServerConfigOverrides {
                listen: Some("127.0.0.1:8000".to_owned()),
                data_dir: Some(PathBuf::from("/env")),
                status_listen: Some("127.0.0.1:8001".to_owned()),
                no_banner: Some(false),
                durability: Some(Durability::Unsafe),
                max_unsynced_ms: Some(2),
                retention: Some(Retention::from_millis(2)),
                expiry_delay_ms: Some(2),
                max_connections: Some(20),
                max_request_bytes: Some(200),
                client_idle_timeout_ms: Some(2_000),
                max_series: None,
                max_series_per_metric: Some(20),
                max_values_per_label: Some(30),
                max_memory_bytes: None,
                max_segment_points: Some(20),
                max_segment_bytes: Some(30),
                max_concurrent_queries: None,
                max_query_series: Some(20),
                max_query_scanned_points: None,
                max_query_result_points: Some(40),
                max_query_memory_bytes: None,
                query_timeout_ms: Some(60),
            },
            ServerConfigOverrides {
                listen: Some("127.0.0.1:9000".to_owned()),
                data_dir: None,
                status_listen: None,
                no_banner: Some(true),
                durability: None,
                max_unsynced_ms: Some(3),
                retention: None,
                expiry_delay_ms: Some(3),
                max_connections: None,
                max_request_bytes: Some(300),
                client_idle_timeout_ms: None,
                max_series: None,
                max_series_per_metric: None,
                max_values_per_label: Some(300),
                max_memory_bytes: None,
                max_segment_points: None,
                max_segment_bytes: Some(300),
                max_concurrent_queries: None,
                max_query_series: None,
                max_query_scanned_points: Some(300),
                max_query_result_points: None,
                max_query_memory_bytes: None,
                query_timeout_ms: Some(600),
            },
        );

        assert_eq!(
            config,
            ServerConfig {
                listen: "127.0.0.1:9000".to_owned(),
                data_dir: PathBuf::from("/env"),
                status_listen: Some("127.0.0.1:8001".to_owned()),
                no_banner: true,
                limits: ServerLimits {
                    max_connections: 20,
                    max_request_bytes: 300,
                    client_idle_timeout: Duration::from_millis(2_000),
                    max_concurrent_queries: 1,
                    query: Limits {
                        max_series: 20,
                        max_points_scanned: 300,
                        max_result_points: 40,
                        max_memory_bytes: 5,
                        timeout: Duration::from_millis(600),
                    },
                    ..ServerLimits::default()
                },
                engine: EngineOptions {
                    limits: EngineLimits {
                        series: IndexLimits {
                            series: 1,
                            series_per_metric: 20,
                            values_per_label: 300,
                        },
                        memory: MemoryLimits {
                            total_bytes: 1,
                            segment_points: 20,
                            segment_bytes: 300,
                        },
                    },
                    durability: Durability::Unsafe,
                    max_unsynced: Duration::from_millis(3),
                    retention: Retention::from_millis(2),
                    expiry_delay: Duration::from_millis(3),
                },
            }
        );
    }

    #[test]
    fn reads_toml_config_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("nova.toml");
        std::fs::write(
            &path,
            r#"
listen = "127.0.0.1:7777"
data_dir = "/tmp/nova-test"
no_banner = true
durability = "always"
retention = "30d"
expiry_delay_ms = 60000
max_connections = 64
max_request_bytes = 4096
client_idle_timeout_ms = 1234
max_series = 5000
"#,
        )
        .unwrap();

        let file = read_config_file(&path).unwrap();
        let config = resolve_server_config(
            file.into(),
            ServerConfigOverrides::default(),
            ServerConfigOverrides::default(),
        );

        assert_eq!(config.listen, "127.0.0.1:7777");
        assert_eq!(config.data_dir, PathBuf::from("/tmp/nova-test"));
        assert!(config.no_banner);
        assert_eq!(config.engine.durability, Durability::Always);
        assert_eq!(config.engine.retention, "30d".parse().unwrap());
        assert_eq!(config.engine.expiry_delay, Duration::from_secs(60));
        assert_eq!(config.limits.max_connections, 64);
        assert_eq!(config.limits.max_request_bytes, 4096);
        assert_eq!(config.engine.limits.series.series, 5000);
        assert_eq!(
            config.limits.client_idle_timeout,
            Duration::from_millis(1234)
        );

        std::fs::write(&path, "durability = \"safe\"").unwrap();
        let error = format!("{:#}", read_config_file(&path).unwrap_err());
        assert!(error.contains("always, group, or unsafe"), "{error}");
        std::fs::write(&path, "retention = \"0d\"").unwrap();
        let error = format!("{:#}", read_config_file(&path).unwrap_err());
        assert!(error.contains("a retention must be forever"), "{error}");
        std::fs::write(&path, "durability = \"unsafe\"\nmax_unsynced_ms = 0").unwrap();
        assert!(load_server_config(Some(&path), ServerConfigOverrides::default()).is_err());
    }
}
