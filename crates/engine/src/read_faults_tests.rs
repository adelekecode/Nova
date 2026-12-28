//! Reads that the disk can't do, in the middle of a segment, while the engine merges, copies and starts.

use std::{
    io,
    ops::Range,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use nova_storage::{
    Gap, GapFault,
    read_faults::{Failing, fail_reads},
};
use tempfile::tempdir;

use crate::{
    DiskLimits, DiskSegment, Engine, EngineOptions, ReplicationOptions,
    checkpoint::{
        Stage,
        tests::{Logged, damage_block, hook, limits, wait_until_idle},
    },
    copies::{check_copy, install_copy},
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

/// A merge whose read fails once, as over a loose cable, reads the block again at once, and has every point.
#[test]
fn a_merge_whose_read_fails_once_is_tried_again() {
    let directory = tempdir().unwrap();
    let paths = segments(directory.path());
    let fault = fail_reads(&paths[0], first_block(&paths[0]), Failing::Once);
    let engine = Engine::open_with_limits(directory.path(), limits(POINTS)).unwrap();
    wait_until("the merge", || engine.disk_segment_count() == 1);
    wait_until_idle(&engine);
    assert_eq!(fault.failed(), 1);
    assert_eq!(engine.metrics().merge_failures.get(), 0);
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
    // A try reads the block more than once, within a few milliseconds.
    let mut tries: Vec<Duration> = Vec::new();
    for failure in failures {
        if tries
            .last()
            .is_none_or(|last| failure - *last > Duration::from_millis(5))
        {
            tries.push(failure);
        }
    }
    assert!(tries.len() <= 12, "{tries:?}");
    let last_pause = tries[tries.len() - 1] - tries[tries.len() - 2];
    assert!(last_pause >= Duration::from_millis(400), "{tries:?}");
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

/// A backup reads a block again after a read that fails once, and has it. A block whose sector is gone becomes zeros,
/// is counted, and the backup is whole as its list says: it never claims a block it doesn't have.
#[test]
fn a_backup_reads_a_block_again_and_counts_one_it_cant_read() {
    let (directory, backups) = (tempdir().unwrap(), tempdir().unwrap());
    segments(directory.path());
    let engine = Engine::open_with_limits(directory.path(), limits(POINTS)).unwrap();
    wait_until("the merge", || engine.disk_segment_count() == 1);
    wait_until_idle(&engine);
    let merged = engine.shared.read_memory().disk()[0].path().to_owned();
    for (failing, damaged) in [(Failing::Once, 0), (Failing::Always, 1)] {
        let fault = fail_reads(&merged, first_block(&merged), failing);
        let name = format!("{failing:?}");
        let report = engine.back_up(backups.path(), Some(&name)).unwrap();
        assert!(fault.failed() >= 1);
        assert_eq!(report.contents.damaged_blocks(), damaged, "{failing:?}");
        let checked = nova_storage::check_backup(&report.path).unwrap();
        assert!(checked.is_intact(), "{:?}", checked.faults);
        // Its notes say which block it lacks, so that a restore can say which times are missing.
        let (_, notes) = nova_storage::load_gaps(&report.path).unwrap();
        let about_it = notes.iter().filter(|note| is_first_block(note, &merged));
        assert_eq!(about_it.count(), usize::from(damaged > 0), "{failing:?}");
        // The database notes it too, as a query does.
        if damaged > 0 {
            let is_noted = || {
                engine
                    .shared
                    .gaps
                    .notes()
                    .iter()
                    .any(|note| is_first_block(note, &merged))
            };
            wait_until("a note", is_noted);
        }
    }
}

/// Whether a note is about the first block of a segment, and says that the disk can't read it.
fn is_first_block(note: &Gap, segment: &Path) -> bool {
    let opened = DiskSegment::open(segment).unwrap();
    note.segment == nova_storage::segment_number(&opened).unwrap()
        && note.block == Some(first_block(segment).start)
        && note.fault == GapFault::Unreadable
}

/// A copy for a replica reads a block again after a read that fails once, and the replica has every point. One whose
/// sector is gone is still copied, without that block, and the replica says what it lacks.
#[test]
fn a_copy_for_a_replica_reads_a_block_again_and_says_what_it_lacks() {
    let options = |start| EngineOptions {
        limits: limits(POINTS),
        replication: Some(ReplicationOptions {
            stream: [6; 16],
            term: (1, [2; 16]),
            start,
            keep_log_bytes: 1 << 30,
        }),
        ..EngineOptions::default()
    };
    for (failing, missing) in [(Failing::Once, 0), (Failing::Always, POINTS)] {
        let (primary_directory, replica_directory) = (tempdir().unwrap(), tempdir().unwrap());
        let primary = Engine::open_with_options(primary_directory.path(), options(0)).unwrap();
        for segment in 0..2 {
            let start = i64::try_from(segment * POINTS).unwrap();
            write(
                &primary,
                "cpu",
                start..start + i64::try_from(POINTS).unwrap(),
            );
            wait_until("a segment", || primary.disk_segment_count() > segment);
        }
        wait_until_idle(&primary);
        let path = primary.shared.read_memory().disk()[0].path().to_owned();
        let fault = fail_reads(&path, first_block(&path), failing);
        let copy = primary.make_copy().unwrap();
        assert!(fault.failed() >= 1);
        drop(fault);

        let replica = replica_directory.path();
        let incoming = replica.join("incoming").join("copy");
        for file in &copy.files {
            let target = incoming.join(&file.path);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::copy(copy.path.join(&file.path), &target).unwrap();
        }
        // The copy's notes say what it lacks, so that a replica that has these points keeps them.
        let (_, notes) = nova_storage::load_gaps(&incoming).unwrap();
        let about_it = notes.iter().filter(|note| is_first_block(note, &path));
        assert_eq!(about_it.count(), usize::from(missing > 0), "{failing:?}");
        let other = tempdir().unwrap();
        let other = Engine::open_with_limits(other.path(), limits(POINTS)).unwrap();
        write(&other, "cpu", 0..i64::try_from(2 * POINTS).unwrap());
        let lacked = other.lacks_beyond(&incoming).unwrap();
        assert_eq!(lacked.len(), usize::from(missing > 0), "{failing:?}");
        check_copy(replica, &incoming, DiskLimits::default()).unwrap();
        install_copy(replica, &incoming, &[], DiskLimits::default()).unwrap();
        let replica = Engine::open_with_options(replica, options(copy.position)).unwrap();
        assert_eq!(
            read(&replica, "cpu").len(),
            2 * POINTS - missing,
            "{failing:?}"
        );
        let status = replica.status();
        let lacks = (status.damaged_blocks.0, status.missing_points);
        let missing = u64::try_from(missing).unwrap();
        assert_eq!(lacks, (usize::from(missing > 0), missing), "{failing:?}");
    }
}

/// Writes segments of `cpu` after the ones there are, waiting for each.
fn more_segments(engine: &Engine, segments: std::ops::Range<usize>) {
    for segment in segments {
        let start = i64::try_from(segment * POINTS).unwrap();
        write(engine, "cpu", start..start + i64::try_from(POINTS).unwrap());
        thread::sleep(Duration::from_millis(50));
    }
}

/// A segment with a block the disk can't read is set apart, as a damaged one is, and all others are merged. It still
/// answers queries, without only that block, and once the disk reads the block again it has all its points and is
/// no longer kept from merging.
#[test]
fn a_bad_sector_sets_its_segment_apart_and_others_merge() {
    let directory = tempdir().unwrap();
    let paths = segments(directory.path());
    let fault = fail_reads(&paths[0], first_block(&paths[0]), Failing::Always);
    let engine = Engine::open_with_limits(directory.path(), limits(POINTS)).unwrap();
    wait_until("a failed merge", || engine.status().merge_failure.is_some());
    let failure = engine.status().merge_failure.unwrap();
    let name = paths[0].file_name().unwrap().to_str().unwrap();
    assert!(failure.contains(name), "{failure}");
    more_segments(&engine, FAN_OUT..4 * FAN_OUT);
    wait_until_idle(&engine);
    let count = engine.disk_segment_count();
    assert!(count < 3 * FAN_OUT, "{count}");
    assert!(paths[0].exists());
    // Only the block that can't be read is missing, and the answer says so.
    let found = read(&engine, "cpu");
    let all: Vec<_> = (0..i64::try_from(4 * FAN_OUT * POINTS).unwrap()).collect();
    assert!(found.len() < all.len() && found.len() >= all.len() - POINTS);
    assert!(found.iter().all(|time| all.contains(time)));

    drop(fault);
    wait_until("every point", || read(&engine, "cpu") == all);
    wait_until("no failure", || engine.status().merge_failure.is_none());
}

/// A disk that is gone for a while fails every read. That sets segments apart only until they can be read again:
/// then they are merged without a restart.
#[test]
fn segments_set_apart_while_the_disk_was_gone_merge_once_it_is_back() {
    let directory = tempdir().unwrap();
    let paths = segments(directory.path());
    let faults: Vec<_> = paths
        .iter()
        .map(|path| fail_reads(path, 0..u64::MAX, Failing::Always))
        .collect();
    let engine = Engine::open_with_limits(directory.path(), limits(POINTS)).unwrap();
    wait_until("a failed merge", || engine.status().merge_failure.is_some());
    thread::sleep(Duration::from_millis(200));
    assert_eq!(engine.disk_segment_count(), FAN_OUT);
    drop(faults);
    wait_until("the merge", || engine.disk_segment_count() == 1);
    wait_until_idle(&engine);
    assert_eq!(read(&engine, "cpu"), all_points());
    wait_until("no failure", || engine.status().merge_failure.is_none());
}

/// A note of a block that the disk couldn't read is read again after a pause that grows, not only once a day. So once
/// the disk reads it again, its points are back in answers by themselves, also while nothing merges the segment.
#[test]
fn points_that_the_disk_reads_again_are_back_without_a_restart() {
    let directory = tempdir().unwrap();
    let paths = segments(directory.path());
    let fault = fail_reads(&paths[0], first_block(&paths[0]), Failing::Always);
    let no_merges = |stage| match stage {
        Stage::Merging => Err(io::Error::other("nothing is merged")),
        _ => Ok(()),
    };
    let engine = Engine::open_with_hook(directory.path(), limits(POINTS), hook(no_merges)).unwrap();
    let all = all_points();
    let found = read(&engine, "cpu");
    assert!(found.len() < all.len());
    let is_noted = || {
        let notes = engine.shared.gaps.notes();
        notes.iter().any(|note| is_first_block(note, &paths[0]))
    };
    wait_until("a note", is_noted);
    // Read again a few times while the disk still can't.
    thread::sleep(Duration::from_millis(200));
    assert!(is_noted());
    drop(fault);
    wait_until("every point", || read(&engine, "cpu") == all);
    assert!(!is_noted());
}

/// A segment of which the disk can read no block gives one line in the log, however many blocks it has. The backup
/// keeps notes of as many blocks as it has room for, and one note for the rest of the segment, and counts them all.
#[test]
fn a_backup_logs_one_line_for_a_segment_of_many_blocks_it_cant_read() {
    const SERIES: usize = crate::gaps::MAX_NARROW + 1_000;
    let (directory, backups) = (tempdir().unwrap(), tempdir().unwrap());
    let engine = Engine::open_with_limits(directory.path(), limits(SERIES)).unwrap();
    let records: Vec<_> = (0..SERIES)
        .map(|series| {
            let key = crate::retention::tests::key(&format!("disk{series}"));
            (key, nova_types::Point::new(1_000, 1.0))
        })
        .collect();
    for batch in records.chunks(500) {
        engine.write_batch(batch.to_vec()).unwrap();
    }
    wait_until("a segment", || engine.disk_segment_count() > 0);
    wait_until_idle(&engine);
    let disk = engine.shared.read_memory().disk();
    let faults: Vec<_> = disk
        .iter()
        .map(|segment| {
            let blocks = segment
                .series()
                .flat_map(|series| series.blocks(i64::MIN, i64::MAX));
            let ranges: Vec<_> = blocks.map(|block| block.file_range()).collect();
            let start = ranges.iter().map(|range| range.start).min().unwrap();
            let end = ranges.iter().map(|range| range.end).max().unwrap();
            fail_reads(segment.path(), start..end, Failing::Always)
        })
        .collect();
    let segments = disk.len();
    drop(disk);

    let logged = Logged::new();
    logged.watch_this_thread();
    let started = Instant::now();
    let report = engine.back_up(backups.path(), None).unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "{:?}",
        started.elapsed()
    );
    assert!(faults.iter().all(|fault| fault.failed() > 0));
    let lines = logged.lines("can't be copied, so the copy lacks");
    assert_eq!(lines.len(), segments, "{lines:?}");
    assert_eq!(
        report.contents.damaged_blocks(),
        u64::try_from(SERIES).unwrap()
    );
    let (_, notes) = nova_storage::load_gaps(&report.path).unwrap();
    let of_blocks = notes.iter().filter(|note| note.block.is_some()).count();
    assert!(of_blocks <= crate::gaps::MAX_NARROW, "{of_blocks}");
    // What has no note of its own is in one without a block, for every series.
    let whole = notes
        .iter()
        .filter(|note| note.block.is_none() && note.series.is_none());
    assert!(
        whole
            .into_iter()
            .any(|note| note.start <= 1_000 && 1_000 <= note.end)
    );
}

/// A block that the disk couldn't read is read again soon, and its note goes once that works. Notes about a block that is
/// damaged, and about a segment that was never here, stay meanwhile, since reading again soon wouldn't help them.
#[test]
fn only_what_the_disk_could_not_read_is_read_again_soon() {
    let directory = tempdir().unwrap();
    let paths = segments(directory.path());
    let no_merges = |stage| match stage {
        Stage::Merging => Err(io::Error::other("nothing is merged")),
        _ => Ok(()),
    };
    let engine = Engine::open_with_hook(directory.path(), limits(POINTS), hook(no_merges)).unwrap();
    let missing = Gap {
        segment: 1_000,
        block: None,
        fault: GapFault::Missing,
        series: None,
        start: 0,
        end: 1,
        points: 2,
        noticed_ms: 1_000,
        summary: None,
    };
    engine.shared.gaps.set_wide(vec![missing.clone()]);
    damage_block(&paths[1], 0);
    let fault = fail_reads(&paths[0], first_block(&paths[0]), Failing::Always);
    let all = POINTS * FAN_OUT;
    assert!(read(&engine, "cpu").len() < all);
    let notes = || engine.shared.gaps.notes();
    wait_until("both notes", || {
        notes().iter().filter(|note| note.block.is_some()).count() == 2
    });
    // It is read again by itself, and fails again.
    let failed = fault.failed();
    wait_until("another attempt", || fault.failed() > failed);
    assert_eq!(notes().len(), 3);

    drop(fault);
    wait_until("the note to go", || notes().len() == 2);
    let left = notes();
    assert!(left.contains(&missing));
    assert!(left.iter().any(|note| note.fault == GapFault::Damaged));
    let points = read(&engine, "cpu").len();
    assert!(points < all, "{points}");
    assert_eq!(read(&engine, "cpu")[0], 0);
}
