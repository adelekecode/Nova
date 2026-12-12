//! The `nova-server repair` command.

use std::{path::Path, process::ExitCode};

use anyhow::Context;
use nova_engine::{LogReport, inspect_logs, repair_logs};

/// Returned when a check finds damage and leaves it in place, so scripts can tell it from success
/// and from errors, which exit with 1.
const DAMAGE_FOUND: u8 = 2;
/// Most damaged ranges to list individually.
const MAX_LISTED_RANGES: usize = 20;

/// Reports the state of a database's logs and, with `apply`, removes any damaged parts.
pub fn run(data_directory: &Path, apply: bool) -> anyhow::Result<ExitCode> {
    if !apply {
        let logs = inspect_logs(data_directory)
            .with_context(|| format!("failed to check the logs in {}", data_directory.display()))?;
        for (log, report) in &logs {
            print_report(log, report);
        }
        if logs.iter().all(|(_, report)| report.damage.is_empty()) {
            return Ok(ExitCode::SUCCESS);
        }
        println!();
        println!("Nothing was changed. To keep every intact write and drop the damaged parts, run");
        println!("the same command with --apply. Each original log is kept as a backup.");
        return Ok(ExitCode::from(DAMAGE_FOUND));
    }

    let logs = repair_logs(data_directory).with_context(|| {
        format!(
            "failed to repair the logs in {}; everything they held is still there",
            data_directory.display()
        )
    })?;
    for (log, repair) in logs {
        print_report(&log, &repair.report);
        if let Some(backup) = repair.backup {
            println!();
            println!("Repaired. The log now holds only the intact writes.");
            println!("Original log kept at {}", backup.display());
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn print_report(log: &Path, report: &LogReport) {
    println!("Log             {}", log.display());
    println!("Log size        {} bytes", report.len);
    println!(
        "Intact          {} points in {} writes",
        report.points, report.writes
    );

    if report.damage.is_empty() {
        println!("Damaged         nothing");
    } else {
        let bytes: u64 = report
            .damage
            .iter()
            .map(|range| range.bytes.end - range.bytes.start)
            .sum();
        println!(
            "Damaged         {bytes} bytes in {} {}",
            report.damage.len(),
            if report.damage.len() == 1 {
                "place"
            } else {
                "places"
            }
        );
        for range in report.damage.iter().take(MAX_LISTED_RANGES) {
            println!(
                "  bytes {} to {}: {}",
                range.bytes.start,
                range.bytes.end - 1,
                range.error
            );
        }
        if let Some(more) = report.damage.len().checked_sub(MAX_LISTED_RANGES + 1) {
            println!("  and {} more", more + 1);
        }
        println!();
        println!(
            "The damaged parts cannot be recovered. If one replaced an earlier value, the earlier"
        );
        println!("value becomes visible again.");
    }

    if let Some(unfinished) = &report.unfinished {
        println!(
            "Unfinished      {} bytes at the end, from a write that was never confirmed. The \
             server removes them when it starts.",
            unfinished.end - unfinished.start
        );
    }
}
