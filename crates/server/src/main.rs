mod backup_commands;
mod migrate_command;
mod repair_command;
mod segments_command;

use std::{
    fmt::Write as _,
    future::Future,
    io::{self, ErrorKind, IsTerminal},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    thread,
    time::Duration,
};

use anyhow::{Context, anyhow, bail, ensure};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use nova_engine::{
    AllowDamage, Durability, Engine, LimitFile, RepairOptions, RestoreLogs, UnclearStart,
    UnknownRecords, Until, UtcTime,
};
use nova_server::{
    Access, Addresses, Certificate, Files, HttpAddress, Hub, Monitor, OFF, PASSWORD_VARIABLE,
    Password, ReplicationSettings, Right, ServerConfig, StatusAddress, Users, add_options,
    check_audit_file, check_backup_directory, check_exposure, check_http, describe_user, heaps,
    is_reachable, load_config, prepare_replication, print_banner, print_changes, record_offline,
    serve_replicated, serve_status, set_engine_options, start_runtime,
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
    ///
    /// With a user, also print what has to be in the file with the users. That only has a hash, so keep the password.
    Password {
        /// The name of a user, with 1 to 64 letters, digits, dots, _, or -
        #[arg(long, requires = "rights")]
        user: Option<String>,
        /// What the user may do, such as read,write
        #[arg(long, requires = "user", value_enum, value_delimiter = ',')]
        rights: Vec<Right>,
    },
    /// Check a stopped server's logs and segments for damage, and optionally leave out the damaged parts.
    ///
    /// Without --apply, nothing is changed. Exits with 0 if they are intact or were repaired, 2 if
    /// damage was found and left in place, and 1 on errors.
    Repair {
        /// Keep everything that is intact, drop the damaged parts, and back up the original files.
        #[arg(long)]
        apply: bool,
        /// Also drop records in the logs that only a newer version of Nova can read. Look at them first, without
        /// --apply.
        #[arg(long)]
        drop_unknown_records: bool,
        /// Read logs whose start is so damaged that their format is unclear as logs of this format. If it's the wrong
        /// one, the result is wrong. Look at it first, without --apply.
        #[arg(long, value_name = "FORMAT")]
        assume_log_format: Option<LogFormat>,
        /// Only give up a lost file with limits that clients set, so that the server starts without it.
        ///
        /// With --apply, this puts an empty file in its place. Points are deleted that the limits in the lost file
        /// would have kept, so restore it from a backup if you can. A file that exists is never changed, even if it
        /// is damaged.
        #[arg(
            long,
            value_name = "FILE",
            value_enum,
            conflicts_with_all = ["drop_unknown_records", "assume_log_format"]
        )]
        without: Option<LostFile>,
        /// Only give up the points of a segment that can't be read, for good. Can be given several times.
        ///
        /// `repair` without options lists the numbers. Without --apply, this only says what would be lost. With it,
        /// answers no longer say that these points may be missing. Restore a backup instead if one has them. A segment
        /// is refused while its points may still be intact, such as without the rights to read it.
        #[arg(
            long,
            value_name = "SEGMENT",
            conflicts_with_all = ["drop_unknown_records", "assume_log_format", "without"]
        )]
        accept_loss: Vec<u64>,
    },
    /// Bring every file of a stopped server to the newest formats at once.
    ///
    /// Nobody has to: a new version reads the files of earlier ones, and writes its own formats as it goes. Without
    /// --apply, this only shows what it would do. It stops below `min_free_disk_bytes`, can be interrupted at any step and
    /// run again, and changes nothing if a file is damaged: run `repair` first then. Exits with 0 when everything has the
    /// newest format, or nothing was asked to change, and with 1 on errors.
    Migrate {
        /// Change the files.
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
    /// Print the changes that an old primary set aside before it followed a new one, as commands.
    ///
    /// The file is in the directory `replaced` of its data directory. Nothing is sent, and no setting is needed:
    /// somebody may have written a newer value since, so decide which commands to send again. Exits with 0, and with
    /// 1 if the file can't be read or is damaged.
    Changes {
        /// The file, such as replaced/3-20261216T104500Z.changes.
        file: PathBuf,
    },
    /// Read every byte of a backup, and say whether it can be restored.
    ///
    /// Nothing is changed, and no setting is needed. Exits with 0 if it can be restored, with 3 if it can and has
    /// damaged blocks that were already in the database or lacks points that couldn't be read then, and with 1 if
    /// it can't.
    CheckBackup {
        /// The directory with the backup, which has a file BACKUP.
        path: PathBuf,
    },
    /// Create a database from a backup, in a data directory that is empty or doesn't exist.
    ///
    /// Give the same settings as to the server, above all --data-dir. The backup is checked first and stays as it
    /// is. Exits with 0 if it was restored, with 3 if it was and has damaged blocks that were already in the
    /// database or lacks points that couldn't be read then, and with 1 if it wasn't.
    Restore {
        /// The directory with the backup, which has a file BACKUP.
        path: PathBuf,
        /// Also copy points that have expired. They stay hidden, and the server deletes them soon after its start,
        /// unless their limits are changed before.
        #[arg(long)]
        keep_expired: bool,
        /// Restore what is left of a backup that was damaged since it was made, which is otherwise refused.
        ///
        /// Damaged segments are copied as they are for `repair`, and those that can't be opened are left out. A backup
        /// whose DELETIONS is damaged is still refused, since deleted points would be visible again.
        #[arg(long)]
        allow_damage: bool,
        /// Also restore without these files if they are missing or damaged. The limits in them are lost, and no
        /// point is left out because it has expired.
        #[arg(
            long,
            value_name = "FILE",
            value_enum,
            value_delimiter = ',',
            requires = "allow_damage"
        )]
        without: Vec<LostFile>,
        /// Also replay the changes after the backup from the logs of this data directory, the one the backup was made
        /// of. It must have archived logs (`log_archive_max_bytes`), its server mustn't run, and it is only read.
        /// Without --until, everything is restored, to the last intact write.
        #[arg(long, value_name = "DIRECTORY")]
        logs: Option<PathBuf>,
        /// Stop in front of the first mark in the logs that is later than this time in UTC, such as
        /// 2026-12-14T13:59:00Z. Marks are usually a second apart.
        #[arg(
            long,
            value_name = "TIME",
            requires = "logs",
            conflicts_with = "until_position"
        )]
        until: Option<String>,
        /// Stop at a place that a restore printed, as LOG:BYTE.
        #[arg(long, value_name = "LOG:BYTE", requires = "logs")]
        until_position: Option<String>,
    },
}

/// A file that the server can do without, if somebody decides so.
#[derive(Clone, Copy, Debug, ValueEnum)]
#[value(rename_all = "UPPER")]
enum LostFile {
    /// Limits set with RETENTION SET, and rollups.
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

#[derive(Clone, Copy, Debug, ValueEnum)]
enum LogFormat {
    /// The one that earlier versions of Nova wrote, without a start.
    Earlier,
    /// The one with a start.
    Current,
}

/// See [`heaps`].
#[cfg(all(target_os = "linux", not(sanitized)))]
#[global_allocator]
static ALLOCATOR: heaps::Allocator = tikv_jemallocator::Jemalloc;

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
    if let Some(Command::Password { user, rights }) = arguments.command {
        let password = Password::generate()?;
        if let Some(user) = user {
            let entry = describe_user(&user, &rights, &password)?;
            println!("# The password of this user is shown only now:");
            println!("# {}", password.reveal());
            println!(
                "# Add the rest to the file in users_file. A running server uses it after 20 seconds."
            );
            print!("{entry}");
        } else {
            println!("{}", password.reveal());
        }
        return Ok(ExitCode::SUCCESS);
    }
    if let Some(Command::CheckBackup { path }) = &arguments.command {
        return backup_commands::check(path);
    }
    if let Some(Command::Changes { file }) = &arguments.command {
        print_changes(file, &mut io::stdout().lock())?;
        return Ok(ExitCode::SUCCESS);
    }
    let (config, warnings) = load_config(
        arguments.config.as_deref(),
        &std::env::vars_os().collect(),
        &options,
    )?;
    let runtime = start_runtime(&config.limits).context("failed to start the threads")?;
    runtime.block_on(execute(arguments.command, config, warnings))
}

/// Creates a database from a backup, and records who allowed what to be lost.
fn restore(
    config: &ServerConfig,
    path: &Path,
    keep_expired: bool,
    allow_damage: bool,
    without: &[LostFile],
    logs: Option<&RestoreLogs>,
) -> anyhow::Result<ExitCode> {
    check_audit_file(&config.audit, &config.data_dir)?;
    let mut command = format!("restore {}", path.display());
    if let Some(logs) = logs {
        let _ = write!(command, " --logs {}", logs.directory.display());
        match logs.until {
            Until::End => {}
            Until::Time(ms) => {
                let _ = write!(command, " --until {}", UtcTime::from_millis(ms));
            }
            Until::Position { log, byte } => {
                let _ = write!(command, " --until-position {log}:{byte}");
            }
        }
    }
    if allow_damage {
        command.push_str(" --allow-damage");
    }
    for file in without {
        command.push_str(match file {
            LostFile::Rules => " --without RULES",
            LostFile::Descriptions => " --without DESCRIPTIONS",
        });
    }
    let allow_damage = allow_damage.then(|| AllowDamage {
        without_rules: without.iter().any(|file| matches!(file, LostFile::Rules)),
        without_descriptions: without
            .iter()
            .any(|file| matches!(file, LostFile::Descriptions)),
    });
    let result = backup_commands::restore(path, config, keep_expired, allow_damage, logs);
    if let Ok((_, lost)) = &result
        && !lost.is_empty()
    {
        let _ = write!(command, ": lacks {}", lost.join(", "));
    }
    record_offline(&config.audit, command, result.is_ok());
    result.map(|(code, _)| code)
}

/// Returns the logs that a restore carries out after its backup, if any.
fn restore_logs(
    directory: Option<PathBuf>,
    until: Option<&str>,
    position: Option<&str>,
) -> anyhow::Result<Option<RestoreLogs>> {
    let Some(directory) = directory else {
        return Ok(None);
    };
    let until = restore_until(until, position)?;
    Ok(Some(RestoreLogs { directory, until }))
}

/// Returns where a restore with logs stops.
fn restore_until(until: Option<&str>, position: Option<&str>) -> anyhow::Result<Until> {
    if let Some(text) = until {
        let Some(time) = UtcTime::parse(text) else {
            bail!("--until must be a time in UTC, such as 2026-12-14T13:59:00Z, not {text}");
        };
        return Ok(Until::Time(time.to_millis()));
    }
    if let Some(text) = position {
        let place = text
            .split_once(':')
            .and_then(|(log, byte)| Some((log.parse().ok()?, byte.parse().ok()?)));
        let Some((log, byte)) = place else {
            bail!(
                "--until-position must be LOG:BYTE as a restore printed it, such as 12:81234, not {text}"
            );
        };
        return Ok(Until::Position { log, byte });
    }
    Ok(Until::End)
}

/// Gives up segments that can't be read, and records which.
fn give_up_segments(
    config: &ServerConfig,
    mut segments: Vec<u64>,
    apply: bool,
) -> anyhow::Result<ExitCode> {
    segments.sort_unstable();
    segments.dedup();
    let result = repair_command::accept_loss(&config.data_dir, &segments, apply);
    if apply {
        let segments = segments.iter();
        let options: Vec<_> = segments
            .map(|segment| format!("--accept-loss {segment}"))
            .collect();
        let options = options.join(" ");
        let command = format_args!("repair --apply {options}");
        record_offline(&config.audit, command, result.is_ok());
    }
    result
}

/// Checks the settings as a start would, and says what they mean.
async fn check_config(config: &ServerConfig, warnings: Vec<String>) -> anyhow::Result<ExitCode> {
    for warning in warnings {
        println!("warning: {warning}");
    }
    prepare(config).await?;
    if let Some(note) = &config.memory_note {
        println!("{note}.");
    }
    println!("{}.", config.limits.concurrent_queries());
    println!("The settings are valid.");
    Ok(ExitCode::SUCCESS)
}

async fn execute(
    command: Option<Command>,
    config: ServerConfig,
    warnings: Vec<String>,
) -> anyhow::Result<ExitCode> {
    match command {
        Some(Command::Repair {
            apply,
            drop_unknown_records,
            assume_log_format,
            without,
            accept_loss,
        }) => {
            check_audit_file(&config.audit, &config.data_dir)?;
            if !accept_loss.is_empty() {
                return give_up_segments(&config, accept_loss, apply);
            }
            let (directory, retention) = (&config.data_dir, config.engine.retention);
            if let Some(file) = without {
                let file = file.into();
                let result = repair_command::run_without(directory, retention, file, apply);
                if apply {
                    let command = format_args!("repair --apply, without {file}");
                    record_offline(&config.audit, command, result.is_ok());
                }
                return result;
            }
            let options = RepairOptions {
                unknown: if drop_unknown_records {
                    UnknownRecords::Drop
                } else {
                    UnknownRecords::Refuse
                },
                unclear: match assume_log_format {
                    Some(LogFormat::Earlier) => UnclearStart::AssumeEarlierFormat,
                    Some(LogFormat::Current) => UnclearStart::AssumeCurrentFormat,
                    None => UnclearStart::Refuse,
                },
            };
            let result = repair_command::run(directory, retention, apply, options);
            if apply {
                let command = if drop_unknown_records {
                    "repair --apply --drop-unknown-records"
                } else {
                    "repair --apply"
                };
                record_offline(&config.audit, command, result.is_ok());
            }
            return result;
        }
        Some(Command::Migrate { apply }) => {
            return migrate_command::run(&config, apply);
        }
        Some(Command::Segments { series }) => {
            return segments_command::run(&config.data_dir, series);
        }
        Some(Command::Restore {
            path,
            keep_expired,
            allow_damage,
            without,
            logs,
            until,
            until_position,
        }) => {
            let logs = restore_logs(logs, until.as_deref(), until_position.as_deref())?;
            return restore(
                &config,
                &path,
                keep_expired,
                allow_damage,
                &without,
                logs.as_ref(),
            );
        }
        Some(Command::CheckConfig) => return check_config(&config, warnings).await,
        Some(Command::Password { .. } | Command::CheckBackup { .. } | Command::Changes { .. })
        | None => {}
    }
    for warning in warnings {
        warn!("{warning}");
    }
    if let Some(note) = &config.memory_note {
        info!("{note}");
    }
    info!(allocator = %heaps::describe(), "what keeps Nova's memory");
    if config.engine.durability == Durability::Fast {
        info!(
            max_unsynced = ?config.engine.max_unsynced,
            "writes are confirmed before they are on the disk: if this machine loses power, those of the last moments \
             are lost, as with Redis. If only Nova ends, none are. With durability = \"group\", writes wait for the disk"
        );
    }

    run(config).await?;
    Ok(ExitCode::SUCCESS)
}

/// What the server needs before it opens the database.
struct Prepared {
    files: Files,
    users: Users,
    certificate: Option<Certificate>,
    plain: Option<Place>,
    encrypted: Option<Place>,
    http: Option<Place>,
    status: Option<Place>,
}

/// Checks everything that can be checked without changing anything.
async fn prepare(config: &ServerConfig) -> anyhow::Result<Prepared> {
    let files = Files::new(
        config.password_file.clone(),
        std::env::var(PASSWORD_VARIABLE),
        config.users_file.clone(),
        certificate_files(config)?,
    )?;
    let users = files.users()?;
    let certificate = files.certificate()?;
    check_http(config.http_listen.is_some())?;

    let plain = (config.listen != OFF).then_some(config.listen.as_str());
    ensure!(
        plain.is_some() || config.tls_listen.is_some(),
        "listen can only be {OFF} if tls_listen is set"
    );
    let plain = Place::look_up("listen", plain).await?;
    let encrypted = Place::look_up("tls_listen", config.tls_listen.as_deref()).await?;
    let http = Place::look_up("http_listen", config.http_listen.as_deref()).await?;
    let status = Place::look_up("status_listen", config.status_listen.as_deref()).await?;
    let places = [&plain, &encrypted, &http, &status];
    let mut places: Vec<_> = places.into_iter().flatten().collect();
    while let Some(place) = places.pop() {
        for other in &places {
            ensure!(
                !place.overlaps(other),
                "{} can't be used: {} is also the address in {}",
                place.setting,
                place.text,
                other.setting
            );
        }
    }

    let needs_login = !users.is_empty();
    for place in [&plain, &encrypted, &http].into_iter().flatten() {
        check_exposure(&place.addresses, needs_login, config.allow_without_password)?;
        if !place.is_reachable() {
            continue;
        }
        let (setting, address) = (place.setting, &place.text);
        if !needs_login {
            warn!(
                setting,
                address,
                "there is no password: everyone who can connect may read and change all data"
            );
        }
        let is_encrypted = setting == "tls_listen" || (setting == "http_listen" && config.http_tls);
        if !is_encrypted {
            warn!(
                setting,
                address,
                "connections to this address aren't encrypted: everyone on the way can read passwords and data"
            );
        }
    }
    if let Some(place) = &status
        && place.is_reachable()
    {
        if !needs_login || config.status_allow_without_password {
            warn!(
                status_listen = place.text,
                "everyone who can connect to the status address may read it"
            );
        } else if !config.status_tls {
            warn!(
                status_listen = place.text,
                "connections to the status address aren't encrypted: everyone on the way can read the password"
            );
        }
    }
    if let Some(directory) = &config.backup_dir
        && let Some(warning) = check_backup_directory(directory, &config.data_dir)?
    {
        warn!("{warning}");
    }
    check_audit_file(&config.audit, &config.data_dir)?;
    Ok(Prepared {
        files,
        users,
        certificate,
        plain,
        encrypted,
        http,
        status,
    })
}

/// Returns where the certificate and its key are, if the settings name them.
fn certificate_files(config: &ServerConfig) -> anyhow::Result<Option<(PathBuf, PathBuf)>> {
    let is_needed = config.tls_listen.is_some() || config.http_tls || config.status_tls;
    let files = match (&config.tls_cert_file, &config.tls_key_file) {
        (Some(certificate), Some(key)) => (certificate.clone(), key.clone()),
        (None, None) => {
            ensure!(
                !is_needed,
                "encrypted connections need a certificate. Set tls_cert_file and tls_key_file"
            );
            return Ok(None);
        }
        (Some(_), None) => bail!("tls_cert_file also needs tls_key_file"),
        (None, Some(_)) => bail!("tls_key_file also needs tls_cert_file"),
    };
    if !is_needed {
        warn!(
            "nothing is encrypted with the certificate. Set tls_listen, http_tls, or status_tls to use it"
        );
    }
    Ok(Some(files))
}

/// An address to listen on that was looked up.
struct Place {
    setting: &'static str,
    /// The value of the setting.
    text: String,
    addresses: Vec<SocketAddr>,
}

impl Place {
    /// Looks up the value of a setting, if it has one.
    async fn look_up(setting: &'static str, text: Option<&str>) -> anyhow::Result<Option<Self>> {
        let Some(text) = text else {
            return Ok(None);
        };
        Ok(Some(Self {
            setting,
            text: text.to_owned(),
            addresses: resolve(setting, text).await?,
        }))
    }

    fn is_reachable(&self) -> bool {
        self.addresses.iter().any(is_reachable)
    }

    /// Returns whether both can be the same address. With port 0, the system chooses another one each time.
    fn overlaps(&self, other: &Self) -> bool {
        let is_same =
            |address: &SocketAddr| address.port() != 0 && other.addresses.contains(address);
        self.addresses.iter().any(is_same)
    }

    fn try_it(&self) -> anyhow::Result<()> {
        try_address(&self.addresses).map_err(|error| self.explain(error))
    }

    /// Listens on the first address that is free. They were looked up before, so that the name can't stand for others by
    /// now.
    async fn bind(&self) -> anyhow::Result<TcpListener> {
        let bound = TcpListener::bind(&*self.addresses).await;
        bound.map_err(|error| self.explain(error))
    }

    /// Says what to do if another program has the address, which is usually a server that runs already.
    fn explain(&self, error: io::Error) -> anyhow::Error {
        let address = &self.text;
        let text = if error.kind() == ErrorKind::AddrInUse {
            format!(
                "another program uses {address} already, maybe another Nova server. Stop it, or choose another \
                 address with --{}",
                self.setting.replace('_', "-")
            )
        } else {
            format!("failed to listen on {address}")
        };
        anyhow::Error::new(error).context(text)
    }
}

/// Serves the database until the process is asked to stop.
/// The settings for replication, with what the rest of the configuration says about this server.
fn replication_settings(config: &ServerConfig) -> ReplicationSettings {
    let mut settings = config.replication.clone();
    // The addresses tell which of the voters this server is.
    settings.failover.listen = [Some(&config.listen), config.tls_listen.as_ref()]
        .into_iter()
        .flatten()
        .cloned()
        .collect();
    // A copy from the primary is checked with the same limits as the database.
    settings.disk = config.engine.disk;
    settings
}

async fn run(config: ServerConfig) -> anyhow::Result<()> {
    // The database stays untouched if this fails.
    let prepared = prepare(&config).await?;
    let Prepared {
        files,
        users,
        certificate,
        plain,
        encrypted,
        http,
        status,
    } = prepared;

    // Register handlers before reporting readiness, so an early signal still shuts down cleanly.
    let shutdown = shutdown_signal()?;
    let monitor = Arc::new(Monitor::new(&config.audit));
    let access = Access::new(&users)?;
    tokio::spawn(files.watch(access.clone(), certificate.clone(), Arc::clone(&monitor)));
    // Before opening the engine, since replaying logs can take a while.
    if let Some(place) = &status {
        let listener = place.bind().await?;
        info!(status_address = %listener.local_addr()?, "Nova answers status requests");
        let is_open = !place.is_reachable() || config.status_allow_without_password;
        let address = StatusAddress {
            listener,
            access: (!is_open).then(|| access.clone()),
            certificate: certificate.clone().filter(|_| config.status_tls),
            allow_any_host: config.allow_without_password || config.status_allow_without_password,
        };
        tokio::spawn(serve_status(address, Arc::clone(&monitor)));
    }
    // If another program has an address, the database stays untouched, and nobody waits for its logs.
    for place in [&plain, &encrypted, &http].into_iter().flatten() {
        place.try_it()?;
    }
    tokio::pin!(shutdown);
    let replication_settings = replication_settings(&config);
    if replication_settings.failover.witness && config.http_listen.is_some() {
        bail!("a witness has no data, so it answers no HTTP requests. Remove http_listen");
    }
    // A replica starts again here once it received a copy of the whole database from its primary.
    loop {
        let opened =
            open_when_there_is_room(&config, &replication_settings, &monitor, shutdown.as_mut())
                .await?;
        let Some((replication, engine)) = opened else {
            return Ok(());
        };
        let engine = Arc::new(engine);
        let replication = replication.map(|prepared| Hub::start(prepared, &engine));
        if let Some(directory) = &config.backup_dir {
            engine.set_backup_directory(directory.clone());
            let engine = Arc::clone(&engine);
            // Its disk can be slow or away, which is no reason to wait.
            thread::spawn(move || {
                if let Err(error) = engine.find_newest_backup() {
                    warn!(%error, "can't look for the newest backup");
                }
            });
        }
        info!(data_dir = %config.data_dir.display(), "opened the database");
        let mut addresses = Addresses::default();
        if let Some(place) = &plain {
            addresses.plain = Some(place.bind().await?);
        }
        // Without the feature, there is never a certificate.
        #[cfg(feature = "tls")]
        if let (Some(place), Some(certificate)) = (&encrypted, &certificate) {
            addresses.encrypted = Some((place.bind().await?, certificate.clone()));
        }
        if let Some(place) = &http {
            addresses.http = Some(HttpAddress {
                listener: place.bind().await?,
                certificate: certificate.clone().filter(|_| config.http_tls),
                max_body_bytes: config.http_max_body_bytes,
                allow_any_host: config.allow_without_password,
            });
        }

        if !config.no_banner {
            let main = plain.as_ref().or(encrypted.as_ref());
            print_banner(
                main.map_or(&config.listen, |place| &place.text),
                &config.data_dir,
            );
        }

        let limits = config.limits;
        info!("{}", limits.concurrent_queries());
        serve_replicated(
            addresses,
            Arc::clone(&engine),
            limits,
            access.clone(),
            Arc::clone(&monitor),
            replication.clone(),
            shutdown.as_mut(),
        )
        .await?;
        if !replication.is_some_and(|hub| hub.starts_again()) {
            return Ok(());
        }
        close_engine(engine).await?;
    }
}

/// How often a start that waits for room on the disk says so again.
const SAY_AGAIN: Duration = Duration::from_secs(300);
/// How often a start that waits for room on the disk looks at the free space.
const LOOK_AGAIN: Duration = Duration::from_secs(1);
/// The longest that a start that waits for room tries again after, if no space was freed meanwhile.
const LONGEST_WAIT: Duration = Duration::from_secs(60);

/// Prepares replication and opens the database. A disk without room for what that writes first, such as the state of
/// replication at the first start with it, doesn't end the server, which would need a person to start it again. It
/// uses the space kept for a full disk, if there is any, and otherwise waits until there is room. Returns `None` if
/// the server is asked to stop meanwhile.
///
/// A failed attempt may have read all the indexes and logs of a large database first, so the next one doesn't come at
/// once. The free space is looked at every second, which costs nothing, and the start tries again as soon as more is
/// free than when it failed. Without that, it tries again after as long as the failed attempt took, from a second up
/// to a minute.
async fn open_when_there_is_room<F: Future<Output = anyhow::Result<()>>>(
    config: &ServerConfig,
    settings: &ReplicationSettings,
    monitor: &Monitor,
    mut shutdown: std::pin::Pin<&mut F>,
) -> anyhow::Result<Option<(Option<nova_server::Prepared>, Engine)>> {
    let directory = &config.data_dir;
    let mut said: Option<std::time::Instant> = None;
    loop {
        let began = std::time::Instant::now();
        let opened = prepare_replication(directory, settings).and_then(|replication| {
            let engine = open_engine(config, replication.as_ref(), settings)?;
            Ok((replication, engine))
        });
        let error = match opened {
            Ok(opened) => {
                if said.is_some() {
                    info!("there is room on the disk again, so the start goes on");
                    monitor.wait_for_room(None);
                }
                return Ok(Some(opened));
            }
            Err(error) if is_disk_full(&error) => error,
            Err(error) => return Err(error),
        };
        let took = began.elapsed();
        match nova_engine::release_reserve(directory) {
            Ok(true) => continue,
            Ok(false) => {}
            // A new directory without room even for its lock file has no reserve either.
            Err(locking) => {
                let locking = anyhow::Error::new(locking);
                if !is_disk_full(&locking) {
                    return Err(locking);
                }
            }
        }
        let free = nova_engine::free_disk_bytes(directory);
        let wait = took.clamp(LOOK_AGAIN, LONGEST_WAIT);
        let why = format!("{error:#}");
        if said.is_none_or(|at| at.elapsed() >= SAY_AGAIN) {
            warn!(
                free_bytes = free.unwrap_or(0),
                needed = %why,
                retry_after_seconds = wait.as_secs(),
                see = "docs/guides/problems/disk-full.md",
                "the disk is full, so the start waits until there is room, and tries again as soon as more is free"
            );
            said = Some(std::time::Instant::now());
        }
        monitor.wait_for_room(Some(why));
        let waited = std::time::Instant::now();
        loop {
            tokio::select! {
                () = tokio::time::sleep(LOOK_AGAIN) => {}
                stopped = shutdown.as_mut() => {
                    stopped?;
                    return Ok(None);
                }
            }
            if tries_again(
                free,
                nova_engine::free_disk_bytes(directory),
                took,
                waited.elapsed(),
            ) {
                break;
            }
        }
    }
}

/// Whether a start that failed for lack of room tries again: as soon as more is free than when it failed, and
/// otherwise once it has waited as long as the failed attempt took, at least a second and at most a minute, in case
/// the free space was misread. `free` is what was free when it failed, and `now` what is free now, if known.
fn tries_again(free: Option<u64>, now: Option<u64>, took: Duration, waited: Duration) -> bool {
    let freed = free.zip(now).is_some_and(|(then, now)| now > then);
    freed || waited >= took.clamp(LOOK_AGAIN, LONGEST_WAIT)
}

/// Whether something failed because the disk is full.
fn is_disk_full(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == ErrorKind::StorageFull)
    })
}

/// Opens the database with what replication has to tell it before, and says what to do if its logs are damaged.
fn open_engine(
    config: &ServerConfig,
    replication: Option<&nova_server::Prepared>,
    settings: &ReplicationSettings,
) -> anyhow::Result<Engine> {
    let directory = &config.data_dir;
    let mut options = config.engine;
    set_engine_options(replication, directory, settings, &mut options)?;
    Engine::open_with_options(directory, options).map_err(|error| {
        let damaged = error.is_log_damage();
        let error = anyhow::Error::new(error).context(format!(
            "failed to open the database in {}",
            directory.display()
        ));
        if damaged {
            error.context(format!(
                "the log is damaged; run `nova-server repair --data-dir {}` to see what can be \
                 recovered",
                directory.display()
            ))
        } else {
            error
        }
    })
}

/// Closes the database once nothing else uses it, so that its files can be replaced.
async fn close_engine(engine: Arc<Engine>) -> anyhow::Result<()> {
    let mut engine = engine;
    for _ in 0..600 {
        match Arc::try_unwrap(engine) {
            Ok(engine) => {
                tokio::task::spawn_blocking(move || drop(engine)).await?;
                return Ok(());
            }
            Err(shared) => engine = shared,
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    bail!(
        "the database is still in use after a minute, so the copy from the primary can't go in place now. It goes in \
         place when the server starts again"
    )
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

    use std::time::Duration;

    use super::{ErrorKind, tries_again, try_address};

    #[test]
    fn a_start_that_waits_for_room_tries_again_once_more_is_free_or_after_as_long_as_it_took() {
        let second = Duration::from_secs(1);
        let (free, more) = (Some(4096), Some(8192));
        // More free than when it failed: at once, however long the attempt took.
        assert!(tries_again(free, more, 30 * second, second));
        // As much or less: only after as long as the attempt took.
        for now in [free, Some(0), None] {
            assert!(!tries_again(free, now, 30 * second, 29 * second));
            assert!(tries_again(free, now, 30 * second, 30 * second));
        }
        // At least a second, and at most a minute.
        assert!(!tries_again(
            free,
            free,
            Duration::from_millis(10),
            Duration::from_millis(999)
        ));
        assert!(tries_again(free, free, Duration::from_millis(10), second));
        assert!(!tries_again(free, free, 600 * second, 59 * second));
        assert!(tries_again(free, free, 600 * second, 60 * second));
        // What was free when it failed isn't known: only the time counts.
        assert!(!tries_again(None, more, 30 * second, second));
    }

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
