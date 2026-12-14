//! Measures acknowledged write throughput and latency over Nova's TCP protocol.
//!
//! By default each client keeps one request in flight and sends the next as soon as the previous
//! one is acknowledged. The results then show the most the server can sustain at a given number of
//! clients. `--rate` sends requests on a schedule instead, which shows the latency of a server
//! running below capacity.

mod client;
mod compare;
mod dataset;
mod load;
mod local_server;
mod report;

use std::{env, fs, net::SocketAddr, path::PathBuf, process::ExitCode, time::Duration};

use anyhow::{Context, ensure};
use clap::{Args, Parser, Subcommand, value_parser};

use client::{ServerInfo, options, server_info};
use dataset::{Dataset, Order};
use load::{Scenario, Workload};
use local_server::{LocalServer, ServerSettings};
use nova_client::Options;
use nova_server::{PASSWORD_VARIABLE, read_password};
use report::{Report, ScenarioResult, ServerUsage};

#[derive(Debug, Parser)]
#[command(
    name = "nova-bench",
    version,
    about = "Nova load benchmark",
    args_conflicts_with_subcommands = true
)]
struct Arguments {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    load: LoadArguments,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Compare two JSON results of the same workload.
    ///
    /// Exits with 0 if nothing worsened beyond the threshold, 2 if throughput or latency did, and 1
    /// on errors.
    Compare {
        /// Result to compare against.
        baseline: PathBuf,
        /// Result to judge.
        candidate: PathBuf,
        /// How much worse a figure may be, in percent. Choose more than the difference between
        /// repeated runs of the same build.
        #[arg(long, default_value_t = 10.0)]
        threshold: f64,
    },
    /// Run the temporary server that a benchmark measures.
    #[command(hide = true)]
    Serve {
        data_directory: PathBuf,
        #[command(flatten)]
        settings: ServerSettings,
    },
}

#[derive(Debug, Args)]
struct LoadArguments {
    /// Benchmark a running server instead of a temporary one. This writes generated metrics to its
    /// database. If it has a password, set `NOVA_PASSWORD_FILE` or `NOVA_PASSWORD`.
    #[arg(long, conflicts_with_all = ["durability", "max_unsynced_ms", "shards"])]
    address: Option<SocketAddr>,
    #[command(flatten)]
    server: ServerSettings,
    /// Where to create temporary databases. Must be on the storage device being measured.
    #[arg(long, default_value = "target/nova-bench")]
    data_dir: PathBuf,
    /// Numbers of concurrent clients to test.
    #[arg(long, value_delimiter = ',', default_value = "1,4,16")]
    clients: Vec<usize>,
    /// Numbers of points per request to test. One uses `WRITE`, more use `BATCH`. Defaults to
    /// 1,10,37, or to 1,10,20 for datasets with longer metric names.
    #[arg(long, value_delimiter = ',')]
    batch_sizes: Vec<usize>,
    /// How long to measure each combination, in seconds.
    #[arg(long, default_value_t = 10)]
    seconds: u64,
    /// How long to run each combination before measuring, in seconds.
    #[arg(long, default_value_t = 1)]
    warmup_seconds: u64,
    /// Also write the results to this file as JSON.
    #[arg(long)]
    json: Option<PathBuf>,
    /// Also write the longest wait of every second to this file as CSV, to find out what the server did then.
    #[arg(long)]
    longest_waits: Option<PathBuf>,
    /// Data to write.
    #[arg(long, value_enum, default_value_t)]
    dataset: Dataset,
    /// Whether some points arrive late.
    #[arg(long, value_enum, default_value_t)]
    order: Order,
    /// Seed for the generated data.
    #[arg(long, default_value_t = 0)]
    seed: u64,
    /// Send this many write requests per second across all clients, instead of sending each as soon
    /// as the previous one is acknowledged. Latency then counts from when a request was due.
    #[arg(long, value_parser = value_parser!(u32).range(1..=1_000_000))]
    rate: Option<u32>,
    /// Send the requests of --rate in bursts of this many, at the same average rate.
    #[arg(long, requires = "rate", default_value_t = 1, value_parser = value_parser!(u32).range(1..))]
    burst: u32,
    /// Clients that repeatedly read recent data with `RANGE` while the others write.
    #[arg(long, default_value_t = 0)]
    readers: usize,
}

impl LoadArguments {
    const fn workload(&self) -> Workload {
        Workload {
            dataset: self.dataset,
            order: self.order,
            seed: self.seed,
            rate: self.rate,
            burst: self.burst,
            readers: self.readers,
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<ExitCode> {
    let arguments = Arguments::parse();
    match arguments.command {
        Some(Command::Compare {
            baseline,
            candidate,
            threshold,
        }) => compare::compare(&baseline, &candidate, threshold),
        Some(Command::Serve {
            data_directory,
            settings,
        }) => {
            local_server::serve(&data_directory, settings).await?;
            Ok(ExitCode::SUCCESS)
        }
        None => {
            measure(arguments.load).await?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Runs every combination of the requested settings and reports the results.
async fn measure(mut arguments: LoadArguments) -> anyhow::Result<()> {
    if arguments.batch_sizes.is_empty() {
        arguments.batch_sizes = arguments.dataset.default_batch_sizes().to_vec();
    }
    ensure!(arguments.seconds > 0, "--seconds must be at least 1");
    ensure!(
        arguments
            .clients
            .iter()
            .chain(&arguments.batch_sizes)
            .all(|&count| count > 0),
        "--clients and --batch-sizes must be at least 1"
    );
    if cfg!(debug_assertions) {
        eprintln!("warning: this is a debug build; use --release for meaningful results");
    }

    // A server that this program starts itself has no password.
    let running_server = match arguments.address {
        Some(address) => {
            let file = env::var_os("NOVA_PASSWORD_FILE").map(PathBuf::from);
            let password = read_password(file.as_deref(), env::var(PASSWORD_VARIABLE))?;
            Some([options(address, password.as_ref())])
        }
        None => None,
    };

    let mut report: Option<Report> = None;
    for &batch_size in &arguments.batch_sizes {
        for &clients in &arguments.clients {
            let scenario = Scenario {
                clients,
                batch_size,
                warmup: Duration::from_secs(arguments.warmup_seconds),
                duration: Duration::from_secs(arguments.seconds),
                workload: arguments.workload(),
            };
            let (server, result) = match &running_server {
                Some(server) => {
                    let (result, _) = load::run(server, scenario).await?;
                    (server_info(server).await?, result)
                }
                // A fresh database per scenario keeps earlier runs from affecting later ones.
                None => run_on_new_server(&arguments, scenario).await?,
            };

            let report = report.get_or_insert_with(|| {
                let report = Report::new(
                    server.build,
                    arguments.address.is_none().then_some(arguments.server),
                    arguments.seconds,
                    arguments.workload(),
                );
                report.print_header();
                report
            });
            result.print();
            report.results.push(result);
        }
    }

    if let (Some(path), Some(report)) = (arguments.longest_waits, &report) {
        let rows = report.results.iter().map(ScenarioResult::longest_wait_rows);
        let csv = ScenarioResult::LONGEST_WAITS_HEADER.to_owned() + &rows.collect::<String>();
        fs::write(&path, csv).with_context(|| format!("failed to write {}", path.display()))?;
    }
    if let (Some(path), Some(report)) = (arguments.json, report) {
        let json = serde_json::to_string_pretty(&report)?;
        fs::write(&path, json + "\n")
            .with_context(|| format!("failed to write {}", path.display()))?;
    }
    Ok(())
}

/// Runs a scenario on a server of its own, then restarts it to measure recovery. Every acknowledged
/// point must be there both times.
async fn run_on_new_server(
    arguments: &LoadArguments,
    scenario: Scenario,
) -> anyhow::Result<(ServerInfo, ScenarioResult)> {
    let mut server = LocalServer::start(&arguments.data_dir, arguments.server)?;
    let (mut result, acknowledged) = load::run(&server.options(), scenario).await?;
    // Read usage first, because counting points also takes processor time.
    let process = server
        .process_usage()
        .inspect_err(|error| eprintln!("warning: server usage is unknown: {error:#}"))
        .ok();
    let info = server_with_points(&server.options(), acknowledged).await?;

    let restart = server.restart()?;
    server_with_points(&server.options(), acknowledged)
        .await
        .context("after a restart")?;
    server.stop()?;

    result.server_usage = Some(ServerUsage {
        memory_bytes: process.as_ref().map(|usage| usage.memory_bytes),
        cpu_seconds: process.as_ref().map(|usage| usage.cpu_seconds),
        database_bytes: restart.database_bytes,
        restart_ms: restart.duration.as_secs_f64() * 1000.0,
    });
    Ok((info, result))
}

async fn server_with_points(servers: &[Options], expected: usize) -> anyhow::Result<ServerInfo> {
    let info = server_info(servers).await?;
    ensure!(
        info.points == expected,
        "server holds {} points, but {expected} were acknowledged",
        info.points
    );
    Ok(info)
}
