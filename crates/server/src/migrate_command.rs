//! The command `nova-server migrate`.

use std::process::ExitCode;

use nova_engine::{Bytes, MigrationPlan, MigrationStep, migrate, plan_migration};
use nova_replication::{STATE_FILE_NAME, failover::VOTES_FILE_NAME};
use nova_server::ServerConfig;

/// The files whose presence means that a database replicates, or did.
const REPLICATION_FILES: [&str; 2] = [STATE_FILE_NAME, VOTES_FILE_NAME];

/// Says what would be done to bring every file of a stopped server to the newest formats, and with `apply` does it.
pub fn run(config: &ServerConfig, apply: bool) -> anyhow::Result<ExitCode> {
    let directory = &config.data_dir;
    let options = config.engine;
    let min_free = |size| options.disk.min_free(size);
    let plan = plan_migration(directory, options.retention, min_free, &REPLICATION_FILES)?;
    print_plan(&plan);
    if plan.is_done() {
        println!("Every file has the newest format already. Nothing was changed.");
        return Ok(ExitCode::SUCCESS);
    }
    if !apply {
        println!("Nothing was changed. Add --apply to start.");
        return Ok(ExitCode::SUCCESS);
    }
    println!();
    migrate(directory, options, &REPLICATION_FILES, |step| match step {
        MigrationStep::Noted(version) => {
            println!("Noted in NEEDS that Nova {version} or later is needed.");
        }
        MigrationStep::LogsMoved => println!("Moved the points of the logs to segments."),
        MigrationStep::Segment {
            path,
            points,
            deleted,
        } => println!(
            "Wrote {} again with {points} points, without {deleted} deleted ones.",
            path.display()
        ),
    })?;
    println!("Every file has the newest format now.");
    Ok(ExitCode::SUCCESS)
}

fn print_plan(plan: &MigrationPlan) {
    println!(
        "{:<10}{:<9}{:>7}{:>12}   To do",
        "File", "Version", "Files", "Size"
    );
    let mut versions: Vec<u32> = plan
        .segments
        .iter()
        .map(|segment| segment.version)
        .collect();
    versions.sort_unstable();
    versions.dedup();
    for version in versions {
        let segments: Vec<_> = plan
            .segments
            .iter()
            .filter(|segment| segment.version == version)
            .collect();
        let bytes = segments.iter().map(|segment| segment.bytes).sum();
        let to_do = if segments[0].is_old() {
            format!(
                "write again as version {}",
                nova_engine::NEWEST_SEGMENT_VERSION
            )
        } else {
            "nothing".to_owned()
        };
        println!(
            "{:<10}{:<9}{:>7}{:>12}   {to_do}",
            "segments",
            version,
            segments.len(),
            Bytes(bytes).to_string()
        );
    }
    let (logs, bytes) = plan.logs;
    if logs > 0 && plan.replicates {
        println!(
            "{:<10}{:<9}{logs:>7}{:>12}   keep, because this database replicates",
            "logs",
            "-",
            Bytes(bytes).to_string()
        );
    } else if logs > 0 {
        println!(
            "{:<10}{:<9}{logs:>7}{:>12}   move to segments",
            "logs",
            "-",
            Bytes(bytes).to_string()
        );
    }
    println!();
    let usable = plan.usable_bytes.map_or_else(String::new, |usable| {
        format!(", and {} can be used", Bytes(usable))
    });
    println!(
        "Needs {} of free space at most{usable}.",
        Bytes(plan.most_bytes())
    );
    println!("Afterwards, Nova {} or later is needed.", plan.needs);
}
