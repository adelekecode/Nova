//! Tests of making room on a full disk once the space that Nova keeps for this is gone, with the files of segments whose
//! points have all expired.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use tempfile::{TempDir, tempdir};

use super::{Stage, tests::Logged};
use crate::{
    Engine,
    retention::tests::{HOUR, START, Setup, files, key, let_it_run, read, wait_until, write},
};

/// Returns the files of segments, or their copies of indexes, oldest first.
fn paths(directory: &Path, extension: &str) -> Vec<PathBuf> {
    let entries = fs::read_dir(directory.join("segments")).unwrap();
    let mut paths: Vec<_> = entries
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|found| found == extension))
        .collect();
    paths.sort();
    paths
}

fn copies(directory: &Path) -> usize {
    paths(directory, "index").len()
}

/// Points in a segment. Two segments are too few to be merged.
const POINTS: i64 = 100;

fn setup() -> Setup {
    Setup {
        segment_points: usize::try_from(POINTS).unwrap(),
        ..Setup::default()
    }
}

/// Writes two segments whose points expire a day later, and points in memory that stay longer.
fn fill(engine: &Engine, directory: &Path) {
    fill_old(engine);
    fill_kept(engine, directory);
}

/// Writes two segments of points that expire later.
fn fill_old(engine: &Engine) {
    write(engine, "old", START..START + POINTS);
    wait_until("a segment", || engine.disk_segment_count() == 1);
    write(engine, "old", START + POINTS..START + 2 * POINTS);
    wait_until("another segment", || engine.disk_segment_count() == 2);
}

/// Writes points that stay, in memory.
fn fill_kept(engine: &Engine, directory: &Path) {
    write(
        engine,
        "kept",
        (0..3).map(|index| START + 20 * HOUR + index),
    );
    let_it_run(engine);
    assert_eq!(files(directory), 2);
}

/// Lets a day pass, and writes a point that is newer than that, so that the oldest points expire.
fn expire(setup: &Setup, engine: &Engine) {
    setup.clock.advance(25 * HOUR);
    write(engine, "new", [START + 25 * HOUR]);
}

/// What is left once the oldest points expired.
fn assert_kept(engine: &Engine) {
    assert_eq!(read(engine, "old"), []);
    assert_eq!(read(engine, "kept").len(), 3);
    assert_eq!(read(engine, "new"), [START + 25 * HOUR]);
}

/// A disk that is full until one of the files of segments that are there now is gone. Nothing is kept for this, so only
/// deleting such a file makes room.
struct Full {
    directory: PathBuf,
    /// How many files of segments there were when the disk became full, or zero while it has room.
    files: AtomicUsize,
    /// The steps that the process ends at once the disk has room again.
    ends_at: Option<Stage>,
    has_ended: AtomicBool,
}

impl Full {
    fn new(directory: &Path, ends_at: Option<Stage>) -> Arc<Self> {
        Arc::new(Self {
            directory: directory.to_owned(),
            files: AtomicUsize::new(0),
            ends_at,
            has_ended: AtomicBool::new(false),
        })
    }

    fn fill_up(&self) {
        self.files.store(files(&self.directory), SeqCst);
    }

    fn call(&self, stage: Stage) -> io::Result<()> {
        if self.has_ended.load(SeqCst) {
            return Err(io::Error::other("the process has ended"));
        }
        let full_at = self.files.load(SeqCst);
        let is_full = full_at > 0 && files(&self.directory) >= full_at;
        if stage == Stage::SpaceNeeded && is_full {
            return Err(io::ErrorKind::StorageFull.into());
        }
        if full_at > 0 && !is_full && self.ends_at == Some(stage) {
            self.has_ended.store(true, SeqCst);
            return Err(io::Error::other("the process ends here"));
        }
        Ok(())
    }

    fn open(self: &Arc<Self>, setup: &Setup) -> Engine {
        let full = Arc::clone(self);
        setup.open_with(&self.directory, move |stage| full.call(stage))
    }

    fn open_replicated(self: &Arc<Self>, setup: &Setup) -> Engine {
        let full = Arc::clone(self);
        setup.open_replicated_with(&self.directory, move |stage| full.call(stage))
    }
}

#[test]
fn files_of_expired_segments_make_room_once_nothing_is_kept_for_it() {
    let directory = tempdir().unwrap();
    let setup = setup();
    let full = Full::new(directory.path(), None);
    let engine = full.open(&setup);
    fill(&engine, directory.path());
    let old = paths(directory.path(), "seg");
    assert!(!directory.path().join("RESERVE").exists());
    full.fill_up();
    expire(&setup, &engine);
    wait_for_removal(&old);
    let_it_run(&engine);
    assert_eq!(engine.status().unusable_segments, 0);
    assert_kept(&engine);
}

/// A merge that fails for lack of space keeps waiting longer after each failure, also while writes are refused and
/// removing points is tried every few milliseconds, as long as that removes nothing.
#[test]
fn a_merge_that_fails_on_a_full_disk_keeps_its_pace_while_nothing_expired() {
    let directory = tempdir().unwrap();
    let setup = setup();
    let merges = Arc::new(AtomicUsize::new(0));
    let is_full = Arc::new(AtomicBool::new(true));
    let engine = {
        let (merges, is_full) = (Arc::clone(&merges), Arc::clone(&is_full));
        setup.open_with(directory.path(), move |stage| {
            // Each attempt fails at its first step.
            if stage == Stage::Merging && is_full.load(SeqCst) {
                merges.fetch_add(1, SeqCst);
                return Err(io::ErrorKind::StorageFull.into());
            }
            Ok(())
        })
    };
    fill_old(&engine);
    write(
        &engine,
        "kept",
        (0..POINTS).map(|index| START + 20 * HOUR + index),
    );
    wait_until("three segments", || files(directory.path()) == 3);
    wait_until("a failed merge", || merges.load(SeqCst) > 0);
    let before = merges.load(SeqCst);
    let until = Instant::now() + Duration::from_secs(3);
    while Instant::now() < until {
        engine.shared.note_refused(std::iter::empty());
        thread::sleep(Duration::from_millis(1));
    }
    // After 10, 20, 40 ms and so on, which is 9 attempts in this time.
    let attempts = merges.load(SeqCst) - before;
    assert!(attempts <= 12, "{attempts}");

    is_full.store(false, SeqCst);
    wait_until("the merge", || files(directory.path()) == 1);
    assert_eq!(read(&engine, "old").len(), 200);
    assert_eq!(read(&engine, "kept").len(), 100);
}

/// A disk that fills up once a merged segment is written, so that the manifest can't list it, and that stays full as
/// long as there are as many files of segments as then.
struct FullAfterMerge {
    directory: PathBuf,
    /// How many files of segments there were when the disk became full, or zero while it has room.
    files: AtomicUsize,
    is_armed: AtomicBool,
    /// How often a merged segment was written.
    merges: AtomicUsize,
    /// How often the file of a segment went before the manifest no longer listed it.
    released: AtomicUsize,
    /// The last merged segment that was written.
    published: Mutex<Option<PathBuf>>,
    /// Whether the disk fails in another way once a merged segment was given up.
    is_broken: AtomicBool,
    /// The merged segments that were given up, each when that happened.
    given_up: Mutex<Vec<PathBuf>>,
    logged: Logged,
}

impl FullAfterMerge {
    /// `expire` happens at the same moment.
    fn open(setup: &Setup, directory: &Path, expire: bool) -> (Arc<Self>, Engine) {
        let full = Arc::new(Self {
            directory: directory.to_owned(),
            files: AtomicUsize::new(0),
            is_armed: AtomicBool::new(true),
            merges: AtomicUsize::new(0),
            released: AtomicUsize::new(0),
            published: Mutex::new(None),
            is_broken: AtomicBool::new(false),
            given_up: Mutex::new(Vec::new()),
            logged: Logged::new(),
        });
        let (hook, clock) = (Arc::clone(&full), setup.clock.clone());
        let engine = setup.open_with(directory, move |stage| {
            if stage == Stage::MergePublished {
                // The merged segment has the highest number.
                let newest = paths(&hook.directory, "seg").pop();
                *hook.published.lock().unwrap() = newest;
            }
            match stage {
                Stage::MergeWritten => {
                    hook.merges.fetch_add(1, SeqCst);
                }
                Stage::MergePublished if hook.is_armed.swap(false, SeqCst) => {
                    hook.files.store(files(&hook.directory), SeqCst);
                    if expire {
                        clock.advance(25 * HOUR);
                    }
                }
                Stage::FileReleased => {
                    hook.released.fetch_add(1, SeqCst);
                }
                Stage::MergeGivenUp => {
                    hook.logged.watch_this_thread();
                    let published = hook.published.lock().unwrap().clone().unwrap();
                    hook.given_up.lock().unwrap().push(published);
                }
                Stage::SpaceNeeded => {
                    let has_given_up = !hook.given_up.lock().unwrap().is_empty();
                    if has_given_up && hook.is_broken.load(SeqCst) {
                        return Err(io::Error::other("the disk is broken"));
                    }
                    let full_at = hook.files.load(SeqCst);
                    if full_at > 0 && files(&hook.directory) >= full_at {
                        return Err(io::ErrorKind::StorageFull.into());
                    }
                }
                _ => {}
            }
            Ok(())
        });
        (full, engine)
    }

    fn is_full(&self) -> bool {
        self.files.load(SeqCst) > 0
    }
}

/// Writes three segments, which are merged then.
fn fill_three(engine: &Engine) {
    fill_old(engine);
    fill_last(engine);
}

/// Writes a third segment, with the newest point.
fn fill_last(engine: &Engine) {
    let kept = (0..POINTS - 1).map(|index| START + 20 * HOUR + index);
    write(engine, "kept", kept);
    write(engine, "new", [START + 25 * HOUR]);
}

/// The merged segment takes the room that the manifest needs. Giving it up frees that again, and the segments that
/// expired are then removed as usual, without deleting a file first.
#[test]
fn a_merged_segment_that_cannot_be_listed_is_given_up_for_room() {
    let directory = tempdir().unwrap();
    let setup = setup();
    let (full, engine) = FullAfterMerge::open(&setup, directory.path(), true);
    assert!(!directory.path().join("RESERVE").exists());
    fill_old(&engine);
    let old = paths(directory.path(), "seg");
    fill_last(&engine);
    wait_until("the full disk", || full.is_full());
    wait_until("the removal", || old.iter().all(|path| !path.exists()));
    wait_until("the copies", || {
        old.iter().all(|path| !copy_of(path).exists())
    });
    let_it_run(&engine);
    assert_eq!(full.released.load(SeqCst), 0);
    // It says which segment went, and where to read about it.
    let given_up = full.given_up.lock().unwrap().clone();
    let [given_up] = &given_up[..] else {
        panic!("{given_up:?}");
    };
    assert!(!given_up.exists());
    let lines = full
        .logged
        .lines("a merged segment that isn't listed yet is deleted");
    assert_eq!(lines.len(), 1, "{lines:?}");
    let path = format!("path={}", given_up.display());
    assert!(lines[0].contains(&path), "{lines:?}");
    assert!(lines[0].contains("disk-full.md"), "{lines:?}");
    assert_eq!(engine.status().unusable_segments, 0);
    assert!(read(&engine, "old").is_empty());
    assert_eq!(read(&engine, "kept").len(), 99);
    assert_eq!(read(&engine, "new"), [START + 25 * HOUR]);
}

/// If the segments that expired can't be removed right after a merged segment was given up, that is tried again later,
/// and nothing is lost until then.
#[test]
fn a_removal_that_fails_after_a_merged_segment_was_given_up_is_tried_again() {
    let directory = tempdir().unwrap();
    let setup = setup();
    let (full, engine) = FullAfterMerge::open(&setup, directory.path(), true);
    full.is_broken.store(true, SeqCst);
    fill_old(&engine);
    let old = paths(directory.path(), "seg");
    fill_last(&engine);
    wait_until("the full disk", || full.is_full());
    wait_until("the failure", || engine.status().merge_failure.is_some());
    assert_eq!(full.given_up.lock().unwrap().len(), 1);
    assert!(old.iter().all(|path| path.exists()));
    assert_eq!(read(&engine, "kept").len(), 99);

    full.is_broken.store(false, SeqCst);
    wait_until("the removal", || old.iter().all(|path| !path.exists()));
    assert!(read(&engine, "old").is_empty());
    assert_eq!(read(&engine, "kept").len(), 99);
    assert_eq!(read(&engine, "new"), [START + 25 * HOUR]);
}

/// Removing expired segments is tried every few milliseconds only while the disk is full and writes are refused. If it
/// fails for another reason, trying again soon wouldn't help, so it waits as merging does.
#[test]
fn removing_waits_after_a_failure_that_is_not_a_full_disk() {
    const FULL: usize = 1;
    const BROKEN: usize = 2;
    let directory = tempdir().unwrap();
    let setup = setup();
    let (state, failed) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let engine = {
        let (state, failed) = (Arc::clone(&state), Arc::clone(&failed));
        setup.open_with(directory.path(), move |stage| {
            let is_background = thread::current().name() == Some("nova-checkpoint");
            match state.load(SeqCst) {
                FULL if stage == Stage::SpaceNeeded && is_background => {
                    Err(io::ErrorKind::StorageFull.into())
                }
                BROKEN if stage == Stage::SpaceNeeded && is_background => {
                    failed.fetch_add(1, SeqCst);
                    Err(io::Error::other("the disk is broken"))
                }
                _ => Ok(()),
            }
        })
    };
    fill_old(&engine);
    let old = paths(directory.path(), "seg");
    // Without the copies, there is no other way to make room.
    for copy in paths(directory.path(), "index") {
        fs::remove_file(copy).unwrap();
    }
    state.store(FULL, SeqCst);
    expire(&setup, &engine);
    let refuse_for = |time: Duration| {
        let until = Instant::now() + time;
        while Instant::now() < until {
            engine.shared.note_refused(std::iter::empty());
            thread::sleep(Duration::from_millis(1));
        }
    };
    // Merging waits for more than a second by then.
    refuse_for(Duration::from_secs(2));
    let failures = engine.metrics().merge_failures.get();
    assert!(failures > 12, "{failures}");

    state.store(BROKEN, SeqCst);
    wait_until("another failure", || {
        engine.shared.note_refused(std::iter::empty());
        failed.load(SeqCst) > 0
    });
    let before = failed.load(SeqCst);
    refuse_for(Duration::from_millis(500));
    let attempts = failed.load(SeqCst) - before;
    assert!(attempts <= 3, "{attempts}");
    assert!(old.iter().all(|path| path.exists()));

    state.store(0, SeqCst);
    wait_until("the removal", || old.iter().all(|path| !path.exists()));
    assert!(read(&engine, "old").is_empty());
    assert_eq!(read(&engine, "new"), [START + 25 * HOUR]);
}

/// While nothing else makes room, the merged segment is written again only as often as merging is tried after a
/// failure, also while writes are refused, which tries removing points every few milliseconds.
#[test]
fn a_merged_segment_that_was_given_up_is_not_written_again_at_once() {
    let directory = tempdir().unwrap();
    let setup = setup();
    let (full, engine) = FullAfterMerge::open(&setup, directory.path(), false);
    fill_three(&engine);
    wait_until("the full disk", || full.is_full());
    let until = Instant::now() + Duration::from_secs(3);
    while Instant::now() < until {
        engine.shared.note_refused(std::iter::empty());
        thread::sleep(Duration::from_millis(1));
    }
    // After 10, 20, 40 ms and so on, which is 9 attempts in this time.
    let merges = full.merges.load(SeqCst);
    assert!((2..=12).contains(&merges), "{merges}");
    assert_eq!(full.released.load(SeqCst), 0);

    full.files.store(0, SeqCst);
    wait_until("the merge", || files(directory.path()) == 1);
    assert_eq!(read(&engine, "old").len(), 200);
    assert_eq!(read(&engine, "kept").len(), 99);
    assert_eq!(read(&engine, "new"), [START + 25 * HOUR]);
}

/// Lets a backup go on once it is dropped.
struct Resume(mpsc::Sender<()>);

impl Drop for Resume {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

/// The files stay as long as a backup copies them, and the manifest is tried again until they are gone.
#[test]
fn a_backup_keeps_the_files_that_make_room() {
    let (directory, backups) = (tempdir().unwrap(), tempdir().unwrap());
    let setup = setup();
    let full = Full::new(directory.path(), None);
    let (reached, has_reached) = mpsc::channel();
    let (resume, go_on) = mpsc::channel::<()>();
    let (reached, go_on) = (Mutex::new(reached), Mutex::new(go_on));
    let is_paused = AtomicBool::new(true);
    let engine = {
        let full = Arc::clone(&full);
        setup.open_with(directory.path(), move |stage| {
            if stage == Stage::BackupCaptured && is_paused.swap(false, SeqCst) {
                reached.lock().unwrap().send(()).unwrap();
                let _ = go_on.lock().unwrap().recv();
            }
            full.call(stage)
        })
    };
    fill_old(&engine);
    let old = paths(directory.path(), "seg");
    let report = thread::scope(|scope| {
        let report = scope.spawn(|| engine.back_up(backups.path(), None));
        let has_paused = has_reached.recv_timeout(Duration::from_secs(20)).is_ok();
        assert!(has_paused, "the backup never paused");
        // After it, so that they stay in memory and don't make a third segment, which a merge could take.
        fill_kept(&engine, directory.path());
        // The backup goes on in the end, also if something here fails.
        let resume = Resume(resume);
        full.fill_up();
        expire(&setup, &engine);
        wait_until("both released", || engine.status().unusable_segments == 2);
        let_it_run(&engine);
        // Nothing could make room, so the manifest still lists them.
        assert!(old.iter().all(|path| path.exists()));
        assert_eq!(engine.status().unusable_segments, 2);
        drop(resume);
        report.join().unwrap().unwrap()
    });
    wait_for_removal(&old);
    let_it_run(&engine);
    assert_eq!(engine.status().unusable_segments, 0);
    assert_kept(&engine);
    // The backup has what it captured.
    let checked = nova_storage::check_backup(&report.path).unwrap();
    assert!(checked.is_intact(), "{:?}", checked.faults);
    assert!(report.unusable.is_empty());
    let segments = checked
        .backup
        .files
        .iter()
        .filter(|entry| entry.file.path(&report.path).extension() == Some("seg".as_ref()));
    assert_eq!(segments.count(), 2);
}

/// A replica removes points by the primary's clock, and so does it when it makes room.
#[test]
fn a_replica_makes_room_by_its_primarys_clock() {
    let (primary_directory, replica_directory) = (tempdir().unwrap(), tempdir().unwrap());
    let setup = setup();
    let primary = setup.open_replicated(primary_directory.path());
    let full = Full::new(replica_directory.path(), None);
    let replica = full.open_replicated(&setup);
    replica.set_following(true);
    write(&primary, "old", START..START + POINTS);
    write(&primary, "old", START + POINTS..START + 2 * POINTS);
    write(
        &primary,
        "kept",
        (0..3).map(|index| START + 20 * HOUR + index),
    );
    let changes = crate::replication::tests::changes_after(&primary, 0);
    replica.apply_changes(&changes).unwrap();
    wait_until("two segments", || files(replica_directory.path()) == 2);
    let old = paths(replica_directory.path(), "seg");
    assert!(!replica_directory.path().join("RESERVE").exists());
    full.fill_up();
    setup.clock.advance(25 * HOUR);
    let after = replica.replication_position().unwrap();
    write(&primary, "new", [START + 25 * HOUR]);
    let changes = crate::replication::tests::changes_after(&primary, after);
    replica.apply_changes(&changes).unwrap();

    // Without the primary's time, nothing goes.
    let_it_run(&replica);
    assert_eq!(files(replica_directory.path()), 2);
    assert_eq!(replica.status().unusable_segments, 0);
    replica.note_primary_time(setup.clock.now().wall);
    wait_for_removal(&old);
    let_it_run(&replica);
    assert_eq!(replica.status().unusable_segments, 0);
    assert!(read(&replica, "old").is_empty());
    assert_eq!(read(&replica, "kept").len(), 3);
}

/// The file of a segment is gone, but the manifest still lists it.
#[test]
fn a_start_after_the_file_went_first_removes_the_rest() {
    let directory = tempdir().unwrap();
    let setup = setup();
    let full = Full::new(directory.path(), Some(Stage::SpaceNeeded));
    let engine = full.open(&setup);
    fill(&engine, directory.path());
    let old = paths(directory.path(), "seg");
    full.fill_up();
    expire(&setup, &engine);
    wait_until("the end", || full.has_ended.load(SeqCst));
    drop(engine);
    assert_eq!(files(directory.path()), 1);
    assert_eq!(copies(directory.path()), 2);

    let engine = setup.open(directory.path());
    assert_kept(&engine);
    wait_for_removal(&old);
    let_it_run(&engine);
    assert_eq!(engine.status().unusable_segments, 0);
    assert_kept(&engine);
}

/// The manifest no longer lists the segments, but some of their files can be left.
#[test]
fn a_start_after_the_manifest_changed_removes_what_is_left() {
    let directory = tempdir().unwrap();
    let setup = setup();
    let full = Full::new(directory.path(), Some(Stage::MergeCommitted));
    let engine = full.open(&setup);
    fill(&engine, directory.path());
    let old = paths(directory.path(), "seg");
    full.fill_up();
    expire(&setup, &engine);
    wait_until("the end", || full.has_ended.load(SeqCst));
    drop(engine);

    let engine = setup.open(directory.path());
    assert_kept(&engine);
    wait_for_removal(&old);
    assert_eq!(engine.status().unusable_segments, 0);
    assert_kept(&engine);
}

/// Writes the segments, and changes their files before the engine is opened again.
fn prepare(setup: &Setup, change: impl FnOnce(&[PathBuf])) -> TempDir {
    let directory = tempdir().unwrap();
    let engine = setup.open(directory.path());
    fill(&engine, directory.path());
    drop(engine);
    change(&paths(directory.path(), "seg"));
    directory
}

fn copy_of(segment: &Path) -> PathBuf {
    segment.with_extension("index")
}

/// Waits until the files of these segments and the copies of their indexes are gone. The points that stay can be in a
/// new segment by then, since moving the clock on makes them old enough to leave memory.
fn wait_for_removal(segments: &[PathBuf]) {
    wait_until("the removal", || segments.iter().all(|path| !path.exists()));
    wait_until("the copies", || {
        segments.iter().all(|path| !copy_of(path).exists())
    });
}

#[test]
fn a_segment_that_expired_is_removed_without_its_file() {
    let setup = setup();
    let directory = prepare(&setup, |segments| fs::remove_file(&segments[0]).unwrap());
    let engine = setup.open(directory.path());
    assert_eq!(engine.status().unusable_segments, 1);
    let old: Vec<_> = paths(directory.path(), "index")
        .iter()
        .map(|copy| copy.with_extension("seg"))
        .collect();
    expire(&setup, &engine);
    wait_for_removal(&old);
    wait_until("the unusable one", || {
        engine.status().unusable_segments == 0
    });
    assert_kept(&engine);
}

/// Nobody can tell which series the segment had. If at least the time of its points is known, it goes once that has
/// expired, and otherwise nothing newer goes, which may have later values of its points.
#[test]
fn a_segment_without_a_copy_of_its_index_goes_by_its_times() {
    for is_damaged in [false, true] {
        for has_times in [true, false] {
            let setup = setup();
            let mut gone = PathBuf::new();
            let directory = prepare(&setup, |segments| {
                gone.clone_from(&segments[0]);
                fs::remove_file(&segments[0]).unwrap();
                let copy = copy_of(&segments[0]);
                if is_damaged {
                    let mut bytes = fs::read(&copy).unwrap();
                    let last = bytes.len() - 1;
                    bytes[last] ^= 1;
                    fs::write(&copy, bytes).unwrap();
                } else {
                    fs::remove_file(copy).unwrap();
                }
            });
            if !has_times {
                fs::remove_file(directory.path().join("segments/TIMES")).unwrap();
            }
            let old = paths(directory.path(), "seg");
            let logged = Logged::new();
            let engine = {
                let logged = logged.clone();
                setup.open_with(directory.path(), move |stage| {
                    if stage == Stage::MergeCommitted {
                        logged.watch_this_thread();
                    }
                    Ok(())
                })
            };
            expire(&setup, &engine);
            if has_times {
                wait_for_removal(&old);
                wait_until("the unusable one", || {
                    engine.status().unusable_segments == 0
                });
                // The one that the manifest still had.
                let number = gone.file_stem().unwrap().to_str().unwrap();
                let number: u64 = number.parse().unwrap();
                let lines = logged.lines("isn't looked for anymore");
                assert_eq!(lines.len(), 1, "{lines:?}");
                assert!(lines[0].contains(&format!("segment={number}")), "{lines:?}");
            } else {
                let_it_run(&engine);
                assert!(old.iter().all(|path| path.exists()));
                assert_eq!(engine.status().unusable_segments, 1);
            }
            assert_kept(&engine);
        }
    }
}

/// A segment is waited for as long as some of its points have not expired. Older ones go without it.
#[test]
fn a_segment_whose_points_have_not_all_expired_stays_and_older_ones_go() {
    let setup = setup();
    let directory = tempdir().unwrap();
    let engine = setup.open(directory.path());
    write(&engine, "old", START..START + POINTS);
    wait_until("a segment", || engine.disk_segment_count() == 1);
    // Half of these expire.
    let half = POINTS / 2;
    let timestamps = (0..half).map(|index| START + POINTS + index);
    write(
        &engine,
        "mixed",
        timestamps.chain((0..half).map(|index| START + 20 * HOUR + index)),
    );
    wait_until("another segment", || engine.disk_segment_count() == 2);
    drop(engine);
    let segments = paths(directory.path(), "seg");
    fs::remove_file(&segments[1]).unwrap();

    let engine = setup.open(directory.path());
    expire(&setup, &engine);
    wait_for_removal(&segments[..1]);
    let_it_run(&engine);
    assert!(copy_of(&segments[1]).exists());
    assert_eq!(engine.status().unusable_segments, 1);
}

/// While writes are refused, removing expired segments is tried again soon, also after many failures.
#[test]
fn removing_is_tried_again_soon_while_writes_are_refused() {
    let directory = tempdir().unwrap();
    let setup = setup();
    let is_full = Arc::new(AtomicBool::new(false));
    let engine = {
        let is_full = Arc::clone(&is_full);
        setup.open_with(directory.path(), move |stage| {
            // Only for the background thread: writes can still start new logs, so that segments wait for it.
            let is_background = thread::current().name() == Some("nova-checkpoint");
            if stage == Stage::SpaceNeeded && is_full.load(SeqCst) && is_background {
                return Err(io::ErrorKind::StorageFull.into());
            }
            Ok(())
        })
    };
    fill(&engine, directory.path());
    let old = paths(directory.path(), "seg");
    // Without the copies, there is no other way to make room.
    for copy in paths(directory.path(), "index") {
        fs::remove_file(copy).unwrap();
    }
    is_full.store(true, SeqCst);
    // Segments that can't be moved to disk.
    let mut written = 0;
    while engine.status().checkpoint_failure.is_none() {
        assert!(written < 5 * POINTS);
        let timestamps = (written..written + POINTS).map(|index| START + 25 * HOUR + index);
        write(&engine, "new", timestamps);
        written += POINTS;
        thread::sleep(Duration::from_millis(50));
    }
    // Less than the limit for writes.
    setup.disk.set_free(7_999);
    wait_until("the look", || {
        engine.status().disk.unwrap().free_bytes == 7_999
    });
    setup.clock.advance(25 * HOUR);
    engine.shared.signals.request();
    let metrics = engine.metrics();
    let checkpoints = metrics.checkpoint_failures.get();
    let removals = metrics.merge_failures.get();
    // Merging is tried again after 10, 20, 40 ms and so on, which would be 12 attempts in a minute, and a pace of one a
    // second, as the checkpoint's, 60. Each attempt takes longer on a slower machine, so this counts attempts, and gives
    // them a minute.
    let full_since = Instant::now();
    while full_since.elapsed() < Duration::from_millis(5_500)
        || metrics.merge_failures.get() - removals <= 100
    {
        assert!(
            full_since.elapsed() < Duration::from_secs(60),
            "{} attempts",
            metrics.merge_failures.get() - removals
        );
        let refused = engine.write(key("new"), &nova_types::Point::new(START, 1.0));
        assert!(refused.is_err());
        thread::sleep(Duration::from_millis(1));
    }
    // The checkpoint keeps its own pace, which is the same, but no longer than a second.
    let checkpoints = metrics.checkpoint_failures.get() - checkpoints;
    let seconds = full_since.elapsed().as_secs();
    assert!(checkpoints <= 10 + seconds, "{checkpoints} in {seconds} s");
    assert!(old.iter().all(|path| path.exists()));

    is_full.store(false, SeqCst);
    let room_at = Instant::now();
    wait_until("the removal", || {
        let refused = engine.write(key("new"), &nova_types::Point::new(START, 1.0));
        assert!(refused.is_err());
        old.iter().all(|path| !path.exists())
    });
    // Both go on at once, although the next attempt of either was due later.
    wait_until("the checkpoint", || {
        engine.status().checkpoint_failure.is_none()
    });
    wait_until("the merge", || engine.status().merge_failure.is_none());
    // After that many failures, the next merge was due an hour later.
    assert!(room_at.elapsed() < Duration::from_secs(60));
    assert!(read(&engine, "old").is_empty());
    assert_eq!(
        read(&engine, "new").len(),
        usize::try_from(written).unwrap()
    );
}

/// The background thread rests between attempts while points can't be moved to disk either, after a merge failed because
/// the disk is full, and no write was refused yet.
#[test]
fn the_background_thread_rests_while_neither_merges_nor_checkpoints_work() {
    let directory = tempdir().unwrap();
    let setup = setup();
    let is_full = Arc::new(AtomicBool::new(false));
    let engine = {
        let is_full = Arc::clone(&is_full);
        setup.open_with(directory.path(), move |stage| {
            let fails = match stage {
                Stage::Merging => true,
                Stage::SegmentBegins => is_full.load(SeqCst),
                _ => false,
            };
            if fails {
                return Err(io::ErrorKind::StorageFull.into());
            }
            Ok(())
        })
    };
    fill_old(&engine);
    write(
        &engine,
        "kept",
        (0..POINTS).map(|index| START + 20 * HOUR + index),
    );
    wait_until("a failed merge", || engine.status().merge_failure.is_some());
    is_full.store(true, SeqCst);
    let mut written = 0;
    while engine.status().checkpoint_failure.is_none() {
        assert!(written < 5 * POINTS);
        let timestamps = (written..written + POINTS).map(|index| START + 21 * HOUR + index);
        write(&engine, "new", timestamps);
        written += POINTS;
        thread::sleep(Duration::from_millis(50));
    }
    // Longer than until the next attempt to merge, which then finds that points can't be moved to disk.
    thread::sleep(Duration::from_secs(3));
    let before = engine.shared.signals.looks();
    thread::sleep(Duration::from_secs(1));
    let looks = engine.shared.signals.looks() - before;
    // Whether removing points can make room is looked at every 5 ms in tests.
    assert!((1..=300).contains(&looks), "{looks}");

    is_full.store(false, SeqCst);
    wait_until("the checkpoint", || {
        engine.status().checkpoint_failure.is_none()
    });
    assert_eq!(
        read(&engine, "new").len(),
        usize::try_from(written).unwrap()
    );
}
