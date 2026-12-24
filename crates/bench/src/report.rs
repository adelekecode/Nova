//! Result calculation and output.

use std::{
    collections::BTreeMap,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::ensure;
use serde::{Deserialize, Serialize};

use crate::{
    load::{FloodMode, Workload},
    local_server::ServerSettings,
};
use nova_engine::Durability;

/// Everything needed to interpret and compare a run.
#[derive(Debug, Deserialize, Serialize)]
pub struct Report {
    /// Version, commit, compiler, and profile reported by the server.
    pub server: String,
    pub os: String,
    pub architecture: String,
    pub durability: String,
    /// Independent databases that shared the load.
    #[serde(default = "one_shard")]
    pub shards: u32,
    /// Memory for series and points that the temporary server had, if not the engine's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_memory_mib: Option<u64>,
    seconds_per_scenario: u64,
    /// Missing from results recorded before workloads could be chosen.
    #[serde(default)]
    pub workload: Workload,
    pub results: Vec<ScenarioResult>,
}

const fn one_shard() -> u32 {
    1
}

/// Says what an acknowledgment meant. A server that was already running reports only its mode.
fn describe_durability(settings: Option<ServerSettings>) -> String {
    let Some(settings) = settings else {
        return "as configured by the running server".to_owned();
    };
    match settings.durability {
        Durability::Always => "synchronized separately before every acknowledgment".to_owned(),
        Durability::Group => "synchronized before every acknowledgment".to_owned(),
        Durability::Fast => format!(
            "fast: acknowledged up to {} ms before synchronization",
            settings.max_unsynced_ms
        ),
    }
}

impl Report {
    /// Starts a report, with the settings of the server if it is a temporary one.
    pub fn new(
        server: String,
        settings: Option<ServerSettings>,
        seconds_per_scenario: u64,
        workload: Workload,
    ) -> Self {
        Self {
            server,
            os: std::env::consts::OS.to_owned(),
            architecture: std::env::consts::ARCH.to_owned(),
            durability: describe_durability(settings),
            shards: settings.map_or(1, |settings| settings.shards),
            max_memory_mib: settings.and_then(|settings| settings.max_memory_mib),
            seconds_per_scenario,
            workload,
            results: Vec::new(),
        }
    }

    pub fn print_header(&self) {
        println!("server: {}", self.server);
        println!("writes: {}, {} shard(s)", self.durability, self.shards);
        if let Some(mib) = self.max_memory_mib {
            println!("memory for series and points: {mib} MiB");
        }
        println!(
            "{:>7} {:>6} {:>11} {:>11} {:>9} {:>9} {:>9} {:>9} {:>9} {:>9}",
            "clients",
            "batch",
            "requests/s",
            "points/s",
            "p50 ms",
            "p95 ms",
            "p99 ms",
            "p999 ms",
            "max ms",
            "requests"
        );
    }
}

/// What one scenario measured.
#[derive(Debug, Deserialize, Serialize)]
pub struct ScenarioResult {
    pub clients: usize,
    pub batch_size: usize,
    /// What a client did that created new series as fast as it could, in the middle third of the measurement.
    #[serde(default, skip_serializing_if = "FloodMode::is_none")]
    pub flood_mode: FloodMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flood: Option<Flood>,
    /// The other clients' writes and reads in each third of the measurement: before, during, and after the flood.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phases: Option<Phases>,
    #[serde(flatten)]
    pub writes: Measurement,
    /// Writes that were due, but that the server was too far behind to be sent. Their latencies are
    /// lower bounds.
    #[serde(default)]
    pub unsent_requests: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reads: Option<Measurement>,
    /// Reads of older points, which come from the disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_reads: Option<Measurement>,
    /// Only known for a server that `nova-bench` started itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_usage: Option<ServerUsage>,
    /// What the scenario cost `nova-bench` itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_usage: Option<ClientUsage>,
    /// Only written to a file of its own.
    #[serde(skip)]
    pub longest_waits: LongestWaits,
}

/// What the client that created new series achieved.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Flood {
    /// Series that were created.
    pub created_series: usize,
    /// Series per second, over the time that the flood ran.
    pub series_per_second: f64,
    /// Requests that were refused, by their code.
    pub refused: BTreeMap<String, usize>,
    /// Seconds from the start of the flood until the first refusal, if there was one.
    pub first_refusal_s: Option<f64>,
    /// Requests of `churn` that deleted the series of an earlier request, and those of them that were refused.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub deletions: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub refused_deletions: usize,
    /// What the server's process had in memory. Only known for a server that `nova-bench` started itself.
    pub server_memory: ServerMemory,
}

impl Flood {
    fn print(&self, mode: FloodMode) {
        let refused: Vec<_> = self
            .refused
            .iter()
            .map(|(code, count)| format!("{count} {code}"))
            .collect();
        let refused = if refused.is_empty() {
            "none".to_owned()
        } else {
            refused.join(", ")
        };
        let first = self.first_refusal_s.map_or_else(String::new, |seconds| {
            format!(", the first after {seconds:.2} s")
        });
        println!(
            "{:>14} {mode:?}: {} series created, {:.0} per second; refused: {refused}{first}",
            "flood", self.created_series, self.series_per_second,
        );
        if self.deletions > 0 {
            println!(
                "{:>14} {} requests deleted earlier series, {} of them refused",
                "", self.deletions, self.refused_deletions
            );
        }
        let memory = &self.server_memory;
        let shown = |bytes: Option<u64>| {
            bytes.map_or_else(|| "?".to_owned(), |bytes| format!("{:.1}", mib(bytes)))
        };
        if memory.most.is_some() {
            println!(
                "{:>14} server memory MiB: limit {}, at first refusal {}, most {}, at end {}",
                "",
                shown(memory.limit),
                shown(memory.at_first_refusal),
                shown(memory.most),
                shown(memory.at_end)
            );
        }
    }
}

/// Memory of the server's process, as the system reports it, in bytes.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct ServerMemory {
    /// What the server may use for series and points, if `nova-bench` set it.
    pub limit: Option<u64>,
    /// At the first refusal, at most, and at the end of the measurement.
    pub at_first_refusal: Option<u64>,
    pub most: Option<u64>,
    pub at_end: Option<u64>,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde passes a reference"
)]
const fn is_zero(count: &usize) -> bool {
    *count == 0
}

/// The other clients' writes and reads before, during, and after a flood, each over a third of the measurement.
#[derive(Debug, Deserialize, Serialize)]
pub struct Phases {
    pub before: Phase,
    pub during: Phase,
    pub after: Phase,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Phase {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writes: Option<Measurement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reads: Option<Measurement>,
}

/// The longest wait for a write in every second of a scenario.
#[derive(Debug, Default)]
pub struct LongestWaits {
    /// When the first of these seconds started.
    pub from: Option<SystemTime>,
    /// By the second in which the write was due, or sent if there was no schedule. Zero if there was none.
    pub seconds: Vec<Duration>,
}

impl ScenarioResult {
    /// The columns of [`ScenarioResult::longest_wait_rows`].
    pub const LONGEST_WAITS_HEADER: &str = "clients,batch_size,unix_seconds,longest_ms\n";

    /// Returns the longest wait for every second as CSV, with the time at which the second started, so that
    /// it can be compared with the server's log.
    pub fn longest_wait_rows(&self) -> String {
        let LongestWaits { from, seconds } = &self.longest_waits;
        let from = from.and_then(|from| from.duration_since(UNIX_EPOCH).ok());
        let from = from.unwrap_or_default().as_secs_f64();
        let rows = (0_u32..).zip(seconds).map(|(second, longest)| {
            let (clients, batch_size) = (self.clients, self.batch_size);
            let time = from + f64::from(second);
            let longest = longest.as_secs_f64() * 1000.0;
            format!("{clients},{batch_size},{time:.3},{longest:.3}\n")
        });
        rows.collect()
    }

    pub fn print(&self) {
        println!(
            "{:>7} {:>6} {}",
            self.clients,
            self.batch_size,
            self.writes.row()
        );
        if let Some(reads) = &self.reads {
            println!("{:>14} {}", "reads", reads.row());
        }
        if let Some(reads) = &self.disk_reads {
            println!("{:>14} {}", "disk reads", reads.row());
        }
        if let Some(flood) = &self.flood {
            flood.print(self.flood_mode);
        }
        if let Some(phases) = &self.phases {
            for (name, phase) in [
                ("before", &phases.before),
                ("during", &phases.during),
                ("after", &phases.after),
            ] {
                if let Some(writes) = &phase.writes {
                    println!("{:>14} {}", format!("{name} writes"), writes.row());
                }
                if let Some(reads) = &phase.reads {
                    println!("{:>14} {}", format!("{name} reads"), reads.row());
                }
            }
        }
        if self.unsent_requests > 0 {
            println!(
                "{:>14} {} requests were due but never sent, because the server fell behind",
                "warning:", self.unsent_requests
            );
        }
        if let Some(usage) = &self.server_usage {
            usage.print();
        }
        if let Some(usage) = &self.client_usage {
            println!(
                "{:>14} CPU s {:.2}, CPU µs per request {}",
                "nova-bench",
                usage.cpu_seconds,
                shown(usage.cpu_us_per_request)
            );
        }
    }
}

/// Throughput and latency of one kind of request.
#[derive(Debug, Deserialize, Serialize)]
pub struct Measurement {
    pub requests: usize,
    pub requests_per_second: f64,
    pub points_per_second: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub p999_ms: f64,
    pub max_ms: f64,
}

impl Measurement {
    /// Summarizes `requests` holding `points` in total, answered within `duration`.
    ///
    /// # Errors
    ///
    /// Returns an error if there are no latencies to summarize.
    #[allow(clippy::cast_precision_loss, reason = "counts stay far below 2^52")]
    pub fn new(
        duration: Duration,
        requests: usize,
        points: usize,
        mut latencies: Vec<Duration>,
    ) -> anyhow::Result<Self> {
        ensure!(
            !latencies.is_empty(),
            "no request finished inside the measurement window"
        );
        latencies.sort_unstable();
        Ok(Self {
            requests,
            requests_per_second: requests as f64 / duration.as_secs_f64(),
            points_per_second: points as f64 / duration.as_secs_f64(),
            p50_ms: percentile_ms(&latencies, 500),
            p95_ms: percentile_ms(&latencies, 950),
            p99_ms: percentile_ms(&latencies, 990),
            p999_ms: percentile_ms(&latencies, 999),
            max_ms: percentile_ms(&latencies, 1000),
        })
    }

    fn row(&self) -> String {
        format!(
            "{:>11.0} {:>11.0} {:>9.3} {:>9.3} {:>9.3} {:>9.3} {:>9.3} {:>9}",
            self.requests_per_second,
            self.points_per_second,
            self.p50_ms,
            self.p95_ms,
            self.p99_ms,
            self.p999_ms,
            self.max_ms,
            self.requests
        )
    }
}

/// What a scenario cost the server.
#[derive(Debug, Deserialize, Serialize)]
pub struct ServerUsage {
    /// Physical memory in use at the end of the load, or `None` if it could not be measured.
    pub memory_bytes: Option<u64>,
    /// Processor time used by the end of the load, including warm-up.
    pub cpu_seconds: Option<f64>,
    /// The same for each request that was answered, including those of the warm-up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_us_per_request: Option<f64>,
    /// Size of the database's files after a clean shutdown.
    pub database_bytes: u64,
    /// Time from launching the server on the finished database until it accepts connections.
    pub restart_ms: f64,
}

impl ServerUsage {
    fn print(&self) {
        let memory = self
            .memory_bytes
            .map_or("unknown".to_owned(), |bytes| format!("{:.1}", mib(bytes)));
        let cpu = self
            .cpu_seconds
            .map_or("unknown".to_owned(), |seconds| format!("{seconds:.2}"));
        println!(
            "{:>14} memory MiB {memory}, CPU s {cpu}, CPU µs per request {}, database MiB {:.1}, restart ms {:.1}",
            "server",
            shown(self.cpu_us_per_request),
            mib(self.database_bytes),
            self.restart_ms
        );
    }
}

/// What a scenario cost `nova-bench` itself.
#[derive(Debug, Deserialize, Serialize)]
pub struct ClientUsage {
    /// Processor time, including warm-up.
    pub cpu_seconds: f64,
    /// The same for each request that was answered.
    pub cpu_us_per_request: Option<f64>,
}

/// Processor time per request in microseconds, if any request was answered.
#[allow(
    clippy::cast_precision_loss,
    reason = "a count of requests is far below 2^52"
)]
pub fn per_request(cpu_seconds: f64, requests: usize) -> Option<f64> {
    (requests > 0).then(|| cpu_seconds * 1e6 / requests as f64)
}

fn shown(value: Option<f64>) -> String {
    value.map_or("unknown".to_owned(), |value| format!("{value:.1}"))
}

#[allow(clippy::cast_precision_loss, reason = "only used for display")]
fn mib(bytes: u64) -> f64 {
    bytes as f64 / 1_048_576.0
}

/// Returns the nearest-rank percentile of sorted values, with the rank given in thousandths.
fn percentile_ms(sorted: &[Duration], per_mille: usize) -> f64 {
    let rank = (sorted.len() * per_mille).div_ceil(1000).max(1);
    sorted[rank - 1].as_secs_f64() * 1000.0
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{Measurement, percentile_ms};

    #[test]
    fn percentiles_use_the_nearest_rank() {
        let latencies: Vec<_> = (1..=1000).map(Duration::from_millis).collect();
        let percentile = |per_mille| percentile_ms(&latencies, per_mille).round().to_string();
        assert_eq!(percentile(500), "500");
        assert_eq!(percentile(999), "999");
        assert_eq!(percentile(1000), "1000");
        assert_eq!(percentile_ms(&latencies[..1], 500).round().to_string(), "1");
    }

    #[test]
    fn throughput_counts_every_point_in_a_batch() {
        let latencies = vec![Duration::from_millis(1); 100];
        let result = Measurement::new(Duration::from_secs(2), 100, 1_000, latencies).unwrap();
        assert_eq!(result.requests_per_second.to_string(), "50");
        assert_eq!(result.points_per_second.to_string(), "500");
    }

    #[test]
    fn a_run_without_measurements_is_an_error() {
        assert!(Measurement::new(Duration::from_secs(1), 0, 0, Vec::new()).is_err());
    }
}
