//! The store: commits, recovery after interruptions, and damage to the manifest.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use nova_storage::{
    MAX_START_NUMBER, RequiredFiles, Segment, SegmentStore, StorageError, UnusableTry,
    segment_version,
};
use nova_types::{Keep, SeriesKey};
use tempfile::tempdir;

use crate::layout::{
    self, SMALLEST, Series, assert_holds, key, names, points, sample, write_segment,
};

const FIRST: &str = "00000000000000000001.seg";
const SECOND: &str = "00000000000000000002.seg";
const FIRST_INDEX: &str = "00000000000000000001.index";
const SECOND_INDEX: &str = "00000000000000000002.index";

fn one_point(value: f64) -> Vec<Series> {
    vec![(key("cpu.usage", &[]), vec![points(&[(1, value)])])]
}

fn paths(segments: &[Arc<Segment>]) -> Vec<&Path> {
    segments.iter().map(|segment| segment.path()).collect()
}

#[test]
fn committed_segments_are_live_after_reopening() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("data/segments");
    let mut store = SegmentStore::open(&path).unwrap();
    assert_eq!((store.generation(), store.first_log()), (0, 0));

    let first = Arc::new(write_segment(&mut store, &one_point(1.0)));
    let second = Arc::new(write_segment(&mut store, &one_point(2.0)));
    // Commit order decides which segment wins, not the order of creation.
    store.commit(&[second], 1).unwrap();
    store.commit(&[first], 2).unwrap();
    let expected = [path.join(SECOND), path.join(FIRST)];
    assert_eq!(paths(store.segments()), expected);
    drop(store);

    let store = SegmentStore::open(&path).unwrap();
    assert_eq!((store.generation(), store.first_log()), (2, 2));
    assert_eq!(paths(store.segments()), expected);
    assert_holds(&store.segments()[0], &one_point(2.0));
    assert_holds(&store.segments()[1], &one_point(1.0));
    assert!(store.orphans().is_empty());
}

#[test]
fn a_segment_appears_only_once_it_is_finished() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();

    let mut writer = store.create_segment().unwrap();
    let series = sample();
    writer
        .add_series(&Arc::new(series[0].0.clone()), series[0].1.concat())
        .unwrap();
    let temporary = format!("{FIRST}.tmp");
    assert_eq!(names(directory.path()), [&temporary[..], "MANIFEST"]);
    drop(writer);
    assert_eq!(names(directory.path()), ["MANIFEST"]);

    write_segment(&mut store, &series);
    let copy = "00000000000000000002.index";
    assert_eq!(names(directory.path()), [copy, SECOND, "MANIFEST"]);
}

#[test]
fn traces_of_a_crash_before_the_commit_are_ignored() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let live = Arc::new(write_segment(&mut store, &one_point(1.0)));
    store.commit(&[live], 1).unwrap();
    drop(store);

    // A crash while writing a segment leaves any prefix of it under a temporary name, a crash
    // before the commit leaves a complete one, and a crash during it leaves part of a manifest.
    let segment = layout::segment(layout::NEWEST, &sample(), &SMALLEST);
    let partial = directory.path().join("00000000000000000007.seg.tmp");
    let uncommitted = directory.path().join("00000000000000000005.seg");
    fs::write(&uncommitted, &segment).unwrap();
    fs::write(directory.path().join("MANIFEST.tmp"), b"NVMF").unwrap();
    fs::write(directory.path().join("notes.txt"), b"not ours").unwrap();
    for len in 0..=segment.len() {
        fs::write(&partial, &segment[..len]).unwrap();
        let store = SegmentStore::open(directory.path()).unwrap();
        assert_eq!(paths(store.segments()), [directory.path().join(FIRST)]);
        assert_eq!(store.first_log(), 1);
        assert_eq!(store.orphans(), [uncommitted.clone(), partial.clone()]);
    }

    let mut store = SegmentStore::open(directory.path()).unwrap();
    // Neither an orphan's name nor a lower one is used again.
    let next = Arc::new(write_segment(&mut store, &one_point(2.0)));
    assert!(next.path().ends_with("00000000000000000008.seg"));
    store.remove_orphans().unwrap();
    assert!(store.orphans().is_empty());
    // The new segment was not an orphan, although it was not committed yet either.
    store.commit(&[next], 2).unwrap();
    assert_eq!(
        names(directory.path()),
        [
            "00000000000000000001.index",
            FIRST,
            "00000000000000000008.index",
            "00000000000000000008.seg",
            "MANIFEST",
            "notes.txt"
        ]
    );
    assert_eq!(
        SegmentStore::open(directory.path())
            .unwrap()
            .segments()
            .len(),
        2
    );
}

#[test]
fn a_failed_commit_changes_nothing_and_can_be_repeated() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let segment = Arc::new(write_segment(&mut store, &one_point(1.0)));

    // A directory in the way makes it impossible to write the new manifest.
    let obstacle = directory.path().join("MANIFEST.tmp");
    fs::create_dir(&obstacle).unwrap();
    let error = store.commit(&[Arc::clone(&segment)], 1).unwrap_err();
    assert_eq!(error.code(), "IO");
    assert_eq!((store.generation(), store.first_log()), (0, 0));
    assert!(store.segments().is_empty());
    let reopened = SegmentStore::open(directory.path()).unwrap();
    assert!(reopened.segments().is_empty());
    let copy = segment.path().with_extension("index");
    assert_eq!(reopened.orphans(), [copy.as_path(), segment.path()]);

    fs::remove_dir(&obstacle).unwrap();
    store.commit(&[segment], 1).unwrap();
    let reopened = SegmentStore::open(directory.path()).unwrap();
    assert_eq!(reopened.segments().len(), 1);
}

#[test]
fn invalid_commits_are_rejected() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path().join("ours")).unwrap();
    let segment = Arc::new(write_segment(&mut store, &one_point(1.0)));
    store.commit(&[Arc::clone(&segment)], 5).unwrap();

    let mut other = SegmentStore::open(directory.path().join("theirs")).unwrap();
    let foreign = Arc::new(write_segment(&mut other, &one_point(1.0)));
    for (segments, first_log) in [(vec![], 4), (vec![segment], 5), (vec![foreign], 5)] {
        let error = store.commit(&segments, first_log).unwrap_err();
        assert_eq!(error.code(), "INVALID_INPUT", "{error}");
    }
    assert_eq!((store.generation(), store.segments().len()), (1, 1));
}

#[test]
fn an_existing_segment_is_never_replaced() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let mut writer = store.create_segment().unwrap();
    writer
        .add_series(&Arc::new(key("a", &[])), points(&[(1, 1.0)]))
        .unwrap();
    fs::write(directory.path().join(FIRST), b"existing").unwrap();

    assert_eq!(writer.finish().unwrap_err().code(), "INVALID_INPUT");
    assert_eq!(fs::read(directory.path().join(FIRST)).unwrap(), b"existing");
    assert_eq!(names(directory.path()), [FIRST, "MANIFEST"]);
}

/// A segment that is missing keeps its place, and comes back once it is there again. A missing manifest is an error.
#[test]
fn missing_files() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let segment = Arc::new(write_segment(&mut store, &one_point(1.0)));
    store.commit(&[segment], 1).unwrap();
    drop(store);
    let segment = directory.path().join(FIRST);

    fs::rename(&segment, directory.path().join("elsewhere")).unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    assert!(store.segments().is_empty());
    assert!(store.numbers().is_empty());
    let [unusable] = store.unusable() else {
        panic!("{:?}", store.unusable());
    };
    assert_eq!((unusable.number, &unusable.path), (1, &segment));
    assert!(matches!(&unusable.error, StorageError::MissingSegment(path) if *path == segment));
    // The copy of its index still says what it had.
    let index = unusable.index.as_ref().unwrap();
    assert_eq!(index.points(), 1);
    assert!(store.retry_unusable(Keep(Arc::new)).is_empty());
    assert_eq!(store.unusable().len(), 1);
    // Nothing that is in the manifest is removed.
    store.remove_orphans().unwrap();

    fs::rename(directory.path().join("elsewhere"), &segment).unwrap();
    let [back] = &store.retry_unusable(Keep(Arc::new))[..] else {
        panic!("{:?}", store.unusable());
    };
    assert_eq!(back.path(), segment);
    assert!(store.unusable().is_empty());
    assert_eq!((store.segments().len(), store.numbers()), (1, vec![1]));
    drop(store);

    // The other copy of the manifest is used.
    fs::remove_file(directory.path().join("MANIFEST")).unwrap();
    drop(SegmentStore::open(directory.path()).unwrap());
    fs::remove_file(directory.path().join("MANIFEST.2")).unwrap();
    let error = SegmentStore::open(directory.path()).unwrap_err();
    assert_eq!(error.code(), "MISSING_MANIFEST");
    assert_eq!(
        names(directory.path()),
        ["00000000000000000001.index", FIRST]
    );
}

/// When the points of a segment were is known without the segment and the copy of its index, as long as nobody else
/// changed the database.
#[test]
fn the_times_of_a_segment_are_known_without_it() {
    let directory = tempdir().unwrap();
    let path = |name: &str| directory.path().join(name);
    let mut store = SegmentStore::open(directory.path()).unwrap();
    for (series, points) in [("a", vec![(5, 1.0), (9, 2.0)]), ("b", vec![(1, 1.0)])] {
        let mut writer = store.create_segment().unwrap();
        writer
            .add_series(&Arc::new(key(series, &[])), self::points(&points))
            .unwrap();
        let segment = Arc::new(writer.finish().unwrap());
        store.commit(&[segment], 1).unwrap();
    }
    drop(store);
    let kept = tempdir().unwrap();
    for name in [FIRST, FIRST_INDEX] {
        fs::rename(path(name), kept.path().join(name)).unwrap();
    }
    let times = |store: &SegmentStore| {
        let [unusable] = store.unusable() else {
            panic!("{:?}", store.unusable());
        };
        assert!(unusable.index.is_none());
        let times = unusable.times?;
        Some((times.first, times.last, times.points))
    };

    // Also after changes, and further starts.
    for round in 0..3 {
        let mut store = SegmentStore::open(directory.path()).unwrap();
        assert_eq!(times(&store), Some((5, 9, 2)), "{round}");
        let segment = Arc::new(write_segment(&mut store, &one_point(1.0)));
        store.commit(&[segment], 2).unwrap();
    }

    // An earlier build changes the manifest, but not this file. The segment could be another one by then.
    let before = fs::read(path("TIMES")).unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let last = Arc::clone(store.segments().last().unwrap());
    store.remove(&[last]).unwrap();
    drop(store);
    let after = fs::read(path("TIMES")).unwrap();
    assert_ne!(before, after);
    fs::write(path("TIMES"), before).unwrap();
    assert_eq!(times(&SegmentStore::open(directory.path()).unwrap()), None);
    // The entry is gone for good.
    assert_eq!(times(&SegmentStore::open(directory.path()).unwrap()), None);
    // With the file as it should be, it is known.
    fs::write(path("TIMES"), &after).unwrap();
    assert!(times(&SegmentStore::open(directory.path()).unwrap()).is_some());

    // A damaged or missing file is as if there had never been one, and written again.
    fs::write(path("TIMES"), &after[..after.len() - 1]).unwrap();
    assert_eq!(times(&SegmentStore::open(directory.path()).unwrap()), None);
    fs::rename(kept.path().join(FIRST), path(FIRST)).unwrap();
    drop(SegmentStore::open(directory.path()).unwrap());
    fs::rename(path(FIRST), kept.path().join(FIRST)).unwrap();
    assert!(times(&SegmentStore::open(directory.path()).unwrap()).is_some());
}

/// What is known about a segment that can't be read is about one manifest, and must stay known in the next.
#[test]
fn rollups_are_forgotten_and_nothing_else() {
    let directory = tempdir().unwrap();
    let path = |name: &str| directory.path().join(name);
    // Without a database, there is nothing to forget, and none is created.
    SegmentStore::forget_rollups(directory.path()).unwrap();
    assert!(names(directory.path()).is_empty());

    let mut store = SegmentStore::open(directory.path()).unwrap();
    let segments = [1.0, 2.0].map(|value| Arc::new(write_segment(&mut store, &one_point(value))));
    store.commit(&segments, 3).unwrap();
    let generation = store.generation();
    drop(store);
    SegmentStore::forget_rollups(directory.path()).unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    assert_eq!(store.generation(), generation, "it had none");

    store.add_rollup(4).unwrap();
    store.require(RequiredFiles::RULES).unwrap();
    let generation = store.generation();
    drop((store, segments));
    assert_eq!(SegmentStore::count_rollups(directory.path()).unwrap(), 1);
    fs::remove_file(path(FIRST)).unwrap();
    fs::remove_file(path(FIRST_INDEX)).unwrap();
    for _ in 0..2 {
        SegmentStore::forget_rollups(directory.path()).unwrap();
        let store = SegmentStore::open(directory.path()).unwrap();
        assert!(store.rollups().is_empty());
        assert_eq!((store.generation(), store.first_log()), (generation + 1, 3));
        assert_eq!(store.numbers(), [2]);
        let [unusable] = store.unusable() else {
            panic!("{:?}", store.unusable());
        };
        assert_eq!(unusable.times.unwrap().points, 1);
        let required = SegmentStore::read_required_files(directory.path()).unwrap();
        assert_eq!(required, RequiredFiles::RULES);
    }
}

/// The number of a segment that is gone could still be in notes or in a file that an entry is about.
#[test]
fn no_number_is_used_again_after_a_restart() {
    let directory = tempdir().unwrap();
    let mut numbers = Vec::new();
    for _ in 0..3 {
        let mut store = SegmentStore::open(directory.path()).unwrap();
        let segment = Arc::new(write_segment(&mut store, &one_point(1.0)));
        store.commit(std::slice::from_ref(&segment), 1).unwrap();
        numbers.extend(store.numbers());
        store.remove(&[segment]).unwrap();
    }
    assert_eq!(numbers, [1, 2, 3]);
}

#[test]
fn damage_to_any_byte_of_the_manifest_is_reported() {
    let directory = tempdir().unwrap();
    for name in [FIRST, SECOND] {
        let segment = layout::segment(layout::NEWEST, &sample(), &SMALLEST);
        fs::write(directory.path().join(name), segment).unwrap();
    }
    let path = directory.path().join("MANIFEST");
    let intact = layout::manifest(9, 3, &[1, 2]);
    let assert_damaged = |contents: &[u8], case: &str| {
        fs::write(&path, contents).unwrap();
        let error = SegmentStore::open(directory.path()).unwrap_err();
        assert_eq!(error.code(), "CORRUPT", "{case}: {error}");
        assert!(error.to_string().contains("MANIFEST"), "{case}: {error}");
        assert_eq!(fs::read(&path).unwrap(), contents, "{case}");
    };

    for position in 0..intact.len() {
        for mask in [0x01, 0x80, 0xFF] {
            let mut damaged = intact.clone();
            damaged[position] ^= mask;
            assert_damaged(&damaged, &format!("byte {position}"));
        }
        assert_damaged(&intact[..position], &format!("length {position}"));
    }
    assert_damaged(&[&intact[..], &[0]].concat(), "extended");
    assert_damaged(&layout::manifest(9, 3, &[1, 1]), "listed twice");

    fs::write(&path, &intact).unwrap();
    let store = SegmentStore::open(directory.path()).unwrap();
    assert_eq!((store.generation(), store.first_log()), (9, 3));
    assert_eq!(store.segments().len(), 2);
}

#[test]
fn manifests_of_newer_versions_are_refused() {
    let directory = tempdir().unwrap();
    let mut contents = layout::manifest(1, 0, &[]);
    contents[..layout::HEADER_BYTES].copy_from_slice(&layout::header(*b"NVMF", 4));
    fs::write(directory.path().join("MANIFEST"), contents).unwrap();
    let error = SegmentStore::open(directory.path()).unwrap_err();
    assert_eq!(error.code(), "UNSUPPORTED_VERSION");
}

/// Whoever copies a segment may need its file for hours, and can't keep the index in memory for that long.
#[test]
fn a_file_stays_for_as_long_as_something_needs_it() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let first = Arc::new(write_segment(&mut store, &one_point(1.0)));
    let second = Arc::new(write_segment(&mut store, &one_point(2.0)));
    store.commit(&[Arc::clone(&first)], 1).unwrap();
    let file = Arc::clone(first.file());
    assert_eq!(
        (file.path(), file.bytes()),
        (first.path(), first.file_bytes())
    );
    assert!(!file.is_replaced());

    store
        .replace(std::slice::from_ref(&first), &second)
        .unwrap();
    assert!(file.is_replaced());
    let index = Arc::downgrade(&first);
    drop(first);
    assert!(index.upgrade().is_none());
    let reopened = file.open().unwrap();
    assert_holds(&reopened, &one_point(1.0));
    drop(file);
    assert_holds(&reopened, &one_point(1.0));
    // Each segment has a copy of its index next to it, which goes with the segment.
    assert_eq!(
        names(directory.path()),
        [FIRST_INDEX, FIRST, SECOND_INDEX, SECOND, "MANIFEST"]
    );
    drop(reopened);
    assert_eq!(names(directory.path()), [SECOND_INDEX, SECOND, "MANIFEST"]);
}

/// Writes both copies of a manifest of the first version, with any numbers.
fn write_manifest(directory: &Path, generation: u64, segments: &[u64]) {
    let mut bytes = b"NVMF\x01\0\0\0".to_vec();
    let checksum = crc32fast::hash(&bytes);
    bytes.extend_from_slice(&checksum.to_le_bytes());
    let mut body = generation.to_le_bytes().to_vec();
    body.extend_from_slice(&0_u64.to_le_bytes());
    for segment in segments {
        body.extend_from_slice(&segment.to_le_bytes());
    }
    let checksum = crc32fast::hash(&body);
    bytes.extend_from_slice(&body);
    bytes.extend_from_slice(&checksum.to_le_bytes());
    for name in ["MANIFEST", "MANIFEST.2"] {
        fs::write(directory.join(name), &bytes).unwrap();
    }
}

/// Writes the file `TIMES` with a next number and no segments.
fn write_times(directory: &Path, next_number: u64) {
    let mut bytes = b"NVTM\x01\0\0\0".to_vec();
    let checksum = crc32fast::hash(&bytes);
    bytes.extend_from_slice(&checksum.to_le_bytes());
    let mut body = 0_u64.to_le_bytes().to_vec();
    body.extend_from_slice(&next_number.to_le_bytes());
    let checksum = crc32fast::hash(&body);
    bytes.extend_from_slice(&body);
    bytes.extend_from_slice(&checksum.to_le_bytes());
    fs::write(directory.join("TIMES"), bytes).unwrap();
}

#[test]
fn numbers_that_no_store_gives_are_not_believed() {
    let directory = tempdir().unwrap();
    let path = |name: &str| directory.path().join(name);
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let segment = Arc::new(write_segment(&mut store, &one_point(1.0)));
    store.commit(&[segment], 1).unwrap();
    drop(store);

    // Files named like segments, with numbers that no store gives, aren't from Nova: they are left alone, and a next
    // number in `TIMES` that no store gives counts as little as a damaged file.
    let foreign = [
        "01152921504606846977.index",
        "18446744073709551615.seg",
        "18446744073709551615.seg.tmp",
    ];
    for name in foreign {
        fs::write(path(name), b"").unwrap();
    }
    write_times(directory.path(), u64::MAX);
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let mut found = store.foreign_files().to_vec();
    found.sort();
    assert_eq!(found, foreign.map(path));
    assert!(store.orphans().is_empty(), "{:?}", store.orphans());
    store.remove_orphans().unwrap();
    assert!(foreign.iter().all(|name| path(name).exists()));
    // The same for the next number that the deletions give.
    store.skip_segments_before(u64::MAX);
    assert_eq!(store.next_segment(), 2);
    let next = write_segment(&mut store, &one_point(2.0));
    assert!(
        next.path().ends_with("00000000000000000002.seg"),
        "{}",
        next.path().display()
    );
    drop((store, next));

    // A manifest with such a number, or a generation that no manifest gets, is damaged.
    for (generation, segments) in [(1, vec![MAX_START_NUMBER + 1]), (1 << 61, vec![1])] {
        write_manifest(directory.path(), generation, &segments);
        let error = SegmentStore::open(directory.path()).unwrap_err();
        assert!(matches!(error, StorageError::Damaged { .. }), "{error}");
    }
    write_manifest(directory.path(), 1, &[1, MAX_START_NUMBER]);
    drop(SegmentStore::open(directory.path()).unwrap());

    // One with the highest generation can be read, and isn't replaced by one that can't.
    write_manifest(directory.path(), 1 << 60, &[1]);
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let error = store.commit(&[], 2).unwrap_err();
    assert!(matches!(error, StorageError::InvalidInput(_)), "{error}");
    drop(store);
    let store = SegmentStore::open(directory.path()).unwrap();
    assert_eq!((store.generation(), store.numbers()), (1 << 60, vec![1]));
}

/// Writes a segment, makes it live, and replaces what was live before, as a checkpoint does. Returns its number.
fn checkpoint(store: &mut SegmentStore) -> u64 {
    let before = store.segments().to_vec();
    let segment = Arc::new(write_segment(store, &one_point(1.0)));
    store.commit(std::slice::from_ref(&segment), 1).unwrap();
    store.remove(&before).unwrap();
    store.numbers()[0]
}

/// A file named like a segment that isn't live, whatever its number, never leaves a store without numbers, and never
/// gets a new segment's number: not at the end of the numbers, not just above the live segments, and not if it can't
/// be removed.
#[test]
fn a_stray_file_never_uses_up_the_numbers_or_gets_used_again() {
    let name = |number: u64| format!("{number:020}.seg");
    let near = 3;
    let strays = [1 << 60, (1 << 60) - 1, MAX_START_NUMBER + 5, near];
    for (stray, removable) in strays
        .iter()
        .map(|&stray| (stray, true))
        .chain([(near, false)])
    {
        let directory = tempdir().unwrap();
        let path = directory.path().join(name(stray));
        let mut store = SegmentStore::open(directory.path()).unwrap();
        assert_eq!(checkpoint(&mut store), 1);
        drop(store);
        if removable {
            fs::write(&path, b"not a segment").unwrap();
        } else {
            // A directory can't be removed as a file.
            fs::create_dir(&path).unwrap();
            fs::write(path.join("inside"), b"").unwrap();
        }
        let mut numbers = Vec::new();
        for _ in 0..3 {
            let is_there = path.exists();
            let mut store = SegmentStore::open(directory.path()).unwrap();
            let is_orphan = store.orphans().contains(&path);
            let is_foreign = store.foreign_files().contains(&path);
            let expected = (is_there && stray == near, is_there && stray != near);
            assert_eq!((is_orphan, is_foreign), expected, "{stray}");
            let removed = store.remove_orphans();
            assert_eq!(removed.is_ok(), removable, "{stray}: {removed:?}");
            numbers.push(checkpoint(&mut store));
            numbers.push(checkpoint(&mut store));
        }
        // Each number once, never the stray's, and the stray is left alone unless it was a trace of this store.
        assert!(
            numbers.windows(2).all(|pair| pair[0] < pair[1]),
            "{stray}: {numbers:?}"
        );
        assert!(
            numbers
                .iter()
                .all(|&number| number != stray && number < 100),
            "{stray}: {numbers:?}"
        );
        assert_eq!(path.exists(), stray != near || !removable, "{stray}");
        if stray == near {
            assert!(numbers[0] > near, "{numbers:?}");
        }
    }
}

/// A next number in `TIMES` that leaves no room is as wrong as a damaged file: it isn't used, and the file is written
/// again with one that is.
#[test]
fn a_next_number_that_leaves_no_room_is_not_believed() {
    for next in [MAX_START_NUMBER + 2, (1 << 60) - 5, (1 << 60) + 1] {
        let directory = tempdir().unwrap();
        let mut store = SegmentStore::open(directory.path()).unwrap();
        assert_eq!(checkpoint(&mut store), 1);
        drop(store);
        write_times(directory.path(), next);
        for expected in [2, 3] {
            let mut store = SegmentStore::open(directory.path()).unwrap();
            assert_eq!(store.next_segment(), expected, "{next}");
            assert_eq!(checkpoint(&mut store), expected);
        }
    }
    // The highest that a store believes.
    let directory = tempdir().unwrap();
    write_times(directory.path(), MAX_START_NUMBER + 1);
    let store = SegmentStore::open(directory.path()).unwrap();
    assert_eq!(store.next_segment(), MAX_START_NUMBER + 1);
}

/// A live segment whose name a pipe has can't be read, and is kept like a damaged one, without waiting for the pipe.
#[cfg(unix)]
#[test]
fn a_pipe_in_place_of_a_live_segment_is_not_waited_for() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    assert_eq!(checkpoint(&mut store), 1);
    drop(store);
    let path = directory.path().join(FIRST);
    fs::remove_file(&path).unwrap();
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    let store = SegmentStore::open(directory.path()).unwrap();
    let [unusable] = store.unusable() else {
        panic!("{:?}", store.unusable());
    };
    assert_eq!(unusable.number, 1);
    assert!(
        unusable.error.to_string().contains("regular file"),
        "{}",
        unusable.error
    );
}

/// A file that has the name of the next segment is left alone, and the segment gets the number after it.
#[test]
fn a_new_segment_never_takes_the_name_of_a_file() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    assert_eq!(checkpoint(&mut store), 1);
    let next = store.next_segment();
    for (offset, suffix) in [(0, ".seg"), (1, ".seg.tmp"), (2, ".index")] {
        let file = directory
            .path()
            .join(format!("{:020}{suffix}", next + offset));
        fs::write(file, b"someone else's").unwrap();
    }
    assert_eq!(checkpoint(&mut store), next + 3);
    for (offset, suffix) in [(0, ".seg"), (1, ".seg.tmp"), (2, ".index")] {
        let file = directory
            .path()
            .join(format!("{:020}{suffix}", next + offset));
        assert_eq!(fs::read(file).unwrap(), b"someone else's");
    }
}

/// What can't be deleted stays listed, so that the next attempt finds it.
#[test]
fn an_orphan_that_cant_be_deleted_stays_listed() {
    let directory = tempdir().unwrap();
    drop(SegmentStore::open(directory.path()).unwrap());
    // Deleting a file fails if there is a directory instead.
    let orphan = directory.path().join(FIRST);
    fs::create_dir(&orphan).unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    assert_eq!(store.orphans(), [orphan.as_path()]);
    for _ in 0..2 {
        let error = store.remove_orphans().unwrap_err();
        assert!(matches!(error, StorageError::Io { .. }), "{error}");
        assert_eq!(store.orphans(), [orphan.as_path()]);
    }
    fs::remove_dir(&orphan).unwrap();
    store.remove_orphans().unwrap();
    assert!(store.orphans().is_empty());
}

/// Only a segment that can't be read, and of which nothing is known, is given up by its number alone.
#[test]
fn a_segment_that_can_be_read_isnt_given_up_by_its_number() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let live = Arc::new(write_segment(&mut store, &one_point(1.0)));
    store.commit(&[live], 1).unwrap();
    // Neither a live one nor one that doesn't exist.
    for number in [1, 2] {
        let error = store.remove_with_unlisted(&[], &[number]).unwrap_err();
        assert!(matches!(error, StorageError::InvalidInput(_)), "{error}");
    }
    assert_holds(&store.segments()[0], &one_point(1.0));
    drop(store);
    let store = SegmentStore::open(directory.path()).unwrap();
    assert_holds(&store.segments()[0], &one_point(1.0));
}

#[test]
fn the_version_of_a_file_that_is_no_segment_isnt_known() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let segment = write_segment(&mut store, &one_point(1.0));
    segment_version(segment.path()).unwrap();
    let path = directory.path().join(SECOND);
    let error = segment_version(&path).unwrap_err();
    assert!(matches!(error, StorageError::Io { .. }), "{error}");
    fs::write(&path, b"NOVA").unwrap();
    let error = segment_version(&path).unwrap_err();
    assert!(error.to_string().contains("too short"), "{error}");
}

/// A store with three segments of one point each, whose files `lost` (counted from 0) were moved to `kept` before it was
/// opened, also with the copies of their indexes for those in `without_index`. Returns the paths of the segments.
fn with_lost(
    directory: &Path,
    kept: &Path,
    lost: &[usize],
    without_index: &[usize],
) -> (SegmentStore, Vec<PathBuf>) {
    let mut store = SegmentStore::open(directory).unwrap();
    for value in [1.0, 2.0, 3.0] {
        let segment = Arc::new(write_segment(&mut store, &one_point(value)));
        store.commit(&[segment], 1).unwrap();
    }
    let all: Vec<_> = paths(store.segments())
        .into_iter()
        .map(Path::to_owned)
        .collect();
    drop(store);
    for &lost in lost {
        let path = &all[lost];
        fs::rename(path, kept.join(path.file_name().unwrap())).unwrap();
    }
    for &lost in without_index {
        fs::remove_file(all[lost].with_extension("index")).unwrap();
    }
    let store = SegmentStore::open(directory).unwrap();
    assert_eq!(store.unusable().len(), lost.len());
    (store, all)
}

/// Puts the file of a segment back.
fn put_back(kept: &Path, path: &Path) {
    fs::rename(kept.join(path.file_name().unwrap()), path).unwrap();
}

/// Opens again the segments that can't be read, as a store that isn't held meanwhile does.
fn open_again(store: &SegmentStore) -> Vec<nova_storage::Reopened> {
    let tries = store.unusable_to_try();
    tries.into_iter().map(UnusableTry::open).collect()
}

/// Segments that were opened again without the store take their places among those that can be read, also when an
/// older one still can't be read.
#[test]
fn segments_opened_again_without_the_store_take_their_places() {
    let (directory, kept) = (tempdir().unwrap(), tempdir().unwrap());
    let (mut store, all) = with_lost(directory.path(), kept.path(), &[0, 1], &[]);
    put_back(kept.path(), &all[1]);
    let reopened = open_again(&store);
    // It keeps the keys that are shared, which are known only once the store is had again.
    let known = Arc::new(key("cpu.usage", &[]));
    let back = store.put_reopened(reopened, Keep(|_: SeriesKey| Arc::clone(&known)));
    assert_eq!(paths(&back), [all[1].as_path()]);
    let series = back[0].get(&known).unwrap();
    assert!(Arc::ptr_eq(series.shared_key(), &known));
    assert_eq!(
        paths(store.segments()),
        [all[1].as_path(), all[2].as_path()]
    );
    // The one that is still missing keeps its error, and comes back later before the others.
    let [still] = store.unusable() else {
        panic!("{:?}", store.unusable());
    };
    assert!(matches!(&still.error, StorageError::MissingSegment(path) if *path == all[0]));
    put_back(kept.path(), &all[0]);
    let reopened = open_again(&store);
    assert_eq!(store.put_reopened(reopened, Keep(Arc::new)).len(), 1);
    assert_eq!(
        paths(store.segments()),
        [&all[0], &all[1], &all[2]].map(PathBuf::as_path)
    );
    assert_holds(&store.segments()[0], &one_point(1.0));
}

/// What was found without the store is left out for a segment that is gone by the time it goes in place: merged or
/// deleted with what the copy of its index says, given up or deleted by its number, or read again meanwhile.
#[test]
fn a_segment_opened_again_goes_in_place_only_if_it_is_still_the_one_that_was_tried() {
    // Removed with the copy of its index, as an expiry, a deletion, or a merge that keeps none of its points does.
    let (directory, kept) = (tempdir().unwrap(), tempdir().unwrap());
    let (mut store, all) = with_lost(directory.path(), kept.path(), &[0], &[]);
    put_back(kept.path(), &all[0]);
    let reopened = open_again(&store);
    let index = Arc::clone(store.unusable()[0].index.as_ref().unwrap());
    store.remove(&[index]).unwrap();
    assert!(store.put_reopened(reopened, Keep(Arc::new)).is_empty());
    assert_eq!(
        paths(store.segments()),
        [all[1].as_path(), all[2].as_path()]
    );
    assert!(store.unusable().is_empty());

    // Removed by its number alone, as giving it up does when nothing is known of it.
    let (directory, kept) = (tempdir().unwrap(), tempdir().unwrap());
    let (mut store, all) = with_lost(directory.path(), kept.path(), &[0], &[0]);
    put_back(kept.path(), &all[0]);
    let reopened = open_again(&store);
    store.remove_with_unlisted(&[], &[1]).unwrap();
    assert!(store.put_reopened(reopened, Keep(Arc::new)).is_empty());
    assert_eq!(
        paths(store.segments()),
        [all[1].as_path(), all[2].as_path()]
    );
    assert_eq!(store.live_numbers(), [2, 3]);

    // Read again meanwhile: it is there once.
    let (directory, kept) = (tempdir().unwrap(), tempdir().unwrap());
    let (mut store, all) = with_lost(directory.path(), kept.path(), &[0], &[]);
    put_back(kept.path(), &all[0]);
    let reopened = open_again(&store);
    let [again] = &store.retry_unusable(Keep(Arc::new))[..] else {
        panic!("{:?}", store.unusable());
    };
    let again = Arc::clone(again);
    assert!(store.put_reopened(reopened, Keep(Arc::new)).is_empty());
    assert_eq!(
        paths(store.segments()),
        [&all[0], &all[1], &all[2]].map(PathBuf::as_path)
    );

    // And then released, as a disk that is too full does with a segment whose points expired: its file goes on
    // purpose, so it is neither tried nor put back.
    let reopened = vec![
        UnusableTry {
            number: 1,
            path: all[0].clone(),
        }
        .open(),
    ];
    assert!(store.release(&again).unwrap());
    assert!(store.unusable_to_try().is_empty());
    assert!(store.put_reopened(reopened, Keep(Arc::new)).is_empty());
    assert_eq!(
        paths(store.segments()),
        [all[1].as_path(), all[2].as_path()]
    );
    assert!(store.unusable()[0].is_released);
}
