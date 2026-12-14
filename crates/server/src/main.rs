mod repair_command;
mod segments_command;

use std::{future::Future, path::PathBuf, process::ExitCode, sync::Arc};

use anyhow::Context;
use clap::{Parser, Subcommand};
use nova_engine::{Durability, Engine};
use nova_server::{
    Monitor, ServerConfigOverrides, load_server_config, print_banner, serve_monitored, serve_status,
};
use nova_types::Retention;
use tokio::net::TcpListener;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "nova-server", version, about = "Nova time-series database")]
struct Arguments {
    #[command(subcommand)]
    command: Option<Command>,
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
    /// Maximum time a client can stay connected without completing a request line or accepting
    /// response data, in milliseconds.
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

#[derive(Debug, Subcommand)]
enum Command {
    /// Check a stopped server's logs and segments for damage, and optionally leave out the damaged parts.
    ///
    /// Without --apply, nothing is changed. Exits with 0 if they are intact or were repaired, 2 if
    /// damage was found and left in place, and 1 on errors.
    Repair {
        /// Keep everything that is intact, drop the damaged parts, and back up the original files.
        #[arg(long)]
        apply: bool,
    },
    /// List a stopped server's segments, the files that points move to from memory, oldest first.
    ///
    /// Nothing is changed. This doesn't read the points, so it finds only some damage, which `repair`
    /// finds all of. Exits with 0, with 2 if a segment can't be opened, and with 1 on errors.
    Segments {
        /// Also list every series with its points and times.
        #[arg(long)]
        series: bool,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<ExitCode> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "nova=info".into()))
        .init();

    let arguments = Arguments::parse();
    let config = load_server_config(
        arguments.config.as_deref(),
        ServerConfigOverrides {
            listen: arguments.listen,
            data_dir: arguments.data_dir,
            status_listen: arguments.status_listen,
            no_banner: arguments.no_banner.then_some(true),
            durability: arguments.durability,
            max_unsynced_ms: arguments.max_unsynced_ms,
            retention: arguments.retention,
            expiry_delay_ms: arguments.expiry_delay_ms,
            max_connections: arguments.max_connections,
            max_request_bytes: arguments.max_request_bytes,
            client_idle_timeout_ms: arguments.client_idle_timeout_ms,
            max_series: arguments.max_series,
            max_series_per_metric: arguments.max_series_per_metric,
            max_values_per_label: arguments.max_values_per_label,
            max_memory_bytes: arguments.max_memory_bytes,
            max_segment_points: arguments.max_segment_points,
            max_segment_bytes: arguments.max_segment_bytes,
            max_concurrent_queries: arguments.max_concurrent_queries,
            max_query_series: arguments.max_query_series,
            max_query_scanned_points: arguments.max_query_scanned_points,
            max_query_result_points: arguments.max_query_result_points,
            max_query_memory_bytes: arguments.max_query_memory_bytes,
            query_timeout_ms: arguments.query_timeout_ms,
        },
    )?;
    match arguments.command {
        Some(Command::Repair { apply }) => {
            return repair_command::run(&config.data_dir, config.engine.retention, apply);
        }
        Some(Command::Segments { series }) => {
            return segments_command::run(&config.data_dir, series);
        }
        None => {}
    }

    // Register handlers before reporting readiness, so an early signal still shuts down cleanly.
    let shutdown = shutdown_signal()?;
    let monitor = Arc::new(Monitor::default());
    // Before opening the engine, since replaying logs can take a while.
    if let Some(address) = &config.status_listen {
        let listener = bind(address).await?;
        info!(status_address = %listener.local_addr()?, "Nova answers status requests");
        tokio::spawn(serve_status(listener, Arc::clone(&monitor)));
    }
    if config.engine.durability == Durability::Unsafe {
        warn!(
            max_unsynced = ?config.engine.max_unsynced,
            "the durability is unsafe: if this machine loses power, acknowledged writes are lost"
        );
    }
    let engine = Engine::open_with_options(&config.data_dir, config.engine).map_err(|error| {
        let damaged = error.is_log_damage();
        let error = anyhow::Error::new(error).context("failed to open Nova engine");
        if damaged {
            error.context(format!(
                "the log is damaged; run `nova-server repair --data-dir {}` to see what can be \
                 recovered",
                config.data_dir.display()
            ))
        } else {
            error
        }
    })?;
    let engine = Arc::new(engine);
    let listener = bind(&config.listen).await?;
    let address = listener
        .local_addr()
        .context("failed to read the listening address")?;

    if !config.no_banner {
        print_banner(&config.listen, &config.data_dir);
    }
    info!(%address, data_dir = %config.data_dir.display(), "Nova is ready");

    serve_monitored(listener, engine, config.limits, monitor, shutdown).await?;
    Ok(ExitCode::SUCCESS)
}

async fn bind(address: &str) -> anyhow::Result<TcpListener> {
    TcpListener::bind(address)
        .await
        .with_context(|| format!("failed to bind {address}"))
}

/// Returns a future that resolves on Ctrl-C or on `SIGTERM`, which service managers and container
/// runtimes send to stop a process.
#[cfg(unix)]
fn shutdown_signal() -> anyhow::Result<impl Future<Output = anyhow::Result<()>>> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut interrupt =
        signal(SignalKind::interrupt()).context("failed to listen for interrupt signal")?;
    let mut terminate =
        signal(SignalKind::terminate()).context("failed to listen for termination signal")?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
        Ok(())
    })
}

/// Returns a future that resolves on Ctrl-C.
#[cfg(not(unix))]
#[allow(clippy::unnecessary_wraps)]
fn shutdown_signal() -> anyhow::Result<impl Future<Output = anyhow::Result<()>>> {
    Ok(async {
        tokio::signal::ctrl_c()
            .await
            .context("failed to listen for shutdown signal")
    })
}
