//! The settings of `nova-server`: their names, defaults, and the places they come from.

use std::{
    ffi::OsString,
    fmt::Display,
    path::{Path, PathBuf},
    str::FromStr,
    time::Duration,
};

use anyhow::{Context, anyhow, ensure};
use clap::Args;
use nova_engine::{Durability, EngineOptions};
use nova_types::Retention;
use serde::{Deserialize, Deserializer, de::Error as _};

use crate::ServerLimits;

/// Complete runtime configuration for `nova-server`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServerConfig {
    /// Address on which Nova accepts TCP connections.
    pub listen: String,
    /// Directory containing durable Nova data.
    pub data_dir: PathBuf,
    /// Address on which Nova answers HTTP requests for its health and metrics, if any.
    pub status_listen: Option<String>,
    /// A file that contains the password which clients need. See [`read_password`](crate::read_password).
    pub password_file: Option<PathBuf>,
    /// Whether other machines can connect although there is no password. See [`check_exposure`](crate::check_exposure).
    pub allow_without_password: bool,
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
            password_file: None,
            allow_without_password: false,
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
    /// Override for [`ServerConfig::password_file`].
    pub password_file: Option<PathBuf>,
    /// Override for [`ServerConfig::allow_without_password`].
    pub allow_without_password: Option<bool>,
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
    password_file: Option<PathBuf>,
    allow_without_password: Option<bool>,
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
            password_file: value.password_file,
            allow_without_password: value.allow_without_password,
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

#[derive(Args, Debug)]
#[expect(
    missing_docs,
    reason = "this would become the description of the program"
)]
pub struct ConfigArguments {
    /// Path to a TOML configuration file.
    #[arg(long, env = "NOVA_CONFIG", global = true)]
    config: Option<PathBuf>,
    /// Address on which Nova accepts TCP connections.
    #[arg(long)]
    listen: Option<String>,
    /// Directory containing durable Nova data.
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,
    /// Address on which Nova answers HTTP requests for /health, /ready, /metrics, and /status. Off by
    /// default. Anyone who can reach it can read them.
    #[arg(long)]
    status_listen: Option<String>,
    /// File that contains the password which clients need. Without one, Nova only accepts connections from
    /// this machine. It can also be in the environment variable `NOVA_PASSWORD`, but not in an option, since
    /// other users of the machine can see those.
    #[arg(long)]
    password_file: Option<PathBuf>,
    /// Let everyone who can connect read and change all data.
    #[arg(long)]
    allow_without_password: bool,
    /// When writes are acknowledged: after a disk synchronization each (always), after one that they
    /// share (group, the default), or before (unsafe). With unsafe, losing power loses acknowledged
    /// writes.
    #[arg(long)]
    durability: Option<Durability>,
    /// How far back the writes can go that are lost with the power if the durability is unsafe, in
    /// milliseconds.
    #[arg(long)]
    max_unsynced_ms: Option<u64>,
    /// How long points are kept, counted from their timestamps, such as 12h, 30d, or 1y. The units are
    /// ms, s, m, h, d, w, and y. The default is forever. The command RETENTION sets other limits for some
    /// series.
    #[arg(long, global = true)]
    retention: Option<Retention>,
    /// Expired points are never returned, but only deleted once the clock and the limits haven't been
    /// changed for this long, in milliseconds. Until then, a mistake can be undone.
    #[arg(long)]
    expiry_delay_ms: Option<u64>,
    /// Maximum number of concurrently active TCP connections.
    #[arg(long)]
    max_connections: Option<usize>,
    /// Maximum accepted request line length, in bytes.
    #[arg(long)]
    max_request_bytes: Option<usize>,
    /// How long a client can be idle before its connection can be closed to make room for another, and how
    /// long it can take no response data, in milliseconds
    #[arg(long)]
    client_idle_timeout_ms: Option<u64>,
    /// Maximum number of series. Writes that would create more are refused.
    #[arg(long)]
    max_series: Option<usize>,
    /// Maximum number of series with the same metric name.
    #[arg(long)]
    max_series_per_metric: Option<usize>,
    /// Maximum number of distinct values of one label name.
    #[arg(long)]
    max_values_per_label: Option<usize>,
    /// Approximate bytes of memory for points and series. Writes wait for points to move to disk
    /// when it is reached.
    #[arg(long)]
    max_memory_bytes: Option<usize>,
    /// Points after which a memory segment moves to disk.
    #[arg(long)]
    max_segment_points: Option<usize>,
    /// Bytes after which a memory segment moves to disk.
    #[arg(long)]
    max_segment_bytes: Option<usize>,
    /// Maximum number of queries that run at once. Others wait.
    #[arg(long)]
    max_concurrent_queries: Option<usize>,
    /// Maximum number of series one query can select.
    #[arg(long)]
    max_query_series: Option<usize>,
    /// Maximum number of points one query can read.
    #[arg(long)]
    max_query_scanned_points: Option<u64>,
    /// Maximum number of points one query can return.
    #[arg(long)]
    max_query_result_points: Option<u64>,
    /// Approximate bytes of memory one query can use.
    #[arg(long)]
    max_query_memory_bytes: Option<u64>,
    /// Maximum time one query can run, and the maximum time it can wait to start, in milliseconds.
    #[arg(long)]
    query_timeout_ms: Option<u64>,
    /// Suppress the startup banner.
    #[arg(long)]
    no_banner: bool,
}

impl ConfigArguments {
    /// Loads the configuration from all places, of which the arguments count most.
    ///
    /// # Errors
    ///
    /// Returns an error if the config file cannot be read or parsed, or if an environment override has
    /// an invalid value.
    pub fn load(self) -> anyhow::Result<ServerConfig> {
        let file = self.config.clone();
        load_server_config(file.as_deref(), self.into(), &|name| std::env::var_os(name))
    }
}

impl From<ConfigArguments> for ServerConfigOverrides {
    fn from(value: ConfigArguments) -> Self {
        Self {
            listen: value.listen,
            data_dir: value.data_dir,
            status_listen: value.status_listen,
            password_file: value.password_file,
            allow_without_password: value.allow_without_password.then_some(true),
            no_banner: value.no_banner.then_some(true),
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

/// Returns the value of an environment variable.
type Variables<'a> = &'a dyn Fn(&str) -> Option<OsString>;

/// Loads server configuration using `defaults < config file < environment < CLI` precedence.
fn load_server_config(
    config_path: Option<&Path>,
    cli: ServerConfigOverrides,
    variable: Variables,
) -> anyhow::Result<ServerConfig> {
    let file = config_path
        .map(read_config_file)
        .transpose()?
        .unwrap_or_default();
    let env = server_config_overrides_from_env(variable)?;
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
    // An error about this line would repeat it.
    ensure!(
        !contents.lines().any(is_password),
        "the config file {} contains a password. Such files are often shared, so put it in a file of its \
         own, and name that with password_file",
        path.display()
    );
    toml::from_str(&contents)
        .with_context(|| format!("failed to parse config file {}", path.display()))
}

/// Returns whether a line of a configuration file sets a password.
fn is_password(line: &str) -> bool {
    line.split_once('=').is_some_and(|(key, _)| {
        let key = key.trim().trim_matches(['"', '\'']);
        key.to_ascii_lowercase().contains("password")
            && !matches!(key, "password_file" | "allow_without_password")
    })
}

fn server_config_overrides_from_env(variable: Variables) -> anyhow::Result<ServerConfigOverrides> {
    Ok(ServerConfigOverrides {
        listen: text("NOVA_LISTEN", variable),
        data_dir: variable("NOVA_DATA_DIR").map(PathBuf::from),
        status_listen: text("NOVA_STATUS_LISTEN", variable),
        password_file: variable("NOVA_PASSWORD_FILE").map(PathBuf::from),
        allow_without_password: parse_optional_bool_env("NOVA_ALLOW_WITHOUT_PASSWORD", variable)?,
        no_banner: parse_optional_bool_env("NOVA_NO_BANNER", variable)?,
        durability: text("NOVA_DURABILITY", variable)
            .map(|name| name.parse().context("NOVA_DURABILITY is invalid"))
            .transpose()?,
        max_unsynced_ms: parse_optional_u64_env("NOVA_MAX_UNSYNCED_MS", variable)?,
        retention: text("NOVA_RETENTION", variable)
            .map(|limit| limit.parse().context("NOVA_RETENTION is invalid"))
            .transpose()?,
        expiry_delay_ms: parse_optional_u64_env("NOVA_EXPIRY_DELAY_MS", variable)?,
        max_connections: parse_optional_usize_env("NOVA_MAX_CONNECTIONS", variable)?,
        max_request_bytes: parse_optional_usize_env("NOVA_MAX_REQUEST_BYTES", variable)?,
        client_idle_timeout_ms: parse_optional_u64_env("NOVA_CLIENT_IDLE_TIMEOUT_MS", variable)?,
        max_series: parse_optional_usize_env("NOVA_MAX_SERIES", variable)?,
        max_series_per_metric: parse_optional_usize_env("NOVA_MAX_SERIES_PER_METRIC", variable)?,
        max_values_per_label: parse_optional_usize_env("NOVA_MAX_VALUES_PER_LABEL", variable)?,
        max_memory_bytes: parse_optional_usize_env("NOVA_MAX_MEMORY_BYTES", variable)?,
        max_segment_points: parse_optional_usize_env("NOVA_MAX_SEGMENT_POINTS", variable)?,
        max_segment_bytes: parse_optional_usize_env("NOVA_MAX_SEGMENT_BYTES", variable)?,
        max_concurrent_queries: parse_optional_usize_env("NOVA_MAX_CONCURRENT_QUERIES", variable)?,
        max_query_series: parse_optional_usize_env("NOVA_MAX_QUERY_SERIES", variable)?,
        max_query_scanned_points: parse_optional_u64_env(
            "NOVA_MAX_QUERY_SCANNED_POINTS",
            variable,
        )?,
        max_query_result_points: parse_optional_u64_env("NOVA_MAX_QUERY_RESULT_POINTS", variable)?,
        max_query_memory_bytes: parse_optional_u64_env("NOVA_MAX_QUERY_MEMORY_BYTES", variable)?,
        query_timeout_ms: parse_optional_u64_env("NOVA_QUERY_TIMEOUT_MS", variable)?,
    })
}

/// Returns an environment variable, or `None` if it is not valid UTF-8.
fn text(name: &str, variable: Variables) -> Option<String> {
    variable(name)?.into_string().ok()
}

fn parse_optional_u64_env(name: &str, variable: Variables) -> anyhow::Result<Option<u64>> {
    text(name, variable)
        .map(|value| {
            value
                .parse()
                .with_context(|| format!("{name} must be a non-negative integer"))
        })
        .transpose()
}

fn parse_optional_usize_env(name: &str, variable: Variables) -> anyhow::Result<Option<usize>> {
    text(name, variable)
        .map(|value| {
            value
                .parse()
                .with_context(|| format!("{name} must be a non-negative integer"))
        })
        .transpose()
}

fn parse_optional_bool_env(name: &str, variable: Variables) -> anyhow::Result<Option<bool>> {
    text(name, variable)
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
    if let Some(password_file) = overrides.password_file {
        config.password_file = Some(password_file);
    }
    if let Some(allow_without_password) = overrides.allow_without_password {
        config.allow_without_password = allow_without_password;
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

#[cfg(test)]
mod tests;
