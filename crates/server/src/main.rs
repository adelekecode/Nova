mod backup_commands;
mod repair_command;
mod segments_command;

use std::{
    future::Future,
    io::{self, ErrorKind, IsTerminal},
    net::SocketAddr,
    path::PathBuf,
    process::ExitCode,
    sync::Arc,
    thread,
};

use anyhow::{Context, anyhow, ensure};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use nova_engine::{Durability, Engine, LimitFile};
use nova_server::{
    HttpAddress, Monitor, PASSWORD_VARIABLE, Password, ServerConfig, add_options,
    check_backup_directory, check_exposure, check_http, is_reachable, load_config, print_banner,
    read_password, serve, serve_status, start_runtime,
};
use tokio::net::{TcpListener, TcpSocket};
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
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Check the settings without starting the server.
    ///
    /// This does everything that the server does before it opens the database, so run it with the same file,
    /// environment, options, and user. Options can be before or after `check-config`. It doesn't look at
    /// the database or at whether the addresses are in use.
    /// Exits with 0 if the settings are valid, even if there are warnings, and with 1 if not.
    CheckConfig,
    /// Print a new password that is hard to guess.
    Password,
    /// Check a stopped server's logs and segments for damage, and optionally leave out the damaged parts.
    ///
    /// Without --apply, nothing is changed. Exits with 0 if they are intact or were repaired, 2 if
    /// damage was found and left in place, and 1 on errors.
    Repair {
        /// Keep everything that is intact, drop the damaged parts, and back up the original files.
        #[arg(long)]
        apply: bool,
        /// Only give up a lost file with limits that clients set, so that the server starts without it.
        ///
        /// With --apply, this puts an empty file in its place. Points are deleted that the limits in the lost file
        /// would have kept, so restore it from a backup if you can. A file that exists is never changed, even if it
        /// is damaged.
        #[arg(long, value_name = "FILE", value_enum)]
        without: Option<LostFile>,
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
    /// Read every byte of a backup, and say whether it can be restored.
    ///
    /// Nothing is changed, and no setting is needed. Exits with 0 if it can be restored, with 3 if it can and has
    /// damaged blocks that were already in the database, and with 1 if it can't.
    CheckBackup {
        /// The directory with the backup, which has a file BACKUP.
        path: PathBuf,
    },
    /// Create a database from a backup, in a data directory that is empty or doesn't exist.
    ///
    /// Give the same settings as to the server, above all --data-dir. The backup is checked first and stays as it
    /// is. Exits with 0 if it was restored, with 3 if it was and has damaged blocks that were already in the
    /// database, and with 1 if it wasn't.
    Restore {
        /// The directory with the backup, which has a file BACKUP.
        path: PathBuf,
        /// Also copy points that have expired. They stay hidden, and the server deletes them soon after its start,
        /// unless their limits are changed before.
        #[arg(long)]
        keep_expired: bool,
    },
}

/// A file that the server can do without, if somebody decides so.
#[derive(Clone, Copy, Debug, clap::ValueEnum)]
#[value(rename_all = "UPPER")]
enum LostFile {
    /// Limits set with RETENTION SET.
    Rules,
    /// Limits and labels of series created by Redis clients.
    Descriptions,
}

impl From<LostFile> for LimitFile {
    fn from(file: LostFile) -> Self {
        match file {
            LostFile::Rules => Self::Rules,
            LostFile::Descriptions => Self::Descriptions,
        }
    }
}

fn main() -> anyhow::Result<ExitCode> {
    // Other programs and files get no colors, nor does anyone who doesn't want them.
    let has_colors = io::stdout().is_terminal()
        && std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty());
    tracing_subscriber::fmt()
        .with_ansi(has_colors)
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "nova=info".into()))
        .init();

    // Besides these, there is an option for each setting.
    let options = add_options(Arguments::command()).get_matches();
    let arguments = Arguments::from_arg_matches(&options).unwrap_or_else(|error| error.exit());
    match &arguments.command {
        Some(Command::Password) => {
            println!("{}", Password::generate()?.reveal());
            return Ok(ExitCode::SUCCESS);
        }
        Some(Command::CheckBackup { path }) => return backup_commands::check(path),
        _ => {}
    }
    let (config, warnings) = load_config(
        arguments.config.as_deref(),
        &std::env::vars_os().collect(),
        &options,
    )?;
    let runtime = start_runtime(&config.limits).context("failed to start the threads")?;
    runtime.block_on(execute(arguments.command, config, warnings))
}

async fn execute(
    command: Option<Command>,
    config: ServerConfig,
    warnings: Vec<String>,
) -> anyhow::Result<ExitCode> {
    match command {
        Some(Command::Repair { apply, without }) => {
            let (directory, retention) = (&config.data_dir, config.engine.retention);
            return match without {
                Some(file) => repair_command::run_without(directory, retention, file.into(), apply),
                None => repair_command::run(directory, retention, apply),
            };
        }
        Some(Command::Segments { series }) => {
            return segments_command::run(&config.data_dir, series);
        }
        Some(Command::Restore { path, keep_expired }) => {
            return backup_commands::restore(&path, &config, keep_expired);
        }
        Some(Command::CheckConfig) => {
            for warning in warnings {
                println!("warning: {warning}");
            }
            prepare(&config).await?;
            if let Some(note) = &config.memory_note {
                println!("{note}.");
            }
            println!("{}.", config.limits.concurrent_queries());
            println!("The settings are valid.");
            return Ok(ExitCode::SUCCESS);
        }
        Some(Command::Password | Command::CheckBackup { .. }) | None => {}
    }
    for warning in warnings {
        warn!("{warning}");
    }
    if let Some(note) = &config.memory_note {
        info!("{note}");
    }

    run(config).await?;
    Ok(ExitCode::SUCCESS)
}

/// What the server needs before it opens the database.
struct Prepared {
    password: Option<Password>,
    addresses: Vec<SocketAddr>,
    status_addresses: Vec<SocketAddr>,
    http_addresses: Vec<SocketAddr>,
}

/// Checks everything that can be checked without changing anything.
async fn prepare(config: &ServerConfig) -> anyhow::Result<Prepared> {
    let password = read_password(
        config.password_file.as_deref(),
        std::env::var(PASSWORD_VARIABLE),
    )?;
    let addresses = resolve("listen", &config.listen).await?;
    check_exposure(
        &addresses,
        password.is_some(),
        config.allow_without_password,
    )?;
    if password.is_none() && addresses.iter().any(is_reachable) {
        warn!(
            listen = config.listen,
            "there is no password: everyone who can connect may read and change all data"
        );
    }
    let status_addresses = match &config.status_listen {
        Some(address) => resolve("status_listen", address).await?,
        None => Vec::new(),
    };
    if let Some(address) = &config.status_listen
        && status_addresses.iter().any(is_reachable)
    {
        warn!(
            status_listen = address,
            "everyone who can connect to the status address may read it"
        );
    }
    let http_addresses = match &config.http_listen {
        Some(address) => {
            check_http(true)?;
            let http_addresses = resolve("http_listen", address).await?;
            // With port 0, the system chooses another one each time.
            let is_taken = |taken: &SocketAddr| taken.port() != 0 && http_addresses.contains(taken);
            ensure!(
                !addresses.iter().chain(&status_addresses).any(is_taken),
                "http_listen can't be used: {address} is also the address of another setting"
            );
            check_exposure(
                &http_addresses,
                password.is_some(),
                config.allow_without_password,
            )?;
            if http_addresses.iter().any(is_reachable) {
                warn!(
                    http_listen = address,
                    "HTTP isn't encrypted: everyone on the way can read passwords and data"
                );
            }
            http_addresses
        }
        None => Vec::new(),
    };
    if let Some(directory) = &config.backup_dir
        && let Some(warning) = check_backup_directory(directory, &config.data_dir)?
    {
        warn!("{warning}");
    }
    if config.engine.durability == Durability::Unsafe {
        warn!(
            max_unsynced = ?config.engine.max_unsynced,
            "the durability is unsafe: if this machine loses power, acknowledged writes are lost"
        );
    }
    Ok(Prepared {
        password,
        addresses,
        status_addresses,
        http_addresses,
    })
}

/// Serves the database until the process is asked to stop.
async fn run(config: ServerConfig) -> anyhow::Result<()> {
    // The database stays untouched if this fails.
    let Prepared {
        password,
        addresses,
        status_addresses,
        http_addresses,
    } = prepare(&config).await?;

    // Register handlers before reporting readiness, so an early signal still shuts down cleanly.
    let shutdown = shutdown_signal()?;
    let monitor = Arc::new(Monitor::default());
    // Before opening the engine, since replaying logs can take a while.
    if let Some(address) = &config.status_listen {
        let listener = bind("status_listen", address, &status_addresses).await?;
        info!(status_address = %listener.local_addr()?, "Nova answers status requests");
        tokio::spawn(serve_status(listener, Arc::clone(&monitor)));
    }
    // If another program has the address, the database stays untouched, and nobody waits for its logs.
    try_address(&addresses).map_err(|error| explain_bind_error(error, "listen", &config.listen))?;
    if let Some(address) = &config.http_listen {
        try_address(&http_addresses)
            .map_err(|error| explain_bind_error(error, "http_listen", address))?;
    }
    let engine = Engine::open_with_options(&config.data_dir, config.engine).map_err(|error| {
        let damaged = error.is_log_damage();
        let error = anyhow::Error::new(error).context(format!(
            "failed to open the database in {}",
            config.data_dir.display()
        ));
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
    if let Some(directory) = config.backup_dir {
        engine.set_backup_directory(directory);
        let engine = Arc::clone(&engine);
        // Its disk can be slow or away, which is no reason to wait.
        thread::spawn(move || {
            if let Err(error) = engine.find_newest_backup() {
                warn!(%error, "can't look for the newest backup");
            }
        });
    }
    info!(data_dir = %config.data_dir.display(), "opened the database");
    let listener = bind("listen", &config.listen, &addresses).await?;
    let http = match &config.http_listen {
        Some(address) => Some(HttpAddress {
            listener: bind("http_listen", address, &http_addresses).await?,
            max_body_bytes: config.http_max_body_bytes,
            allow_any_host: config.allow_without_password,
        }),
        None => None,
    };

    if !config.no_banner {
        print_banner(&config.listen, &config.data_dir);
    }

    let limits = config.limits;
    info!("{}", limits.concurrent_queries());
    serve(
        listener,
        http,
        engine,
        limits,
        password.as_ref(),
        monitor,
        shutdown,
    )
    .await
}

/// Returns all addresses that a name with a port stands for.
async fn resolve(setting: &str, address: &str) -> anyhow::Result<Vec<SocketAddr>> {
    let addresses: Vec<_> = tokio::net::lookup_host(address)
        .await
        .map_err(|error| {
            let reason = match error.kind() {
                // It wasn't looked up at all.
                ErrorKind::InvalidInput => {
                    return anyhow!(
                        "{setting} can't be used: {address} is not a host and a port, such as 127.0.0.1:7422"
                    );
                }
                _ => format!("{setting} can't be used: failed to look up {address}"),
            };
            anyhow::Error::new(error).context(reason)
        })?
        .collect();
    ensure!(
        !addresses.is_empty(),
        "{setting} can't be used: {address} stands for no address"
    );
    Ok(addresses)
}

/// Checks whether one of the addresses is free, and leaves it free.
///
/// The server only takes the address once the database is open, so that clients are refused until then. If the
/// address was taken earlier, without listening, macOS would let them wait instead.
fn try_address(addresses: &[SocketAddr]) -> io::Result<()> {
    let mut result = Err(ErrorKind::AddrNotAvailable.into());
    for address in addresses {
        result = try_one_address(*address);
        if result.is_ok() {
            break;
        }
    }
    result
}

fn try_one_address(address: SocketAddr) -> io::Result<()> {
    let socket = if address.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    // As `TcpListener::bind` does. Otherwise, a server can't start again while the system still remembers
    // connections of the last one.
    #[cfg(unix)]
    socket.set_reuseaddr(true)?;
    socket.bind(address)
}

/// Listens on the first address that is free. They were looked up before, so that the name can't stand for
/// others by now.
async fn bind(
    setting: &str,
    address: &str,
    addresses: &[SocketAddr],
) -> anyhow::Result<TcpListener> {
    TcpListener::bind(addresses)
        .await
        .map_err(|error| explain_bind_error(error, setting, address))
}

/// Says what to do if another program has the address, which is usually a server that runs already.
fn explain_bind_error(error: io::Error, setting: &str, address: &str) -> anyhow::Error {
    let text = if error.kind() == ErrorKind::AddrInUse {
        format!(
            "another program uses {address} already, maybe another Nova server. Stop it, or choose another \
             address with --{}",
            setting.replace('_', "-")
        )
    } else {
        format!("failed to listen on {address}")
    };
    anyhow::Error::new(error).context(text)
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

#[cfg(test)]
mod tests {
    use tokio::net::{TcpListener, TcpStream};

    use super::{ErrorKind, try_address};

    #[tokio::test]
    async fn trying_an_address_leaves_it_free() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let error = try_address(&[address]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::AddrInUse);
        // One that is free is enough.
        try_address(&[address, "127.0.0.1:0".parse().unwrap()]).unwrap();

        // It is also free while the system remembers a connection that the server closed.
        let client = TcpStream::connect(address).await.unwrap();
        drop(listener.accept().await.unwrap());
        drop((client, listener));
        try_address(&[address]).unwrap();
        // Clients are refused until the server listens, and don't wait.
        let error = TcpStream::connect(address).await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ConnectionRefused);
        TcpListener::bind(address).await.unwrap();
    }
}
