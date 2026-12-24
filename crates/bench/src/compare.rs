//! Compares two result files, so that a script can refuse a slower build.

use std::{fs, path::Path, process::ExitCode};

use anyhow::{Context, ensure};

use crate::report::{Measurement, Report};

/// Exit code for results that are worse than allowed, distinct from 1 for errors.
const REGRESSED: u8 = 2;

/// One figure in both results.
struct Change {
    scenario: String,
    metric: &'static str,
    baseline: f64,
    candidate: f64,
    regressed: bool,
}

/// Prints how each figure changed, and fails if any worsened by more than `threshold` percent.
pub fn compare(baseline: &Path, candidate: &Path, threshold: f64) -> anyhow::Result<ExitCode> {
    ensure!(
        threshold.is_finite() && threshold >= 0.0,
        "--threshold must be zero or more"
    );
    let baseline = read_report(baseline)?;
    let candidate = read_report(candidate)?;
    println!("baseline:  {}", baseline.server);
    println!("candidate: {}", candidate.server);
    if (&baseline.os, &baseline.architecture) != (&candidate.os, &candidate.architecture) {
        eprintln!("warning: the results come from different kinds of machines");
    }

    let (before, after) = (
        same_durability(&baseline.durability),
        same_durability(&candidate.durability),
    );
    if (before, baseline.shards) != (after, candidate.shards) {
        eprintln!(
            "warning: the servers worked differently: {}, {} shard(s); {}, {} shard(s)",
            baseline.durability, baseline.shards, candidate.durability, candidate.shards
        );
    }

    let changes = changes(&baseline, &candidate, threshold)?;
    println!(
        "{:<30} {:<14} {:>12} {:>12}",
        "scenario", "metric", "baseline", "candidate"
    );
    for change in &changes {
        println!(
            "{:<30} {:<14} {:>12.3} {:>12.3}{}",
            change.scenario,
            change.metric,
            change.baseline,
            change.candidate,
            if change.regressed { "  WORSE" } else { "" }
        );
    }

    let regressions = changes.iter().filter(|change| change.regressed).count();
    if regressions == 0 {
        println!("nothing worsened by more than {threshold}%");
        return Ok(ExitCode::SUCCESS);
    }
    println!("{regressions} figures worsened by more than {threshold}%");
    Ok(REGRESSED.into())
}

fn read_report(path: &Path) -> anyhow::Result<Report> {
    let json =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    serde_json::from_str(&json)
        .with_context(|| format!("{} is not a nova-bench result", path.display()))
}

/// Pairs up the figures of every scenario in the baseline.
///
/// # Errors
///
/// Returns an error if the results cannot be compared, rather than passing for lack of data.
fn changes(baseline: &Report, candidate: &Report, threshold: f64) -> anyhow::Result<Vec<Change>> {
    ensure!(
        baseline.workload == candidate.workload,
        "the results are for different workloads: {:?} and {:?}",
        baseline.workload,
        candidate.workload
    );
    ensure!(!baseline.results.is_empty(), "the baseline has no results");

    let mut changes = Vec::new();
    for before in &baseline.results {
        let flooding = if before.flood_mode.is_none() {
            String::new()
        } else {
            format!(", flood {:?}", before.flood_mode)
        };
        let name = format!(
            "{} clients, batch {}{flooding}",
            before.clients, before.batch_size
        );
        let after = candidate
            .results
            .iter()
            .find(|after| {
                (after.clients, after.batch_size, after.flood_mode)
                    == (before.clients, before.batch_size, before.flood_mode)
            })
            .with_context(|| format!("the candidate has no result for {name}"))?;
        add_changes(
            &mut changes,
            &name,
            &before.writes,
            &after.writes,
            threshold,
        );
        if let Some(before) = &before.reads {
            let after = after
                .reads
                .as_ref()
                .with_context(|| format!("the candidate has no reads for {name}"))?;
            add_changes(
                &mut changes,
                &format!("{name}, reads"),
                before,
                after,
                threshold,
            );
        }
    }
    Ok(changes)
}

/// Compares throughput and the percentiles that enough requests fall into to be repeatable.
fn add_changes(
    changes: &mut Vec<Change>,
    scenario: &str,
    before: &Measurement,
    after: &Measurement,
    threshold: f64,
) {
    let factor = threshold / 100.0;
    let mut add = |metric, baseline, candidate, regressed| {
        changes.push(Change {
            scenario: scenario.to_owned(),
            metric,
            baseline,
            candidate,
            regressed,
        });
    };
    let (old, new) = (before.points_per_second, after.points_per_second);
    add("points/s", old, new, new < old * (1.0 - factor));
    for (metric, old, new) in [
        ("p50 ms", before.p50_ms, after.p50_ms),
        ("p95 ms", before.p95_ms, after.p95_ms),
        ("p99 ms", before.p99_ms, after.p99_ms),
    ] {
        add(metric, old, new, new > old * (1.0 + factor));
    }
}

/// Results from before fast was the default call it by its old name.
fn same_durability(durability: &str) -> String {
    durability
        .strip_prefix("unsafe:")
        .map_or_else(|| durability.to_owned(), |rest| format!("fast:{rest}"))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{Report, changes, same_durability};

    /// A result in the format from before workloads and reads were recorded.
    fn result() -> Value {
        json!({
            "server": "version=0.1.0",
            "os": "linux",
            "architecture": "x86_64",
            "durability": "synchronized before every acknowledgment",
            "seconds_per_scenario": 10,
            "results": [{
                "clients": 4,
                "batch_size": 10,
                "requests": 1000,
                "requests_per_second": 100.0,
                "points_per_second": 1000.0,
                "p50_ms": 10.0,
                "p95_ms": 20.0,
                "p99_ms": 30.0,
                "p999_ms": 40.0,
                "max_ms": 50.0
            }]
        })
    }

    fn report(result: Value) -> Report {
        serde_json::from_value(result).unwrap()
    }

    /// Returns the metrics that regressed by more than 10 percent from [`result`].
    fn regressions(candidate: Value) -> Vec<&'static str> {
        changes(&report(result()), &report(candidate), 10.0)
            .unwrap()
            .into_iter()
            .filter(|change| change.regressed)
            .map(|change| change.metric)
            .collect()
    }

    #[test]
    fn small_changes_and_improvements_pass() {
        let mut candidate = result();
        assert!(regressions(candidate.clone()).is_empty());
        candidate["results"][0]["points_per_second"] = json!(950.0);
        candidate["results"][0]["p50_ms"] = json!(10.5);
        candidate["results"][0]["p99_ms"] = json!(3.0);
        assert!(regressions(candidate).is_empty());
    }

    #[test]
    fn lower_throughput_and_higher_latency_are_regressions() {
        let mut candidate = result();
        candidate["results"][0]["points_per_second"] = json!(850.0);
        assert_eq!(regressions(candidate), ["points/s"]);

        let mut candidate = result();
        candidate["results"][0]["p95_ms"] = json!(23.0);
        candidate["results"][0]["p99_ms"] = json!(34.0);
        assert_eq!(regressions(candidate), ["p95 ms", "p99 ms"]);
    }

    #[test]
    fn slower_reads_are_regressions() {
        let mut baseline = result();
        baseline["results"][0]["reads"] = baseline["results"][0].clone();
        let mut candidate = baseline.clone();
        candidate["results"][0]["reads"]["p50_ms"] = json!(12.0);
        let changes = changes(&report(baseline), &report(candidate), 10.0).unwrap();
        let regressed: Vec<_> = changes
            .iter()
            .filter(|change| change.regressed)
            .map(|change| (change.scenario.as_str(), change.metric))
            .collect();
        assert_eq!(regressed, [("4 clients, batch 10, reads", "p50 ms")]);
    }

    #[test]
    fn results_that_do_not_match_are_an_error() {
        let error = |baseline: Value, candidate: Value| {
            changes(&report(baseline), &report(candidate), 10.0)
                .err()
                .unwrap()
                .to_string()
        };

        let mut other_clients = result();
        other_clients["results"][0]["clients"] = json!(8);
        assert_eq!(
            error(result(), other_clients),
            "the candidate has no result for 4 clients, batch 10"
        );

        let mut other_workload = result();
        other_workload["workload"] = json!({
            "dataset": "iot",
            "order": "ordered",
            "seed": 0,
            "rate": null,
            "burst": 1,
            "readers": 0
        });
        assert!(error(result(), other_workload).contains("different workloads"));

        let mut empty = result();
        empty["results"] = json!([]);
        assert_eq!(error(empty, result()), "the baseline has no results");
    }

    #[test]
    fn results_from_before_the_rename_have_the_same_mode() {
        let old = "unsafe: acknowledged up to 1000 ms before synchronization";
        let new = "fast: acknowledged up to 1000 ms before synchronization";
        assert_eq!(same_durability(old), new);
        assert_eq!(same_durability(new), new);
        assert_eq!(
            same_durability("synchronized before every acknowledgment"),
            "synchronized before every acknowledgment"
        );
    }

    #[test]
    fn published_results_can_still_be_read() {
        let published =
            include_str!("../../../benchmarks/results/2026-12-12-write-baseline/run1.json");
        let report: Report = serde_json::from_str(published).unwrap();
        assert!(!report.results.is_empty());
    }
}
