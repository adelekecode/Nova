//! The commands `nova-server check-backup` and `nova-server restore`.

use std::{path::Path, process::ExitCode, time::Duration};

use anyhow::{Context, bail};
use nova_engine::{
    AllowDamage, AppliedLimit, Backup, LimitFile, RestoreLogs, RestoreOptions, RestoreReport,
    StillExpired, Stopped, UtcTime, check_backup, restore as create_database, restore_with_logs,
};
use nova_server::ServerConfig;
use nova_types::Retention;

use crate::repair_command::counted;

/// Returned for a backup that can be restored and has damaged blocks, or lacks points that couldn't be read when it
/// was made. `nova-cli` does the same after it made one.
///
/// It isn't 2, which also stands for a mistake in the command line.
const DAMAGED: u8 = 3;

/// Reads a whole backup, and says whether it can be restored.
pub fn check(path: &Path) -> anyhow::Result<ExitCode> {
    println!("Checking {}. This reads every byte of it.", path.display());
    let this = nova_engine::needs::Version::this();
    nova_engine::needs::check_backup(path, this)?;
    let checked = check_backup(path)?;
    println!();
    print_backup(&checked.backup);
    if !checked.is_intact() {
        println!();
        for fault in &checked.faults {
            println!("{fault}");
        }
        bail!(
            "this backup can't be restored, because of the files above. Try another one, or if it is the only one, \
             `nova-server restore --allow-damage` restores what is left"
        );
    }
    let default = Retention::from_millis(checked.backup.retention_ms);
    println!("Default limit   {default}");
    println!("Other limits    {}", checked.rules);
    println!("Deletions       {}", checked.deletions);
    println!("Descriptions    {}", checked.descriptions);
    print_gaps(checked.gaps);
    println!();
    println!("Every file is as it was when the backup was made, so it can be restored.");
    Ok(warn_of_damage(&checked.backup, checked.segment_gaps))
}

/// Creates a database from a backup in the data directory of the settings.
pub fn restore(
    path: &Path,
    config: &ServerConfig,
    keep_expired: bool,
    allow_damage: Option<AllowDamage>,
    logs: Option<&RestoreLogs>,
) -> anyhow::Result<(ExitCode, Vec<String>)> {
    let directory = &config.data_dir;
    println!(
        "Restoring {} to {}. This reads every byte of it twice.",
        path.display(),
        directory.display()
    );
    let options = RestoreOptions {
        keep_expired,
        disk: config.engine.disk,
        allow_damage,
    };
    let report = match logs {
        Some(logs) => restore_with_logs(path, directory, options, logs),
        None => create_database(path, directory, options),
    };
    let report = report.with_context(|| format!("failed to restore {}", path.display()))?;
    println!();
    print_backup(&report.backup);
    print_points(&report);
    if let Some(stopped) = &report.logs {
        print_stopped(stopped);
    }
    print_damage(&report);
    println!();
    if report.gaps == 0 && report.damaged_segments.is_empty() {
        println!("The database is complete. Before you start the server:");
    } else {
        println!(
            "The database has everything that the backup could read, and lacks only the points of the notes\nabove. \
             Before you start the server:"
        );
    }
    println!(
        "- Settings, passwords, and certificates aren't part of a backup. Check that you have them."
    );
    if report.logs.is_none() {
        println!(
            "- Everything that was changed after the backup is as before. Points that were deleted since then are\n  \
             back, and limits that were shortened have their old length. Repeat what has to last, such as\n  \
             deletions that a law demands, before clients can connect."
        );
    } else {
        println!(
            "- Every change until the place above is there. What was changed after it is missing."
        );
    }
    let keep_expired = keep_expired || !report.without.is_empty();
    print_expired(&report, keep_expired, config.engine.expiry_delay);
    let code = warn_of_damage(&report.backup, report.segment_gaps);
    let is_damaged = !report.damaged_segments.is_empty() || !report.without.is_empty();
    let code = if is_damaged {
        ExitCode::from(DAMAGED)
    } else {
        code
    };
    Ok((code, lost(&report)))
}

/// Says in a few words what a restore with `--allow-damage` accepted to lose, for the record of commands.
fn lost(report: &RestoreReport) -> Vec<String> {
    let mut lost = Vec::new();
    if !report.damaged_segments.is_empty() {
        let count = report.damaged_segments.len() as u64;
        lost.push(format!("{} copied with damage", counted(count, "segment")));
    }
    if !report.left_out.is_empty() {
        let count = report.left_out.len() as u64;
        lost.push(format!("{} left out", counted(count, "segment")));
    }
    lost.extend(report.without.iter().map(ToString::to_string));
    lost
}

/// Says where a restore with logs stopped, so that another one can stop at the same place.
fn print_stopped(stopped: &Stopped) {
    if stopped.is_unlocked {
        println!(
            "Not locked      the old data directory can't be written, so it was read without its lock. No server may \
             run there"
        );
    }
    println!(
        "Carried out     {} from the logs, as a replica would",
        counted(stopped.changes, "change")
    );
    let place = format!("{}:{}", stopped.log, stopped.byte);
    if stopped.is_end {
        let last = stopped.mark_before.map_or_else(
            || "no write after the backup".to_owned(),
            |ms| format!("the last write is from about {}", UtcTime::from_millis(ms)),
        );
        println!("Stopped at      the end of the logs, {place}: {last}");
        return;
    }
    if !stopped.is_moment {
        println!(
            "Stopped at      {place}, the end of the logs that are there. The live log of the old data directory \
             isn't\n                among them, so writes after it may be missing"
        );
        return;
    }
    println!("Stopped at      {place}, which --until-position {place} reaches again");
    match (stopped.mark_before, stopped.mark_after) {
        (Some(before), Some(after)) => println!(
            "Between marks   {} and {}, {} ms apart. Writes between them may be from either side of the moment",
            UtcTime::from_millis(before),
            UtcTime::from_millis(after),
            after - before
        ),
        (None, Some(after)) => println!(
            "Before          the first mark, at {}",
            UtcTime::from_millis(after)
        ),
        _ => {}
    }
    if let (Some(before), Some((log, byte))) = (stopped.mark_before, stopped.mark_before_at)
        && (log, byte) != (stopped.log, stopped.byte)
    {
        println!(
            "To be sure      that nothing after {} is in it, restore with --until-position {log}:{byte}, in front of \
             that mark",
            UtcTime::from_millis(before)
        );
    }
    for (before, after) in &stopped.jumps {
        println!(
            "WARNING: after that place, the time of the marks goes from {} to {}. The clock was changed, or the log \
             wasn't synchronized for a while, so moments around it may stop earlier than they seem to.",
            UtcTime::from_millis(*before),
            UtcTime::from_millis(*after)
        );
    }
}

fn print_backup(backup: &Backup) {
    println!(
        "Made            {} by Nova {}",
        UtcTime::from_millis(backup.timestamp),
        backup.version
    );
    println!("Points          {}", backup.points);
    println!(
        "Size            {} bytes in {}",
        backup.bytes(),
        counted(backup.files.len() as u64, "file")
    );
}

fn print_points(report: &RestoreReport) {
    println!("Restored        {}", counted(report.points, "point"));
    if report.expired > 0 {
        println!(
            "Left out        {} that had expired",
            counted(report.expired, "point")
        );
    }
    if report.deleted > 0 {
        println!(
            "Left out        {} that had been deleted",
            counted(report.deleted, "point")
        );
    }
    println!("Default limit   {}", report.default_retention);
    println!("Other limits    {}", report.rules);
    println!("Descriptions    {}", report.descriptions);
    print_gaps(report.gaps);
}

/// Says what a restore with `--allow-damage` did with damage that happened after the backup was made.
fn print_damage(report: &RestoreReport) {
    if !report.damaged_segments.is_empty() {
        println!();
        println!(
            "WARNING: these segments were damaged since the backup was made, and were copied as they are. Run\n\
             `nova-server repair` before you start the server. It says which series and times are affected:"
        );
        for path in &report.damaged_segments {
            println!("- {}", path.display());
        }
    }
    if !report.left_out.is_empty() {
        println!();
        println!(
            "WARNING: these segments of the backup couldn't be opened, and were left out. Nothing says which series\n\
             they had, so queries say that they may miss points of every series, at any time:"
        );
        for (path, reason) in &report.left_out {
            println!("- {}: {reason}", path.display());
        }
    }
    for file in &report.without {
        println!();
        let lost = match file {
            LimitFile::Rules => {
                "the limits that RETENTION SET gave, the rollups, and the rules from one series into another\n\
                 (TS.CREATERULE) are lost. The values that they calculated stay as series, but nothing calculates\n\
                 them anymore, and the default limit applies to them"
            }
            LimitFile::Descriptions => {
                "the limits and labels that series were created with are lost"
            }
        };
        println!(
            "WARNING: {file} was missing or damaged, so the database has an empty one, and {lost}.\n\
             No point was left out because it had expired, since those limits aren't known. Set them again before\n\
             the server deletes points by the default limit."
        );
    }
}

/// Says that some points of the database couldn't be read when the backup was made.
fn print_gaps(gaps: usize) {
    if gaps > 0 {
        println!(
            "Lost points     {}, of blocks or segments that couldn't be read when the backup",
            counted(gaps as u64, "note")
        );
        println!("                was made. Queries say which points they miss");
    }
}

/// Says which points are in the database and hidden, and how to keep them if somebody wants that.
fn print_expired(report: &RestoreReport, keep_expired: bool, delay: Duration) {
    if report.still_expired.is_empty() {
        return;
    }
    println!();
    if keep_expired {
        println!(
            "WARNING: these points have expired. They are hidden, and the server deletes them for good {} after its\n\
             start (expiry_delay_ms), unless you change their limits before:",
            seconds(delay)
        );
    } else {
        println!(
            "These points have expired and were copied nevertheless, because a damaged block is near them. They stay\n\
             hidden, and the server deletes them once it can:"
        );
    }
    for expired in &report.still_expired {
        let StillExpired {
            limit,
            points,
            first,
        } = expired;
        let points = counted(*points, "point");
        let first = UtcTime::from_millis(*first);
        println!(
            "- {points}, the first from {first}, because of {}",
            reason(limit)
        );
        if keep_expired {
            println!("  {}", advice(limit));
        }
    }
}

fn reason(limit: &AppliedLimit) -> String {
    match limit {
        AppliedLimit::Default => "the default limit".to_owned(),
        AppliedLimit::Rule(selector) => format!("the limit for {selector}"),
        AppliedLimit::Series => "the limits that clients gave to single series".to_owned(),
        AppliedLimit::Rollup(name) => format!("the limit for the values of the rollup {name}"),
    }
}

/// Says how to keep points that a limit hides.
fn advice(limit: &AppliedLimit) -> String {
    match limit {
        AppliedLimit::Default => {
            "Start the server with a longer `retention`, such as --retention forever".to_owned()
        }
        AppliedLimit::Rule(selector) => {
            format!("Right after the start, run RETENTION SET {selector} <limit> with a longer one")
        }
        AppliedLimit::Series => {
            "These limits can't be changed yet, so no query returns the points. With a higher `expiry_delay_ms`, the \
             server keeps them for longer"
                .to_owned()
        }
        AppliedLimit::Rollup(name) => format!(
            "Right after the start, run ROLLUP SET for {name} again with a longer limit after KEEP"
        ),
    }
}

fn seconds(delay: Duration) -> String {
    let seconds = delay.as_secs();
    if seconds >= 120 && seconds.is_multiple_of(60) {
        counted(seconds / 60, "minute")
    } else {
        counted(seconds, "second")
    }
}

/// Warns if blocks were already damaged in the database, or if notes say that the backup lacks whole segments or
/// series in them, and returns how the program ends.
fn warn_of_damage(backup: &Backup, segment_gaps: usize) -> ExitCode {
    let blocks = backup.damaged_blocks();
    if blocks == 0 && segment_gaps == 0 {
        return ExitCode::SUCCESS;
    }
    if segment_gaps > 0 {
        println!();
        println!(
            "WARNING: this backup lacks points that the server couldn't read when it was made, of whole\nsegments \
             or series in them ({}). An older backup may have them, so keep those that you have.",
            counted(segment_gaps as u64, "note")
        );
    }
    if blocks == 0 {
        return ExitCode::from(DAMAGED);
    }
    println!();
    println!(
        "WARNING: {} in this backup, because they were already damaged in the database. An older\nbackup may have \
         them intact, so keep those that you have. In a restored database, `nova-server repair`\nshows what is \
         affected.",
        if blocks == 1 {
            "1 block is damaged".to_owned()
        } else {
            format!("{blocks} blocks are damaged")
        }
    );
    ExitCode::from(DAMAGED)
}
