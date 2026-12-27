//! Tests of what happens meanwhile, while the background thread is between two steps of its work.

use std::{
    fs,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use tempfile::tempdir;

use super::{
    Stage,
    tests::{damage_block, hook, limits},
};
use crate::{
    Engine, EngineOptions, Hook,
    merge_policy::FAN_OUT,
    retention::tests::{
        DAY, HOUR, START, Setup, key, key_selector, let_it_run, read, wait_until, write,
    },
};

/// A round of a rollup that claims segments after a merge chose them, but before the merge claimed them, keeps them as
/// they are. The merge gives up without claiming them, and merges them once the round is over.
#[test]
fn a_round_that_starts_just_before_a_merge_keeps_its_segments() {
    let directory = tempdir().unwrap();
    let setup = Setup::default();
    let (chosen, is_chosen) = mpsc::channel();
    let (go_on, may_go_on) = mpsc::channel::<()>();
    let (choices, written) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let engine = {
        let (choices, written) = (Arc::clone(&choices), Arc::clone(&written));
        let may_go_on = Mutex::new(may_go_on);
        setup.open_with(directory.path(), move |stage| {
            match stage {
                Stage::MergeChosen if choices.fetch_add(1, SeqCst) == 0 => {
                    chosen.send(()).unwrap();
                    may_go_on.lock().unwrap().recv().unwrap();
                }
                Stage::MergeWritten => {
                    written.fetch_add(1, SeqCst);
                }
                _ => {}
            }
            Ok(())
        })
    };
    let points = i64::try_from(setup.segment_points * FAN_OUT).unwrap();
    for start in (START..START + points).step_by(setup.segment_points) {
        let end = start + i64::try_from(setup.segment_points).unwrap();
        write(&engine, "cpu", start..end);
    }
    is_chosen.recv_timeout(Duration::from_secs(60)).unwrap();
    // As the thread of the rollups does it.
    let segments = engine.shared.lock_files().store.segments().to_vec();
    assert_eq!(segments.len(), FAN_OUT);
    engine.shared.lock_files().notes.start_round(&segments);
    go_on.send(()).unwrap();
    let_it_run(&engine);
    {
        let files = engine.shared.lock_files();
        assert!(
            segments
                .iter()
                .all(|segment| !files.notes.is_in_merge(segment))
        );
        assert_eq!(files.store.segments().len(), FAN_OUT);
    }
    assert_eq!((choices.load(SeqCst), written.load(SeqCst)), (1, 0));

    // As at the end of each round.
    engine.shared.lock_files().notes.start_round(&[]);
    engine.shared.signals.request();
    wait_until("the merge", || engine.disk_segment_count() == 1);
    assert_eq!((choices.load(SeqCst), written.load(SeqCst)), (2, 1));
    assert_eq!(
        read(&engine, "cpu"),
        (START..START + points).collect::<Vec<_>>()
    );
}

/// A command that the log has, but not its file, is carried out again by the next write, before anything else. Points
/// that have been in memory for a day wait for that as well, and move to disk after that write.
#[test]
fn old_points_wait_for_a_command_that_is_not_finished() {
    let directory = tempdir().unwrap();
    let setup = Setup::default();
    let engine = setup.open_replicated(directory.path());
    write(&engine, "cpu", [START, START + 1]);
    // A file can't replace a directory that has something in it.
    let rules = directory.path().join("RULES");
    assert!(!rules.exists());
    fs::create_dir_all(rules.join("in the way")).unwrap();
    let changed = engine.set_retention(key_selector("mem"), "30d".parse().unwrap());
    assert!(changed.unwrap_err().is_storage_failure());
    let number = engine.shared.lock_log().number;
    // Once the background thread has seen the points, they are a day old a day later.
    let_it_run(&engine);
    setup.clock.advance(DAY);
    let_it_run(&engine);
    {
        let log = engine.shared.lock_log();
        assert!(log.unfinished.is_some());
        assert_eq!(log.number, number);
        assert!(engine.shared.is_move_wanted(&log));
    }
    assert_eq!(engine.disk_segment_count(), 0);
    assert_eq!(read(&engine, "cpu"), [START, START + 1]);

    fs::remove_dir_all(&rules).unwrap();
    write(&engine, "cpu", [START + 2]);
    assert!(engine.shared.lock_log().unfinished.is_none());
    wait_until("the points on disk", || engine.disk_segment_count() == 1);
    let all = [START, START + 1, START + 2];
    assert_eq!(read(&engine, "cpu"), all);
    assert_eq!(engine.retention_rules().len(), 1);
    drop(engine);
    let engine = setup.open_replicated(directory.path());
    assert_eq!(read(&engine, "cpu"), all);
    assert_eq!(engine.retention_rules().len(), 1);
}

/// A note about a block that can't be read stays while its segment is there. Once the segment is gone, here because all
/// of its points expired, the next check of the notes forgets the note, and stores that.
#[test]
fn a_note_goes_at_the_next_check_once_its_segment_is_gone() {
    let directory = tempdir().unwrap();
    let setup = Setup {
        notes_period: Some(Duration::from_millis(20)),
        ..Setup::default()
    };
    let stored = || nova_storage::load_gaps(directory.path()).unwrap().1.len();
    let engine = setup.open(directory.path());
    let end = START + i64::try_from(setup.segment_points).unwrap();
    write(&engine, "old", START..end);
    wait_until("a segment", || engine.disk_segment_count() == 1);
    let segment = engine.shared.read_memory().disk()[0].path().to_owned();
    damage_block(&segment, 0);
    assert!(engine.range(&key("old"), i64::MIN, i64::MAX).is_ok());
    wait_until("a note about the block", || stored() == 1);
    // It is read again at each check, and stays.
    let_it_run(&engine);
    assert_eq!((engine.status().gaps, stored()), (1, 1));

    setup.clock.advance(25 * HOUR);
    write(&engine, "new", [START + 25 * HOUR]);
    wait_until("the removal", || !segment.exists());
    wait_until("the note to go", || stored() == 0);
    assert_eq!(engine.status().gaps, 0);
    assert_eq!(read(&engine, "old"), []);
    assert_eq!(read(&engine, "new"), [START + 25 * HOUR]);
}

/// Every round of the background thread takes longer here than the pause before the next look for points to remove, so
/// that something is due again at once after each round. A merge and a deletion still finish, since each round does
/// all that is due, in turn.
#[test]
fn merges_and_deletions_finish_while_each_round_takes_longer_than_its_period() {
    let directory = tempdir().unwrap();
    let slow = hook(|_| {
        if thread::current().name() == Some("nova-checkpoint") {
            thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    });
    let hook = Hook {
        removal_period: Some(Duration::ZERO),
        ..slow
    };
    let options = EngineOptions {
        limits: limits(4),
        retention: Some("1d".parse().unwrap()),
        ..EngineOptions::default()
    };
    let engine = Engine::open_with_hook(directory.path(), options, hook).unwrap();
    // An hour ago, so that the points stay by the clock.
    let first = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let first = i64::try_from(first).unwrap() - HOUR;
    let points = i64::try_from(4 * FAN_OUT).unwrap();
    for start in (first..first + points).step_by(4) {
        write(&engine, "cpu", start..start + 4);
    }
    engine
        .delete_series(key("cpu"), first + 5, first + 5)
        .unwrap();
    let expected: Vec<_> = (first..first + points)
        .filter(|&time| time != first + 5)
        .collect();
    let started = Instant::now();
    loop {
        let status = engine.status();
        let is_done = status.merges_waiting == 0
            && status.sealed_segments == 0
            && engine.shared.deletions().is_empty()
            && engine.disk_segment_count() == 1;
        if is_done {
            break;
        }
        let signals = engine.shared.signals.describe();
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "{status:?}, {signals}"
        );
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(read(&engine, "cpu"), expected);
    assert!(engine.metrics().merge_seconds.count() > 0);
    assert!(engine.metrics().deleted_points.get() > 0);
}
