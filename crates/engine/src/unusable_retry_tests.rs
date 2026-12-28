//! Segments that couldn't be read are opened again without the locks that writes and queries need.

use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    thread,
    time::{Duration, Instant},
};

use tempfile::TempDir;

use crate::{
    Engine,
    checkpoint::Stage,
    give_up_tests::{Loss, create, lose, number},
    retention::tests::{Setup, read, wait_until, write},
};

const LOST: &str = r#"mem{host="a"}"#;

fn setup() -> Setup {
    Setup {
        retention: "forever",
        ..Setup::default()
    }
}

/// An engine whose first segment couldn't be read, and is back on the disk while the engine is about to open it again,
/// which waits until `is_waiting` is false.
struct Held {
    directory: TempDir,
    paths: Vec<PathBuf>,
    engine: Engine,
    is_waiting: Arc<AtomicBool>,
}

impl Held {
    fn new(loss: Loss) -> Self {
        let setup = setup();
        let (directory, paths) = create(&setup, 2);
        let kept = lose(&paths[0], loss);
        let is_armed = Arc::new(AtomicBool::new(false));
        let is_held = Arc::new(AtomicBool::new(true));
        let is_reached = Arc::new(AtomicBool::new(false));
        let engine = {
            let (is_armed, is_held, is_reached) = (
                Arc::clone(&is_armed),
                Arc::clone(&is_held),
                Arc::clone(&is_reached),
            );
            setup.open_with(directory.path(), move |stage| {
                if stage == Stage::UnusableOpening && is_armed.load(SeqCst) {
                    is_reached.store(true, SeqCst);
                    // A disk that takes long, but not for ever if the test fails.
                    let started = Instant::now();
                    while is_held.load(SeqCst) && started.elapsed() < Duration::from_secs(120) {
                        thread::sleep(Duration::from_millis(1));
                    }
                }
                Ok(())
            })
        };
        wait_until("the segment that can't be read", || {
            engine.status().unusable_segments == 1
        });
        // Armed first, so that the file is back by the time it is opened, whenever the try comes.
        is_armed.store(true, SeqCst);
        for (path, contents) in kept {
            fs::write(path, contents).unwrap();
        }
        wait_until("the opening", || is_reached.load(SeqCst));
        Self {
            directory,
            paths,
            engine,
            is_waiting: is_held,
        }
    }

    /// Lets the opening go on.
    fn release(&self) {
        self.is_waiting.store(false, SeqCst);
    }
}

/// While the disk takes long to open a segment again, writes and queries go on, and the segment is back afterwards.
#[test]
fn writes_and_queries_go_on_while_a_segment_is_opened_again() {
    let held = Held::new(Loss::File);
    let engine = &held.engine;
    // Each of these needs the memory, which the opening doesn't hold.
    write(engine, "new", 100..102);
    assert_eq!(read(engine, "new"), [100, 101]);
    assert!(
        held.is_waiting.load(SeqCst),
        "the opening was over before the write"
    );
    held.release();
    wait_until("the segment", || engine.status().unusable_segments == 0);
    assert_eq!(read(engine, LOST), [12, 13]);
    assert_eq!(read(engine, "new"), [100, 101]);
    assert_eq!(engine.disk_segment_count(), 2);
}

/// A segment that is removed while it is opened again stays removed: once with what the copy of its index says, as
/// an expiry, a deletion, or a merge does, and once by its number alone, as giving it up does when nothing is known
/// of it. Only the background thread that opens it removes segments today, so this test removes it from outside.
#[test]
fn a_segment_removed_while_it_is_opened_again_stays_removed() {
    for loss in [Loss::File, Loss::Both] {
        let held = Held::new(loss);
        let engine = &held.engine;
        let removed = number(&held.paths[0]);
        {
            let files = &mut engine.shared.lock_files();
            let store = &mut files.store;
            let [unusable] = store.unusable() else {
                panic!("{:?}", store.unusable());
            };
            match unusable.index.clone() {
                Some(index) => store.remove(&[index]).unwrap(),
                None => store.remove_with_unlisted(&[], &[removed]).unwrap(),
            }
        }
        held.release();
        wait_until("the try", || engine.status().unusable_segments == 0);
        assert_eq!(read(engine, LOST), [] as [i64; 0]);
        assert_eq!(engine.disk_segment_count(), 1);
        let files = engine.shared.lock_files();
        assert!(!files.store.live_numbers().contains(&removed));
        assert!(!held.paths[0].exists());
        drop(files);
        let directory = held.directory;
        drop(held.engine);
        let engine = setup().open(directory.path());
        assert_eq!(engine.disk_segment_count(), 1);
        assert_eq!(engine.status().unusable_segments, 0);
    }
}

/// How many series each segment of [`lost_together`] has.
const SERIES: usize = 64;

/// An engine with segments that all have the same [`SERIES`] series, and whose files were all lost, as on a disk that
/// couldn't read them, and what to put back. Nothing is merged, so that only opening them again counts work.
fn lost_together(count: usize) -> (TempDir, Engine, Vec<(PathBuf, Vec<u8>)>) {
    let setup = Setup {
        segment_points: SERIES,
        ..setup()
    };
    let directory = tempfile::tempdir().unwrap();
    let no_merges = |stage| match stage {
        Stage::Merging | Stage::MergeWritten => {
            Err(std::io::Error::other("nothing is merged here"))
        }
        _ => Ok(()),
    };
    let engine = setup.open_with(directory.path(), no_merges);
    for segment in 0..count {
        let time = 10 * i64::try_from(segment).unwrap();
        let points = (0..SERIES).map(|series| {
            let key = crate::retention::tests::key(&format!("s{series}"));
            (key, nova_types::Point::new(time, 1.0))
        });
        engine.write_batch(points.collect::<Vec<_>>()).unwrap();
        wait_until("the segment", || engine.disk_segment_count() == segment + 1);
    }
    for segment in engine.shared.read_memory().disk().iter() {
        wait_until("the copies of their indexes", || segment.has_index_copy());
    }
    drop(engine);
    let live = crate::list_segments(directory.path()).unwrap();
    assert_eq!(live.len(), count);
    let kept = live
        .iter()
        .flat_map(|live| lose(&live.path, Loss::File))
        .collect();
    let engine = setup.open_with(directory.path(), no_merges);
    wait_until("the segments that can't be read", || {
        engine.status().unusable_segments == count
    });
    (directory, engine, kept)
}

/// Segments that come back together are opened one at a time, and what each takes is counted until it is in place, so
/// that the most counted at once is what one of them takes, however many there are.
#[test]
fn segments_that_come_back_together_are_counted_one_at_a_time() {
    const COUNT: usize = 4;
    let (_directory, engine, kept) = lost_together(COUNT);
    engine.shared.write_memory().peak_working_bytes = 0;
    for (path, contents) in kept {
        fs::write(path, contents).unwrap();
    }
    wait_until("the segments", || engine.status().unusable_segments == 0);
    assert_eq!(engine.disk_segment_count(), COUNT);
    let one = SERIES * crate::memory::WORK_BYTES_PER_SERIES;
    let peak = engine.shared.read_memory().peak_working_bytes;
    assert_eq!(
        peak,
        one,
        "one segment takes {one} bytes, and {COUNT} take {}",
        COUNT * one
    );
    assert_eq!(read(&engine, "s0"), [0, 10, 20, 30]);
}

/// Without room in memory for its index, a segment isn't opened again: it waits, says why, and that doesn't count
/// toward giving it up. Once there is room, it comes back.
#[test]
fn a_segment_waits_for_room_in_memory_before_it_is_opened_again() {
    let (_directory, engine, kept) = lost_together(2);
    // As much as the whole limit, so that no other work that ends meanwhile makes room.
    let total = engine.limits().memory.total_bytes;
    let taken = engine
        .shared
        .write_memory()
        .start_work(total / crate::memory::WORK_BYTES_PER_SERIES);
    for (path, contents) in kept {
        fs::write(path, contents).unwrap();
    }
    let waits = |engine: &Engine| {
        let files = engine.shared.lock_files();
        let unusable = files.store.unusable();
        unusable.len() == 2
            && unusable
                .iter()
                .all(|segment| matches!(segment.error, nova_storage::StorageError::NoMemory { .. }))
    };
    wait_until("a try that found no room", || waits(&engine));
    let status = engine.status();
    assert_eq!(status.unusable_segments, 2);
    for wait in &status.waiting_segments {
        let reason = wait.not_counted.as_deref().unwrap_or_default();
        assert!(reason.contains("room in memory"), "{reason}");
    }
    engine.shared.write_memory().end_work(taken);
    wait_until("the segments", || engine.status().unusable_segments == 0);
    assert_eq!(read(&engine, "s1"), [0, 10]);
}
