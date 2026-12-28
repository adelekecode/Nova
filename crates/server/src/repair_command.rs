//! The `nova-server repair` command.

use std::{path::Path, process::ExitCode};

use anyhow::{Context, bail};
use nova_engine::{
    CheckedSegment, Gap, LimitFile, LogReport, LogStart, Loss, Losses, LostBlock,
    MisdescribedBlock, RepairOptions, RepairedSegment, StorageError, UnclearStart, UnknownRecords,
    UtcTime, WaitingSegment, find_losses, find_missing, inspect_logs, inspect_segments_with,
    repair_logs,
};
use nova_server::primary_of;
use nova_types::Retention;

/// Returned when a check finds damage and leaves it in place, so scripts can tell it from success
/// and from errors, which exit with 1.
pub const DAMAGE_FOUND: u8 = 2;
/// Most damaged ranges, and most unknown records, of a log to list individually.
const MAX_LISTED_RANGES: usize = 20;

/// Why a segment can't be used, which decides what helps.
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Problem {
    Damaged,
    /// The system refuses to read it, so whether it is damaged is unknown.
    Unreadable,
    /// It is intact.
    NewerVersion,
}

impl Problem {
    pub fn of(error: &StorageError) -> Self {
        match error {
            error if error.needs_newer_version() => Self::NewerVersion,
            StorageError::Io { .. } => Self::Unreadable,
            _ => Self::Damaged,
        }
    }

    /// What the line with the error starts with.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Damaged => "Damaged",
            Self::Unreadable => "Unreadable",
            Self::NewerVersion => "Newer version",
        }
    }

    /// Why a segment with this problem isn't given up.
    const fn reason_to_wait(self) -> &'static str {
        match self {
            // Only the copy of its index is out of reach.
            Self::Damaged => "The copy of its index can't be read now, and may help to read it",
            Self::Unreadable => "Find out why the system can't read it first",
            Self::NewerVersion => "Use the version of Nova that wrote it",
        }
    }

    const fn advice(self) -> &'static str {
        match self {
            Self::Damaged => {
                "A damaged segment that can't be repaired has to be restored from a backup."
            }
            Self::Unreadable => {
                "A segment that can't be read may be intact. Find out why first, such as missing\n\
                 permissions. It only has to be restored from a backup if the disk can't read it."
            }
            Self::NewerVersion => {
                "A segment from a newer version of Nova is intact. Use that version for this database."
            }
        }
    }
}

/// What a check found.
#[derive(Clone, Copy, Default)]
struct Found {
    damage: bool,
    /// Whether `--apply` would repair some of it.
    repairable: bool,
}

/// Reports the state of a database's logs and segments and, with `apply`, leaves out any damaged parts.
///
/// `retention` is the setting for series that no stored rule matches. `options` is for the logs.
pub fn run(
    data_directory: &Path,
    retention: Option<Retention>,
    apply: bool,
    options: RepairOptions,
) -> anyhow::Result<ExitCode> {
    // Neither needs the other, so an error in one doesn't prevent saving what is in the other.
    let logs = run_logs(data_directory, apply, options);
    println!();
    let segments = run_segments(data_directory, retention, apply);
    let (logs, segments) = match (logs, segments) {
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
    list_losses(&losses_of(data_directory)?);
    if apply || !(logs.damage || segments.damage) {
        return Ok(ExitCode::SUCCESS);
    }
    println!();
    if logs.repairable || segments.repairable {
        println!(
            "Nothing was changed. To keep everything that is intact and drop the damaged parts, run"
        );
        println!("the same command with --apply. Each original file is kept as a backup.");
    } else {
        println!("Nothing was changed.");
    }
    Ok(ExitCode::from(DAMAGE_FOUND))
}

/// Reports what is lost with a missing file of limits and, with `apply`, puts an empty one in its place.
///
/// `retention` is the setting for series that no other limit applies to.
pub fn run_without(
    data_directory: &Path,
    retention: Option<Retention>,
    file: LimitFile,
    apply: bool,
) -> anyhow::Result<ExitCode> {
    let missing = find_missing(data_directory, file)
        .with_context(|| format!("failed to look for {file} in {}", data_directory.display()))?;
    let Some(missing) = missing else {
        bail!(
            "{file} isn't missing in {}, so nothing was changed. If it is damaged, restore it from a backup, or move \
             it somewhere else first",
            data_directory.display()
        );
    };
    let lost = match file {
        LimitFile::Rules => "all limits set with RETENTION SET, and all rollups",
        LimitFile::Descriptions => {
            "all limits and labels that series were given with TS.CREATE or TS.ADD"
        }
    };
    println!("{file} is missing in {}.", data_directory.display());
    match missing.rollups()? {
        0 => {}
        1 => println!("The database has 1 rollup. Its name was only in this file."),
        many => println!("The database has {many} rollups. Their names were only in this file."),
    }
    println!();
    if !apply {
        println!("If you have a backup, restore the file from there.");
        println!("Otherwise, run the same command with --apply. This gives up {lost}.");
        println!("Nothing was changed.");
        return Ok(ExitCode::from(DAMAGE_FOUND));
    }
    let retention = missing.default_retention(retention)?;
    missing
        .give_up()
        .with_context(|| format!("failed to write an empty {file}"))?;
    println!("There is an empty one now. This gave up {lost}.");
    println!();
    println!(
        "The default limit applies instead, which is {retention} here. Check that it is long enough"
    );
    println!(
        "before you start the server, since it deletes older points, and then set the limits again."
    );
    if file == LimitFile::Rules {
        println!();
        println!(
            "The values of rollups stay, as ordinary series that nothing updates. To calculate new ones, set each"
        );
        println!("rollup again with another name: ROLLUP SET <selector> EVERY <width> AS <name>.");
    }
    Ok(ExitCode::SUCCESS)
}

/// Says what is lost with segments that can't be read and, with `apply`, gives it up for good.
pub fn accept_loss(
    data_directory: &Path,
    segments: &[u64],
    apply: bool,
) -> anyhow::Result<ExitCode> {
    let losses = losses_of(data_directory)?;
    for number in segments {
        let Some(loss) = losses.all().get(number) else {
            bail!(
                "nothing is lost with segment {number} as a whole, so nothing was changed. nova-server repair lists the \
                 segments whose loss can be accepted, and with --apply, it repairs damaged blocks"
            );
        };
        if let Some(waiting) = loss.waiting.as_ref().filter(|waiting| !waiting.is_lost) {
            bail!(
                "segment {number} can't be opened, but its points may be intact, so nothing was changed: {}. {}",
                waiting.segment.error,
                Problem::of(&waiting.segment.error).reason_to_wait()
            );
        }
        print_loss(*number, loss, usize::MAX);
    }
    println!();
    // Before anything about giving up, since this loses nothing.
    if let Some(primary) = primary_of(data_directory)? {
        println!(
            "This server is a replica of {primary}. A new copy from there has these points if the"
        );
        println!(
            "primary does: set replica_of, and start this server with an empty data directory."
        );
        println!();
    }
    if !apply {
        println!("If a backup has these points, restore them from there instead.");
        println!(
            "Otherwise, run the same command with --apply. It gives them up for good: answers no"
        );
        println!(
            "longer say that they may be missing. Where they had replaced earlier values, answers"
        );
        println!("have the earlier ones. What is left of the files is kept under other names.");
        println!("Nothing was changed.");
        return Ok(ExitCode::from(DAMAGE_FOUND));
    }
    let kept = losses.accept(segments).with_context(|| {
        format!(
            "failed to give up all of these points in {}. Those that weren't are still said to be missing, and the \
             same command can be repeated",
            data_directory.display()
        )
    })?;
    println!("These points were given up. Answers no longer say that they may be missing.");
    for path in kept {
        println!("Kept            {}", path.display());
    }
    Ok(ExitCode::SUCCESS)
}

fn losses_of(data_directory: &Path) -> anyhow::Result<Losses> {
    find_losses(data_directory).with_context(|| {
        format!(
            "failed to look for lost segments in {}",
            data_directory.display()
        )
    })
}

/// Lists what can be given up with `--accept-loss`.
fn list_losses(losses: &Losses) {
    let mut lost = losses
        .all()
        .iter()
        .filter(|(_, loss)| loss.can_be_accepted());
    let Some(first) = lost.next() else {
        return;
    };
    println!();
    println!("Answers say that they may lack the points of these segments:");
    for (number, loss) in std::iter::once(first).chain(lost) {
        print_loss(*number, loss, MAX_LISTED_RANGES);
    }
    println!();
    println!(
        "Restore a backup if one has them. If not, --accept-loss with the number of a segment gives"
    );
    println!("up its points for good.");
}

/// Prints what is lost with a segment, with at most so many series.
fn print_loss(number: u64, loss: &Loss, most: usize) {
    println!();
    println!("Lost segment    {number}");
    match &loss.waiting {
        Some(WaitingSegment { segment, .. }) => println!("Reason          {}", segment.error),
        None => {
            println!(
                "Reason          They were lost before, here or where this database was copied from"
            );
        }
    }
    let noticed = loss.notes.iter().map(|note| note.noticed_ms).min();
    if let Some(noticed) = noticed {
        println!("Noticed         {}", UtcTime::from_millis(noticed));
    }
    println!("Points          At most:");
    for gap in loss.points().take(most) {
        print_gap(gap);
    }
    if let Some(more) = loss.points().count().checked_sub(most.saturating_add(1)) {
        println!("  and {} more", more + 1);
    }
}

fn print_gap(gap: &Gap) {
    match &gap.series {
        Some(series) => println!("  {series}"),
        None => println!("  any series"),
    }
    let points = match gap.points {
        u64::MAX => String::from("any number of points"),
        points => counted(points, "point"),
    };
    if (gap.start, gap.end) == (i64::MIN, i64::MAX) {
        println!("    {points} at any time");
    } else {
        println!("    {points} from {} to {}", gap.start, gap.end);
    }
}

fn run_logs(data_directory: &Path, apply: bool, options: RepairOptions) -> anyhow::Result<Found> {
    let logs = inspect_logs(data_directory, options.unclear)
        .with_context(|| format!("failed to check the logs in {}", data_directory.display()))?;
    // Before anything changes.
    for (log, report) in &logs {
        print_log(log, report);
    }
    let is_any = |check: fn(&LogReport) -> bool| logs.iter().any(|(_, report)| check(report));
    let has_unknown = is_any(|report| !report.unknown.is_empty());
    let has_unclear_start = is_any(|report| report.start == LogStart::Unclear);
    let has_lost_start = is_any(|report| report.start == LogStart::Lost);
    if has_unknown {
        print_unknown_advice(options.unknown);
    }
    if has_unclear_start {
        print_unclear_advice(options.unclear);
    }
    if has_lost_start {
        println!();
        println!(
            "A log whose start is damaged in both places can't be repaired. Restore a backup."
        );
    }
    let must_stay = has_lost_start
        || has_unknown && options.unknown == UnknownRecords::Refuse
        || has_unclear_start && options.unclear == UnclearStart::Refuse;
    if !apply {
        let damage = has_unknown || has_unclear_start || is_any(|report| !report.damage.is_empty());
        return Ok(Found {
            damage,
            repairable: damage && !must_stay,
        });
    }
    if must_stay {
        bail!(
            "the logs in {} were not changed, because some of what they have can't be read",
            data_directory.display()
        );
    }

    let repairs = repair_logs(data_directory, options).with_context(|| {
        format!(
            "failed to repair the logs in {}; everything they held is still there",
            data_directory.display()
        )
    })?;
    for (log, repair) in repairs {
        if let Some(backup) = repair.backup {
            println!();
            println!(
                "Repaired. {} now holds only the intact writes.",
                log.display()
            );
            println!("Original log kept at {}", backup.display());
        }
    }
    Ok(Found::default())
}

/// Says what to do about records that this version can't read.
fn print_unknown_advice(unknown: UnknownRecords) {
    println!();
    if unknown == UnknownRecords::Drop {
        println!("With --drop-unknown-records, what only a newer version can read is dropped too.");
        return;
    }
    println!("If a newer version of Nova has used this database, repair it with that version.");
    println!(
        "--drop-unknown-records drops them, and --apply changes nothing in the logs without it."
    );
}

/// Says what to do about a log whose format is unclear.
fn print_unclear_advice(unclear: UnclearStart) {
    println!();
    if unclear != UnclearStart::Refuse {
        println!("With --assume-log-format, the result is wrong if a log has the other format.");
        return;
    }
    println!(
        "Nova can't tell which format a log has, and --apply changes nothing in the logs. Look at"
    );
    println!(
        "what it has with --assume-log-format earlier, for logs that an earlier version of Nova"
    );
    println!("wrote, and with --assume-log-format current. Use --apply only with the right one.");
}

fn run_segments(
    data_directory: &Path,
    retention: Option<Retention>,
    apply: bool,
) -> anyhow::Result<Found> {
    let reading_again = |path: &Path| {
        println!(
            "The disk can't read a block of {}, so it is read again after pauses of up to 10 seconds.",
            path.display()
        );
    };
    let inspection =
        inspect_segments_with(data_directory, retention, reading_again).with_context(|| {
            format!(
                "failed to check the segments in {}; they were not changed",
                data_directory.display()
            )
        })?;
    let segments = inspection.segments();
    let intact = segments
        .iter()
        .filter_map(|found| found.result.as_ref().ok());
    let repairable = intact.clone().filter(|check| check.is_damaged()).count();
    let problems: Vec<_> = segments
        .iter()
        .filter_map(|found| found.result.as_ref().err().map(Problem::of))
        .collect();
    let unrepairable = problems
        .iter()
        .filter(|problem| **problem == Problem::Damaged)
        .count();
    let damaged = repairable + unrepairable;
    println!(
        "Segments        {}, of which {damaged} damaged",
        segments.len()
    );
    let unknown = problems.len() - unrepairable;
    if unknown > 0 {
        println!("Not checked     {}", counted(unknown as u64, "segment"));
    }
    println!(
        "Intact          {}",
        counted(intact.map(|check| check.points).sum(), "point")
    );
    for segment in segments {
        print_segment(segment);
    }
    if !problems.is_empty() {
        println!();
        for problem in [Problem::Damaged, Problem::Unreadable, Problem::NewerVersion] {
            if problems.contains(&problem) {
                println!("{}", problem.advice());
            }
        }
        println!("Until then, --apply leaves every segment as it is.");
    }
    if !apply {
        if unknown > 0 {
            bail!(
                "{} could not be checked",
                counted(unknown as u64, "segment")
            );
        }
        return Ok(Found {
            damage: damaged > 0,
            repairable: repairable > 0 && problems.is_empty(),
        });
    }

    inspection.repair(print_repaired).with_context(|| {
        format!(
            "failed to repair all segments in {}; everything intact in them is still there",
            data_directory.display()
        )
    })?;
    Ok(Found::default())
}

fn print_repaired(segment: RepairedSegment) {
    println!();
    println!("Repaired        {}", segment.path.display());
    match segment.replacement {
        Some(replacement) => println!("The intact points are now in {}", replacement.display()),
        None => println!("No point was intact, so nothing takes its place."),
    }
    println!("Original segment kept at {}", segment.backup.display());
}

/// Prints what is wrong with a segment, if anything is.
fn print_segment(segment: &CheckedSegment) {
    let check = match &segment.result {
        Ok(check) if !check.is_damaged() => return,
        check => check,
    };
    println!();
    println!("Segment         {}", segment.path.display());
    let check = match check {
        Ok(check) => check,
        Err(error) => {
            let label = Problem::of(error).label();
            println!("{label:<16}It can't be repaired: {error}");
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
    if check.index_from_copy {
        println!(
            "Index           Damaged, so its copy was read. --apply writes the segment again."
        );
    }
    if !check.misdescribed.is_empty() {
        let blocks = check.misdescribed.len() as u64;
        println!(
            "Misdescribed    {}. The points are intact, but the",
            counted(blocks, "block")
        );
        println!(
            "                index is wrong about them. --apply keeps the points and describes"
        );
        println!("                them again:");
        for block in &check.misdescribed {
            print_misdescribed(block);
        }
    }
    if lost > 0 {
        println!("Damaged         {}. This is lost:", counted(lost, "block"));
        for lost in &check.lost {
            print_lost(lost);
        }
    }
}

fn print_misdescribed(block: &MisdescribedBlock) {
    let MisdescribedBlock {
        damage,
        points,
        span: (start, end),
    } = block;
    println!("  {}", damage.series);
    println!(
        "    {} from {start} to {end} (bytes {} to {})",
        counted(*points, "point"),
        damage.bytes.start,
        damage.bytes.end - 1
    );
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
            "    nothing visible: {points} from {} to {}, which {} (bytes {} to {}: {})",
            stats.start,
            stats.end,
            if lost.is_deleted {
                "were deleted"
            } else {
                "have expired"
            },
            damage.bytes.start,
            damage.bytes.end - 1,
            damage.fault
        );
        return;
    };
    println!(
        "    {}{points} from {start} to {end} (bytes {} to {}: {})",
        // Some of them may have expired or may have been deleted.
        if start > stats.start || lost.has_deleted {
            "at most "
        } else {
            ""
        },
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
    match report.start {
        LogStart::Known => {}
        LogStart::Unclear => println!("Start           damaged, so the format is unclear"),
        LogStart::Lost => {
            println!("Start           damaged in both places, so nothing can be read");
        }
    }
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

    if !report.unknown.is_empty() {
        println!(
            "Newer version   {} that this version can't read:",
            counted(report.unknown.len() as u64, "record")
        );
        for bytes in report.unknown.iter().take(MAX_LISTED_RANGES) {
            println!("  bytes {} to {}", bytes.start, bytes.end - 1);
        }
        if let Some(more) = report.unknown.len().checked_sub(MAX_LISTED_RANGES + 1) {
            println!("  and {} more", more + 1);
        }
    }

    if let Some(unfinished) = &report.unfinished {
        println!(
            "Unfinished      {} bytes at the end, from a write that was never confirmed. The \
             server removes them when it starts.",
            unfinished.end - unfinished.start
        );
    }
}
