//! Copies of the indexes of segments that a start finds damaged.

use std::{
    fs,
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

use nova_storage::{Segment, SegmentStore};
use tempfile::{TempDir, tempdir};

use crate::{
    Engine,
    retention::tests::{START, Setup, key, wait_until, write},
};

fn setup() -> Setup {
    Setup {
        retention: "forever",
        ..Setup::default()
    }
}

/// Creates a database with some segments that aren't merged, and returns their paths.
fn create(setup: &Setup) -> (TempDir, Vec<PathBuf>) {
    let directory = tempdir().unwrap();
    let engine = setup.open(directory.path());
    // So few aren't merged.
    for segment in 0..2 {
        let first = START + 4 * segment;
        write(&engine, "cpu", first..first + 4);
        let count = usize::try_from(segment).unwrap();
        wait_until("a segment", || engine.disk_segment_count() > count);
    }
    crate::checkpoint::tests::wait_until_idle(&engine);
    let segments = engine.shared.read_memory().disk();
    let paths = segments.iter().map(|segment| segment.path().to_owned());
    let paths: Vec<_> = paths.collect();
    assert_eq!(paths.len(), 2);
    (directory, paths)
}

fn copy_of(path: &Path) -> PathBuf {
    path.with_extension("index")
}

fn repaired(engine: &Engine) -> u64 {
    engine.metrics().index_copies_repaired.get()
}

fn is_checked(engine: &Engine) -> bool {
    engine.shared.signals.is_idle()
}

#[test]
fn a_start_writes_damaged_copies_of_indexes_again() {
    let setup = setup();
    let (directory, paths) = create(&setup);
    let intact: Vec<_> = paths
        .iter()
        .map(|path| fs::read(copy_of(path)).unwrap())
        .collect();
    let mut damaged = intact[0].clone();
    damaged[40] ^= 0x01;
    for (name, bytes) in [
        ("damaged", &damaged[..]),
        ("cut short", &intact[0][..50]),
        ("of another segment", &intact[1]),
        ("empty", &[]),
    ] {
        fs::write(copy_of(&paths[0]), bytes).unwrap();
        let engine = setup.open(directory.path());
        wait_until(name, || repaired(&engine) == 1);
        wait_until("the other copies", || is_checked(&engine));
        assert_eq!(repaired(&engine), 1, "{name}");
        drop(engine);
        for (path, intact) in paths.iter().zip(&intact) {
            assert_eq!(&fs::read(copy_of(path)).unwrap(), intact, "{name}");
        }
    }
    // Nothing is wrong now, and a missing one is written without counting as damage.
    fs::remove_file(copy_of(&paths[0])).unwrap();
    let engine = setup.open(directory.path());
    wait_until("the missing copy", || copy_of(&paths[0]).exists());
    wait_until("the other copies", || is_checked(&engine));
    assert_eq!(repaired(&engine), 0);
    assert_eq!(fs::read(copy_of(&paths[0])).unwrap(), intact[0]);
}

/// The copy is all that is left of the index then, whatever is wrong with the segment.
#[test]
fn a_start_leaves_the_copy_of_a_damaged_index_alone() {
    let setup = setup();
    let (directory, paths) = create(&setup);
    let intact = fs::read(copy_of(&paths[0])).unwrap();
    let mut segment = fs::read(&paths[0]).unwrap();
    let last = segment.len() - 1;
    segment[last] ^= 0x01;
    fs::write(&paths[0], &segment).unwrap();
    assert!(Segment::open(&paths[0]).unwrap().uses_index_copy());
    let engine = setup.open(directory.path());
    wait_until("the copies", || is_checked(&engine));
    assert_eq!(repaired(&engine), 0);
    assert_eq!(fs::read(copy_of(&paths[0])).unwrap(), intact);
    let points = engine.range(&key("cpu"), i64::MIN, i64::MAX).unwrap();
    assert_eq!(points.len(), 8);
}

/// A copy that can't be written stops nothing, and is written once that is possible.
#[cfg(unix)]
#[test]
fn a_copy_that_cant_be_written_is_tried_again() {
    use std::os::unix::fs::PermissionsExt;

    let setup = setup();
    let (directory, paths) = create(&setup);
    let intact = fs::read(copy_of(&paths[0])).unwrap();
    fs::write(copy_of(&paths[0]), &intact[..50]).unwrap();
    let segments = paths[0].parent().unwrap();
    let allow = |mode| fs::set_permissions(segments, fs::Permissions::from_mode(mode)).unwrap();
    allow(0o500);
    if fs::write(segments.join("test"), "").is_ok() {
        // Nothing stops the administrator.
        allow(0o700);
        return;
    }
    let engine = setup.open(directory.path());
    thread::sleep(Duration::from_millis(100));
    assert_eq!(repaired(&engine), 0);
    let points = engine.range(&key("cpu"), i64::MIN, i64::MAX).unwrap();
    assert_eq!(points.len(), 8);
    allow(0o700);
    wait_until("the copy", || repaired(&engine) == 1);
    assert_eq!(fs::read(copy_of(&paths[0])).unwrap(), intact);
}

/// Such as one that a disk error keeps from being read. Only its own next try is an hour away.
#[test]
fn a_copy_that_cant_be_written_does_not_hold_up_the_others() {
    let setup = Setup {
        copies_retry: Some(Duration::from_secs(60 * 60)),
        ..setup()
    };
    let (directory, paths) = create(&setup);
    let intact: Vec<_> = paths
        .iter()
        .map(|path| fs::read(copy_of(path)).unwrap())
        .collect();
    for (failing, other) in [(0, 1), (1, 0)] {
        // Neither can it be read, nor a file be put in its place.
        fs::remove_file(copy_of(&paths[failing])).unwrap();
        fs::create_dir(copy_of(&paths[failing])).unwrap();
        fs::write(copy_of(&paths[failing]).join("file"), "").unwrap();
        fs::write(copy_of(&paths[other]), &intact[other][..50]).unwrap();
        let engine = setup.open(directory.path());
        wait_until("the other copy", || repaired(&engine) == 1);
        assert_eq!(fs::read(copy_of(&paths[other])).unwrap(), intact[other]);
        drop(engine);
        fs::remove_dir_all(copy_of(&paths[failing])).unwrap();
        fs::write(copy_of(&paths[failing]), &intact[failing]).unwrap();
    }
}

/// Merges and deletions need the last space, and writes come before copies.
#[test]
fn no_copy_is_written_while_the_disk_is_short() {
    let setup = setup();
    let (directory, paths) = create(&setup);
    let intact = fs::read(copy_of(&paths[0])).unwrap();
    // Writes go on, but there is nothing left for anything else.
    setup.disk.set_free(8_001);
    fs::write(copy_of(&paths[0]), &intact[..50]).unwrap();
    fs::remove_file(copy_of(&paths[1])).unwrap();
    let engine = setup.open(directory.path());
    thread::sleep(Duration::from_millis(100));
    assert_eq!(repaired(&engine), 0);
    assert_eq!(fs::read(copy_of(&paths[0])).unwrap(), intact[..50]);
    assert!(!copy_of(&paths[1]).exists());
    setup.disk.set_free(500_000);
    wait_until("the damaged copy", || repaired(&engine) == 1);
    wait_until("the missing copy", || copy_of(&paths[1]).exists());
    assert_eq!(fs::read(copy_of(&paths[0])).unwrap(), intact);
}

#[test]
fn each_copy_is_checked_once_and_missing_ones_first() {
    let (_directory, paths) = create(&setup());
    fs::remove_file(copy_of(&paths[1])).unwrap();
    let mut store = SegmentStore::open(paths[0].parent().unwrap()).unwrap();
    let found = super::copies_to_check(&mut store);
    let found: Vec<_> = found
        .iter()
        .map(|(segment, _)| segment.upgrade().unwrap().path().to_owned())
        .collect();
    assert_eq!(found, [paths[1].clone(), paths[0].clone()]);
}
