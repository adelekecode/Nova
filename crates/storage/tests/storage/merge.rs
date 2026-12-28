//! Tests of merging segments and of replacing them in a store.

use std::{collections::BTreeMap, fs, ops::RangeInclusive, sync::Arc};

use nova_storage::{Keep, MAX_BLOCK_POINTS, Segment, SegmentStore, StorageError, verify_segment};
use nova_types::{
    MAX_STORED_LABELS, MAX_STORED_SERIES_BYTES, Point, STORED_LABEL_BYTES, SeriesKey,
};
use proptest::prelude::*;
use tempfile::tempdir;

use crate::layout::{
    self, SMALLEST, STALE_MARKER, Series, VERSIONS, assert_holds, bits, key, names, points,
    stored_key, write_segment,
};

fn merge(store: &mut SegmentStore, inputs: &[Arc<Segment>]) -> Result<Segment, StorageError> {
    let mut merge = store.start_merge(inputs)?;
    while merge.step(|_| i64::MIN)? {}
    Ok(merge.finish()?.expect("nothing is left out"))
}

fn commit(store: &mut SegmentStore, series: &[Series]) -> Arc<Segment> {
    let segment = Arc::new(write_segment(store, series));
    store.commit(&[Arc::clone(&segment)], 0).unwrap();
    segment
}

/// Like [`commit`], but for a segment of any version.
fn commit_version(store: &mut SegmentStore, version: u32, series: &[Series]) -> Arc<Segment> {
    let path = write_segment(store, series).path().to_owned();
    let in_blocks = |points: &Vec<Point>| -> Vec<Vec<Point>> {
        points.chunks(MAX_BLOCK_POINTS).map(<[_]>::to_vec).collect()
    };
    let series: Vec<Series> = series
        .iter()
        .map(|(key, blocks)| (key.clone(), in_blocks(&blocks.concat())))
        .collect();
    fs::write(&path, layout::segment(version, &series, &SMALLEST)).unwrap();
    let segment = Arc::new(Segment::open(path).unwrap());
    store.commit(&[Arc::clone(&segment)], 0).unwrap();
    segment
}

fn one(metric: &str, values: &[(i64, f64)]) -> Vec<Series> {
    vec![(key(metric, &[]), vec![points(values)])]
}

#[test]
fn a_merged_segment_takes_the_place_of_its_inputs() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let segments = [1.0, 2.0, 3.0, 4.0].map(|value| commit(&mut store, &one("cpu", &[(7, value)])));
    let merged = Arc::new(merge(&mut store, &segments[1..3]).unwrap());
    assert_holds(&merged, &one("cpu", &[(7, 3.0)]));
    let generation = store.generation();
    store.replace(&segments[1..3], &merged).unwrap();

    let expected = [segments[0].path(), merged.path(), segments[3].path()].map(ToOwned::to_owned);
    let live = |store: &SegmentStore| -> Vec<_> {
        let segments = store.segments().iter();
        segments.map(|segment| segment.path().to_owned()).collect()
    };
    assert_eq!(live(&store), expected);
    assert_eq!(store.generation(), generation + 1);

    // The inputs stay readable for as long as something uses them.
    assert_holds(&segments[1], &one("cpu", &[(7, 2.0)]));
    let replaced = segments[1].path().to_owned();
    drop(segments);
    assert!(!replaced.exists());
    // Each segment has the copy of its index.
    assert_eq!(names(directory.path()).len(), 7);

    let store = SegmentStore::open(directory.path()).unwrap();
    assert_eq!(live(&store), expected);
    assert!(store.orphans().is_empty());
}

#[test]
fn a_failed_replacement_changes_nothing_and_can_be_repeated() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let segments = [1.0, 2.0].map(|value| commit(&mut store, &one("cpu", &[(7, value)])));
    let merged = Arc::new(merge(&mut store, &segments).unwrap());
    // A directory in the place of the temporary manifest makes writing it fail.
    let blocker = directory.path().join("MANIFEST.tmp");
    fs::create_dir(&blocker).unwrap();
    assert!(store.replace(&segments, &merged).is_err());
    assert_eq!(store.segments().len(), 2);
    fs::remove_dir(&blocker).unwrap();

    // Closing now must not remove anything, as the manifest still lists the inputs.
    drop((store, segments));
    let mut store = SegmentStore::open(directory.path()).unwrap();
    assert_eq!(
        store.orphans(),
        [
            merged.path().with_extension("index"),
            merged.path().to_owned()
        ]
    );
    let segments = store.segments().to_vec();
    store.replace(&segments, &merged).unwrap();
    assert!(store.orphans().is_empty());
    assert_holds(&store.segments()[0], &one("cpu", &[(7, 2.0)]));
}

#[test]
fn only_neighbors_can_be_replaced() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let [a, b, c] = [1.0, 2.0, 3.0].map(|value| commit(&mut store, &one("cpu", &[(7, value)])));
    let merged = Arc::new(merge(&mut store, &[Arc::clone(&a), Arc::clone(&b)]).unwrap());
    let before = fs::read(directory.path().join("MANIFEST")).unwrap();
    for (replaced, by) in [
        (vec![], &merged),
        (vec![a.clone(), c.clone()], &merged),
        (vec![b.clone(), a.clone()], &merged),
        (vec![b.clone(), c.clone(), a.clone()], &merged),
        (vec![merged.clone()], &merged),
        (vec![a.clone(), b.clone()], &c),
    ] {
        let error = store.replace(&replaced, by).unwrap_err();
        assert!(matches!(error, StorageError::InvalidInput(_)), "{error}");
    }
    assert_eq!(fs::read(directory.path().join("MANIFEST")).unwrap(), before);
    store.replace(&[a.clone(), b.clone()], &merged).unwrap();
    // Not a second time, as the inputs are no longer live.
    assert!(store.replace(&[a, b], &merged).is_err());
    assert_eq!(store.segments().len(), 2);
}

#[test]
fn small_blocks_become_full_ones() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let segments: Vec<_> = (0..90)
        .map(|segment| {
            let values: Vec<_> = (0..100)
                .map(|point| {
                    (
                        segment * 100 + point,
                        f64::from(u8::try_from(point).unwrap()),
                    )
                })
                .collect();
            commit(&mut store, &one("cpu", &values))
        })
        .collect();
    let merged = merge(&mut store, &segments).unwrap();
    let series = merged.series().next().unwrap();
    let counts: Vec<_> = series
        .blocks(i64::MIN, i64::MAX)
        .map(|block| block.stats().count as usize)
        .collect();
    let full = MAX_BLOCK_POINTS;
    assert_eq!(counts, [full, full, 9_000 - 2 * full]);
    let before: usize = segments.iter().map(|segment| segment.index_bytes()).sum();
    assert!(merged.index_bytes() * 20 < before);
}

#[test]
fn merging_saves_as_much_memory_as_expected() {
    let ramp = |start: i64, count: usize| -> Vec<_> {
        (start..).take(count).map(|time| (time, 1.0)).collect()
    };
    let full = MAX_BLOCK_POINTS;
    // Full blocks stay as they are, and two small ones become one.
    for (first, second) in [
        (full, full),
        (3 * full, 10),
        (10, 10),
        (full + 10, full + 20),
    ] {
        let directory = tempdir().unwrap();
        let mut store = SegmentStore::open(directory.path()).unwrap();
        let segments = [
            commit(&mut store, &one("cpu", &ramp(0, first))),
            commit(&mut store, &one("cpu", &ramp(1_000_000, second))),
        ];
        let [a, b] = [&segments[0], &segments[1]].map(|segment| segment.series().next().unwrap());
        let expected = a.bytes_saved_by_merging(&b);
        assert_eq!(expected, b.bytes_saved_by_merging(&a));
        let before: usize = segments.iter().map(|segment| segment.index_bytes()).sum();
        let saved = before - merge(&mut store, &segments).unwrap().index_bytes();
        // Nearly, because places that stay free in the last block are divided among both.
        assert!(
            saved.abs_diff(expected) < 2,
            "{first} {second}: {saved} {expected}"
        );
    }
}

#[test]
fn segments_share_their_keys() {
    let directory = tempdir().unwrap();
    let keys: Vec<_> = ["a", "b", "c"].map(|name| Arc::new(key(name, &[]))).into();
    let is_shared = |segment: &Segment, expected: &[usize]| {
        let found: Vec<_> = segment.series().map(|series| series.shared_key()).collect();
        assert_eq!(found.len(), expected.len());
        let mut pairs = found.iter().zip(expected);
        assert!(pairs.all(|(found, &expected)| Arc::ptr_eq(found, &keys[expected])));
    };
    let mut store = SegmentStore::open(directory.path()).unwrap();
    for (time, present) in [(1, [0, 1]), (2, [1, 2])] {
        let mut writer = store.create_segment().unwrap();
        for series in present {
            writer
                .add_series(&keys[series], points(&[(time, 1.0)]))
                .unwrap();
        }
        let segment = Arc::new(writer.finish().unwrap());
        is_shared(&segment, &present);
        store.commit(&[segment], 0).unwrap();
    }
    drop(store);

    let share = |found: SeriesKey| {
        let mut keys = keys.iter();
        Arc::clone(keys.find(|key| ***key == found).unwrap())
    };
    let mut store = SegmentStore::open_sharing(directory.path(), nova_types::Keep(share)).unwrap();
    let segments = store.segments().to_vec();
    is_shared(&segments[0], &[0, 1]);
    is_shared(&segments[1], &[1, 2]);
    is_shared(&merge(&mut store, &segments).unwrap(), &[0, 1, 2]);
}

#[test]
fn series_can_end_where_a_step_does() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let full: Vec<_> = (0..)
        .take(MAX_BLOCK_POINTS)
        .map(|time| (time, 1.0))
        .collect();
    let series = [one("a", &full), one("b", &full), one("c", &[(1, 1.0)])].concat();
    let segment = commit(&mut store, &series);
    assert_holds(&merge(&mut store, &[segment]).unwrap(), &series);
}

/// Files of version 2 can have names that nothing writes yet. Merging must not change or refuse them.
#[test]
fn names_that_are_not_accepted_yet_survive_a_merge() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let value = "x".repeat(MAX_STORED_SERIES_BYTES - "m".len() - "n".len() - STORED_LABEL_BYTES);
    let names: Vec<_> = (0..MAX_STORED_LABELS).map(|n| format!("{n:04}")).collect();
    let many: Vec<_> = names.iter().map(|name| (name.as_str(), "v")).collect();
    let keys = [
        stored_key("m", &many),
        stored_key("m", &[("n", &value)]),
        stored_key("m", &[("path", "two\nlines"), ("service.name", "\0")]),
    ];
    let series = |values: &[(i64, f64)]| -> Vec<Series> {
        let keys = keys.iter().cloned();
        keys.map(|key| (key, vec![points(values)])).collect()
    };
    let inputs = [(1, 1.0), (2, 2.0)].map(|point| commit_version(&mut store, 2, &series(&[point])));
    let merged = Arc::new(merge(&mut store, &inputs).unwrap());
    store.replace(&inputs, &merged).unwrap();

    let expected = series(&[(1, 1.0), (2, 2.0)]);
    let contents = fs::read(merged.path()).unwrap();
    assert_eq!(contents, layout::segment(2, &expected, &SMALLEST));
    drop((store, inputs, merged));
    let store = SegmentStore::open(directory.path()).unwrap();
    assert_holds(&store.segments()[0], &expected);
}

#[test]
fn damage_ends_a_merge_instead_of_spreading() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let segments = [1.0, 2.0].map(|value| commit(&mut store, &one("cpu", &[(7, value)])));
    let path = segments[0].path();
    let mut bytes = fs::read(path).unwrap();
    let first = layout::blocks_range(&bytes).start;
    bytes[first] ^= 1;
    fs::write(path, bytes).unwrap();

    let error = merge(&mut store, &segments).unwrap_err();
    assert!(matches!(&error, StorageError::DamagedBlock(damage) if damage.path == path));
    // Nothing is left of the merged segment, and the inputs are still there, with the copies of their indexes.
    assert_eq!(names(directory.path()).len(), 5);
}

#[test]
fn segments_can_be_removed_without_a_replacement() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let segments = [1.0, 2.0, 3.0].map(|value| commit(&mut store, &one("cpu", &[(7, value)])));
    let mut merge = store.start_merge(&segments[..2]).unwrap();
    assert!(!merge.step(|_| 8).unwrap());
    assert_eq!(merge.expired(), 2);
    assert!(merge.finish().unwrap().is_none());

    store.remove(&segments[..2]).unwrap();
    let left = segments[2].path().to_owned();
    drop((store, segments));
    let mut store = SegmentStore::open(directory.path()).unwrap();
    assert!(store.orphans().is_empty());
    let segments = store.segments().to_vec();
    assert_eq!(segments.len(), 1);
    assert_eq!(segments[0].path(), left);

    store.remove(&segments).unwrap();
    drop((store, segments));
    let store = SegmentStore::open(directory.path()).unwrap();
    assert!(store.segments().is_empty());
    assert_eq!(names(directory.path()), ["MANIFEST"]);
}

#[test]
fn segments_that_do_not_follow_each_other_are_removed_in_one_step() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let segments = [1.0, 2.0, 3.0].map(|value| commit(&mut store, &one("cpu", &[(7, value)])));
    let [a, b, c] = segments;
    for removed in [
        vec![a.clone(), a.clone()],
        vec![a.clone(), {
            let other = tempdir().unwrap();
            commit(
                &mut SegmentStore::open(other.path()).unwrap(),
                &one("cpu", &[(7, 1.0)]),
            )
        }],
    ] {
        assert!(matches!(
            store.remove(&removed),
            Err(StorageError::InvalidInput(_))
        ));
    }
    assert_eq!(store.segments().len(), 3);
    let generation = store.generation();
    store.remove(&[c, a.clone()]).unwrap();
    assert_eq!(store.generation(), generation + 1);
    assert_eq!(store.segments().len(), 1);
    assert_eq!(store.segments()[0].path(), b.path());
    assert!(store.remove(&[a]).is_err());
}

/// After a failed attempt, the manifest on disk could be the one that lists the merged segment.
#[test]
fn giving_up_writes_the_manifest_again_if_it_is_uncertain() {
    let directory = tempdir().unwrap();
    let manifest = || fs::read(directory.path().join("MANIFEST")).unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let segments = [1.0, 2.0].map(|value| commit(&mut store, &one("cpu", &[(7, value)])));
    let merged = Arc::new(merge(&mut store, &segments).unwrap());
    let before = manifest();
    // The first copy is the new one then, and the second fails.
    let blocker = directory.path().join("MANIFEST.2.tmp");
    fs::create_dir(&blocker).unwrap();
    assert!(store.replace(&segments, &merged).is_err());
    assert!(store.abandon(Some(&merged)).is_err());
    fs::remove_dir(&blocker).unwrap();
    assert!(merged.path().exists());

    assert!(store.abandon(Some(&segments[0])).is_err());
    store.abandon(Some(&merged)).unwrap();
    assert_ne!(manifest(), before);
    assert_eq!(store.segments().len(), 2);
    let path = merged.path().to_owned();
    drop(merged);
    assert!(!path.exists());

    // Nothing is uncertain now.
    let before = manifest();
    store.abandon(None).unwrap();
    assert_eq!(manifest(), before);
}

/// Nothing new can be in place if no copy of the manifest could be written, so the merged segment just goes.
#[test]
fn giving_up_writes_nothing_if_no_copy_of_the_manifest_was_replaced() {
    let directory = tempdir().unwrap();
    let manifest = || fs::read(directory.path().join("MANIFEST")).unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let segments = [1.0, 2.0].map(|value| commit(&mut store, &one("cpu", &[(7, value)])));
    let merged = Arc::new(merge(&mut store, &segments).unwrap());
    let (before, generation) = (manifest(), store.generation());
    let blocker = directory.path().join("MANIFEST.tmp");
    fs::create_dir(&blocker).unwrap();
    assert!(store.replace(&segments, &merged).is_err());
    // As if the disk were still full.
    store.abandon(Some(&merged)).unwrap();
    assert_eq!(manifest(), before);
    assert_eq!(store.generation(), generation);
    let path = merged.path().to_owned();
    drop(merged);
    assert!(!path.exists());
    fs::remove_dir(&blocker).unwrap();
    drop((store, segments));
    assert_eq!(
        SegmentStore::open(directory.path())
            .unwrap()
            .segments()
            .len(),
        2
    );
}

/// A rename that fails may still have happened, as far as anyone can tell.
#[test]
fn a_manifest_whose_rename_failed_is_uncertain() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("MANIFEST");
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let segments = [1.0, 2.0].map(|value| commit(&mut store, &one("cpu", &[(7, value)])));
    let merged = Arc::new(merge(&mut store, &segments).unwrap());
    let kept = fs::read(&path).unwrap();
    // Nothing can be renamed to a directory that isn't empty.
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    fs::write(path.join("in the way"), []).unwrap();
    assert!(store.replace(&segments, &merged).is_err());
    assert!(store.abandon(Some(&merged)).is_err());
    assert!(merged.path().exists());
    fs::remove_dir_all(&path).unwrap();
    fs::write(&path, kept).unwrap();
    let generation = store.generation();
    store.abandon(Some(&merged)).unwrap();
    assert_eq!(store.generation(), generation + 1);
    drop((store, segments, merged));
    assert_eq!(
        SegmentStore::open(directory.path())
            .unwrap()
            .segments()
            .len(),
        2
    );
}

/// A later failure that replaced nothing doesn't make up for one that may have.
#[test]
fn a_manifest_stays_uncertain_after_a_failure_that_replaced_nothing() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let segments = [1.0, 2.0].map(|value| commit(&mut store, &one("cpu", &[(7, value)])));
    let merged = Arc::new(merge(&mut store, &segments).unwrap());
    let second = directory.path().join("MANIFEST.2.tmp");
    fs::create_dir(&second).unwrap();
    assert!(store.replace(&segments, &merged).is_err());
    fs::remove_dir(&second).unwrap();
    let first = directory.path().join("MANIFEST.tmp");
    fs::create_dir(&first).unwrap();
    assert!(store.abandon(None).is_err());
    fs::remove_dir(&first).unwrap();
    // Still uncertain, so this writes the manifest.
    let generation = store.generation();
    store.abandon(None).unwrap();
    assert_eq!(store.generation(), generation + 1);
    // And now it isn't.
    store.abandon(None).unwrap();
    assert_eq!(store.generation(), generation + 1);
}

#[test]
fn damage_to_points_that_are_left_out_does_not_matter() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    // Two blocks, the first of which is damaged.
    let end = i64::try_from(MAX_BLOCK_POINTS).unwrap();
    let values: Vec<_> = (0..end + 2).map(|time| (time, 1.0)).collect();
    let segment = commit(&mut store, &one("cpu", &values));
    let mut bytes = fs::read(segment.path()).unwrap();
    let first = layout::blocks_range(&bytes).start;
    bytes[first] ^= 1;
    fs::write(segment.path(), bytes).unwrap();

    let mut merge = store.start_merge(&[Arc::clone(&segment)]).unwrap();
    assert!(merge.step(|_| end - 1).is_err());
    drop(merge);
    let mut merge = store.start_merge(&[segment]).unwrap();
    while merge.step(|_| end + 1).unwrap() {}
    assert_eq!(merge.expired(), end.unsigned_abs() + 1);
    let cleaned = merge.finish().unwrap().unwrap();
    assert_holds(&cleaned, &one("cpu", &[(end + 1, 1.0)]));
}

#[test]
fn deleted_points_are_left_out_before_segments_are_combined() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let older = commit(&mut store, &one("cpu", &[(1, 1.0), (2, 1.0), (3, 1.0)]));
    let newer = commit(&mut store, &one("cpu", &[(2, 2.0), (3, 2.0)]));
    let keep = |from, deleted: [Vec<_>; 2]| Keep {
        from,
        deleted: deleted.to_vec(),
    };
    for (keep, expected, counts) in [
        // A deleted value doesn't hide the older one, for example if that was restored from a copy.
        (
            keep(i64::MIN, [vec![], vec![2..=2]]),
            vec![(1, 1.0), (2, 1.0), (3, 2.0)],
            (0, 1),
        ),
        (
            keep(i64::MIN, [vec![i64::MIN..=2], vec![]]),
            vec![(2, 2.0), (3, 2.0)],
            (0, 2),
        ),
        (
            keep(i64::MIN, [vec![1..=1, 3..=9], vec![2..=3]]),
            vec![(2, 1.0)],
            (0, 4),
        ),
        // Expired points are counted as such, whether or not they were deleted.
        (keep(3, [vec![2..=3], vec![2..=2]]), vec![(3, 2.0)], (3, 1)),
        (
            keep(i64::MIN, [vec![1..=3], vec![i64::MIN..=i64::MAX]]),
            vec![],
            (0, 5),
        ),
    ] {
        let inputs = [Arc::clone(&older), Arc::clone(&newer)];
        let mut merge = store.start_merge(&inputs).unwrap();
        while merge.step(|_| keep.clone()).unwrap() {}
        assert_eq!((merge.expired(), merge.deleted()), counts, "{keep:?}");
        let merged = merge.finish().unwrap();
        assert_eq!(merged.is_none(), expected.is_empty());
        if let Some(merged) = merged {
            assert_holds(&merged, &one("cpu", &expected));
        }
    }
}

#[test]
fn damage_to_deleted_blocks_does_not_matter() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let end = i64::try_from(MAX_BLOCK_POINTS).unwrap();
    let values: Vec<_> = (0..end + 2).map(|time| (time, 1.0)).collect();
    let segment = commit(&mut store, &one("cpu", &values));
    let mut bytes = fs::read(segment.path()).unwrap();
    let blocks = layout::blocks_range(&bytes);
    bytes[blocks.start] ^= 1;
    fs::write(segment.path(), bytes).unwrap();

    let keep = |deleted| Keep {
        from: i64::MIN,
        deleted: vec![vec![deleted]],
    };
    let mut merge = store.start_merge(&[Arc::clone(&segment)]).unwrap();
    assert!(merge.step(|_| keep(1..=end)).is_err());
    drop(merge);
    let mut merge = store.start_merge(&[segment]).unwrap();
    while merge.step(|_| keep(0..=end)).unwrap() {}
    assert_eq!(merge.deleted(), end.unsigned_abs() + 1);
    let cleaned = merge.finish().unwrap().unwrap();
    assert_holds(&cleaned, &one("cpu", &[(end + 1, 1.0)]));
}

#[test]
fn a_merge_can_only_be_finished_when_it_is_complete() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let segments = [1.0, 2.0].map(|value| commit(&mut store, &one("cpu", &[(7, value)])));
    let mut merge = store.start_merge(&segments).unwrap();
    assert!(merge.step(|_| i64::MIN).unwrap());
    assert!(matches!(merge.finish(), Err(StorageError::InvalidInput(_))));
    assert_eq!(names(directory.path()).len(), 5);
}

/// Deleted ranges that don't overlap, in order. Often there are none.
fn any_ranges() -> impl Strategy<Value = Vec<RangeInclusive<i64>>> {
    let lengths = prop_oneof![3 => 0_i64..8, 1 => 0_i64..9_000];
    let ranges = prop::collection::vec((0_i64..60, lengths), 0..4);
    prop_oneof![1 => Just(Vec::new()), 1 => ranges.prop_map(|ranges| {
        let mut start = -60;
        let place = |(gap, length)| {
            start += gap;
            let range = start..=start + length;
            start += length + 1;
            range
        };
        ranges.into_iter().map(place).collect()
    })]
}

/// Points of a few series, some of which need several blocks.
fn any_segment() -> impl Strategy<Value = Vec<(usize, i64, usize, i64, u64)>> {
    let length = prop_oneof![
        6 => 1_usize..40,
        1 => MAX_BLOCK_POINTS - 2..2 * MAX_BLOCK_POINTS + 2,
    ];
    // The values count up from this one, so that one of them can be a marker.
    let value =
        prop_oneof![3 => any::<u64>(), 1 => STALE_MARKER.to_bits() - 20..=STALE_MARKER.to_bits()];
    let run = (0_usize..4, -50_i64..50, length, 1_i64..4, value);
    prop::collection::vec(run, 1..5)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(60))]

    /// Merging gives what writing every input in turn to an ordered map would, whatever their versions, without
    /// the points that are too old, and those that were deleted from that input.
    #[test]
    fn agrees_with_an_ordered_map(
        inputs in prop::collection::vec((prop::sample::select(&VERSIONS[..]), any_segment()), 1..6),
        // Most blocks are cut in two by some of these, and others are left out or kept as a whole.
        keep_from in prop::array::uniform4(prop_oneof![
            2 => Just(i64::MIN),
            3 => -60_i64..100,
            1 => 0_i64..20_000,
            1 => Just(i64::MAX),
        ]),
        deleted in prop::collection::vec(prop::array::uniform4(any_ranges()), 6),
    ) {
        let keys = [key("a", &[]), key("a", &[("host", "1")]), key("b", &[]), key("c", &[])];
        let directory = tempdir().unwrap();
        let mut store = SegmentStore::open(directory.path()).unwrap();
        let keep_from: BTreeMap<_, _> = keys.iter().cloned().zip(keep_from).collect();
        let (mut expired, mut expected) = (0, BTreeMap::<SeriesKey, BTreeMap<i64, u64>>::new());
        let is_deleted = |input: usize, key: &SeriesKey, time: i64| {
            let index = keys.iter().position(|other| other == key).unwrap();
            deleted[input][index].iter().any(|range| range.contains(&time))
        };
        let (mut left_out, mut only_expired) = (0, 0);
        let mut segments = Vec::new();
        for (input, (version, runs)) in inputs.into_iter().enumerate() {
            let mut series: BTreeMap<SeriesKey, BTreeMap<i64, u64>> = BTreeMap::new();
            for (index, start, length, step, value) in runs {
                let timestamps = (0..length).map(|point| start + step * i64::try_from(point).unwrap());
                // The bits of a value include NaNs with a payload, which have to survive.
                let values = timestamps.zip((0..).map(|point: u64| value.wrapping_add(point)));
                series.entry(keys[index].clone()).or_default().extend(values);
            }
            for (key, points) in &series {
                expired += points.range(..keep_from[key]).count() as u64;
                let too_old = points.range(..keep_from[key]);
                only_expired += too_old.filter(|(time, _)| !is_deleted(input, key, **time)).count() as u64;
                let kept = points.range(keep_from[key]..);
                left_out += kept.clone().filter(|(time, _)| is_deleted(input, key, **time)).count() as u64;
                let kept = kept.filter(|(time, _)| !is_deleted(input, key, **time));
                expected.entry(key.clone()).or_default().extend(kept);
            }
            let series: Vec<_> = series
                .into_iter()
                .map(|(key, points)| {
                    let points = points.into_iter();
                    let points = points.map(|(time, bits)| Point::new(time, f64::from_bits(bits)));
                    (key, vec![points.collect()])
                })
                .collect();
            segments.push(commit_version(&mut store, version, &series));
        }

        expected.retain(|_, points| !points.is_empty());

        let mut merge = store.start_merge(&segments).unwrap();
        let keep = |key: &SeriesKey| {
            let index = keys.iter().position(|other| other == key).unwrap();
            Keep {
                from: keep_from[key],
                deleted: deleted.iter().map(|ranges| ranges[index].clone()).collect(),
            }
        };
        while merge.step(keep).unwrap() {}
        // A point that had expired and was deleted counts as either.
        prop_assert_eq!(merge.expired() + merge.deleted(), expired + left_out);
        prop_assert!((only_expired..=expired).contains(&merge.expired()));
        let Some(merged) = merge.finish().unwrap() else {
            prop_assert!(expected.is_empty());
            return Ok(());
        };
        let found: Vec<_> = merged
            .series()
            .map(|series| {
                let mut blocks = series.blocks(i64::MIN, i64::MAX);
                assert!(blocks.all(|block| {
                    let stats = block.stats();
                    let points = block.read().unwrap();
                    let is_marker = |point: &&Point| point.value.to_bits() == STALE_MARKER.to_bits();
                    let markers = points.iter().filter(is_marker).count();
                    stats.sum.is_some() && stats.markers.map(|markers| markers as usize) == Some(markers)
                }));
                let points = series.read_range(i64::MIN, i64::MAX).unwrap();
                (series.key().clone(), bits(&points))
            })
            .collect();
        let expected: Vec<_> = expected
            .into_iter()
            .map(|(key, points)| (key, points.into_iter().collect::<Vec<_>>()))
            .collect();
        prop_assert_eq!(found, expected);
        let report = verify_segment(merged.path()).unwrap();
        prop_assert!(report.damage.is_empty());
        prop_assert_eq!(report.points, merged.points());
    }
}

/// The capacity guide gives the memory that the index of a segment on disk takes for each series in it:
/// `docs/guides/capacity.md`, the table under "Memory". This is its number, for series with fewer points in the segment
/// than a block holds, as most have.
const GUIDE_SEGMENT_INDEX_BYTES: usize = 110;
/// And what each further block of [`MAX_BLOCK_POINTS`] adds.
const GUIDE_BLOCK_INDEX_BYTES: usize = 80;

#[test]
fn the_capacity_guide_gives_the_memory_of_a_segment_index() {
    const SERIES: usize = 1_000;
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let names: Vec<_> = (0..SERIES)
        .map(|series| format!("cpu{series:04}"))
        .collect();
    let segment = |start: i64| -> Vec<Series> {
        let values: Vec<_> = (start..start + 4).map(|time| (time, 1.0)).collect();
        names
            .iter()
            .map(|name| (key(name, &[]), vec![points(&values)]))
            .collect()
    };
    let segments = [
        commit(&mut store, &segment(0)),
        commit(&mut store, &segment(100)),
    ];
    let merged = merge(&mut store, &segments).unwrap();
    for each in [
        segments[0].index_bytes(),
        segments[1].index_bytes(),
        merged.index_bytes(),
    ]
    .map(|bytes| bytes / SERIES)
    {
        assert!(
            each.abs_diff(GUIDE_SEGMENT_INDEX_BYTES) * 20 <= GUIDE_SEGMENT_INDEX_BYTES,
            "the index of a segment takes {each} bytes for each series, and the guide says {GUIDE_SEGMENT_INDEX_BYTES}"
        );
    }

    let long: Vec<_> = (0..=i64::try_from(MAX_BLOCK_POINTS).unwrap())
        .map(|time| (time, 1.0))
        .collect();
    let few: Vec<_> = names[..10]
        .iter()
        .map(|name| (key(name, &[]), vec![points(&long)]))
        .collect();
    let two_blocks = commit(&mut store, &few).index_bytes() / 10;
    let block = two_blocks - segments[0].index_bytes() / SERIES;
    assert!(
        block.abs_diff(GUIDE_BLOCK_INDEX_BYTES) * 20 <= GUIDE_BLOCK_INDEX_BYTES,
        "a further block takes {block} bytes in the index, and the guide says {GUIDE_BLOCK_INDEX_BYTES}"
    );
}
