//! Files of every released format version have to stay readable. `tests/golden` holds one store per
//! version, and those files must never change.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use nova_storage::SegmentStore;
use tempfile::tempdir;

use crate::layout::{self, PLAIN, SMALLEST, Series, assert_holds, sample, write_segment};

const SEGMENT: &str = "00000000000000000001.seg";

fn golden_directory() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/v1")
}

#[test]
fn golden_files_match_the_documented_layout() {
    let directory = golden_directory();
    assert_eq!(
        fs::read(directory.join(SEGMENT)).unwrap(),
        layout::segment(&sample(), &PLAIN)
    );
    assert_eq!(
        fs::read(directory.join("MANIFEST")).unwrap(),
        layout::manifest(7, 42, &[1])
    );
}

#[test]
fn golden_store_is_readable() {
    let store = SegmentStore::open(golden_directory()).unwrap();

    assert_eq!((store.generation(), store.first_log()), (7, 42));
    assert!(store.orphans().is_empty());
    let [segment] = store.segments() else {
        panic!("expected one segment: {store:?}");
    };
    assert_holds(segment, &sample());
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
        layout::segment(&series, &SMALLEST)
    );

    store.commit(&[Arc::new(segment)], 3).unwrap();
    assert_eq!(
        fs::read(directory.path().join("MANIFEST")).unwrap(),
        layout::manifest(1, 3, &[1])
    );
}

/// Only for adding a new format version, in a new directory.
#[test]
#[ignore = "overwrites the golden files"]
fn regenerate_golden_files() {
    let directory = golden_directory();
    fs::create_dir_all(&directory).unwrap();
    fs::write(directory.join(SEGMENT), layout::segment(&sample(), &PLAIN)).unwrap();
    fs::write(directory.join("MANIFEST"), layout::manifest(7, 42, &[1])).unwrap();
}
