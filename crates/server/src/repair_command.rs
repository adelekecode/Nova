//! The `nova-server repair` command.

use std::{path::Path, process::ExitCode};

use anyhow::Context;
use nova_engine::{LogReport, inspect_log, repair_log};

/// Returned when a check finds damage and leaves it in place, so scripts can tell it from success
/// and from errors, which exit with 1.
const DAMAGE_FOUND: u8 = 2;
/// Most damaged ranges to list individually.
const MAX_LISTED_RANGES: usize = 20;

/// Reports the state of a database's log and, with `apply`, removes any damaged parts.
pub fn run(data_directory: &Path, apply: bool) -> anyhow::Result<ExitCode> {
    if !apply {
        let report = inspect_log(data_directory)
            .with_context(|| format!("failed to check the log in {}", data_directory.display()))?;
        print_report(data_directory, &report);
        if report.damage.is_empty() {
            return Ok(ExitCode::SUCCESS);
        }
        println!();
        println!("Nothing was changed. To keep every intact write and drop the damaged parts, run");
        println!("the same command with --apply. The original log is kept as a backup.");
        return Ok(ExitCode::from(DAMAGE_FOUND));
    }

    let repair = repair_log(data_directory).with_context(|| {
        format!(
            "failed to repair the log in {}; the original log is still in place",
            data_directory.display()
        )
    })?;
    print_report(data_directory, &repair.report);
    if let Some(backup) = repair.backup {
        println!();
        println!("Repaired. The log now holds only the intact writes, and the server can start.");
        println!("Original log kept at {}", backup.display());
    }
    Ok(ExitCode::SUCCESS)
}

fn print_report(data_directory: &Path, report: &LogReport) {
    println!("Data directory  {}", data_directory.display());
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
