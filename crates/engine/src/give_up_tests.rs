//! Giving up segments that stay missing or damaged while the engine runs, by a clock that only moves when a test says
//! so.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use nova_storage::{Gap, Tried, Waiting, load_gaps};
use tempfile::{TempDir, tempdir};

use crate::{
    Description, Engine, Rollup, RollupFunctions,
    checkpoint::Stage,
    retention::tests::{Setup, TestClock, key, read, wait_until, write},
};

const HOUR_MS: i64 = 60 * 60 * 1000;
/// How many hours of tries count before a segment is given up here.
const LIMIT: u32 = 5;
const LOST: &str = r#"mem{host="a"}"#;

fn setup() -> Setup {
    Setup {
        retention: "forever",
        give_up_hours: Some(LIMIT),
        ..Setup::default()
    }
}

/// Creates a database with `count` segments of 4 points each. The first has points of `cpu` and is the only one with
/// `mem{host="a"}`, at 12 and 13. Returns the paths of the segments.
fn create(setup: &Setup, count: usize) -> (TempDir, Vec<PathBuf>) {
    let directory = tempdir().unwrap();
    let paths = fill(&setup.open(directory.path()), count);
    (directory, paths)
}

/// Writes what [`create`] describes.
fn fill(engine: &Engine, count: usize) -> Vec<PathBuf> {
    let points = [("cpu", 10), ("cpu", 11), (LOST, 12), (LOST, 13)];
    let points = points.map(|(series, time)| (key(series), nova_types::Point::new(time, 1.0)));
    engine.write_batch(points).unwrap();
    for position in 1..count {
        let first = 20 * i64::try_from(position).unwrap();
        write(engine, "cpu", first..first + 4);
    }
    wait_until("the segments", || engine.disk_segment_count() == count);
    let disk = engine.shared.read_memory().disk();
    for segment in disk.iter() {
        wait_until("the copies of their indexes", || segment.has_index_copy());
    }
    disk.iter().map(|segment| segment.path().to_owned()).collect()
}

/// How a segment is lost.
#[derive(Clone, Copy, Debug)]
enum Loss {
    /// Its file is missing, and the copy of its index says what it had.
    File,
    /// Its file and the copy of its index are missing.
    Both,
    /// Its file and the copy of its index are damaged.
    Damaged,
}

/// Loses a segment, and returns what to put back to bring it back.
fn lose(path: &Path, loss: Loss) -> Vec<(PathBuf, Vec<u8>)> {
    let index = path.with_extension("index");
    let files = match loss {
        Loss::File => vec![path.to_owned()],
        Loss::Both | Loss::Damaged => vec![path.to_owned(), index],
    };
    files
        .into_iter()
        .map(|file| {
            let contents = fs::read(&file).unwrap();
            match loss {
                Loss::Damaged => fs::write(&file, &contents[..contents.len() / 2]).unwrap(),
                Loss::File | Loss::Both => fs::remove_file(&file).unwrap(),
            }
            (file, contents)
        })
        .collect()
}

/// Returns the numbers of the segments that are waited for, and how many hours each was tried.
fn tried(engine: &Engine) -> Vec<(u64, u32)> {
    let status = engine.status();
    let waits = status.waiting_segments.iter();
    waits.map(|wait| (wait.number, wait.hours)).collect()
}

/// Lets hours pass, and waits for the try of each.
fn try_for(engine: &Engine, clock: &TestClock, hours: u32) {
    for _ in 0..hours {
        let before = tried(engine);
        clock.advance(HOUR_MS);
        wait_until("a try that counts", || tried(engine) != before);
    }
}

/// Lets an hour pass, and checks that the try doesn't count.
fn try_in_vain(engine: &Engine, clock: &TestClock) {
    let before = tried(engine);
    clock.advance(HOUR_MS);
    let_it_look(engine);
    assert_eq!(tried(engine), before);
}

/// Waits until so many segments were given up since the start.
fn wait_for_given_up(engine: &Engine, count: usize) {
    wait_until("segments to be given up", || {
        engine.status().given_up_segments.len() == count
    });
}

fn segments_directory(directory: &Path) -> PathBuf {
    directory.join("segments")
}

fn notes_of(directory: &Path, number: u64) -> Vec<Gap> {
    let (_, notes) = load_gaps(directory).unwrap();
    notes.into_iter().filter(|note| note.segment == number).collect()
}

fn number(path: &Path) -> u64 {
    let name = path.file_name().unwrap().to_str().unwrap();
    name.split('.').next().unwrap().parse().unwrap()
}

/// Returns how often the background thread has looked at the segments that can't be read.
fn looks(engine: &Engine) -> u64 {
    engine.shared.waits().looks
}

/// Waits until the background thread has looked at them a few more times.
fn let_it_look(engine: &Engine) {
    let before = looks(engine);
    wait_until("a few looks", || looks(engine) > before + 3);
}

#[test]
fn a_lost_segment_is_given_up_after_hours_of_tries_that_count_across_restarts() {
    for loss in [Loss::File, Loss::Both, Loss::Damaged] {
        let setup = setup();
        let (directory, paths) = create(&setup, 2);
        let lost = number(&paths[0]);
        lose(&paths[0], loss);
        let engine = setup.open(directory.path());
        let status = engine.status();
        assert_eq!(tried(&engine), [(lost, 0)], "{loss:?}");
        let wait = &status.waiting_segments[0];
        assert_eq!(wait.not_counted, None, "{loss:?}");
        assert_eq!(
            wait.gives_up_at_ms,
            Some(setup.clock.now().wall + i64::from(LIMIT) * HOUR_MS)
        );

        try_for(&engine, &setup.clock, 2);
        assert_eq!(tried(&engine), [(lost, 2)]);
        let since = setup.clock.now().wall - HOUR_MS;
        assert_eq!(engine.status().waiting_segments[0].since_ms, Some(since));
        // The count stays across a restart, and a clock that jumps adds nothing.
        drop(engine);
        let engine = setup.open(directory.path());
        assert_eq!(tried(&engine), [(lost, 2)]);
        setup.clock.jump(10 * 24 * HOUR_MS);
        let_it_look(&engine);
        assert_eq!(tried(&engine), [(lost, 2)]);
        // Nor does a server that is off.
        drop(engine);
        setup.clock.jump(30 * 24 * HOUR_MS);
        let engine = setup.open(directory.path());
        try_for(&engine, &setup.clock, 2);
        assert_eq!(tried(&engine), [(lost, 4)]);
        assert_eq!(engine.status().given_up_segments, []);

        try_for(&engine, &setup.clock, 1);
        wait_for_given_up(&engine, 1);
        let status = engine.status();
        assert_eq!((status.unusable_segments, status.missing_segments), (0, 0));
        let [given_up] = &status.given_up_segments[..] else {
            panic!("{status:?}");
        };
        assert_eq!((given_up.number, given_up.hours), (lost, LIMIT));
        assert_eq!(engine.take_given_up(), std::slice::from_ref(given_up));
        assert_eq!(engine.take_given_up(), []);
        // Nothing is deleted. What there was keeps a name that nothing reads or deletes.
        let kept: Vec<_> = given_up
            .kept
            .iter()
            .map(|path| path.file_name().unwrap().to_str().unwrap().to_owned())
            .collect();
        let name = |extension: &str| {
            let path = paths[0].with_extension(extension);
            format!("{}.lost-1", path.file_name().unwrap().to_str().unwrap())
        };
        let expected: Vec<_> = match loss {
            Loss::File => vec![name("index")],
            Loss::Both => Vec::new(),
            Loss::Damaged => vec![name("seg"), name("index")],
        };
        assert_eq!(kept, expected, "{loss:?}");
        for path in &given_up.kept {
            assert!(path.exists());
        }
        // Answers and the status still say what is missing.
        assert!(status.gaps > 0 && status.missing_points >= 4, "{status:?}");
        assert!(!engine.missing_points(&key(LOST)).is_empty());
        assert!(!engine.missing_points(&key("cpu")).is_empty());
        assert_eq!(read(&engine, "cpu"), [20, 21, 22, 23]);
        let notes = notes_of(directory.path(), lost);
        assert!(!notes.is_empty() && notes.iter().all(|note| note.block.is_none()));

        // A start no longer waits for it, and still knows what is missing.
        drop(engine);
        let engine = setup.open(directory.path());
        let status = engine.status();
        assert_eq!((status.unusable_segments, status.waiting_segments.len()), (0, 0));
        assert_eq!(notes_of(directory.path(), lost), notes);
        assert!(!engine.missing_points(&key(LOST)).is_empty());
        assert!(!segments_directory(directory.path()).join("WAITING").exists());
        // A stop after the manifest, before the count was forgotten, gives up nothing more.
        drop(engine);
        let mut waiting = Waiting::default();
        let stale = Tried {
            hours: LIMIT,
            since_ms: 0,
        };
        waiting.segments.insert(lost, stale);
        waiting.store(&segments_directory(directory.path())).unwrap();
        let engine = setup.open(directory.path());
        assert_eq!(engine.status().waiting_segments, []);
        assert!(!segments_directory(directory.path()).join("WAITING").exists());
        assert_eq!(notes_of(directory.path(), lost), notes);
        drop(engine);
    }
}

#[test]
fn a_file_that_comes_back_on_the_last_day_ends_the_count() {
    let setup = setup();
    let (directory, paths) = create(&setup, 2);
    let kept = lose(&paths[0], Loss::Both);
    let engine = setup.open(directory.path());
    try_for(&engine, &setup.clock, LIMIT - 1);
    for (path, contents) in kept {
        fs::write(path, contents).unwrap();
    }
    setup.clock.advance(HOUR_MS);
    wait_until("the segment", || engine.status().unusable_segments == 0);
    let status = engine.status();
    assert_eq!((status.waiting_segments, status.given_up_segments), (Vec::new(), Vec::new()));
    assert_eq!(read(&engine, LOST), [12, 13]);
    assert_eq!((status.gaps, status.missing_points), (0, 0));
    wait_until("the count to go", || {
        !segments_directory(directory.path()).join("WAITING").exists()
    });
    drop(engine);
    let engine = setup.open(directory.path());
    assert_eq!(read(&engine, LOST), [12, 13]);
    assert_eq!(engine.status().waiting_segments, []);
}

#[test]
fn tries_only_count_while_the_points_cant_be_intact() {
    let setup = setup();
    let (directory, paths) = create(&setup, 3);
    let lost = number(&paths[0]);
    lose(&paths[0], Loss::File);
    let engine = setup.open(directory.path());
    try_for(&engine, &setup.clock, 1);
    assert_eq!(tried(&engine), [(lost, 1)]);

    // A whole directory that is out of reach is a problem of the disk.
    let segments = segments_directory(directory.path());
    let away = directory.path().join("away");
    fs::rename(&segments, &away).unwrap();
    for _ in 0..LIMIT {
        try_in_vain(&engine, &setup.clock);
    }
    let status = engine.status();
    let reason = status.waiting_segments[0].not_counted.as_deref();
    assert!(reason.is_some_and(|reason| reason.contains("out of reach")), "{reason:?}");
    assert_eq!(status.waiting_segments[0].gives_up_at_ms, None);
    assert_eq!(status.unusable_segments, 1);
    fs::rename(&away, &segments).unwrap();
    try_for(&engine, &setup.clock, 1);
    assert_eq!(tried(&engine), [(lost, 2)]);
}

#[test]
fn two_segments_lost_at_different_times_are_given_up_in_turn() {
    let setup = setup();
    let (directory, paths) = create(&setup, 3);
    let (first, second) = (number(&paths[0]), number(&paths[1]));
    lose(&paths[0], Loss::File);
    let engine = setup.open(directory.path());
    try_for(&engine, &setup.clock, 2);
    drop(engine);
    lose(&paths[1], Loss::Both);
    let engine = setup.open(directory.path());
    assert_eq!(tried(&engine), [(first, 2), (second, 0)]);
    try_for(&engine, &setup.clock, LIMIT - 2);
    wait_for_given_up(&engine, 1);
    assert_eq!(tried(&engine), [(second, LIMIT - 2)]);
    try_for(&engine, &setup.clock, 2);
    wait_for_given_up(&engine, 2);
    let status = engine.status();
    let given_up: Vec<_> = status.given_up_segments.iter().map(|segment| segment.number).collect();
    assert_eq!(given_up, [first, second]);
    assert_eq!(status.unusable_segments, 0);
    assert!(!notes_of(directory.path(), first).is_empty());
    assert!(!notes_of(directory.path(), second).is_empty());
    assert_eq!(read(&engine, "cpu"), [40, 41, 42, 43]);
}

#[test]
fn a_rollup_that_waits_for_the_file_goes_on() {
    let setup = setup();
    let directory = tempdir().unwrap();
    // The rollup isn't done with any segment before the first is lost.
    let engine = setup.open_with(directory.path(), |stage| {
        if stage == Stage::RollupWritten {
            return Err(io::Error::other("the power fails"));
        }
        Ok(())
    });
    fill(&engine, 3);
    let destination = key("cpu_1s");
    engine
        .create_series(destination.clone(), Description::default())
        .unwrap();
    let rule = Rollup::into_series(
        &key("cpu"),
        &destination,
        RollupFunctions::MAX,
        1000,
        "forever".parse().unwrap(),
    );
    engine.set_rollup(rule).unwrap();
    // Small segments are merged into one.
    wait_until("one segment", || engine.disk_segment_count() == 1);
    let segment = Arc::clone(&engine.shared.read_memory().disk()[0]);
    wait_until("the copy of its index", || segment.has_index_copy());
    drop(engine);
    lose(segment.path(), Loss::File);
    let engine = setup.open(directory.path());
    // A later segment waits for the one before it.
    write(&engine, "cpu", 100..104);
    wait_until("a new segment", || engine.disk_segment_count() == 1);
    // How many live segments it isn't done with.
    let left = |engine: &Engine| {
        let files = engine.shared.lock_files();
        let done = files.store.rollups()[0].done_segments;
        files.store.live_numbers().len() as u64 - done
    };
    try_for(&engine, &setup.clock, LIMIT - 1);
    write(&engine, "cpu", 150..154);
    let_it_look(&engine);
    assert!(left(&engine) >= 2);
    try_for(&engine, &setup.clock, 1);
    wait_for_given_up(&engine, 1);
    // Its next round is done with all of them.
    write(&engine, "cpu", 200..204);
    wait_until("the rollup", || left(&engine) == 0);
}

#[test]
fn a_stop_at_each_step_of_giving_up_loses_nothing_and_counts_nothing_twice() {
    // What a complete one leaves.
    let complete = setup();
    let (directory, paths) = create(&complete, 2);
    let lost = number(&paths[0]);
    lose(&paths[0], Loss::File);
    let engine = complete.open(directory.path());
    try_for(&engine, &complete.clock, LIMIT);
    wait_for_given_up(&engine, 1);
    let expected = (notes_of(directory.path(), lost), engine.status().missing_points);
    drop(engine);

    for stage in [Stage::GiveUpNoted, Stage::GiveUpKept] {
        let setup = setup();
        let (directory, paths) = create(&setup, 2);
        lose(&paths[0], Loss::File);
        let engine = setup.open(directory.path());
        try_for(&engine, &setup.clock, LIMIT - 1);
        drop(engine);
        let reached = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&reached);
        let engine = setup.open_with(directory.path(), move |reached| {
            if reached == stage {
                stop.store(true, Ordering::Relaxed);
                return Err(io::Error::other("the power fails"));
            }
            Ok(())
        });
        setup.clock.advance(HOUR_MS);
        wait_until("the step", || reached.load(Ordering::Relaxed));
        drop(engine);

        let engine = setup.open(directory.path());
        wait_until("the segment to be given up", || engine.status().given_up_segments.len() == 1);
        let status = engine.status();
        assert_eq!(
            (notes_of(directory.path(), lost), status.missing_points),
            expected,
            "{stage:?}"
        );
        assert_eq!(status.unusable_segments, 0);
        assert!(status.given_up_segments[0].kept.iter().all(|path| path.exists()));
        drop(engine);
        let engine = setup.open(directory.path());
        assert_eq!(engine.status().missing_points, expected.1);
    }
}
