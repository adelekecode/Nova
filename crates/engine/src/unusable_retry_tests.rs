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
