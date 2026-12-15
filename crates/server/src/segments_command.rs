//! The `nova-server segments` command.

use std::{path::Path, process::ExitCode};

use anyhow::Context;
use nova_engine::{LiveSegment, list_segments};

use crate::repair_command::{DAMAGE_FOUND, Problem, counted};

/// Lists the live segments of a database, and with `series` also what they hold of each series.
pub fn run(data_directory: &Path, series: bool) -> anyhow::Result<ExitCode> {
    let segments = list_segments(data_directory).with_context(|| {
        format!(
            "failed to list the segments in {}",
            data_directory.display()
        )
    })?;
    for segment in &segments {
        print_segment(segment, series);
        println!();
    }
    let opened = || {
        segments
            .iter()
            .filter_map(|live| live.segment.as_ref().ok())
    };
    println!(
        "{}, {}, {} bytes",
        counted(segments.len() as u64, "segment"),
        counted(opened().map(|segment| segment.points()).sum(), "point"),
        opened().map(|segment| segment.file_bytes()).sum::<u64>()
    );
    Ok(if opened().count() == segments.len() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(DAMAGE_FOUND)
    })
}

fn print_segment(live: &LiveSegment, series: bool) {
    println!("Segment         {}", live.path.display());
    let segment = match &live.segment {
        Ok(segment) => segment,
        Err(error) => {
            println!("{:<16}{error}", Problem::of(error).label());
            return;
        }
    };
    println!("Size            {} bytes", segment.file_bytes());
    println!("Series          {}", segment.series().len());
    println!("Points          {}", segment.points());
    if segment.uses_index_copy() {
        println!("Index           Damaged, so its copy is used");
    }
    if let Some((start, end)) = segment.span() {
        println!("Times           {start} to {end}");
    }
    if !series {
        return;
    }
    for series in segment.series() {
        let blocks = || series.blocks(i64::MIN, i64::MAX);
        let points: u64 = blocks().map(|block| u64::from(block.stats().count)).sum();
        let (Some(first), Some(last)) = (blocks().next(), blocks().last()) else {
            continue;
        };
        println!(
            "  {}: {} from {} to {}, {} bytes",
            series.key(),
            counted(points, "point"),
            first.stats().start,
            last.stats().end,
            blocks().map(|block| block.file_bytes()).sum::<u64>()
        );
    }
}
