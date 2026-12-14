//! Tests of listing, checking, and repairing the live segments of a store.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use nova_compression::CodecError;
use nova_storage::{
    BlockFault, CheckedSegment, RepairedSegment, SegmentStore, StorageError, check_segments,
    live_segments, repair_segments,
};
use nova_types::{Point, SeriesKey};
use proptest::{prelude::*, sample::Index};
use tempfile::{TempDir, tempdir};

use crate::layout::{
    self, Columns, HEADER_BYTES, PLAIN, SMALLEST, Series, bits, key, names, points, sample,
};

/// Every visible point of every series, by its timestamp.
type State = BTreeMap<SeriesKey, BTreeMap<i64, u64>>;

fn path(directory: &Path, number: usize) -> PathBuf {
    directory.join(format!("{number:020}.seg"))
}

/// Creates a store whose live segments have these contents, numbered from 1 on.
fn store(segments: &[Vec<u8>]) -> TempDir {
    let directory = tempdir().unwrap();
    for (number, contents) in (1..).zip(segments) {
        fs::write(path(directory.path(), number), contents).unwrap();
    }
    let numbers: Vec<_> = (1..).take(segments.len()).collect();
    let manifest = layout::manifest(5, 3, &numbers);
    fs::write(directory.path().join("MANIFEST"), manifest).unwrap();
    directory
}

fn files(directory: &Path) -> Vec<(String, Vec<u8>)> {
    let read = |name: String| (name.clone(), fs::read(directory.join(name)).unwrap());
    names(directory).into_iter().map(read).collect()
}

/// Checks a store whose points never expire.
fn check(directory: &Path) -> Vec<CheckedSegment> {
    check_segments(directory, |_| i64::MIN).unwrap()
}

fn repair(
    directory: &Path,
    checked: Vec<CheckedSegment>,
) -> Result<Vec<RepairedSegment>, StorageError> {
    let mut repaired = Vec::new();
    repair_segments(directory, checked, |segment| repaired.push(segment))?;
    Ok(repaired)
}

/// What these segments hold together, where later ones win.
fn merged<'a>(segments: impl IntoIterator<Item = &'a Vec<Series>>) -> State {
    let mut state = State::new();
    for (key, blocks) in segments.into_iter().flatten() {
        let points = blocks.iter().flat_map(|points| bits(points));
        state.entry(key.clone()).or_default().extend(points);
    }
    state.retain(|_, points| !points.is_empty());
    state
}

/// What an open store holds. Every segment has to be intact.
fn visible(store: &SegmentStore) -> State {
    let read = |segment: &nova_storage::Segment| -> Vec<Series> {
        let series = segment.series();
        let all = |series: nova_storage::SegmentSeries| series.read_range(i64::MIN, i64::MAX);
        series
            .map(|series| (series.key().clone(), vec![all(series).unwrap()]))
            .collect()
    };
    let segments: Vec<_> = store.segments().iter().map(|found| read(found)).collect();
    merged(&segments)
}

/// Leaves out one block, and the series if it has no other.
fn without(series: &[Series], lost: (&SeriesKey, usize)) -> Vec<Series> {
    let mut series = series.to_vec();
    for (key, blocks) in &mut series {
        if &*key == lost.0 {
            blocks.remove(lost.1);
        }
    }
    series.retain(|(_, blocks)| !blocks.is_empty());
    series
}

#[test]
fn live_segments_are_listed_in_order_without_creating_anything() {
    let directory = tempdir().unwrap();
    let missing = directory.path().join("segments");
    assert!(live_segments(&missing).unwrap().is_empty());
    assert!(check(&missing).is_empty());
    assert!(repair(&missing, Vec::new()).unwrap().is_empty());
    assert!(!missing.exists());
    assert!(live_segments(directory.path()).unwrap().is_empty());
    assert!(names(directory.path()).is_empty());

    let contents = layout::segment(&sample(), &SMALLEST);
    for number in 1..4 {
        fs::write(path(directory.path(), number), &contents).unwrap();
    }
    let error = live_segments(directory.path()).unwrap_err();
    assert!(matches!(error, StorageError::MissingManifest(_)), "{error}");

    let manifest = directory.path().join("MANIFEST");
    fs::write(&manifest, layout::manifest(0, 0, &[3, 1, 9])).unwrap();
    fs::write(path(directory.path(), 1), &contents[1..]).unwrap();
    let before = files(directory.path());
    let live = live_segments(directory.path()).unwrap();
    let paths: Vec<_> = live.iter().map(|live| live.path.clone()).collect();
    assert_eq!(
        paths,
        [3, 1, 9].map(|number| path(directory.path(), number))
    );
    assert_eq!(live[0].segment.as_ref().unwrap().points(), 8);
    let error = |position: usize| live[position].segment.as_ref().unwrap_err().code();
    assert_eq!((error(1), error(2)), ("CORRUPT", "MISSING_SEGMENT"));
    let checked = check(directory.path());
    assert_eq!(checked[0].result.as_ref().unwrap().points, 8);
    assert!(checked[1].result.is_err() && checked[2].result.is_err());
    assert_eq!(files(directory.path()), before);

    fs::write(&manifest, b"damaged").unwrap();
    assert!(live_segments(directory.path()).is_err());
}

/// The middle of three segments is damaged at each byte in turn. Either everything else is saved, or the
/// repair is refused and nothing changes.
#[test]
fn damage_to_any_byte_is_repaired_or_refused() {
    let (short, long) = (key("cpu.usage", &[]), key("other", &[]));
    let older = vec![
        (
            short.clone(),
            vec![points(&[(500, 1.0), (2000, 2.0), (4500, 3.0)])],
        ),
        (long.clone(), vec![points(&[(1, 1.0)])]),
    ];
    let newer = vec![(short, vec![points(&[(4500, 4.0), (9000, 5.0)])])];
    let encode = |series: &Vec<Series>| layout::segment(series, &SMALLEST);
    let intact = encode(&sample());
    let blocks = HEADER_BYTES..layout::index_range(&intact).start;

    for position in 0..intact.len() {
        for mask in [0x01, 0xFF] {
            let mut damaged = intact.clone();
            damaged[position] ^= mask;
            let directory = store(&[encode(&older), damaged.clone(), encode(&newer)]);
            let directory = directory.path();
            let before = files(directory);

            let checked = check(directory);
            assert_eq!(files(directory), before);
            if !blocks.contains(&position) {
                let error = checked[1].result.as_ref().unwrap_err();
                assert_eq!(error.code(), "CORRUPT", "byte {position}");
                assert!(repair(directory, checked).is_err());
                assert_eq!(files(directory), before, "byte {position}");
                continue;
            }

            let found = checked[1].result.as_ref().unwrap();
            let [lost] = &found.lost[..] else {
                panic!("byte {position}: {found:?}");
            };
            assert!(lost.damage.bytes.contains(&(position as u64)));
            assert_eq!(found.blocks, 4);
            assert_eq!(found.points + u64::from(lost.stats.count), 8);
            let expected = merged([
                &older,
                &without(&sample(), (&lost.damage.series, lost.damage.block)),
                &newer,
            ]);

            let [repaired] = &repair(directory, checked).unwrap()[..] else {
                panic!("byte {position}: expected one repair");
            };
            assert_eq!(repaired.path, path(directory, 2));
            assert_eq!(fs::read(&repaired.backup).unwrap(), damaged);
            let store = SegmentStore::open(directory).unwrap();
            assert_eq!(visible(&store), expected, "byte {position}");
            assert_eq!((store.generation(), store.first_log()), (6, 3));
            assert!(store.orphans().is_empty());
            // The new segment takes the place of the old one, whatever its number is.
            let live: Vec<_> = store.segments().iter().map(|live| live.path()).collect();
            let replacement = repaired.replacement.as_deref().unwrap();
            assert_eq!(
                live,
                [&path(directory, 1), replacement, &path(directory, 3)]
            );

            let again = check(directory);
            let is_intact = |found: &CheckedSegment| found.result.as_ref().unwrap().lost.is_empty();
            assert!(again.iter().all(is_intact));
            assert!(repair(directory, again).unwrap().is_empty());
        }
    }
}

#[test]
fn a_shortened_segment_is_refused() {
    let intact = layout::segment(&sample(), &SMALLEST);
    for len in 0..intact.len() {
        let directory = store(&[intact[..len].to_vec()]);
        let before = files(directory.path());
        assert!(repair(directory.path(), check(directory.path())).is_err());
        assert_eq!(files(directory.path()), before);
    }
}

/// Damage found later has to stop a repair, since the block was not reported as lost.
#[test]
fn only_reported_blocks_are_left_out() {
    let mut contents = layout::segment(&sample(), &SMALLEST);
    contents[HEADER_BYTES] ^= 1;
    let directory = store(&[contents.clone()]);
    let checked = check(directory.path());
    let last_block_byte = layout::index_range(&contents).start - 1;
    contents[last_block_byte] ^= 1;
    fs::write(path(directory.path(), 1), &contents).unwrap();
    let before = files(directory.path());

    let error = repair(directory.path(), checked).unwrap_err();
    assert!(matches!(error, StorageError::DamagedBlock(_)), "{error}");
    assert_eq!(files(directory.path()), before);
}

#[test]
fn blocks_from_a_newer_version_are_never_dropped() {
    let newer = Columns {
        timestamps: |timestamps| [&[200], &(PLAIN.timestamps)(timestamps)[..]].concat(),
        values: PLAIN.values,
    };
    let mut contents = layout::segment(&sample(), &newer);
    let directory = store(&[contents.clone()]);
    let is_refused = |checked: &CheckedSegment| {
        let error = checked.result.as_ref().unwrap_err();
        let StorageError::DamagedBlock(damage) = error else {
            return false;
        };
        damage.fault == BlockFault::Column(CodecError::UnknownCodec)
    };
    assert!(is_refused(&check(directory.path())[0]));

    // The same if another block is damaged.
    contents[HEADER_BYTES] ^= 1;
    fs::write(path(directory.path(), 1), &contents).unwrap();
    let checked = check(directory.path());
    assert!(is_refused(&checked[0]));
    assert!(repair(directory.path(), checked).is_err());
    assert_eq!(names(directory.path()).len(), 2);
}

#[test]
fn an_interrupted_repair_can_be_repeated() {
    let mut contents = layout::segment(&sample(), &SMALLEST);
    contents[HEADER_BYTES] ^= 1;
    let directory = store(&[contents.clone(), contents.clone()]);
    let directory = directory.path();
    // A directory in the place of the temporary manifest makes writing it fail, which is the last step.
    let blocker = directory.join("MANIFEST.tmp");
    fs::create_dir(&blocker).unwrap();
    assert!(repair(directory, check(directory)).is_err());
    fs::remove_dir(&blocker).unwrap();

    // The next start removes the new segment, but neither the original nor its second name.
    let mut store = SegmentStore::open(directory).unwrap();
    assert_eq!(store.orphans().len(), 1);
    store.remove_orphans().unwrap();
    drop(store);
    for number in [1, 2] {
        assert_eq!(fs::read(path(directory, number)).unwrap(), contents);
    }

    let repaired = repair(directory, check(directory)).unwrap();
    let backups: Vec<_> = repaired.iter().map(|repaired| &repaired.backup).collect();
    let name = |number, backup| {
        let mut name = path(directory, number).into_os_string();
        name.push(format!(".damaged-{backup}"));
        PathBuf::from(name)
    };
    assert_eq!(backups, [&name(1, 2), &name(2, 1)]);
    for backup in [name(1, 1), name(1, 2), name(2, 1)] {
        assert_eq!(fs::read(backup).unwrap(), contents);
    }
    assert!(SegmentStore::open(directory).unwrap().orphans().is_empty());
}

#[test]
fn what_was_repaired_before_an_error_is_reported() {
    let mut contents = layout::segment(&sample(), &SMALLEST);
    contents[HEADER_BYTES] ^= 1;
    let directory = store(&[contents.clone(), contents]);
    let directory = directory.path();
    let mut repaired = Vec::new();
    let result = repair_segments(directory, check(directory), |segment| {
        fs::create_dir(directory.join("MANIFEST.tmp")).unwrap();
        repaired.push(segment.path);
    });
    assert!(result.is_err());
    assert_eq!(repaired, [path(directory, 1)]);
    let lost: Vec<_> = check(directory)
        .into_iter()
        .map(|checked| checked.result.unwrap().lost.len())
        .collect();
    assert_eq!(lost, [0, 1]);
}

#[test]
fn a_segment_without_intact_blocks_is_removed() {
    let cpu = |value| vec![(key("cpu", &[]), vec![points(&[(7, value)])])];
    let mut contents = layout::segment(&cpu(2.0), &SMALLEST);
    contents[HEADER_BYTES] ^= 1;
    let directory = store(&[layout::segment(&cpu(1.0), &SMALLEST), contents]);
    let repaired = repair(directory.path(), check(directory.path())).unwrap();
    assert!(repaired[0].replacement.is_none() && repaired[0].backup.exists());
    let store = SegmentStore::open(directory.path()).unwrap();
    assert_eq!(store.segments().len(), 1);
    assert!(store.orphans().is_empty());
    assert_eq!(visible(&store), merged([&cpu(1.0)]));
}

#[test]
fn only_points_that_have_not_expired_are_lost() {
    let cpu = key("cpu", &[]);
    let series = |values: &[(i64, f64)]| vec![(cpu.clone(), vec![points(values)])];
    let older = layout::segment(&series(&[(10, 1.0), (20, 2.0), (30, 3.0)]), &SMALLEST);
    let mut damaged = layout::segment(&series(&[(10, 4.0), (40, 5.0)]), &SMALLEST);
    damaged[HEADER_BYTES] ^= 1;
    let directory = store(&[older, damaged]);

    for (keep_from, span, earlier) in [
        (i64::MIN, Some((10, 40)), 3),
        (20, Some((20, 40)), 2),
        (40, Some((40, 40)), 0),
        (41, None, 0),
    ] {
        let limit = |key: &SeriesKey| if *key == cpu { keep_from } else { 0 };
        let checked = check_segments(directory.path(), limit).unwrap();
        let lost = &checked[1].result.as_ref().unwrap().lost[0];
        assert_eq!(lost.span(), span);
        assert_eq!(lost.earlier.points, earlier);
    }
}

/// Blocks of a few series, given as the distance of each point from the one before.
fn any_segment() -> impl Strategy<Value = Vec<(usize, Vec<Vec<i64>>)>> {
    let block = prop::collection::vec(1_i64..6, 1..6);
    let series = (0_usize..3, prop::collection::vec(block, 1..4));
    prop::collection::vec(series, 1..4)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(200))]

    /// A repair leaves exactly the intact blocks, in the same order, and says which values that shows.
    #[test]
    fn agrees_with_a_model(
        input in prop::collection::vec(any_segment(), 1..6),
        damage in prop::collection::vec(any::<(Index, Index)>(), 1..5),
    ) {
        let keys = [key("a", &[]), key("a", &[("host", "1")]), key("b", &[])];
        let mut value = 0.0;
        let mut segments: Vec<Vec<Series>> = Vec::new();
        for series in input {
            let series: BTreeMap<_, _> = series.into_iter().collect();
            segments.push(series.into_iter().map(|(index, blocks)| {
                let mut time = 0;
                let mut point = |distance| {
                    time += distance;
                    value += 1.0;
                    Point::new(time, value)
                };
                let mut block = |distances: Vec<i64>| distances.into_iter().map(&mut point).collect();
                (keys[index].clone(), blocks.into_iter().map(&mut block).collect())
            }).collect());
        }
        let mut contents: Vec<_> = segments.iter().map(|series| layout::segment(series, &SMALLEST)).collect();
        for (segment, position) in damage {
            let contents = segment.get_mut(&mut contents);
            let blocks = HEADER_BYTES..layout::index_range(contents).start;
            contents[blocks.start + position.index(blocks.len())] ^= 1;
        }
        let directory = store(&contents);
        let checked = check(directory.path());

        // Take the lost blocks out of the model, last ones first so that positions stay right.
        let mut kept = segments.clone();
        for (segment, checked) in kept.iter_mut().zip(&checked) {
            for lost in checked.result.as_ref().unwrap().lost.iter().rev() {
                let (_, blocks) = segment.iter_mut().find(|(key, _)| *key == lost.damage.series).unwrap();
                let block = blocks.remove(lost.damage.block);
                prop_assert_eq!(block.len(), lost.stats.count as usize);
                prop_assert_eq!(lost.span(), Some((block[0].timestamp, block[block.len() - 1].timestamp)));
            }
        }
        for (position, checked) in checked.iter().enumerate() {
            for lost in &checked.result.as_ref().unwrap().lost {
                let newer = merged(&kept[position + 1..]).remove(&lost.damage.series).unwrap_or_default();
                let mut earlier = merged(&kept[..position]).remove(&lost.damage.series).unwrap_or_default();
                earlier.retain(|time, _| {
                    (lost.stats.start..=lost.stats.end).contains(time) && !newer.contains_key(time)
                });
                let earlier: Vec<_> = earlier.into_iter().collect();
                prop_assert_eq!(lost.earlier.points, earlier.len() as u64);
                prop_assert_eq!(lost.earlier.last, earlier.last().map(|(time, _)| *time));
                prop_assert_eq!(bits(&lost.earlier.first), &earlier[..earlier.len().min(10)]);
            }
        }

        repair(directory.path(), checked).unwrap();
        let store = SegmentStore::open(directory.path()).unwrap();
        prop_assert_eq!(visible(&store), merged(&kept));
    }
}
