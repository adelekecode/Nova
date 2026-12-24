//! Tests of merging segments early because their indexes take up the memory.

use std::{
    collections::BTreeMap,
    io,
    path::Path,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use nova_types::{Point, SeriesKey};
use proptest::prelude::*;
use tempfile::{TempDir, tempdir};

use super::{
    Stage,
    tests::{assert_keys_are_shared, copy_at_one_moment, damage_block, hook, wait_until_idle},
};
use crate::{
    Description, Durability, Engine, EngineError, EngineLimits, EngineOptions, Hook, MemoryFull,
    MemoryLimits, PreparedWrite, Shared,
    memory::POINT_BYTES,
    retention::{Moment, tests::wait_until},
};

const SERIES: usize = 200;
/// Rounds of one point for each series until a segment is full.
const ROUNDS: usize = 5;

/// Enough for [`SERIES`] series and the indexes of about five segments. Ordinary merging leaves up to two segments of
/// each size, and more sizes the more points there are.
fn tight() -> EngineLimits {
    EngineLimits {
        memory: MemoryLimits {
            total_bytes: 288 * 1024,
            segment_points: SERIES * ROUNDS,
            ..MemoryLimits::default()
        },
        ..EngineLimits::default()
    }
}

fn key(number: usize) -> SeriesKey {
    format!(
        r#"cpu{{host="web-{number:05}.example",region="region-{}"}}"#,
        number % 4
    )
    .parse()
    .unwrap()
}

/// These compress badly, so that the size of a segment grows with its points, and merging leaves several.
fn value(round: usize, number: usize) -> f64 {
    f64::from(u32::try_from(round * 7 + number).unwrap()) / 7.1
}

fn timestamp(round: usize) -> i64 {
    i64::try_from(round).unwrap()
}

fn write_round(engine: &Engine, series: usize, round: usize) -> Result<(), EngineError> {
    let point = |number| Point::new(timestamp(round), value(round, number));
    // As many as fit into one batch.
    for first in (0..series).step_by(SERIES) {
        let numbers = first..series.min(first + SERIES);
        engine.write_batch(numbers.map(|number| (key(number), point(number))))?;
    }
    Ok(())
}

fn assert_complete(engine: &Engine, series: usize, rounds: usize) {
    for number in (0..series).step_by(17) {
        let found = engine.range(&key(number), i64::MIN, i64::MAX).unwrap();
        let expected: Vec<_> = (0..rounds)
            .map(|round| Point::new(timestamp(round), value(round, number)))
            .collect();
        assert_eq!(found, expected, "series {number}");
    }
}

/// Writes until a write is refused. Returns the number of rounds before that, and the reason.
fn write_until_refused(engine: &Engine, series: usize) -> (usize, MemoryFull) {
    for round in 0..1_000 {
        match write_round(engine, series, round) {
            Ok(()) => {}
            Err(EngineError::MemoryLimit(full)) => return (round, full),
            Err(error) => panic!("{error}"),
        }
    }
    panic!("nothing was refused");
}

/// Without early merges, the indexes of segments fill the memory after a while, and nothing ever frees it.
#[test]
fn writes_go_on_when_segment_indexes_fill_the_memory() {
    let directory = tempdir().unwrap();
    let mut engine = Engine::open_with_limits(directory.path(), tight()).unwrap();
    let rounds = 80 * ROUNDS;
    let mut most = 0;
    for round in 0..rounds {
        write_round(&engine, SERIES, round).unwrap();
        most = most.max(engine.memory_bytes());
        if round == rounds / 2 {
            drop(engine);
            engine = Engine::open_with_limits(directory.path(), tight()).unwrap();
        }
    }
    // The index of a new segment can exceed the limit until others are merged.
    assert!(most <= tight().memory.total_bytes / 4 * 5, "{most}");
    wait_until_idle(&engine);
    assert!(!engine.shared.read_memory().is_short());
    // Each point is written a few times more than without early merges, and not once for every segment.
    let metrics = engine.metrics();
    let (merged, moved) = (metrics.merge_bytes.get(), metrics.checkpoint_bytes.get());
    assert!(merged < 12 * moved, "{merged} for {moved}");
    assert_complete(&engine, SERIES, rounds);
    drop(engine);
    let engine = Engine::open_with_limits(directory.path(), tight()).unwrap();
    assert_complete(&engine, SERIES, rounds);
}

#[test]
fn too_many_series_are_still_refused_without_endless_work() {
    let directory = tempdir().unwrap();
    let series = 3 * SERIES;
    // With the lower limit, they couldn't be created.
    let engine = Engine::open(directory.path()).unwrap();
    write_round(&engine, series, 0).unwrap();
    drop(engine);
    let engine = Engine::open_with_limits(directory.path(), tight()).unwrap();
    let (rounds, full) = write_until_refused(&engine, series);
    assert_eq!(full.limit, tight().memory.total_bytes);
    assert!(full.series > 0 && full.segment_indexes > 0);
    let message = full.to_string();
    for part in [
        full.series.to_string(),
        full.segment_indexes.to_string(),
        "Raise max_memory_bytes, or shorten the retention".into(),
    ] {
        assert!(message.contains(&part), "{message}");
    }

    wait_until_idle(&engine);
    let shortage = engine.status().memory_shortage.unwrap();
    assert!(shortage.series + shortage.segment_indexes >= shortage.limit / 4 * 3);
    let merges = engine.metrics().merge_seconds.count();
    for _ in 0..1_000 {
        let refused = write_round(&engine, series, rounds).unwrap_err();
        assert_eq!(refused.code(), "MEMORY_LIMIT");
        // No write wakes the thread again, since that can't help.
        assert!(engine.shared.signals.is_idle());
    }
    assert_eq!(engine.metrics().merge_seconds.count(), merges);
    // Some batches of the last round were accepted.
    let found = engine.range(&key(series - 1), i64::MIN, i64::MAX).unwrap();
    assert!(found.len() >= rounds);
    drop(engine);

    // Neither does starting again, but raising the limit does.
    let engine = Engine::open_with_limits(directory.path(), tight()).unwrap();
    assert!(write_round(&engine, series, rounds).is_err());
    drop(engine);
    let mut limits = tight();
    limits.memory.total_bytes *= 4;
    let engine = Engine::open_with_limits(directory.path(), limits).unwrap();
    write_round(&engine, series, rounds).unwrap();
    assert!(engine.status().memory_shortage.is_none());
    assert_complete(&engine, series, rounds + 1);
}

#[test]
fn the_status_warns_before_there_are_too_many_series() {
    let directory = tempdir().unwrap();
    let mut limits = tight();
    limits.series.series = 10;
    let engine = Engine::open_with_limits(directory.path(), limits).unwrap();
    for number in 0..10 {
        assert_eq!(engine.status().series_warning.is_some(), number >= 8);
        engine.write(key(number), &Point::new(0, 1.0)).unwrap();
    }
    let warning = engine.status().series_warning.unwrap();
    assert!(
        warning.contains("more than 10. Raise max_series"),
        "{warning}"
    );
    drop(engine);

    // Also if it is the memory that isn't enough for more.
    let engine = Engine::open_with_limits(directory.path(), tight()).unwrap();
    assert!(engine.status().series_warning.is_none());
    let write = |number| engine.write(key(number), &Point::new(0, 1.0));
    let mut warned_at = None;
    let refused = (10..100_000)
        .find(|&number| {
            if engine.status().series_warning.is_some() {
                warned_at.get_or_insert(number);
            }
            write(number).is_err()
        })
        .unwrap();
    assert!(warned_at.unwrap() < refused, "{warned_at:?} {refused}");
    let warning = engine.status().series_warning.unwrap();
    assert!(warning.contains("Raise max_memory_bytes"), "{warning}");
}

/// New series use up memory although no points move to disk, so the write itself has to ask for relief.
#[test]
fn new_series_make_room_by_merging() {
    let directory = tempdir().unwrap();
    let mut limits = tight();
    limits.memory.total_bytes = 1024 * 1024;
    let engine = Engine::open_with_limits(directory.path(), limits).unwrap();
    // This would usually refuse new series before they take up so much.
    engine.shared.write_memory().limits_series = false;
    let mut rounds = 0;
    // So many that their indexes and a few more series take up the memory.
    while engine.disk_segment_count() < 5 {
        write_round(&engine, SERIES, rounds).unwrap();
        wait_until_idle(&engine);
        rounds += 1;
        assert!(rounds < 1_000);
    }
    let merges = engine.metrics().merge_seconds.count();
    assert!(!engine.shared.read_memory().is_short());
    let mut created = 0;
    while engine.metrics().merge_seconds.count() == merges {
        let new: SeriesKey = format!(r#"new{{host="{created}"}}"#).parse().unwrap();
        // One can be refused, because the index grows in steps. Trying again helps.
        if engine.write(new.clone(), &Point::new(0, 1.0)).is_err() {
            wait_until_idle(&engine);
            engine.write(new, &Point::new(0, 1.0)).unwrap();
        }
        created += 1;
        assert!(created < 5_000);
    }
    assert_complete(&engine, SERIES, rounds);
}

/// Whoever creates as many series as possible can't stop writes to those that exist.
#[test]
fn new_series_leave_room_for_the_points_of_all() {
    for label_bytes in [0, 200] {
        let directory = tempdir().unwrap();
        let mut limits = tight();
        limits.memory.total_bytes = 2 * 1024 * 1024;
        // Each point is a write of its own. This would take minutes if each waited for the disk.
        let options = |limits| EngineOptions {
            limits,
            durability: Durability::Fast,
            ..EngineOptions::default()
        };
        let engine = Engine::open_with_options(directory.path(), options(limits)).unwrap();
        let label = "x".repeat(label_bytes);
        let key = |number: usize| -> SeriesKey {
            let labels = ('a'..='h').map(|name| format!(r#"{name}="{number}{label}""#));
            let labels: Vec<_> = labels.collect();
            format!("long{{{}}}", labels.join(",")).parse().unwrap()
        };
        let write = |number, round| {
            let point = Point::new(timestamp(round), value(round, number));
            engine.write(key(number), &point)
        };
        let mut series = 0;
        let refused = loop {
            match write(series, 0) {
                Ok(()) => series += 1,
                Err(error) => break error,
            }
        };
        assert_eq!(refused.code(), "SERIES_MEMORY_LIMIT");
        assert!(series > 50, "{series}");
        let describe = |number| engine.create_series(key(number), Description::default());
        assert_eq!(describe(series).unwrap_err().code(), "SERIES_MEMORY_LIMIT");
        assert_eq!(describe(0).unwrap_err().code(), "SERIES_EXISTS");

        // Far more than fits into memory, so that they have to move to disk.
        let rounds = 15_000 / series;
        for round in 1..rounds {
            for number in 0..series {
                write(number, round).unwrap();
            }
        }
        // Writes don't wait for the segments to be written while there is room, so it can be behind.
        wait_until_idle(&engine);
        assert!(engine.metrics().checkpoint_seconds.count() > 10);
        assert_eq!(write(series, 0).unwrap_err().code(), "SERIES_MEMORY_LIMIT");
        let found = engine.range(&key(series - 1), i64::MIN, i64::MAX).unwrap();
        assert_eq!(found.len(), rounds);
        drop(engine);

        // A database that has too many for its limit still opens, and takes their points.
        limits.memory.total_bytes = limits.memory.total_bytes / 8 * 7;
        let engine = Engine::open_with_options(directory.path(), options(limits)).unwrap();
        let point = Point::new(timestamp(rounds), 1.0);
        engine.write(key(0), &point).unwrap();
        let refused = engine.write(key(series), &point).unwrap_err();
        assert_eq!(refused.code(), "SERIES_MEMORY_LIMIT");
    }
}

/// Series that are created together can't take more memory than those that are created one by one.
#[test]
fn each_created_series_needs_room_of_its_own() {
    let directory = tempdir().unwrap();
    let mut limits = tight();
    limits.memory.total_bytes = 2 * 1024 * 1024;
    let options = EngineOptions {
        limits,
        durability: Durability::Fast,
        ..EngineOptions::default()
    };
    let engine = Engine::open_with_options(directory.path(), options).unwrap();
    let key = |number: usize| -> SeriesKey {
        let label = "x".repeat(200);
        let labels = ('a'..='e').map(|name| format!(r#"{name}="{number}{label}""#));
        let labels: Vec<_> = labels.collect();
        format!("long{{{}}}", labels.join(",")).parse().unwrap()
    };
    let has_room = |more| {
        let memory = engine.shared.read_memory();
        let described = engine.shared.descriptions.bytes();
        memory.check_room_with(described + more).is_ok()
    };
    // Until about 20 more fit. Descriptions alone could take up far more.
    let written = (0..).take_while(|&number| {
        let has_room = has_room(40_000);
        if has_room {
            engine.write(key(number), &Point::new(0, 1.0)).unwrap();
        }
        has_room
    });
    let written = written.count();
    assert!(has_room(0));

    let new = |numbers: std::ops::Range<usize>| {
        let new = numbers.map(|number| (key(number), Description::default()));
        engine.create_many_series(new.collect())
    };
    let results = new(written - 1..written + 100);
    let code = |result: &Result<(), EngineError>| result.as_ref().err().map(EngineError::code);
    let codes: Vec<_> = results.iter().map(code).collect();
    assert_eq!(codes[0], Some("SERIES_EXISTS"));
    let created = codes.iter().filter(|code| code.is_none()).count();
    assert!((5..50).contains(&created), "{created}");
    let mut refused = codes[1 + created..].iter().flatten();
    assert!(refused.all(|&code| code == "SERIES_MEMORY_LIMIT"));

    // Only the last of them went over the limit, as with one by one.
    assert!(!has_room(0));
    let one = engine.shared.descriptions.bytes() / created;
    let memory = engine.shared.read_memory();
    assert!(memory.check_room_with(one * (created - 1)).is_ok());
    drop(memory);
    // Those that exist are still reported as such, and those with points take more.
    let again = new(written..written + 1);
    assert_eq!(code(&again[0]), Some("SERIES_EXISTS"));
    engine.write(key(0), &Point::new(1, 1.0)).unwrap();
}

#[test]
fn reads_go_on_while_writes_wait_for_a_merge() {
    let directory = tempdir().unwrap();
    let (started, has_started) = mpsc::channel();
    let (resume, is_resumed) = mpsc::channel::<()>();
    let is_resumed = Mutex::new(is_resumed);
    let merges = AtomicUsize::new(0);
    let pause = hook(move |stage| {
        if stage == Stage::MergeWritten && merges.fetch_add(1, Ordering::Relaxed) == 3 {
            started.send(()).unwrap();
            let _ = is_resumed.lock().unwrap().recv();
        }
        Ok(())
    });
    let engine = Engine::open_with_hook(directory.path(), tight(), pause).unwrap();
    let written = AtomicUsize::new(0);
    let rounds = 60 * ROUNDS;
    thread::scope(|scope| {
        // If this panics, the merge must not wait forever.
        let resume = resume;
        scope.spawn(|| {
            for round in 0..rounds {
                write_round(&engine, SERIES, round).unwrap();
                written.store(round + 1, Ordering::SeqCst);
            }
        });
        has_started.recv().unwrap();
        // Nothing frees memory during the merge, so no write can follow the one that takes up the last room.
        wait_until("a write that has to wait", || {
            !engine.shared.read_memory().has_room_for(SERIES)
        });
        // The write that took up the last room may still be storing its points, so the rounds count once every
        // series has all of them and no other round follows.
        let has_rounds = |rounds: usize| {
            (0..SERIES).step_by(17).all(|number| {
                engine
                    .range(&key(number), i64::MIN, i64::MAX)
                    .unwrap()
                    .len()
                    == rounds
            })
        };
        wait_until("the end of the last write with room", || {
            let done = written.load(Ordering::SeqCst);
            thread::sleep(Duration::from_millis(50));
            written.load(Ordering::SeqCst) == done && has_rounds(done)
        });
        let before = written.load(Ordering::SeqCst);
        assert!(before < rounds);
        assert_complete(&engine, SERIES, before);
        assert_eq!(written.load(Ordering::SeqCst), before);
        resume.send(()).unwrap();
    });
    assert_complete(&engine, SERIES, rounds);
}

/// A merge can take much longer than confirmed writes may be in danger, and the write that waits for it keeps the
/// log locked.
#[test]
fn nothing_stays_in_danger_while_writes_wait_for_a_merge() {
    // If the points were all sealed just before the write had to wait, the log has nothing to synchronize.
    assert!((3..20).any(wait_for_merge_without_danger));
}

/// Lets a write wait for one of the merges. Returns whether the log had points then that aren't in any segment.
fn wait_for_merge_without_danger(paused: usize) -> bool {
    let directory = tempdir().unwrap();
    let (started, has_started) = mpsc::channel();
    let (resume, is_resumed) = mpsc::channel::<()>();
    let is_resumed = Mutex::new(is_resumed);
    let merges = AtomicUsize::new(0);
    let pause = hook(move |stage| {
        if stage == Stage::MergeWritten && merges.fetch_add(1, Ordering::Relaxed) == paused {
            started.send(()).unwrap();
            let _ = is_resumed.lock().unwrap().recv();
        }
        Ok(())
    });
    let options = EngineOptions {
        limits: tight(),
        durability: Durability::Fast,
        // Only a write that has to wait synchronizes the log.
        max_unsynced: Duration::from_secs(1_000),
        ..EngineOptions::default()
    };
    let engine = Engine::open_with_hook(directory.path(), options, pause).unwrap();
    let rounds = 60 * ROUNDS;
    let has_recent = thread::scope(|scope| {
        // If this panics, the merge must not wait forever.
        let resume = resume;
        scope.spawn(|| {
            for round in 0..rounds {
                write_round(&engine, SERIES, round).unwrap();
            }
        });
        has_started.recv().unwrap();
        // The log is only synchronized by the write that finds no room.
        wait_until("a write that has to wait", || {
            !engine.shared.read_memory().has_room_for(SERIES)
        });
        wait_until("a synchronized log", || {
            engine.status().unsynced_for.is_zero()
        });
        let has_recent = !engine.shared.read_memory().active().is_empty();
        resume.send(()).unwrap();
        has_recent
    });
    assert_complete(&engine, SERIES, rounds);
    has_recent
}

#[test]
fn writes_are_refused_while_early_merges_fail_and_accepted_afterwards() {
    let directory = tempdir().unwrap();
    let is_failing = Arc::new(AtomicBool::new(true));
    let fail = {
        let is_failing = Arc::clone(&is_failing);
        hook(move |stage| {
            if stage == Stage::MergeWritten && is_failing.load(Ordering::SeqCst) {
                return Err(io::Error::other("injected failure"));
            }
            Ok(())
        })
    };
    let engine = Engine::open_with_hook(directory.path(), tight(), fail).unwrap();
    let (rounds, _) = write_until_refused(&engine, SERIES);
    let failure = engine.status().merge_failure.unwrap();
    assert!(failure.contains("injected failure"), "{failure}");
    assert_complete(&engine, SERIES, rounds);

    is_failing.store(false, Ordering::SeqCst);
    let started = Instant::now();
    while write_round(&engine, SERIES, rounds).is_err() {
        assert!(started.elapsed() < Duration::from_secs(60));
        thread::sleep(Duration::from_millis(5));
    }
    for round in rounds + 1..rounds + 100 {
        write_round(&engine, SERIES, round).unwrap();
    }
    assert_complete(&engine, SERIES, rounds + 100);
}

/// Otherwise, writes would be refused for up to an hour after the reason for the failures is gone.
#[test]
fn refused_writes_bring_the_next_merge_forward() {
    let directory = tempdir().unwrap();
    let is_failing = Arc::new(AtomicBool::new(true));
    let fail = {
        let is_failing = Arc::clone(&is_failing);
        hook(move |stage| {
            if stage == Stage::MergeWritten && is_failing.load(Ordering::SeqCst) {
                return Err(io::Error::other("injected failure"));
            }
            Ok(())
        })
    };
    let engine = Engine::open_with_hook(directory.path(), tight(), fail).unwrap();
    let (rounds, _) = write_until_refused(&engine, SERIES);
    let failures = || engine.metrics().merge_failures.get();

    // After so many failures, the next attempt on its own comes after more than a minute.
    let (started, before) = (Instant::now(), failures());
    let mut writes = 0;
    while failures() < before + 14 {
        assert!(write_round(&engine, SERIES, rounds).is_err());
        assert!(started.elapsed() < Duration::from_secs(20));
        writes += 1;
    }
    assert!(
        writes > 2 * (failures() - before),
        "{writes} writes must not all start an attempt"
    );

    is_failing.store(false, Ordering::SeqCst);
    let started = Instant::now();
    while write_round(&engine, SERIES, rounds).is_err() {
        assert!(started.elapsed() < Duration::from_secs(20));
        thread::sleep(Duration::from_millis(5));
    }
    assert_complete(&engine, SERIES, rounds + 1);
}

/// When a segment moves to disk, its index can take up the room that a write has just found.
#[test]
fn a_write_makes_room_again_if_it_is_gone() {
    let directory = tempdir().unwrap();
    let opened: Arc<OnceLock<Weak<Shared>>> = Arc::default();
    let calls = Arc::new(AtomicUsize::new(0));
    let made_room = {
        let (opened, calls) = (Arc::clone(&opened), Arc::clone(&calls));
        move || {
            // Only set for the last write.
            let Some(shared) = opened.get().and_then(Weak::upgrade) else {
                return;
            };
            if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                let mut memory = shared.write_memory();
                assert!(memory.has_room_for(1));
                let free = tight().memory.total_bytes - memory.bytes();
                memory.description_bytes += free;
            }
        }
    };
    let hook = Hook {
        made_room: Some(Box::new(made_room)),
        ..Hook::default()
    };
    let engine = Engine::open_with_hook(directory.path(), tight(), hook).unwrap();
    for round in 0..2 * ROUNDS {
        write_round(&engine, SERIES, round).unwrap();
    }
    wait_until_idle(&engine);
    assert_eq!(engine.disk_segment_count(), 2);

    opened.set(Arc::downgrade(&engine.shared)).unwrap();
    let last = Point::new(timestamp(2 * ROUNDS), value(2 * ROUNDS, 0));
    engine.write(key(0), &last).unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_eq!(engine.disk_segment_count(), 1);
    assert_complete(&engine, 1, 2 * ROUNDS + 1);
}

/// The points of a write can have room although its new series don't.
#[test]
fn a_write_makes_room_for_its_new_series() {
    let directory = tempdir().unwrap();
    let engine = Engine::open_with_limits(directory.path(), tight()).unwrap();
    for round in 0..2 * ROUNDS {
        write_round(&engine, SERIES, round).unwrap();
    }
    wait_until_idle(&engine);
    assert_eq!(engine.disk_segment_count(), 2);

    let fill = || {
        let mut memory = engine.shared.write_memory();
        // Otherwise, what fills the memory here would count as series.
        memory.limits_series = false;
        let free = tight().memory.total_bytes - memory.bytes();
        memory.description_bytes += free - 3 * POINT_BYTES;
        assert!(memory.has_room_for(3) && !memory.has_room_for(4));
    };
    let write = |number| {
        let point = Point::new(timestamp(2 * ROUNDS), value(2 * ROUNDS, number));
        PreparedWrite::point(key(number), point).unwrap()
    };
    let commit = || {
        engine
            .commit([SERIES, 0, SERIES + 1].map(write).into())
            .unwrap()
    };
    fill();
    let results: Vec<_> = commit().into_iter().map(Result::unwrap).collect();
    assert_eq!(results, [1, 0, 1]);
    assert_eq!(engine.disk_segment_count(), 1);
    assert_complete(&engine, 1, 2 * ROUNDS + 1);

    // Nothing is left to merge now. What has room is still stored.
    fill();
    let refused = engine.commit([1, SERIES + 2, 2].map(write).into()).unwrap();
    assert!(
        matches!(refused[..], [Ok(0), Err(EngineError::MemoryLimit(_)), _]),
        "{refused:?}"
    );
    assert!(!engine.has_series(&key(SERIES + 2)));
    for number in [SERIES, SERIES + 1] {
        let points = engine.range(&key(number), i64::MIN, i64::MAX).unwrap();
        assert_eq!(points.len(), 1);
    }
    drop(engine);
    let engine = Engine::open(directory.path()).unwrap();
    assert_complete(&engine, 2, 2 * ROUNDS + 1);
    assert_eq!(engine.series_count(), SERIES + 2);
}

#[test]
fn a_damaged_segment_stays_where_it_is() {
    let directory = tempdir().unwrap();
    let mut limits = tight();
    limits.memory.total_bytes += limits.memory.total_bytes / 2;
    let engine = Engine::open_with_limits(directory.path(), limits).unwrap();
    let mut rounds = 0;
    while engine.disk_segment_count() == 0 {
        write_round(&engine, SERIES, rounds).unwrap();
        wait_until_idle(&engine);
        rounds += 1;
    }
    let first = engine.shared.read_memory().disk()[0].path().to_owned();
    damage_block(&first, 0);

    for round in rounds..60 * ROUNDS {
        write_round(&engine, SERIES, round).unwrap();
    }
    wait_until_idle(&engine);
    assert_eq!(engine.shared.read_memory().disk()[0].path(), first);
    let failure = engine.status().merge_failure.unwrap();
    assert!(failure.contains(&first.display().to_string()), "{failure}");
    // The damage is in the first series, whose reads go on without it.
    let found = engine.range(&key(0), i64::MIN, i64::MAX).unwrap();
    assert!(found.len() < 60 * ROUNDS);
    let found = engine.range(&key(1), i64::MIN, i64::MAX).unwrap();
    assert_eq!(found.len(), 60 * ROUNDS);
}

/// A damaged segment can't be merged, so neither it nor a merge that would need it is work that waits.
#[test]
fn a_damaged_segment_is_not_work_that_waits() {
    let directory = tempdir().unwrap();
    let mut limits = tight();
    limits.memory.total_bytes += limits.memory.total_bytes / 2;
    let engine = Engine::open_with_limits(directory.path(), limits).unwrap();
    let mut round = 0;
    let mut write_until = |segments: usize| {
        while engine.disk_segment_count() < segments {
            write_round(&engine, SERIES, round).unwrap();
            wait_until_idle(&engine);
            round += 1;
        }
    };
    write_until(1);
    let first = engine.shared.read_memory().disk()[0].path().to_owned();
    damage_block(&first, 0);
    // Three of the same size would be merged, if the first could be read.
    write_until(crate::merge_policy::FAN_OUT);
    wait_until_idle(&engine);
    let status = engine.status();
    assert_eq!(status.disk_segments, crate::merge_policy::FAN_OUT);
    assert!(status.merge_failure.is_some());
    assert_eq!((status.merges_waiting, status.merge_waiting_bytes), (0, 0));
}

/// While points can't move to disk, nothing is merged. That has to be made up for as soon as they can again.
#[test]
fn merging_goes_on_once_a_deletion_has_made_room_on_the_disk() {
    let directory = tempdir().unwrap();
    let opened: Arc<OnceLock<Weak<Shared>>> = Arc::default();
    let is_full = Arc::new(AtomicBool::new(false));
    let (started, has_started) = mpsc::channel();
    let (go_on, can_go_on) = mpsc::channel::<()>();
    let call = {
        let (opened, is_full) = (Arc::clone(&opened), Arc::clone(&is_full));
        let first = Mutex::new(Some((started, can_go_on)));
        move |stage| {
            if stage == Stage::SegmentWritten && is_full.load(Ordering::SeqCst) {
                let first = first.lock().unwrap().take();
                if let Some((started, can_go_on)) = first {
                    started.send(()).unwrap();
                    let _ = can_go_on.recv_timeout(Duration::from_secs(20));
                }
                return Err(io::ErrorKind::StorageFull.into());
            }
            if stage == Stage::MergedFilesRemoved && is_full.swap(false, Ordering::SeqCst) {
                // Once the next segment is on disk, this and the indexes of two segments take up all of the memory.
                let shared = opened.get().and_then(Weak::upgrade).unwrap();
                let mut memory = shared.write_memory();
                let used = memory.usage().series + 2 * memory.disk_index_bytes();
                memory.description_bytes += tight().memory.total_bytes - used;
            }
            Ok(())
        }
    };
    let hook = Hook {
        // Looking for points to remove would also merge segments.
        removal_period: Some(Duration::from_secs(1_000)),
        ..hook(call)
    };
    let engine = Engine::open_with_hook(directory.path(), tight(), hook).unwrap();
    opened.set(Arc::downgrade(&engine.shared)).unwrap();
    let deleted: SeriesKey = "deleted".parse().unwrap();
    for round in 0..ROUNDS {
        let points = (0..SERIES).map(|number| Point::new(timestamp(round * SERIES + number), 1.0));
        let records = points.map(|point| (deleted.clone(), point));
        engine.write_batch(records).unwrap();
    }
    for round in 0..ROUNDS {
        write_round(&engine, SERIES, round).unwrap();
    }
    wait_until_idle(&engine);
    assert_eq!(engine.disk_segment_count(), 2);

    is_full.store(true, Ordering::SeqCst);
    for round in ROUNDS..2 * ROUNDS {
        write_round(&engine, SERIES, round).unwrap();
    }
    has_started.recv_timeout(Duration::from_secs(20)).unwrap();
    engine.delete_series(deleted, i64::MIN, i64::MAX).unwrap();
    // As if the thread had paused after a failure during the deletion. Otherwise, this would also make it merge.
    assert!(engine.shared.signals.take_request());
    go_on.send(()).unwrap();
    wait_until("the deletion", || {
        !is_full.load(Ordering::SeqCst) && engine.shared.signals.is_waiting()
    });
    let last = Point::new(timestamp(2 * ROUNDS), value(2 * ROUNDS, 0));
    engine.write(key(0), &last).unwrap();
    assert_eq!(engine.disk_segment_count(), 1);
    assert_complete(&engine, 1, 2 * ROUNDS + 1);
}

#[test]
fn a_crash_at_any_stage_of_an_early_merge_loses_nothing() {
    let directory = tempdir().unwrap();
    let images: Arc<Mutex<Vec<(Stage, usize, TempDir)>>> = Arc::default();
    let current = Arc::new(AtomicUsize::new(0));
    let capture = {
        let (images, current) = (Arc::clone(&images), Arc::clone(&current));
        let path = directory.path().to_owned();
        hook(move |stage| {
            let round = current.load(Ordering::SeqCst);
            let mut images = images.lock().unwrap();
            let is_merging = matches!(
                stage,
                Stage::MergeWritten
                    | Stage::MergePublished
                    | Stage::MergeCommitted
                    | Stage::MergedFilesRemoved
            );
            let is_new = |(other, at, _): &(Stage, usize, TempDir)| *other != stage || *at != round;
            let is_wanted = is_merging || (stage == Stage::Merging && images.iter().all(is_new));
            if is_wanted && images.len() < 30 {
                images.push((stage, round, copy_at_one_moment(&path)));
            }
            Ok(())
        })
    };
    let engine = Engine::open_with_hook(directory.path(), tight(), capture).unwrap();
    for round in 0..40 * ROUNDS {
        current.store(round, Ordering::SeqCst);
        write_round(&engine, SERIES, round).unwrap();
        // So that each image has one exact expected state.
        wait_until_idle(&engine);
    }
    drop(engine);
    let images = std::mem::take(&mut *images.lock().unwrap());
    assert_eq!(images.len(), 30);
    for (stage, round, image) in images {
        let engine = Engine::open_with_limits(image.path(), tight())
            .unwrap_or_else(|error| panic!("{stage:?} in round {round}: {error}"));
        assert_complete(&engine, SERIES, round + 1);
        for round in round + 1..=round + 2 * ROUNDS {
            write_round(&engine, SERIES, round).unwrap();
        }
        wait_until_idle(&engine);
        assert_complete(&engine, SERIES, round + 1 + 2 * ROUNDS);
    }
}

/// Opens an engine that keeps points for some time, with a clock that the test sets.
fn open_with_retention(
    directory: &Path,
    limits: EngineLimits,
    retention: &str,
    now: &Arc<AtomicI64>,
) -> Engine {
    let mut options = EngineOptions::from(limits);
    options.retention = Some(retention.parse().unwrap());
    options.expiry_delay = Duration::ZERO;
    let now = Arc::clone(now);
    let hook = Hook {
        clock: Some(Box::new(move || {
            let now = now.load(Ordering::SeqCst);
            Moment {
                wall: now,
                steady: Duration::from_millis(now.unsigned_abs()),
            }
        })),
        ..Hook::default()
    };
    Engine::open_with_hook(directory, options, hook).unwrap()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    /// With little memory, answers are those of an engine with much memory, and of an ordered map.
    #[test]
    fn answers_do_not_depend_on_the_memory(
        batches in prop::collection::vec(
            (0_usize..SERIES, 1_usize..SERIES, 0_i64..40, prop::bool::weighted(0.05)),
            80..160,
        ),
        expires in any::<bool>(),
    ) {
        let (small, large) = (tempdir().unwrap(), tempdir().unwrap());
        let now = Arc::new(AtomicI64::new(0));
        let retention = if expires { "1s" } else { "forever" };
        let ample = EngineLimits {
            memory: MemoryLimits { segment_points: 700, ..MemoryLimits::default() },
            ..EngineLimits::default()
        };
        let little = EngineLimits {
            memory: MemoryLimits { total_bytes: 288 * 1024, segment_points: 400, ..MemoryLimits::default() },
            ..EngineLimits::default()
        };
        let mut engine = open_with_retention(small.path(), little, retention, &now);
        let other = open_with_retention(large.path(), ample, retention, &now);
        let mut model = BTreeMap::new();
        for (position, (first, count, late, restart)) in batches.into_iter().enumerate() {
            let time = timestamp(position) * 20 - late;
            now.store(timestamp(position) * 20, Ordering::SeqCst);
            let records: Vec<_> = (first..SERIES.min(first + count))
                .map(|number| (number, Point::new(time, value(position, number))))
                .collect();
            for (number, point) in &records {
                model.insert((*number, time), point.value);
            }
            let records = || records.iter().map(|(number, point)| (key(*number), point.clone()));
            engine.write_batch(records()).unwrap();
            other.write_batch(records()).unwrap();
            if restart {
                drop(engine);
                engine = open_with_retention(small.path(), little, retention, &now);
            }
        }
        for is_settled in [false, true] {
            if is_settled {
                while !engine.shared.signals.is_waiting() {
                    thread::sleep(Duration::from_millis(1));
                }
                assert_keys_are_shared(&engine);
            }
            let oldest = if expires { now.load(Ordering::SeqCst) - 1_000 } else { i64::MIN };
            for number in (0..SERIES).step_by(9) {
                let expected: Vec<_> = model
                    .range((number, oldest)..=(number, i64::MAX))
                    .map(|(&(_, time), &value)| Point::new(time, value))
                    .collect();
                let read = |engine: &Engine| engine.range(&key(number), i64::MIN, i64::MAX).unwrap();
                prop_assert_eq!(read(&other), expected.clone());
                prop_assert_eq!(read(&engine), expected);
            }
        }
    }
}
