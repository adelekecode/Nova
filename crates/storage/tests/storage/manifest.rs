//! Random manifests: every state a store can be in survives a restart, and damage is never accepted.

use std::{collections::BTreeSet, fs, path::Path, sync::Arc};

use nova_storage::{
    DeletedPoints, RequiredFiles, Segment, SegmentStore, StorageError, check_segments,
    segment_number,
};
use proptest::{
    collection::{btree_set, vec},
    prelude::*,
    sample::Index,
};
use tempfile::tempdir;

use crate::layout::{self, key, points, write_segment};

/// What can happen to a store.
#[derive(Clone, Debug)]
enum Step {
    /// Adds this many segments and moves the first log by the second number.
    Commit(usize, u32),
    /// Replaces the live segments between two positions with one, or removes them.
    Merge(Index, Index, bool),
    Reopen,
    /// Records that the database needs some files, at once or with the next manifest.
    Require(u32, bool),
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        4 => (0_usize..4, any::<u32>()).prop_map(|(count, logs)| Step::Commit(count, logs)),
        2 => any::<(Index, Index, bool)>()
            .prop_map(|(from, to, is_empty)| Step::Merge(from, to, is_empty)),
        1 => Just(Step::Reopen),
        2 => (1_u32..8, any::<bool>()).prop_map(|(files, at_once)| Step::Require(files, at_once)),
    ]
}

fn required(files: u32) -> RequiredFiles {
    let known = [
        (1, RequiredFiles::DELETIONS),
        (2, RequiredFiles::RULES),
        (4, RequiredFiles::DESCRIPTIONS),
        (8, RequiredFiles::GAPS),
    ];
    let required = known.into_iter().filter(|(bit, _)| files & bit != 0);
    required.fold(RequiredFiles::default(), |all, (_, file)| all.with(file))
}

fn file_name(number: u64) -> String {
    format!("{number:020}.seg")
}

fn number(segment: &Segment) -> u64 {
    let name = segment.path().file_stem().unwrap().to_str().unwrap();
    name.parse().unwrap()
}

fn numbers(store: &SegmentStore) -> Vec<u64> {
    let segments = store.segments().iter();
    segments.map(|segment| number(segment)).collect()
}

/// Writes a manifest, and a segment without any series for each number in it.
fn write_store(directory: &Path, manifest: &[u8], segments: &[u64]) {
    fs::write(directory.join("MANIFEST"), manifest).unwrap();
    for &number in segments {
        fs::write(
            directory.join(file_name(number)),
            layout::segment(1, &[], &layout::PLAIN),
        )
        .unwrap();
    }
}

proptest! {
    // Every commit is synchronized, which takes several milliseconds on some systems.
    #![proptest_config(ProptestConfig::with_cases(16))]

    #[test]
    fn the_manifest_follows_every_commit(steps in vec(step(), 1..8)) {
        let directory = tempdir().unwrap();
        let mut store = SegmentStore::open(directory.path()).unwrap();
        let (mut generation, mut first_log, mut live) = (0, 0, Vec::new());
        let (mut files, mut next_files) = (0, 0);
        for step in steps {
            let before = store.generation();
            let new_segment = |store: &mut SegmentStore| {
                let series = [(key("cpu", &[]), vec![points(&[(1, 1.0)])])];
                Arc::new(write_segment(store, &series))
            };
            match step {
                Step::Commit(count, logs) => {
                    let segments: Vec<_> = (0..count).map(|_| new_segment(&mut store)).collect();
                    live.extend(segments.iter().map(|segment| number(segment)));
                    first_log += u64::from(logs);
                    store.commit(&segments, first_log).unwrap();
                    generation += 1;
                }
                Step::Merge(from, to, is_empty) if !live.is_empty() => {
                    let (from, to) = (from.index(live.len()), to.index(live.len()));
                    let range = from.min(to)..from.max(to) + 1;
                    let replaced = store.segments()[range.clone()].to_vec();
                    let merged = (!is_empty).then(|| new_segment(&mut store));
                    match &merged {
                        Some(merged) => store.replace(&replaced, merged).unwrap(),
                        None => store.remove(&replaced).unwrap(),
                    }
                    live.splice(range, merged.map(|merged| number(&merged)));
                    generation += 1;
                }
                Step::Merge(..) => {}
                Step::Reopen => {
                    store = SegmentStore::open(directory.path()).unwrap();
                    next_files = files;
                }
                Step::Require(more, true) => {
                    store.require(required(more)).unwrap();
                    next_files |= more;
                    generation += u64::from(files & more != more);
                }
                Step::Require(more, false) => {
                    store.require_next(required(more));
                    next_files |= more;
                }
            }
            // Every new manifest has them, whatever it was written for.
            if store.generation() != before {
                files = next_files;
            }

            prop_assert_eq!((store.generation(), store.first_log()), (generation, first_log));
            prop_assert_eq!(numbers(&store), &live[..]);
            let manifest = fs::read(directory.path().join("MANIFEST")).unwrap();
            let expected = layout::manifest_requiring(files, generation, first_log, &live);
            prop_assert_eq!(manifest, expected);
            prop_assert_eq!(store.required_files(), required(files));
        }

        drop(store);
        let store = SegmentStore::open(directory.path()).unwrap();
        prop_assert_eq!((store.generation(), store.first_log()), (generation, first_log));
        prop_assert_eq!(numbers(&store), live);
        prop_assert!(store.orphans().is_empty());
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn any_documented_manifest_is_read(
        generation in any::<u64>(),
        first_log in any::<u64>(),
        segments in btree_set(0..u64::MAX, 0..12).prop_map(Vec::from_iter).prop_shuffle(),
        missing in any::<Index>(),
        files in 0_u32..16,
        skipped in any::<u64>(),
    ) {
        let directory = tempdir().unwrap();
        let path = directory.path();
        let manifest = layout::manifest_requiring(files, generation, first_log, &segments);
        write_store(path, &manifest, &segments);

        prop_assert_eq!(SegmentStore::read_first_log(path).unwrap(), first_log);
        prop_assert_eq!(SegmentStore::read_required_files(path).unwrap(), required(files));
        let mut store = SegmentStore::open(path).unwrap();
        prop_assert_eq!((store.generation(), store.first_log()), (generation, first_log));
        prop_assert_eq!(numbers(&store), &segments[..]);
        prop_assert_eq!(store.required_files(), required(files));
        // New segments never take the name of one that exists, however high its number is.
        if skipped % 2 == 0 {
            store.skip_segments_before(skipped);
            prop_assert!(store.next_segment() >= skipped);
        }
        let next = store.next_segment();
        match store.create_segment() {
            Ok(mut writer) => {
                writer.add_series(&Arc::new(key("cpu", &[])), points(&[(1, 1.0)])).unwrap();
                let writer = writer.finish().unwrap();
                let new = number(&writer);
                prop_assert_eq!((new, segment_number(&writer)), (next, Some(next)));
                prop_assert_eq!(store.next_segment(), next + 1);
                prop_assert!(segments.iter().all(|&segment| segment < new));
            }
            Err(error) => prop_assert_eq!(error.code(), "INVALID_INPUT"),
        }

        if !segments.is_empty() {
            let number = *missing.get(&segments);
            let missing = path.join(file_name(number));
            fs::remove_file(&missing).unwrap();
            // It keeps its place, and the start goes on without it.
            let store = SegmentStore::open(path).unwrap();
            let [unusable] = store.unusable() else {
                panic!("{:?}", store.unusable());
            };
            prop_assert_eq!(unusable.number, number);
            prop_assert!(
                matches!(&unusable.error, StorageError::MissingSegment(path) if *path == missing),
                "{}", unusable.error
            );
            let usable: Vec<_> = segments.iter().copied().filter(|&live| live != number).collect();
            prop_assert_eq!(store.numbers(), usable);
        }
    }

    #[test]
    fn damaged_manifests_are_never_read(
        generation in any::<u64>(),
        first_log in any::<u64>(),
        segments in btree_set(0_u64..1_000, 0..12),
        position in any::<Index>(),
        // A checksum notices all damage within four consecutive bytes.
        masks in vec(any::<u8>(), 1..=4),
        cut in any::<Index>(),
        repeated in any::<Index>(),
        files in 0_u32..16,
    ) {
        let segments = Vec::from_iter(segments);
        let intact = layout::manifest_requiring(files, generation, first_log, &segments);
        let mut damaged = intact.clone();
        let position = position.index(intact.len());
        for (byte, mask) in damaged[position..].iter_mut().zip(masks) {
            *byte ^= mask;
        }
        prop_assume!(damaged != intact);
        let mut cases = vec![damaged, intact[..cut.index(intact.len())].to_vec()];
        if !segments.is_empty() {
            let twice = [&segments[..], &[*repeated.get(&segments)]].concat();
            prop_assert_eq!(BTreeSet::from_iter(&twice).len(), segments.len());
            cases.push(layout::manifest_requiring(files, generation, first_log, &twice));
        }

        let directory = tempdir().unwrap();
        for manifest in cases {
            write_store(directory.path(), &manifest, &segments);
            let error = SegmentStore::open(directory.path()).unwrap_err();
            prop_assert_eq!(error.code(), "CORRUPT");
            prop_assert!(SegmentStore::read_first_log(directory.path()).is_err());
            let left = fs::read(directory.path().join("MANIFEST")).unwrap();
            prop_assert_eq!(left, manifest);
        }
    }
}

/// A newer build may need a file that this one doesn't know, and that must not be damage, which a repair would drop.
#[test]
fn unknown_required_files_need_a_newer_version() {
    let directory = tempdir().unwrap();
    let path = directory.path();
    for files in (4..32).map(|bit| 1 << bit).chain([17, u32::MAX]) {
        let manifest = layout::manifest_requiring(files, 7, 3, &[]);
        write_store(path, &manifest, &[]);
        for error in [
            SegmentStore::open(path).unwrap_err(),
            SegmentStore::read_required_files(path).unwrap_err(),
            check_segments(path, |_| i64::MIN, DeletedPoints::NONE).unwrap_err(),
        ] {
            assert!(error.needs_newer_version(), "{files:b}: {error}");
        }
        assert_eq!(fs::read(path.join("MANIFEST")).unwrap(), manifest);
    }

    // Nothing writes version 2 without any file.
    let mut none = layout::manifest_requiring(1, 7, 3, &[]);
    none[12] = 0;
    let end = none.len() - 4;
    let checksum = crc32fast::hash(&none[12..end]).to_le_bytes();
    none[end..].copy_from_slice(&checksum);
    write_store(path, &none, &[]);
    let error = SegmentStore::open(path).unwrap_err();
    assert_eq!(error.code(), "CORRUPT");
    assert!(error.to_string().contains("no file is required"), "{error}");
}
