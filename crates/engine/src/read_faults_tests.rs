//! Reads that the disk can't do, in the middle of a segment, while the engine merges, copies and starts.

use std::{
    io,
    ops::Range,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use nova_storage::read_faults::{Failing, fail_reads};
use tempfile::tempdir;

use crate::{
    DiskSegment, Engine,
    checkpoint::{
        Stage,
        tests::{hook, limits, wait_until_idle},
    },
    merge_policy::FAN_OUT,
    retention::tests::{read, wait_until, write},
};

/// Points in each segment.
const POINTS: usize = 500;

/// Writes `FAN_OUT` segments of `cpu` while nothing is merged, and returns their paths, oldest first.
fn segments(directory: &Path) -> Vec<PathBuf> {
    let no_merges = |stage| match stage {
        Stage::Merging => Err(io::Error::other("nothing is merged yet")),
        _ => Ok(()),
    };
    let engine = Engine::open_with_hook(directory, limits(POINTS), hook(no_merges)).unwrap();
    for segment in 0..FAN_OUT {
        let start = i64::try_from(segment * POINTS).unwrap();
        write(
            &engine,
            "cpu",
            start..start + i64::try_from(POINTS).unwrap(),
        );
        wait_until("a segment", || engine.disk_segment_count() == segment + 1);
    }
    let disk = engine.shared.read_memory().disk();
    disk.iter()
        .map(|segment| segment.path().to_owned())
        .collect()
}

/// Where the first block of a segment is.
fn first_block(path: &Path) -> Range<u64> {
    let segment = DiskSegment::open(path).unwrap();
    let series = segment.series().next().unwrap();
    series
        .blocks(i64::MIN, i64::MAX)
        .next()
        .unwrap()
        .file_range()
}

fn all_points() -> Vec<i64> {
    (0..i64::try_from(FAN_OUT * POINTS).unwrap()).collect()
}

/// A merge whose read fails once, as over a loose cable, is tried again after a pause, and then has every point.
#[test]
fn a_merge_whose_read_fails_once_is_tried_again() {
    let directory = tempdir().unwrap();
    let paths = segments(directory.path());
    let fault = fail_reads(&paths[0], first_block(&paths[0]), Failing::Once);
    let engine = Engine::open_with_limits(directory.path(), limits(POINTS)).unwrap();
    wait_until("the merge", || engine.disk_segment_count() == 1);
    wait_until_idle(&engine);
    assert_eq!(fault.failed(), 1);
    assert_eq!(engine.metrics().merge_failures.get(), 1);
    assert_eq!(read(&engine, "cpu"), all_points());
    assert!(!paths[0].exists());
}

/// A merge that can't read a block leaves the segments as they are, says which file failed, and tries again only
/// after pauses that grow, not as fast as it can. Once the disk reads the block again, the merge is done.
#[test]
fn a_merge_that_cant_read_a_block_keeps_the_segments_and_pauses() {
    let directory = tempdir().unwrap();
    let paths = segments(directory.path());
    let fault = fail_reads(&paths[0], first_block(&paths[0]), Failing::Always);
    let started = Instant::now();
    let engine = Engine::open_with_limits(directory.path(), limits(POINTS)).unwrap();
    wait_until("a failed merge", || engine.status().merge_failure.is_some());
    let failure = engine.status().merge_failure.unwrap();
    let name = paths[0].file_name().unwrap().to_str().unwrap();
    assert!(failure.contains(name), "{failure}");
    // Each pause is twice the one before, from 10 milliseconds in tests and a second otherwise.
    let mut failures = Vec::new();
    while started.elapsed() < Duration::from_secs(3) {
        if fault.failed() > failures.len() {
            failures.push(started.elapsed());
        }
        thread::sleep(Duration::from_millis(1));
    }
    assert!(failures.len() <= 12, "{failures:?}");
    let last_pause = failures[failures.len() - 1] - failures[failures.len() - 2];
    assert!(last_pause >= Duration::from_millis(400), "{failures:?}");
    assert_eq!(engine.disk_segment_count(), FAN_OUT);
    assert!(paths.iter().all(|path| path.exists()));

    drop(fault);
    wait_until("the merge", || engine.disk_segment_count() == 1);
    wait_until_idle(&engine);
    assert_eq!(read(&engine, "cpu"), all_points());
}

/// Where the index of a segment is: after its last block, to the end of the file.
fn index(path: &Path) -> Range<u64> {
    let segment = DiskSegment::open(path).unwrap();
    let blocks = segment
        .series()
        .flat_map(|series| series.blocks(i64::MIN, i64::MAX));
    let end = blocks.map(|block| block.file_range().end).max().unwrap();
    end..std::fs::metadata(path).unwrap().len()
}

/// A start reads only the indexes. One that the disk can't read is taken from its copy, and every point is there. If
/// the copy can't be read either, the engine still starts, says which segment waits, and has every other point.
#[test]
fn a_start_takes_an_index_the_disk_cant_read_from_its_copy() {
    let directory = tempdir().unwrap();
    let paths = segments(directory.path());
    let open = || {
        let no_merges = |stage| match stage {
            Stage::Merging => Err(io::Error::other("nothing is merged here")),
            _ => Ok(()),
        };
        Engine::open_with_hook(directory.path(), limits(POINTS), hook(no_merges)).unwrap()
    };
    let _index = fail_reads(&paths[1], index(&paths[1]), Failing::Always);
    let engine = open();
    assert_eq!(read(&engine, "cpu"), all_points());
    assert!(engine.status().waiting_segments.is_empty());
    drop(engine);

    let copy = paths[1].with_extension("index");
    let len = std::fs::metadata(&copy).unwrap().len();
    let _copy = fail_reads(&copy, 0..len, Failing::Always);
    let engine = open();
    let waiting = engine.status().waiting_segments;
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    let points = i64::try_from(POINTS).unwrap();
    let expected: Vec<_> = all_points()
        .into_iter()
        .filter(|time| !(points..2 * points).contains(time))
        .collect();
    assert_eq!(read(&engine, "cpu"), expected);
}

/// A backup has every block it can read. One whose sector is gone becomes zeros, is counted, and the backup is
/// whole as its list says: it never claims a block it doesn't have.
#[test]
fn a_backup_counts_a_block_the_disk_cant_read() {
    let (directory, backups) = (tempdir().unwrap(), tempdir().unwrap());
    let paths = segments(directory.path());
    let engine = Engine::open_with_limits(directory.path(), limits(POINTS)).unwrap();
    wait_until("the merge", || engine.disk_segment_count() == 1);
    wait_until_idle(&engine);
    let merged = engine.shared.read_memory().disk()[0].path().to_owned();
    assert!(!paths.contains(&merged));
    let fault = fail_reads(&merged, first_block(&merged), Failing::Always);
    let report = engine.back_up(backups.path(), None).unwrap();
    assert!(fault.failed() >= 1);
    assert_eq!(report.contents.damaged_blocks(), 1);
    let checked = nova_storage::check_backup(&report.path).unwrap();
    assert!(checked.is_intact(), "{:?}", checked.faults);
}
