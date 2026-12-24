//! A temporary Nova server for benchmarks that don't target a running one.
//!
//! It runs in its own process, so that its memory and processor use can be told apart from the load
//! generator's.

use std::{
    fs,
    io::{self, BufRead, BufReader},
    net::SocketAddr,
    path::Path,
    process::{Child, Command, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, bail, ensure};
use clap::{Args, value_parser};
use nova_engine::{Durability, Engine, EngineOptions};
use nova_server::serve_until_shutdown;
use tempfile::TempDir;
use tokio::{net::TcpListener, sync::watch, task::JoinSet};

use crate::client::Server;

/// The hidden `nova-bench` subcommand that runs [`serve`].
const SERVE_COMMAND: &str = "serve";

/// How to run a temporary server.
#[derive(Args, Clone, Copy, Debug)]
pub struct ServerSettings {
    /// When the temporary server acknowledges writes: always, group, or fast, as the server does by default.
    #[arg(long, default_value_t = Durability::Fast)]
    pub durability: Durability,
    /// How long writes can stay unsynchronized if the durability is fast, in milliseconds.
    #[arg(long, default_value_t = 1000, value_parser = value_parser!(u64).range(1..))]
    pub max_unsynced_ms: u64,
    /// Experimental: run this many independent databases in the temporary server, each with its own
    /// log and writer, and divide the clients among them.
    #[arg(long, default_value_t = 1, value_parser = value_parser!(u32).range(1..=64))]
    pub shards: u32,
    /// Memory for series and points in the temporary server, in MiB, instead of the engine's default. A small limit
    /// shows what happens once new series fill it.
    #[arg(long, value_parser = value_parser!(u64).range(1..))]
    pub max_memory_mib: Option<u64>,
}

/// A server with an empty database, which is deleted afterwards.
pub struct LocalServer {
    /// Declared first, so the process ends before its database is deleted.
    process: ServerProcess,
    directory: TempDir,
    settings: ServerSettings,
}

/// How a server came back after a restart.
pub struct Restart {
    /// Size of the database's files while the server was stopped.
    pub database_bytes: u64,
    /// Time from launching the server until it accepted connections.
    pub duration: Duration,
}

impl LocalServer {
    pub fn start(parent: &Path, settings: ServerSettings) -> anyhow::Result<Self> {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
        let directory = tempfile::tempdir_in(parent)?;
        Ok(Self {
            process: ServerProcess::start(directory.path(), settings)?,
            directory,
            settings,
        })
    }

    /// Returns how to connect to each shard.
    pub fn servers(&self) -> Vec<Server> {
        let addresses = self.process.addresses.iter();
        let server = |&address| Server {
            address,
            password: None,
            encryption: None,
        };
        addresses.map(server).collect()
    }

    /// The server's process.
    pub fn process_id(&self) -> u32 {
        self.process.child.id()
    }

    pub fn process_usage(&self) -> anyhow::Result<ProcessUsage> {
        ProcessUsage::of(self.process.child.id())
    }

    /// Shuts the server down cleanly and starts it again on the same database, at new addresses.
    pub fn restart(&mut self) -> anyhow::Result<Restart> {
        self.process.stop()?;
        let database_bytes = directory_bytes(self.directory.path())?;
        let started = Instant::now();
        self.process = ServerProcess::start(self.directory.path(), self.settings)?;
        Ok(Restart {
            database_bytes,
            duration: started.elapsed(),
        })
    }

    pub fn stop(mut self) -> anyhow::Result<()> {
        self.process.stop()
    }
}

struct ServerProcess {
    child: Child,
    addresses: Vec<SocketAddr>,
}

impl ServerProcess {
    /// Starts a server and waits until it accepts connections.
    fn start(data_directory: &Path, settings: ServerSettings) -> anyhow::Result<Self> {
        let mut child = Command::new(std::env::current_exe()?)
            .arg(SERVE_COMMAND)
            .arg(data_directory)
            .args(["--durability", settings.durability.name()])
            .args(["--max-unsynced-ms", &settings.max_unsynced_ms.to_string()])
            .args(["--shards", &settings.shards.to_string()])
            .args(
                settings
                    .max_memory_mib
                    .map(|mib| ["--max-memory-mib".to_owned(), mib.to_string()])
                    .into_iter()
                    .flatten(),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("failed to start the benchmark server")?;
        let output = child.stdout.take().context("server output is missing")?;
        let mut line = String::new();
        BufReader::new(output).read_line(&mut line)?;
        let addresses: Result<Vec<_>, _> = line.split_whitespace().map(str::parse).collect();
        let expected = settings.shards as usize;
        let Some(addresses) = addresses.ok().filter(|found| found.len() == expected) else {
            // It has reported why on the standard error output, which it shares with this process.
            let _ = child.kill();
            let _ = child.wait();
            bail!("the benchmark server failed to start");
        };
        Ok(Self { child, addresses })
    }

    /// Requests a clean shutdown and waits for it.
    fn stop(&mut self) -> anyhow::Result<()> {
        drop(self.child.stdin.take());
        let status = self.child.wait()?;
        ensure!(status.success(), "the benchmark server failed: {status}");
        Ok(())
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Runs a server for each shard on an unused port, printing the addresses once they accept
/// connections.
///
/// They stop when the standard input closes. That also happens if the process that started them dies,
/// so a benchmark never leaves a server behind.
pub async fn serve(data_directory: &Path, settings: ServerSettings) -> anyhow::Result<()> {
    let mut options = EngineOptions {
        durability: settings.durability,
        max_unsynced: Duration::from_millis(settings.max_unsynced_ms),
        ..EngineOptions::default()
    };
    if let Some(mib) = settings.max_memory_mib {
        options.limits.memory.total_bytes = usize::try_from(mib * 1024 * 1024)?;
    }
    let (shutdown, shutdown_requested) = watch::channel(false);
    let mut addresses = Vec::new();
    let mut shards = JoinSet::new();
    for shard in 0..settings.shards {
        let directory = data_directory.join(format!("shard-{shard}"));
        let engine = Arc::new(Engine::open_with_options(directory, options)?);
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        addresses.push(listener.local_addr()?.to_string());
        let mut shutdown_requested = shutdown_requested.clone();
        let shutdown = async move {
            shutdown_requested.wait_for(|&requested| requested).await?;
            Ok(())
        };
        shards.spawn(serve_until_shutdown(listener, engine, shutdown));
    }
    thread::spawn(move || {
        let _ = io::copy(&mut io::stdin(), &mut io::sink());
        let _ = shutdown.send(true);
    });

    println!("{}", addresses.join(" "));
    while let Some(shard) = shards.join_next().await {
        shard??;
    }
    Ok(())
}

/// Resources that a process has used, as reported by `ps`.
pub struct ProcessUsage {
    pub memory_bytes: u64,
    /// Linux reports this in whole seconds.
    pub cpu_seconds: f64,
}

impl ProcessUsage {
    pub fn of(process: u32) -> anyhow::Result<Self> {
        let output = Command::new("ps")
            .env("LC_ALL", "C")
            .args(["-o", "rss=", "-o", "time=", "-p", &process.to_string()])
            .output()
            .context("failed to run ps")?;
        let text = String::from_utf8_lossy(&output.stdout);
        Self::parse(&text).with_context(|| format!("unexpected output from ps: {text:?}"))
    }

    /// Parses resident memory in KiB, followed by `[[days-]hours:]minutes:seconds`.
    fn parse(text: &str) -> Option<Self> {
        let (memory, time) = text.trim().split_once(' ')?;
        let (days, clock) = time.trim().split_once('-').unwrap_or(("0", time.trim()));
        let seconds = clock.split(':').try_fold(0.0, |total, part| {
            part.parse::<f64>().ok().map(|part| total * 60.0 + part)
        })?;
        Some(Self {
            memory_bytes: memory.parse::<u64>().ok()?.checked_mul(1024)?,
            cpu_seconds: days.parse::<f64>().ok()? * 86_400.0 + seconds,
        })
    }
}

fn directory_bytes(directory: &Path) -> io::Result<u64> {
    let mut total = 0;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let metadata = entry.metadata()?;
        total += if metadata.is_dir() {
            directory_bytes(&entry.path())?
        } else {
            metadata.len()
        };
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{ProcessUsage, directory_bytes};

    #[test]
    fn parses_resource_usage_from_ps() {
        let parse = |text| {
            ProcessUsage::parse(text).map(|usage| {
                let cpu_seconds = format!("{:.2}", usage.cpu_seconds);
                (usage.memory_bytes, cpu_seconds)
            })
        };
        assert_eq!(
            parse("  2976   0:00.02\n"),
            Some((3_047_424, "0.02".into()))
        );
        assert_eq!(parse("1 01:02:03\n"), Some((1024, "3723.00".into())));
        assert_eq!(parse("1 2-01:00:00"), Some((1024, "176400.00".into())));
        assert_eq!(parse(""), None);
        assert_eq!(parse("1 soon"), None);
    }

    #[test]
    fn measures_the_current_process() {
        let usage = ProcessUsage::of(std::process::id()).unwrap();
        assert!(usage.memory_bytes > 0);
    }

    #[test]
    fn database_size_includes_subdirectories() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("a"), [0_u8; 10]).unwrap();
        fs::create_dir(directory.path().join("segments")).unwrap();
        fs::write(directory.path().join("segments/b"), [0_u8; 5]).unwrap();
        assert_eq!(directory_bytes(directory.path()).unwrap(), 15);
    }
}
