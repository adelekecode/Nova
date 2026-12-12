//! Measures acknowledged write throughput and latency over Nova's TCP protocol.
//!
//! Each client keeps one request in flight and sends the next as soon as the previous one is
//! acknowledged. The results therefore show the most the server can sustain at a given number of
//! clients, not the latency of a server running below capacity.

mod local_server;
mod report;

use std::{
    fmt::Write as _,
    fs,
    net::SocketAddr,
    path::PathBuf,
    time::{Duration, Instant},
};

use anyhow::{Context, bail, ensure};
use clap::Parser;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{
        TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    task::JoinSet,
};

use local_server::LocalServer;
use report::{Report, ScenarioResult};

#[derive(Debug, Parser)]
#[command(name = "nova-bench", version, about = "Nova write-load benchmark")]
struct Arguments {
    /// Benchmark a running server instead of a temporary one. This writes `bench.*` metrics to its
    /// database.
    #[arg(long)]
    address: Option<SocketAddr>,
    /// Where to create temporary databases. Must be on the storage device being measured.
    #[arg(long, default_value = "target/nova-bench")]
    data_dir: PathBuf,
    /// Numbers of concurrent clients to test.
    #[arg(long, value_delimiter = ',', default_value = "1,4,16")]
    clients: Vec<usize>,
    /// Numbers of points per request to test. One uses `WRITE`, more use `BATCH`.
    #[arg(long, value_delimiter = ',', default_value = "1,10,37")]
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
}

/// One combination of load settings.
#[derive(Clone, Copy)]
struct Scenario {
    clients: usize,
    batch_size: usize,
    warmup: Duration,
    duration: Duration,
}

/// What one client observed.
#[derive(Default)]
struct ClientResult {
    /// Latency of each request acknowledged inside the measurement window.
    latencies: Vec<Duration>,
    /// Requests acknowledged over the whole run, including warm-up.
    acknowledged: usize,
}

struct Connection {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    response: String,
}

impl Connection {
    async fn open(address: SocketAddr) -> anyhow::Result<Self> {
        let stream = TcpStream::connect(address)
            .await
            .with_context(|| format!("failed to connect to {address}"))?;
        stream.set_nodelay(true)?;
        let (reader, writer) = stream.into_split();
        Ok(Self {
            reader: BufReader::new(reader),
            writer,
            response: String::new(),
        })
    }

    async fn request(&mut self, command: &str) -> anyhow::Result<&str> {
        self.writer.write_all(command.as_bytes()).await?;
        self.response.clear();
        let read = self.reader.read_line(&mut self.response).await?;
        ensure!(read > 0, "server closed the connection");
        Ok(self.response.trim_end())
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let arguments = Arguments::parse();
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

    let mut report: Option<Report> = None;
    for &batch_size in &arguments.batch_sizes {
        for &clients in &arguments.clients {
            let scenario = Scenario {
                clients,
                batch_size,
                warmup: Duration::from_secs(arguments.warmup_seconds),
                duration: Duration::from_secs(arguments.seconds),
            };
            // A fresh database per scenario keeps earlier runs from affecting later ones.
            let local = match arguments.address {
                Some(_) => None,
                None => Some(LocalServer::start(&arguments.data_dir)?),
            };
            let address = match (&local, arguments.address) {
                (Some(server), _) => server.address(),
                (None, Some(address)) => address,
                (None, None) => unreachable!("a local server runs when no address is given"),
            };

            let (result, acknowledged_points) = run(address, scenario).await?;
            let info = server_info(address).await?;
            if local.is_some() {
                ensure!(
                    info.points == acknowledged_points,
                    "server holds {} points, but {acknowledged_points} were acknowledged",
                    info.points
                );
            }
            if let Some(server) = local {
                server.stop()?;
            }

            let report = report.get_or_insert_with(|| {
                let report = Report::new(info.build, arguments.seconds);
                report.print_header();
                report
            });
            result.print();
            report.results.push(result);
        }
    }

    if let (Some(path), Some(report)) = (arguments.json, report) {
        let json = serde_json::to_string_pretty(&report)?;
        fs::write(&path, json + "\n")
            .with_context(|| format!("failed to write {}", path.display()))?;
    }
    Ok(())
}

/// Runs one scenario. Returns its result and the number of points acknowledged in total.
async fn run(address: SocketAddr, scenario: Scenario) -> anyhow::Result<(ScenarioResult, usize)> {
    let mut connections = Vec::with_capacity(scenario.clients);
    for _ in 0..scenario.clients {
        connections.push(Connection::open(address).await?);
    }

    let measure_from = Instant::now() + scenario.warmup;
    let mut clients = JoinSet::new();
    for (index, connection) in connections.into_iter().enumerate() {
        clients.spawn(run_client(connection, index, scenario, measure_from));
    }

    let mut latencies = Vec::new();
    let mut acknowledged = 0;
    while let Some(client) = clients.join_next().await {
        let client = client??;
        latencies.extend(client.latencies);
        acknowledged += client.acknowledged;
    }
    ensure!(
        !latencies.is_empty(),
        "no request finished inside the measurement window"
    );
    Ok((
        ScenarioResult::new(
            scenario.clients,
            scenario.batch_size,
            scenario.duration,
            latencies,
        ),
        acknowledged * scenario.batch_size,
    ))
}

async fn run_client(
    mut connection: Connection,
    index: usize,
    scenario: Scenario,
    measure_from: Instant,
) -> anyhow::Result<ClientResult> {
    let measure_until = measure_from + scenario.duration;
    let mut result = ClientResult::default();
    let mut next_timestamp = 0;
    loop {
        let command = write_command(index, next_timestamp, scenario.batch_size);
        next_timestamp += scenario.batch_size;

        let sent = Instant::now();
        let response = connection.request(&command).await?;
        let received = Instant::now();
        if response != "OK" {
            bail!("server refused a write: {response}");
        }
        result.acknowledged += 1;
        if received >= measure_until {
            return Ok(result);
        }
        if received >= measure_from {
            result.latencies.push(received - sent);
        }
    }
}

/// Builds a request for consecutive timestamps of one client's own metric.
fn write_command(client: usize, first_timestamp: usize, points: usize) -> String {
    let mut command = String::from(if points == 1 { "WRITE" } else { "BATCH" });
    for timestamp in first_timestamp..first_timestamp + points {
        write!(command, " bench.{client:03} {timestamp} 42.5").expect("write to string");
    }
    command.push('\n');
    command
}

struct ServerInfo {
    /// Version, commit, compiler, and profile, as the server reports them.
    build: String,
    points: usize,
}

async fn server_info(address: SocketAddr) -> anyhow::Result<ServerInfo> {
    let mut connection = Connection::open(address).await?;
    let response = connection.request("INFO\n").await?;
    let (build, counts) = response
        .strip_prefix("INFO ")
        .and_then(|info| info.split_once(" metrics="))
        .with_context(|| format!("unexpected INFO response: {response}"))?;
    let points = counts
        .split_once("points=")
        .context("INFO response has no point count")?
        .1
        .parse()?;
    Ok(ServerInfo {
        build: build.to_owned(),
        points,
    })
}

#[cfg(test)]
mod tests {
    use super::write_command;

    #[test]
    fn builds_single_and_batch_commands() {
        assert_eq!(write_command(2, 7, 1), "WRITE bench.002 7 42.5\n");
        assert_eq!(
            write_command(0, 5, 2),
            "BATCH bench.000 5 42.5 bench.000 6 42.5\n"
        );
    }
}
