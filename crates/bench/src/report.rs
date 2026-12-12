//! Result calculation and output.

use std::time::Duration;

use serde::Serialize;

/// Everything needed to interpret and compare a run.
#[derive(Debug, Serialize)]
pub struct Report {
    /// Version, commit, compiler, and profile reported by the server.
    server: String,
    os: &'static str,
    architecture: &'static str,
    durability: &'static str,
    seconds_per_scenario: u64,
    pub results: Vec<ScenarioResult>,
}

impl Report {
    pub fn new(server: String, seconds_per_scenario: u64) -> Self {
        Self {
            server,
            os: std::env::consts::OS,
            architecture: std::env::consts::ARCH,
            durability: "synchronized before every acknowledgment",
            seconds_per_scenario,
            results: Vec::new(),
        }
    }

    pub fn print_header(&self) {
        println!("server: {}", self.server);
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

/// Throughput and latency of one scenario.
#[derive(Debug, Serialize)]
pub struct ScenarioResult {
    clients: usize,
    batch_size: usize,
    requests: usize,
    requests_per_second: f64,
    points_per_second: f64,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    p999_ms: f64,
    max_ms: f64,
}

impl ScenarioResult {
    /// Summarizes the latencies of requests acknowledged within `duration`.
    ///
    /// # Panics
    ///
    /// Panics if `latencies` is empty.
    #[allow(clippy::cast_precision_loss, reason = "counts stay far below 2^52")]
    pub fn new(
        clients: usize,
        batch_size: usize,
        duration: Duration,
        mut latencies: Vec<Duration>,
    ) -> Self {
        latencies.sort_unstable();
        let requests_per_second = latencies.len() as f64 / duration.as_secs_f64();
        Self {
            clients,
            batch_size,
            requests: latencies.len(),
            requests_per_second,
            points_per_second: requests_per_second * batch_size as f64,
            p50_ms: percentile_ms(&latencies, 500),
            p95_ms: percentile_ms(&latencies, 950),
            p99_ms: percentile_ms(&latencies, 990),
            p999_ms: percentile_ms(&latencies, 999),
            max_ms: percentile_ms(&latencies, 1000),
        }
    }

    pub fn print(&self) {
        println!(
            "{:>7} {:>6} {:>11.0} {:>11.0} {:>9.3} {:>9.3} {:>9.3} {:>9.3} {:>9.3} {:>9}",
            self.clients,
            self.batch_size,
            self.requests_per_second,
            self.points_per_second,
            self.p50_ms,
            self.p95_ms,
            self.p99_ms,
            self.p999_ms,
            self.max_ms,
            self.requests
        );
    }
}

/// Returns the nearest-rank percentile of sorted values, with the rank given in thousandths.
fn percentile_ms(sorted: &[Duration], per_mille: usize) -> f64 {
    let rank = (sorted.len() * per_mille).div_ceil(1000).max(1);
    sorted[rank - 1].as_secs_f64() * 1000.0
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{ScenarioResult, percentile_ms};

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
        let result = ScenarioResult::new(1, 10, Duration::from_secs(2), latencies);
        assert_eq!(result.requests_per_second.to_string(), "50");
        assert_eq!(result.points_per_second.to_string(), "500");
    }
}
