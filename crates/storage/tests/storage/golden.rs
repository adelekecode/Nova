//! Files of every released format version have to stay readable. `tests/golden` holds one store per
//! version, and those files must never change.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use nova_storage::{BackupFile, SegmentStore, copy_segment};
use tempfile::{TempDir, tempdir};

use crate::layout::{
    self, NEWEST, PLAIN, SMALLEST, Series, VERSIONS, assert_holds, key, sample, write_segment,
};

const SEGMENT: &str = "00000000000000000001.seg";

fn golden_directory(version: u32) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/golden/v{version}"))
}

/// Returns a copy of a golden store, since opening a store writes files into it.
fn copy_of_golden_store(version: u32) -> TempDir {
    let copy = tempdir().unwrap();
    for entry in fs::read_dir(golden_directory(version)).unwrap() {
        let entry = entry.unwrap();
        fs::copy(entry.path(), copy.path().join(entry.file_name())).unwrap();
    }
    copy
}

#[test]
fn golden_files_match_the_documented_layout() {
    for version in VERSIONS {
        let directory = golden_directory(version);
        assert_eq!(
            fs::read(directory.join(SEGMENT)).unwrap(),
            layout::segment(version, &sample(), &PLAIN)
        );
        assert_eq!(
            fs::read(directory.join("MANIFEST")).unwrap(),
            layout::manifest(7, 42, &[1])
        );
    }
}

#[test]
fn golden_stores_are_readable() {
    for version in VERSIONS {
        let directory = copy_of_golden_store(version);
        let store = SegmentStore::open(directory.path()).unwrap();

        assert_eq!((store.generation(), store.first_log()), (7, 42));
        assert!(store.orphans().is_empty());
        let [segment] = store.segments() else {
            panic!("expected one segment: {store:?}");
        };
        assert_holds(segment, &sample());
    }
}

/// Every existing database has segments of version 1 at its first backup.
#[test]
fn backups_have_the_same_bytes_as_golden_files() {
    for version in VERSIONS {
        let golden = golden_directory(version);
        let directory = copy_of_golden_store(version);
        let store = SegmentStore::open(directory.path()).unwrap();
        let backup = tempdir().unwrap();
        fs::create_dir(backup.path().join("segments")).unwrap();
        let copied = copy_segment(&store.segments()[0], backup.path(), |_| i64::MIN, |_| true);
        let copied = copied.unwrap().unwrap();
        assert!(copied.is_original_usable, "{version}");
        assert_eq!(copied.entry.damaged_blocks, 0);
        let copy = fs::read(BackupFile::Segment(1).path(backup.path())).unwrap();
        assert_eq!(copy, fs::read(golden.join(SEGMENT)).unwrap(), "{version}");
    }
}

#[test]
fn writers_follow_the_documented_layout() {
    // The writer fills each block before starting another, so this much data takes one per series.
    let series: Vec<Series> = sample()
        .into_iter()
        .map(|(key, blocks)| (key, vec![blocks.concat()]))
        .collect();
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    assert_eq!(
        fs::read(directory.path().join("MANIFEST")).unwrap(),
        layout::manifest(0, 0, &[])
    );

    let segment = write_segment(&mut store, &series);
    assert_eq!(
        fs::read(segment.path()).unwrap(),
        layout::segment(NEWEST, &series, &SMALLEST)
    );

    store.commit(&[Arc::new(segment)], 3).unwrap();
    assert_eq!(
        fs::read(directory.path().join("MANIFEST")).unwrap(),
        layout::manifest(1, 3, &[1])
    );
}

/// More names, series, and blocks than fit into one part or page of an index.
#[test]
fn large_indexes_follow_the_documented_layout() {
    let mut series: Vec<Series> = (0..4500_i32)
        .map(|number| {
            let host = format!("{number:0250}");
            let point = nova_types::Point::new(i64::from(number % 7), f64::from(number));
            (key("cpu", &[("host", &host)]), vec![vec![point]])
        })
        .collect();
    series.sort_by(|(earlier, _), (later, _)| earlier.cmp(later));
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let segment = write_segment(&mut store, &series);
    assert_eq!((segment.points(), segment.span()), (4500, Some((0, 6))));
    assert_holds(&segment, &series);
    assert!(
        fs::read(segment.path()).unwrap() == layout::segment(NEWEST, &series, &SMALLEST),
        "the files differ"
    );
}

/// Only for adding a new format version, in a new directory.
#[test]
#[ignore = "overwrites the golden files"]
fn regenerate_golden_files() {
    let directory = golden_directory(NEWEST);
    fs::create_dir_all(&directory).unwrap();
    fs::write(
        directory.join(SEGMENT),
        layout::segment(NEWEST, &sample(), &PLAIN),
    )
    .unwrap();
    fs::write(directory.join("MANIFEST"), layout::manifest(7, 42, &[1])).unwrap();
}
