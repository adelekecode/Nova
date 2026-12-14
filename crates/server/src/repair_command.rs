//! The `nova-server repair` command.

use std::{path::Path, process::ExitCode};

use anyhow::Context;
use nova_engine::{
    CheckedSegment, LogReport, LostBlock, inspect_logs, inspect_segments, repair_logs,
};
use nova_types::Retention;

/// Returned when a check finds damage and leaves it in place, so scripts can tell it from success
/// and from errors, which exit with 1.
pub const DAMAGE_FOUND: u8 = 2;
/// Most damaged ranges of a log to list individually.
const MAX_LISTED_RANGES: usize = 20;

/// Reports the state of a database's logs and segments and, with `apply`, leaves out any damaged parts.
///
/// `retention` is the limit of series that no stored rule matches.
pub fn run(data_directory: &Path, retention: Retention, apply: bool) -> anyhow::Result<ExitCode> {
    // Neither needs the other, so an error in one doesn't prevent saving what is in the other.
    let logs = run_logs(data_directory, apply);
    println!();
    let segments = run_segments(data_directory, retention, apply);
    let (logs_damaged, segments_damaged) = match (logs, segments) {
        (Ok(logs), Ok(segments)) => (logs, segments),
        (Err(logs), Err(segments)) => {
            // Both fail for the same reason if there is no database or it is in use.
            if logs.root_cause().to_string() != segments.root_cause().to_string() {
                eprintln!("Error: {segments:#}");
            }
            return Err(logs);
        }
        (Err(error), _) | (_, Err(error)) => return Err(error),
    };
    if apply || !(logs_damaged || segments_damaged) {
        return Ok(ExitCode::SUCCESS);
    }
    println!();
    println!(
        "Nothing was changed. To keep everything that is intact and drop the damaged parts, run"
    );
    println!("the same command with --apply. Each original file is kept as a backup.");
    Ok(ExitCode::from(DAMAGE_FOUND))
}

/// Returns whether there was damage.
fn run_logs(data_directory: &Path, apply: bool) -> anyhow::Result<bool> {
    if !apply {
        let logs = inspect_logs(data_directory)
            .with_context(|| format!("failed to check the logs in {}", data_directory.display()))?;
        for (log, report) in &logs {
            print_log(log, report);
        }
        return Ok(logs.iter().any(|(_, report)| !report.damage.is_empty()));
    }

    let logs = repair_logs(data_directory).with_context(|| {
        format!(
            "failed to repair the logs in {}; everything they held is still there",
            data_directory.display()
        )
    })?;
    let mut was_damaged = false;
    for (log, repair) in logs {
        print_log(&log, &repair.report);
        if let Some(backup) = repair.backup {
            was_damaged = true;
            println!();
            println!("Repaired. The log now holds only the intact writes.");
            println!("Original log kept at {}", backup.display());
        }
    }
    Ok(was_damaged)
}

/// Returns whether there was damage.
fn run_segments(data_directory: &Path, retention: Retention, apply: bool) -> anyhow::Result<bool> {
    let inspection = inspect_segments(data_directory, retention).with_context(|| {
        format!(
            "failed to check the segments in {}; they were not changed",
            data_directory.display()
        )
    })?;
    let segments = inspection.segments();
    let is_damaged =
        |segment: &&CheckedSegment| !matches!(&segment.result, Ok(check) if check.lost.is_empty());
    let damaged = segments.iter().filter(is_damaged).count();
    let intact = segments
        .iter()
        .filter_map(|found| found.result.as_ref().ok());
    println!(
        "Segments        {}, of which {damaged} damaged",
        segments.len()
    );
    println!(
        "Intact          {}",
        counted(intact.map(|check| check.points).sum(), "point")
    );
    for segment in segments.iter().filter(is_damaged) {
        println!();
        print_segment(segment);
    }
    if segments.iter().any(|segment| segment.result.is_err()) {
        println!();
        println!("A segment that can't be repaired has to be restored from a backup. Until then,");
        println!("--apply leaves every segment as it is.");
    }
    if !apply {
        return Ok(damaged > 0);
    }

    let repaired = inspection.repair().with_context(|| {
        format!(
            "failed to repair the segments in {}; everything intact in them is still there",
            data_directory.display()
        )
    })?;
    for segment in repaired {
        println!();
        match segment.replacement {
            Some(replacement) => println!(
                "Repaired. The intact points are now in {}",
                replacement.display()
            ),
            None => println!("Repaired. No point was intact, so nothing takes its place."),
        }
        println!("Original segment kept at {}", segment.backup.display());
    }
    Ok(damaged > 0)
}

fn print_segment(segment: &CheckedSegment) {
    println!("Segment         {}", segment.path.display());
    let check = match &segment.result {
        Ok(check) => check,
        Err(error) => {
            println!("Damaged         It can't be repaired: {error}");
            return;
        }
    };
    let lost = check.lost.len() as u64;
    println!(
        "Intact          {} in {} of {}",
        counted(check.points, "point"),
        check.blocks - lost,
        counted(check.blocks, "block")
    );
    println!("Damaged         {}. This is lost:", counted(lost, "block"));
    for lost in &check.lost {
        print_lost(lost);
    }
}

/// Writes a number with its unit.
pub fn counted(number: u64, unit: &str) -> String {
    let plural = if number == 1 { "" } else { "s" };
    format!("{number} {unit}{plural}")
}

fn print_lost(lost: &LostBlock) {
    let LostBlock {
        damage,
        stats,
        earlier,
        ..
    } = lost;
    println!("  {}", damage.series);
    let points = counted(u64::from(stats.count), "point");
    let Some((start, end)) = lost.span() else {
        println!(
            "    nothing visible: {points} from {} to {}, which have expired (bytes {} to {}: {})",
            stats.start,
            stats.end,
            damage.bytes.start,
            damage.bytes.end - 1,
            damage.fault
        );
        return;
    };
    println!(
        "    {}{points} from {start} to {end} (bytes {} to {}: {})",
        // Some of them may have expired.
        if start > stats.start { "at most " } else { "" },
        damage.bytes.start,
        damage.bytes.end - 1,
        damage.fault
    );
    let (Some(first), Some(until)) = (earlier.first.first(), earlier.last) else {
        return;
    };
    println!(
        "    Older segments have {} from {} to {until}. What the lost points had",
        counted(earlier.points, "value"),
        first.timestamp
    );
    println!("    replaced becomes visible again:");
    for point in &earlier.first {
        println!("      {} {}", point.timestamp, point.value);
    }
    let more = earlier.points - earlier.first.len() as u64;
    if more > 0 {
        println!("      and {more} more");
    }
}

fn print_log(log: &Path, report: &LogReport) {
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
