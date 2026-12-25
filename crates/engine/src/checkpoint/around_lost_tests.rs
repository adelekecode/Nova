//! Tests that merging, expiry, and deletions go on around a segment that can't be read, and that nothing is wrong once it
//! can be read again.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use nova_storage::SegmentStore;
use nova_types::Point;
use proptest::{collection::vec, prelude::*, sample::select};
use tempfile::tempdir;

use crate::{
    Engine, SEGMENTS_DIRECTORY_NAME,
    retention::tests::{HOUR, START, Setup, key, let_it_run, read, wait_until, write},
};

const SERIES: [&str; 3] = ["a", "b", "c"];

/// What is left of a segment that can't be read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Known {
    /// The copy of its index.
    Index,
    /// Only when its points are.
    Times,
    Nothing,
}

/// The series and hours of the points of a segment. All of them have the position of the segment as their value.
type Points = BTreeSet<(usize, i64)>;

/// Half an hour later, so that no point is exactly at a limit.
const fn time(hour: i64) -> i64 {
    START + hour * HOUR + HOUR / 2
}

/// Adds segments to a closed database. Returns their files.
fn add_segments(directory: &Path, segments: &[Points]) -> Vec<PathBuf> {
    let mut store = SegmentStore::open(directory.join(SEGMENTS_DIRECTORY_NAME)).unwrap();
    let mut paths = Vec::new();
    for (position, points) in segments.iter().enumerate() {
        let mut writer = store.create_segment().unwrap();
        for (index, series) in SERIES.iter().enumerate() {
            let own: Vec<_> = points
                .range((index, i64::MIN)..=(index, i64::MAX))
                .map(|&(_, hour)| Point::new(time(hour), value(position)))
                .collect();
            if !own.is_empty() {
                writer.add_series(&Arc::new(key(series)), own).unwrap();
            }
        }
        let segment = Arc::new(writer.finish().unwrap());
        paths.push(segment.path().to_owned());
        let first_log = store.first_log();
        store.commit(&[segment], first_log).unwrap();
    }
    paths
}

fn value(position: usize) -> f64 {
    f64::from(u32::try_from(position).unwrap())
}

/// Takes away the file of a segment and what isn't known about it. Returns the file's contents.
fn lose(directory: &Path, path: &Path, known: Known) -> Vec<u8> {
    let contents = fs::read(path).unwrap();
    fs::remove_file(path).unwrap();
    if known != Known::Index {
        fs::remove_file(path.with_extension("index")).unwrap();
    }
    if known == Known::Nothing {
        fs::remove_file(directory.join("segments/TIMES")).unwrap();
    }
    contents
}

/// Returns the value and time of each point that a read shows, by series.
fn shown(engine: &Engine) -> BTreeMap<(usize, i64), f64> {
    let mut shown = BTreeMap::new();
    for (index, series) in SERIES.iter().enumerate() {
        for point in engine.range(&key(series), i64::MIN, i64::MAX).unwrap() {
            shown.insert((index, point.timestamp), point.value);
        }
    }
    shown
}

/// Returns the newest value of each point of some segments, except the deleted ones.
fn newest<'a>(
    segments: impl Iterator<Item = (usize, &'a Points)>,
    deletions: &[(usize, i64, i64)],
) -> BTreeMap<(usize, i64), f64> {
    let mut newest = BTreeMap::new();
    for (position, points) in segments {
        for &(series, hour) in points {
            let is_deleted = |&(deleted, first, last): &(usize, i64, i64)| {
                deleted == series && first <= hour && hour <= last
            };
            if !deletions.iter().any(is_deleted) {
                newest.insert((series, time(hour)), value(position));
            }
        }
    }
    newest
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// Segments that overlap in any way, of which one can't be read for a while. Meanwhile, those on both sides of it are
    /// merged and lose expired and deleted points. Then it comes back, and points don't expire anymore. No read may show
    /// an earlier value of a point than the newest one that was ever written, nor a deleted point, and none that hasn't
    /// expired may be missing.
    #[test]
    fn nothing_old_comes_back_with_a_segment(
        segments in vec(proptest::collection::btree_set((0..SERIES.len(), 0_i64..48), 1..12), 2..9),
        lost in any::<prop::sample::Index>(),
        known in select(vec![Known::Index, Known::Times, Known::Nothing]),
        deletions in vec((0..SERIES.len(), 0_i64..48, 0_i64..24), 0..3),
        now in 24_i64..80,
    ) {
        let lost = lost.index(segments.len());
        let deletions: Vec<_> = deletions
            .into_iter()
            .map(|(series, first, more)| (series, first, first + more))
            .collect();
        let setup = Setup::default();
        let directory = tempdir().unwrap();
        drop(setup.open(directory.path()));
        let paths = add_segments(directory.path(), &segments);
        let contents = lose(directory.path(), &paths[lost], known);

        let engine = setup.open(directory.path());
        for &(series, first, last) in &deletions {
            engine.delete_series(key(SERIES[series]), time(first), time(last)).unwrap();
        }
        setup.clock.advance(now * HOUR);
        write(&engine, "now", [START + now * HOUR]);
        let_it_run(&engine);
        let_it_run(&engine);
        let is_kept = |(_, timestamp): &(usize, i64)| *timestamp >= START + (now - 24) * HOUR;
        let others = segments.iter().enumerate().filter(|(position, _)| *position != lost);
        let mut expected = newest(others, &deletions);
        expected.retain(|point, _| is_kept(point));
        prop_assert_eq!(shown(&engine), expected);
        drop(engine);

        // It may be gone for good by now, since nobody could see its points anymore. Then this file does nothing.
        fs::write(&paths[lost], contents).unwrap();
        let engine = setup.open(directory.path());
        prop_assert_eq!(engine.status().unusable_segments, 0);
        let all = newest(segments.iter().enumerate(), &deletions);
        let mut expected = all.clone();
        expected.retain(|point, _| is_kept(point));
        prop_assert_eq!(shown(&engine), expected.clone());
        drop(engine);
        let forever = Setup { clock: setup.clock.clone(), retention: "forever", ..Setup::default() };
        let engine = forever.open(directory.path());
        let_it_run(&engine);
        let shown = shown(&engine);
        for (point, value) in &shown {
            prop_assert_eq!(all.get(point), Some(value), "{:?}", point);
        }
        for point in expected.keys() {
            prop_assert!(shown.contains_key(point), "{:?}", point);
        }
    }
}

/// Returns the hours at which segments still have points of a series, also expired ones, which reads don't show.
fn on_disk(engine: &Engine, series: &str) -> Vec<Vec<i64>> {
    let disk = engine.shared.read_memory().disk();
    let of = |segment: &Arc<super::DiskSegment>| {
        let series = segment.get(&key(series))?;
        let blocks = series.blocks(i64::MIN, i64::MAX);
        Some(
            blocks
                .map(|block| (block.stats().start - START) / HOUR)
                .collect(),
        )
    };
    disk.iter().filter_map(of).collect()
}

/// Everything expires at its time as if all segments could be read, except where it could be a newer value of a point in
/// the lost one. That goes with it.
#[test]
fn expired_points_only_stay_where_the_lost_segment_may_have_others() {
    for known in [Known::Index, Known::Times] {
        let setup = Setup::default();
        let directory = tempdir().unwrap();
        drop(setup.open(directory.path()));
        // The second one is lost. It has points of two days.
        let hours = |series, hours: &[i64]| hours.iter().map(|&hour| (series, hour)).collect();
        let segments: [Points; 5] = [
            hours(0, &[0, 9]),
            hours(0, &[5, 40]),
            hours(0, &[1, 2]),
            hours(0, &[4, 6]),
            hours(1, &[7, 8]),
        ];
        let paths = add_segments(directory.path(), &segments);
        lose(directory.path(), &paths[1], known);
        // Merges would join some of these.
        let engine = setup.open_with(directory.path(), |stage| match stage {
            super::Stage::MergeWritten => Err(std::io::Error::other("no merges")),
            _ => Ok(()),
        });
        setup.clock.advance(36 * HOUR);
        write(&engine, "now", [START + 36 * HOUR]);
        let left = usize::from(known == Known::Times);
        wait_until("what isn't in the way", || {
            let files = paths.iter().filter(|path| path.exists()).count();
            files == 1 + left
        });
        let_it_run(&engine);
        assert_eq!(on_disk(&engine, "a"), [[4]], "{known:?}");
        // Nobody knows that the lost one didn't have this series.
        assert_eq!(on_disk(&engine, "b").len(), left, "{known:?}");
        assert_eq!(engine.status().unusable_segments, 1);

        setup.clock.advance(36 * HOUR);
        write(&engine, "now", [START + 72 * HOUR]);
        wait_until("the lost segment to expire", || {
            engine.status().unusable_segments == 0
        });
        wait_until("the others", || paths.iter().all(|path| !path.exists()));
        assert!(!paths[1].with_extension("index").exists());
        assert_eq!(read(&engine, "a"), []);
        drop(engine);
        assert_eq!(setup.open(directory.path()).status().unusable_segments, 0);
    }
}

/// A deletion is kept as long as the lost segment may have some of its points, and others are carried out as usual.
#[test]
fn only_deletions_that_concern_a_lost_segment_are_kept() {
    for known in [Known::Index, Known::Times, Known::Nothing] {
        let setup = Setup {
            retention: "forever",
            ..Setup::default()
        };
        let directory = tempdir().unwrap();
        drop(setup.open(directory.path()));
        let hours = |hours: &[i64]| hours.iter().map(|&hour| (0, hour)).collect::<Points>();
        let segments = [hours(&[0, 1, 2]), hours(&[3, 4, 5]), hours(&[4, 6, 7])];
        let paths = add_segments(directory.path(), &segments);
        let contents = lose(directory.path(), &paths[1], known);
        let engine = setup.open(directory.path());
        for (first, last) in [(0, 1), (4, 4), (7, 9)] {
            engine
                .delete_series(key("a"), time(first), time(last))
                .unwrap();
        }
        // They have waited for as long as they may.
        setup.clock.advance(24 * HOUR);
        let kept = if known == Known::Nothing { 3 } else { 1 };
        wait_until("both segments to be written again", || {
            !paths[0].exists() && !paths[2].exists()
        });
        wait_until("the other deletions", || {
            engine.shared.deletions().len() <= kept
        });
        let_it_run(&engine);
        assert_eq!(engine.shared.deletions().len(), kept, "{known:?}");
        assert_eq!(read(&engine, "a"), [2, 6].map(time));

        fs::write(&paths[1], &contents).unwrap();
        wait_until("the segment to be read again", || {
            engine.status().unusable_segments == 0
        });
        assert_eq!(read(&engine, "a"), [2, 3, 5, 6].map(time));
        wait_until("the last deletion", || engine.shared.deletions().is_empty());
        assert_eq!(read(&engine, "a"), [2, 3, 5, 6].map(time));
    }
}
