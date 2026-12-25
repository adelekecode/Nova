use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

use nova_storage::{Gap, GapFault, load_gaps, store_gaps};
use tempfile::{TempDir, tempdir};

use super::find_losses;
use crate::{
    Engine,
    retention::tests::{DAY, Setup, key, let_it_run, read, wait_until, write},
};

/// The number of the segment that gets lost, and one that no database here has.
const LOST: u64 = 1;
const OTHER: u64 = 1_000_000;

fn setup() -> Setup {
    Setup {
        retention: "forever",
        ..Setup::default()
    }
}

/// Creates a database with two segments. The second one replaces a value of the first. Returns the path of the first.
fn create(setup: &Setup) -> (TempDir, PathBuf) {
    let directory = tempdir().unwrap();
    let engine = setup.open(directory.path());
    write(&engine, "cpu", [10, 11, 12, 13]);
    wait_until("the first segment", || engine.disk_segment_count() == 1);
    let segment = engine.shared.read_memory().disk()[0].clone();
    wait_until("the copy of its index", || segment.has_index_copy());
    write(&engine, "cpu", [20, 21, 22, 23]);
    wait_until("the second segment", || engine.disk_segment_count() == 2);
    let_it_run(&engine);
    (directory, segment.path().to_owned())
}

fn note(segment: u64, block: Option<u64>, series: &str) -> Gap {
    Gap {
        segment,
        block,
        fault: GapFault::Unusable,
        series: Some(key(series)),
        start: 30,
        end: 40,
        points: 7,
        noticed_ms: 0,
        summary: None,
    }
}

fn lacks(engine: &Engine, series: &str) -> bool {
    let read = engine
        .start_range(&key(series), i64::MIN, i64::MAX)
        .unwrap();
    let read = read.finish_at_most(usize::MAX).unwrap().unwrap();
    !read.incomplete.is_empty()
}

fn kept(path: &Path, number: u32) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".lost-{number}"));
    name.into()
}

/// Wherever it is interrupted, either everything that is lost is still said to be missing, or it can be repeated until
/// nothing is. The files are kept in any case, and other notes stay.
#[test]
fn accepting_a_loss_can_be_interrupted_at_any_step() {
    let setup = setup();
    for has_file in [true, false] {
        for has_copy in [true, false] {
            for steps in 0..=4 {
                let what = format!("file {has_file}, copy {has_copy}, {steps} steps");
                let (directory, path) = create(&setup);
                let copy = path.with_extension("index");
                let intact = fs::read(&path).unwrap();
                let damaged = &intact[..intact.len() / 2];
                if has_file && has_copy {
                    // Otherwise the copy of the index would be enough to read it.
                    fs::write(&copy, b"damaged").unwrap();
                }
                if has_file {
                    fs::write(&path, damaged).unwrap();
                } else {
                    fs::remove_file(&path).unwrap();
                }
                if !has_copy {
                    fs::remove_file(&copy).unwrap();
                }
                let copied = fs::read(&copy).ok();
                let notes = [
                    note(LOST, None, "gone"),
                    note(LOST, Some(12), "cpu"),
                    note(OTHER, None, "other"),
                ];
                store_gaps(directory.path(), 1, &notes).unwrap();

                let numbers = HashSet::from([LOST]);
                let losses = find_losses(directory.path()).unwrap();
                assert_eq!(
                    losses.all().keys().copied().collect::<Vec<_>>(),
                    [LOST, OTHER]
                );
                if steps >= 1 {
                    losses.keep_files(&numbers).unwrap();
                }
                if steps >= 2 {
                    losses.remove_segments(&numbers).unwrap();
                }
                if steps == 2 {
                    // The manifest changed, but the files weren't deleted yet.
                    fs::write(&path, damaged).unwrap();
                }
                if steps >= 4 {
                    losses.end_notes(&numbers).unwrap();
                }
                drop(losses);

                let engine = setup.open(directory.path());
                assert_eq!(lacks(&engine, "gone"), steps < 4, "{what}");
                assert!(lacks(&engine, "other"), "{what}");
                assert_eq!(
                    engine.status().unusable_segments,
                    usize::from(steps < 2),
                    "{what}"
                );
                assert_eq!(read(&engine, "cpu"), [20, 21, 22, 23]);
                if steps >= 2 {
                    // Otherwise, it always has the segment left to look for.
                    let_it_run(&engine);
                }
                drop(engine);

                let losses = find_losses(directory.path()).unwrap();
                if steps < 4 {
                    losses.accept(&[LOST]).unwrap();
                } else {
                    assert!(losses.accept(&[LOST]).is_err());
                }
                drop(losses);
                let (_, left) = load_gaps(directory.path()).unwrap();
                assert_eq!(left, notes[2..], "{what}");
                let engine = setup.open(directory.path());
                assert_eq!(engine.status().unusable_segments, 0, "{what}");
                assert!(!lacks(&engine, "gone") && !lacks(&engine, "cpu"), "{what}");
                assert!(lacks(&engine, "other"), "{what}");
                assert_eq!(read(&engine, "cpu"), [20, 21, 22, 23]);
                let_it_run(&engine);
                assert!(!path.exists() && !copy.exists(), "{what}");
                let first = fs::read(kept(&path, 1)).ok();
                assert_eq!(first.as_deref(), has_file.then_some(damaged), "{what}");
                assert_eq!(fs::read(kept(&copy, 1)).ok(), copied, "{what}");
            }
        }
    }
}

/// Everything else that waited for the segment goes on.
#[test]
fn a_deletion_that_waited_for_a_lost_segment_ends_with_it() {
    let setup = setup();
    let (directory, path) = create(&setup);
    fs::remove_file(&path).unwrap();
    let engine = setup.open(directory.path());
    engine.delete_series(key("cpu"), 12, 20).unwrap();
    setup.clock.advance(DAY);
    let_it_run(&engine);
    assert_eq!(engine.shared.deletions().len(), 1);
    drop(engine);

    let losses = find_losses(directory.path()).unwrap();
    let points = losses.all()[&LOST].points();
    let points: Vec<_> = points.map(|gap| (gap.start, gap.end, gap.points)).collect();
    assert_eq!(points, [(10, 13, 4)]);
    losses.accept(&[LOST]).unwrap();
    drop(losses);
    let engine = setup.open(directory.path());
    setup.clock.advance(DAY);
    wait_until("the deletion", || engine.shared.deletions().is_empty());
    assert_eq!(read(&engine, "cpu"), [21, 22, 23]);
}

/// Points that can still come back are never given up, whatever else is lost.
#[test]
fn only_segments_that_are_lost_can_be_given_up() {
    let header = [&b"NVSG"[..], &99_u32.to_le_bytes()].concat();
    let newer = [
        &header[..],
        &crc32fast::hash(&header).to_le_bytes(),
        &[0; 100],
    ]
    .concat();
    let setup = setup();
    let (directory, path) = create(&setup);
    let intact = fs::read(&path).unwrap();
    let refuses = |what: &str| {
        store_gaps(directory.path(), 1, &[note(OTHER, None, "other")]).unwrap();
        let losses = find_losses(directory.path()).unwrap();
        assert!(!losses.all()[&LOST].can_be_accepted(), "{what}");
        assert!(losses.accept(&[OTHER, LOST]).is_err(), "{what}");
        // One that can be read, and one that doesn't exist.
        assert!(losses.accept(&[2]).is_err() && losses.accept(&[3]).is_err());
        assert_eq!(load_gaps(directory.path()).unwrap().1.len(), 1);
        assert!(path.exists() && !kept(&path, 1).exists(), "{what}");
    };

    fs::write(&path, newer).unwrap();
    refuses("a newer version");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let copy = path.with_extension("index");
        let allow = |path: &Path, mode| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        };
        fs::write(&path, &intact).unwrap();
        allow(&path, 0o000);
        // Nothing is refused to an administrator.
        if fs::read(&path).is_err() {
            refuses("no rights");
            allow(&path, 0o600);
            // With the copy of the index, its blocks could be read.
            fs::write(&path, &intact[..intact.len() - 1]).unwrap();
            allow(&copy, 0o000);
            refuses("no rights to the copy of the index");
            allow(&copy, 0o600);
        }
        allow(&path, 0o600);
    }
    fs::write(&path, &intact).unwrap();
    let losses = find_losses(directory.path()).unwrap();
    assert_eq!(losses.all().keys().copied().collect::<Vec<_>>(), [OTHER]);
    losses.accept(&[OTHER]).unwrap();
    drop(losses);
    let engine = setup.open(directory.path());
    assert_eq!(read(&engine, "cpu").len(), 8);
    assert!(!lacks(&engine, "other"));
}

/// A repair that stopped after it noted what it leaves out of a segment, but before the manifest no longer had the
/// segment, leaves notes that don't count, since the notes of its blocks still do. They aren't offered either.
#[test]
fn notes_of_a_segment_that_a_repair_has_yet_to_replace_are_no_loss() {
    let setup = setup();
    let (directory, path) = create(&setup);
    let number: u64 = path.file_stem().unwrap().to_str().unwrap().parse().unwrap();
    // The note of the block that the repair left out, as it would be without its block.
    let notes = [
        note(number, Some(12), "cpu"),
        note(number, None, "cpu"),
        note(OTHER, None, "other"),
    ];
    store_gaps(directory.path(), 1, &notes).unwrap();
    let losses = find_losses(directory.path()).unwrap();
    assert_eq!(losses.all().keys().copied().collect::<Vec<_>>(), [OTHER]);
    assert!(losses.accept(&[number]).is_err());
    drop(losses);
    let engine = setup.open(directory.path());
    assert!(lacks(&engine, "other"));
    // The start forgot it, since the next repair notes it again.
    let (_, stored) = load_gaps(directory.path()).unwrap();
    assert!(!stored.contains(&notes[1]) && stored.contains(&notes[2]));
}
