//! Measures acknowledged write throughput and latency over Nova's TCP protocol.
//!
//! By default each client keeps one request in flight and sends the next as soon as the previous
//! one is acknowledged. The results then show the most the server can sustain at a given number of
//! clients. `--rate` sends requests on a schedule instead, which shows the latency of a server
//! running below capacity. `--pipeline` keeps more requests in flight, and `--command` sends others
//! than writes.

mod client;
mod compare;
mod dataset;
mod load;
mod local_server;
mod raw;
mod report;

use std::{env, fs, net::SocketAddr, path::PathBuf, process::ExitCode, time::Duration};

use anyhow::{Context, ensure};
use clap::{Args, Parser, Subcommand, value_parser};

use client::{Server, ServerInfo, server_info};
use dataset::{Dataset, Order};
use load::{DiskReads, FloodMode, Process, Scenario, Totals, Workload};
use local_server::{LocalServer, ProcessUsage, ServerSettings};
use nova_client::Encryption;
use nova_server::{PASSWORD_VARIABLE, read_password};
use raw::Command as RequestCommand;
use report::{ClientUsage, Report, ScenarioResult, ServerUsage, per_request};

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
    #[arg(long, conflicts_with_all = ["durability", "max_unsynced_ms", "shards", "max_memory_mib"])]
    address: Option<SocketAddr>,
    /// Encrypt the connections to `--address`, and trust a server with a certificate in this PEM file.
    #[arg(long, value_name = "FILE", requires = "address")]
    tls_ca: Option<PathBuf>,
    /// Begin every encrypted connection with the whole handshake, instead of resuming the session of an earlier one.
    /// With `--command connect`, this shows what resuming saves.
    #[arg(long, requires = "tls_ca")]
    no_resumption: bool,
    #[command(flatten)]
    server: ServerSettings,
    /// Where to create temporary databases. Must be on the storage device being measured.
    #[arg(long, default_value = "target/nova-bench")]
    data_dir: PathBuf,
    /// Numbers of concurrent clients to test.
    #[arg(long, value_delimiter = ',', default_value = "1,4,16")]
    clients: Vec<usize>,
    /// What a client does that creates new series as fast as it can, 50 in each request, in the middle third of the
    /// measurement: nothing (`none`), go on after it is refused (`keep`), stop at the first refusal (`stop`), or delete
    /// older series so that they come and go (`churn`). Each one given is a combination of its own. The results show
    /// the others' writes and reads before, during, and after it, and the memory of a temporary server.
    #[arg(long, value_enum, value_delimiter = ',', default_value = "none")]
    flood: Vec<FloodMode>,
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
    /// Clients that read older points of data written before, such as by an earlier run with --dataset, so that they
    /// come from the disk. Each read is of a random series at a random time. Needs --disk-span-ms.
    #[arg(long, default_value_t = 0, requires = "disk_span_ms")]
    disk_readers: usize,
    /// The data that the clients of --disk-readers read.
    #[arg(long, value_enum, default_value = "financial")]
    disk_dataset: Dataset,
    /// How many clients wrote that data.
    #[arg(long, default_value_t = 16)]
    disk_clients: usize,
    /// How far after its first point every series of that data has points, in milliseconds.
    #[arg(long)]
    disk_span_ms: Option<i64>,
    /// What each request does. `ping` shows what a request costs without any data, `range`, `ts-range`, and
    /// `ts-mrange` read 10,000 points at once, and `connect` opens a new connection for each request.
    #[arg(long, value_enum, default_value_t)]
    command: RequestCommand,
    /// Requests that each client keeps in flight. With more than one, or with another command than `write`, this
    /// program writes the requests itself instead of the client library.
    #[arg(long, default_value_t = 1)]
    pipeline: usize,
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
            disk_reads: match self.disk_span_ms {
                Some(span_ms) if self.disk_readers > 0 => Some(DiskReads {
                    readers: self.disk_readers,
                    dataset: self.disk_dataset,
                    clients: self.disk_clients,
                    span_ms,
                }),
                _ => None,
            },
            command: self.command,
            pipeline: self.pipeline,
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

/// How to encrypt the connections, if at all.
fn encryption(arguments: &LoadArguments) -> anyhow::Result<Option<Encryption>> {
    let Some(file) = &arguments.tls_ca else {
        return Ok(None);
    };
    let encryption = Encryption::trusting(file);
    let encryption = encryption.with_context(|| format!("can't use {}", file.display()))?;
    Ok(Some(if arguments.no_resumption {
        encryption.without_resumption()
    } else {
        encryption
    }))
}

/// Runs every combination of the requested settings and reports the results.
async fn measure(mut arguments: LoadArguments) -> anyhow::Result<()> {
    let writes_batches = arguments.command == RequestCommand::Write;
    if arguments.batch_sizes.is_empty() {
        arguments.batch_sizes = if writes_batches {
            arguments.dataset.default_batch_sizes().to_vec()
        } else {
            vec![1]
        };
    }
    ensure!(arguments.seconds > 0, "--seconds must be at least 1");
    ensure!(arguments.pipeline > 0, "--pipeline must be at least 1");
    ensure!(
        arguments.command != RequestCommand::Connect || arguments.pipeline == 1,
        "--command connect sends one request on each connection, so it needs --pipeline 1"
    );
    ensure!(
        writes_batches || arguments.batch_sizes == [1],
        "only --command write sends several points in one request"
    );
    ensure!(
        arguments.workload().uses_client() || (arguments.rate.is_none() && arguments.readers == 0),
        "--rate and --readers only work with --command write and --pipeline 1"
    );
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
            Some([Server {
                address,
                password,
                encryption: encryption(&arguments)?,
            }])
        }
        None => None,
    };

    let mut report: Option<Report> = None;
    for &batch_size in &arguments.batch_sizes {
        for (&clients, &flood) in pairs(&arguments.clients, &arguments.flood) {
            let scenario = Scenario {
                clients,
                batch_size,
                flood,
                warmup: Duration::from_secs(arguments.warmup_seconds),
                duration: Duration::from_secs(arguments.seconds),
                workload: arguments.workload(),
            };
            let (server, result) = match &running_server {
                Some(server) => {
                    let (result, _) = run(server, scenario, None).await?;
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

/// Every combination of the two lists, with the second one changing fastest, so that runs with and without flooding
/// are next to each other.
fn pairs<'a, A, B>(first: &'a [A], second: &'a [B]) -> impl Iterator<Item = (&'a A, &'a B)> {
    first
        .iter()
        .flat_map(move |a| second.iter().map(move |b| (a, b)))
}

/// Runs a scenario on a server of its own, then restarts it to measure recovery. Every acknowledged
/// point must be there both times.
async fn run_on_new_server(
    arguments: &LoadArguments,
    scenario: Scenario,
) -> anyhow::Result<(ServerInfo, ScenarioResult)> {
    let mut server = LocalServer::start(&arguments.data_dir, arguments.server)?;
    let process = Process {
        id: server.process_id(),
        memory_limit_bytes: arguments.server.max_memory_mib.map(|mib| mib * 1024 * 1024),
    };
    let (mut result, totals) = run(&server.servers(), scenario, Some(process)).await?;
    // Read usage first, because counting points also takes processor time.
    let process = server
        .process_usage()
        .inspect_err(|error| eprintln!("warning: server usage is unknown: {error:#}"))
        .ok();
    let info = server_with_points(&server.servers(), &totals).await?;

    let restart = server.restart()?;
    server_with_points(&server.servers(), &totals)
        .await
        .context("after a restart")?;
    server.stop()?;

    result.server_usage = Some(ServerUsage {
        memory_bytes: process.as_ref().map(|usage| usage.memory_bytes),
        cpu_seconds: process.as_ref().map(|usage| usage.cpu_seconds),
        cpu_us_per_request: process
            .as_ref()
            .and_then(|usage| per_request(usage.cpu_seconds, totals.requests)),
        database_bytes: restart.database_bytes,
        restart_ms: restart.duration.as_secs_f64() * 1000.0,
    });
    Ok((info, result))
}

/// Runs a scenario, and adds what it cost this program.
async fn run(
    servers: &[Server],
    scenario: Scenario,
    process: Option<Process>,
) -> anyhow::Result<(ScenarioResult, Totals)> {
    let before = own_cpu_seconds();
    let (mut result, totals) = load::run(servers, scenario, process).await?;
    if let (Some(before), Some(after)) = (before, own_cpu_seconds()) {
        let cpu_seconds = after - before;
        result.client_usage = Some(ClientUsage {
            cpu_seconds,
            cpu_us_per_request: per_request(cpu_seconds, totals.requests),
        });
    }
    Ok((result, totals))
}

fn own_cpu_seconds() -> Option<f64> {
    let usage = ProcessUsage::of(std::process::id());
    let usage = usage.inspect_err(|error| eprintln!("warning: own usage is unknown: {error:#}"));
    usage.ok().map(|usage| usage.cpu_seconds)
}

/// Returns what the server says of itself, after checking that it holds every acknowledged point, unless points were
/// deleted.
async fn server_with_points(servers: &[Server], totals: &Totals) -> anyhow::Result<ServerInfo> {
    let expected = totals.points;
    let info = server_info(servers).await?;
    ensure!(
        !totals.is_exact || info.points == expected,
        "server holds {} points, but {expected} were acknowledged",
        info.points
    );
    Ok(info)
}
