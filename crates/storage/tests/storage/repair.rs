//! Tests of listing, checking, and repairing the live segments of a store.

use std::{
    collections::BTreeMap,
    fs,
    ops::RangeInclusive,
    path::{Path, PathBuf},
};

use nova_compression::CodecError;
use nova_storage::{
    BlockFault, CheckedSegment, DeletedPoints, GapFault, LossNotes, OpenFiles, RepairedSegment,
    Segment, SegmentStore, StorageError, backup_times, check_segments, live_segments, load_gaps,
    migrate_segment, repair_segments, segment_number,
};
use nova_types::{Point, SeriesKey};
use proptest::{prelude::*, sample::Index};
use tempfile::{TempDir, tempdir};

use crate::layout::{
    self, Columns, NEWEST, PLAIN, SMALLEST, Series, VERSIONS, bits, key, names, points, sample,
    stored_key,
};

/// Every visible point of every series, by its timestamp.
type State = BTreeMap<SeriesKey, BTreeMap<i64, u64>>;

fn path(directory: &Path, number: usize) -> PathBuf {
    directory.join(format!("{number:020}.seg"))
}

/// Creates a store whose live segments have these contents, numbered from 1 on.
fn store(segments: &[Vec<u8>]) -> TempDir {
    let directory = tempdir().unwrap();
    store_in(directory.path(), segments);
    directory
}

fn store_in(directory: &Path, segments: &[Vec<u8>]) {
    for (number, contents) in (1..).zip(segments) {
        fs::write(path(directory, number), contents).unwrap();
    }
    let numbers: Vec<_> = (1..).take(segments.len()).collect();
    let manifest = layout::manifest(5, 3, &numbers);
    fs::write(directory.join("MANIFEST"), manifest).unwrap();
}

/// Changes the first byte of the first block.
fn damage_first_block(contents: &mut [u8]) {
    contents[layout::blocks_range(contents).start] ^= 1;
}

fn files(directory: &Path) -> Vec<(String, Vec<u8>)> {
    let read = |name: String| (name.clone(), fs::read(directory.join(name)).unwrap());
    names(directory).into_iter().map(read).collect()
}

/// Leaves a range out of every series of a segment.
fn without_range(segment: &[Series], deleted: &RangeInclusive<i64>) -> Vec<Series> {
    let mut segment = segment.to_vec();
    for (_, blocks) in &mut segment {
        for block in blocks {
            block.retain(|point| !deleted.contains(&point.timestamp));
        }
    }
    segment
}

/// Checks a store whose points never expire, and were not deleted.
fn check(directory: &Path) -> Vec<CheckedSegment> {
    check_segments(directory, |_| i64::MIN, DeletedPoints::NONE).unwrap()
}

fn repair(
    directory: &Path,
    checked: Vec<CheckedSegment>,
) -> Result<Vec<RepairedSegment>, StorageError> {
    let mut repaired = Vec::new();
    repair_segments(
        directory,
        checked,
        DeletedPoints::NONE,
        notes(directory),
        |segment| {
            repaired.push(segment);
        },
    )?;
    Ok(repaired)
}

/// Notes of lost points in the directory of the segments, as if it were that of the database.
const fn notes(directory: &Path) -> LossNotes<'_> {
    LossNotes {
        directory,
        noticed_ms: 7,
        fit: |notes, _| notes,
    }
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

    let contents = layout::segment(NEWEST, &sample(), &SMALLEST);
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
    // The other segments are of the other version, since repairs and upgrades can happen in any order.
    for version in VERSIONS {
        let other = VERSIONS[0] + VERSIONS[1] - version;
        let (short, long) = (key("cpu.usage", &[]), key("other", &[]));
        let older = vec![
            (
                short.clone(),
                vec![points(&[(500, 1.0), (2000, 2.0), (4500, 3.0)])],
            ),
            (long.clone(), vec![points(&[(1, 1.0)])]),
        ];
        let newer = vec![(short, vec![points(&[(4500, 4.0), (9000, 5.0)])])];
        let encode = |version, series: &Vec<Series>| layout::segment(version, series, &SMALLEST);
        let intact = encode(version, &sample());
        let blocks = layout::blocks_range(&intact);

        for position in 0..intact.len() {
            // Two masks at each place would take twice as long, as every repair is synchronized.
            let mask = if position % 2 == 0 { 0x01 } else { 0xFF };
            let mut damaged = intact.clone();
            damaged[position] ^= mask;
            let directory = store(&[
                encode(other, &older),
                damaged.clone(),
                encode(other, &newer),
            ]);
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
    for version in VERSIONS {
        let intact = layout::segment(version, &sample(), &SMALLEST);
        for len in 0..intact.len() {
            let directory = store(&[intact[..len].to_vec()]);
            let before = files(directory.path());
            assert!(repair(directory.path(), check(directory.path())).is_err());
            assert_eq!(files(directory.path()), before);
        }
    }
}

/// Damage found later has to stop a repair, since the block was not reported as lost.
/// Files of version 2 can have names that nothing writes yet. A repair keeps them.
#[test]
fn names_that_are_not_accepted_yet_survive_a_repair() {
    let value = "x".repeat(12_000);
    let mut series: Vec<Series> = vec![
        (
            stored_key("cpu", &[("a.b", "two\nlines")]),
            sample().remove(0).1,
        ),
        (stored_key("cpu", &[("path", &value)]), sample().remove(1).1),
    ];
    let mut contents = layout::segment(2, &series, &SMALLEST);
    damage_first_block(&mut contents);
    let directory = store(&[contents]);
    repair(directory.path(), check(directory.path())).unwrap();
    series[0].1.remove(0);
    let store = SegmentStore::open(directory.path()).unwrap();
    layout::assert_holds(&store.segments()[0], &series);
}

#[test]
fn only_reported_blocks_are_left_out() {
    let mut contents = layout::segment(NEWEST, &sample(), &SMALLEST);
    damage_first_block(&mut contents);
    let directory = store(&[contents.clone()]);
    let checked = check(directory.path());
    let last_block_byte = layout::blocks_range(&contents).end - 1;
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
        ..PLAIN
    };
    let blocks = layout::encode_blocks(&sample(), &newer);
    let mut contents = layout::segment_with(NEWEST, &sample(), &blocks, &PLAIN);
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
    damage_first_block(&mut contents);
    fs::write(path(directory.path(), 1), &contents).unwrap();
    let checked = check(directory.path());
    assert!(is_refused(&checked[0]));
    assert!(repair(directory.path(), checked).is_err());
    assert_eq!(names(directory.path()).len(), 2);
}

#[test]
fn an_interrupted_repair_can_be_repeated() {
    let mut contents = layout::segment(NEWEST, &sample(), &SMALLEST);
    damage_first_block(&mut contents);
    let directory = store(&[contents.clone(), contents.clone()]);
    let directory = directory.path();
    // A directory in the place of the temporary manifest makes writing it fail, which is the last step.
    let blocker = directory.join("MANIFEST.tmp");
    fs::create_dir(&blocker).unwrap();
    assert!(repair(directory, check(directory)).is_err());
    fs::remove_dir(&blocker).unwrap();

    // The next start removes the new segment and the copy of its index, but neither the original nor its second
    // name.
    let mut store = SegmentStore::open(directory).unwrap();
    assert_eq!(store.orphans().len(), 2);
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
    // The second name that the first attempt gave is the same file, so it is used again rather than adding another.
    assert_eq!(backups, [&name(1, 1), &name(2, 1)]);
    for backup in [name(1, 1), name(2, 1)] {
        assert_eq!(fs::read(backup).unwrap(), contents);
    }
    assert!(!name(1, 2).exists());
    assert!(SegmentStore::open(directory).unwrap().orphans().is_empty());
}

#[test]
fn what_was_repaired_before_an_error_is_reported() {
    let mut contents = layout::segment(NEWEST, &sample(), &SMALLEST);
    damage_first_block(&mut contents);
    let directory = store(&[contents.clone(), contents]);
    let directory = directory.path();
    let mut repaired = Vec::new();
    let result = repair_segments(
        directory,
        check(directory),
        DeletedPoints::NONE,
        notes(directory),
        |segment| {
            fs::create_dir(directory.join("MANIFEST.tmp")).unwrap();
            repaired.push(segment.path);
        },
    );
    assert!(result.is_err());
    assert_eq!(repaired, [path(directory, 1)]);
    let lost: Vec<_> = check(directory)
        .into_iter()
        .map(|checked| checked.result.unwrap().lost.len())
        .collect();
    assert_eq!(lost, [0, 1]);

    // What both left out is noted, the second before its manifest, which failed. A second repair notes it again in
    // place of the first note, and not twice.
    let noted = || {
        let (_, notes) = load_gaps(directory).unwrap();
        let notes = notes.into_iter().map(|note| {
            assert_eq!(
                (note.block, note.fault, note.noticed_ms),
                (None, GapFault::Damaged, 7)
            );
            assert!(note.series.is_some() && note.points > 0 && note.start <= note.end);
            note.segment
        });
        notes.collect::<Vec<_>>()
    };
    assert_eq!(noted(), [1, 2]);
    fs::remove_dir(directory.join("MANIFEST.tmp")).unwrap();
    assert_eq!(repair(directory, check(directory)).unwrap().len(), 1);
    assert_eq!(noted(), [1, 2]);
    assert!(repair(directory, check(directory)).unwrap().is_empty());
    assert_eq!(noted(), [1, 2]);
}

/// `TIMES` has the times of a repaired segment under its new number, and not under the old one, also if the repair
/// stopped before the manifest changed, or after that but before `TIMES` did.
#[test]
fn the_times_of_a_repaired_segment_go_with_its_new_number() {
    let mut contents = layout::segment(NEWEST, &sample(), &SMALLEST);
    damage_first_block(&mut contents);
    let root = tempdir().unwrap();
    let directory = root.path().join("segments");
    fs::create_dir(&directory).unwrap();
    store_in(&directory, &[contents]);
    drop(SegmentStore::open(&directory).unwrap());
    // Which numbers `TIMES` knows of, besides the live one, and whether it knows that one.
    let known = || {
        let live = SegmentStore::open(&directory)
            .unwrap()
            .live_numbers()
            .to_vec();
        assert_eq!(live.len(), 1);
        let others: Vec<_> = (1..10)
            .filter(|&number| number != live[0] && backup_times(root.path(), number).is_some())
            .collect();
        (
            live[0],
            others,
            backup_times(root.path(), live[0]).is_some(),
        )
    };
    assert_eq!(known(), (1, vec![], true));
    let before = fs::read(directory.join("TIMES")).unwrap();

    // Stopped before the manifest changed.
    fs::create_dir(directory.join("MANIFEST.tmp")).unwrap();
    assert!(repair(&directory, check(&directory)).is_err());
    fs::remove_dir(directory.join("MANIFEST.tmp")).unwrap();
    assert_eq!(known(), (1, vec![], true));

    assert_eq!(repair(&directory, check(&directory)).unwrap().len(), 1);
    let (number, others, has_times) = known();
    assert!(number > 1 && others.is_empty() && has_times);
    // Stopped after the manifest changed, but before `TIMES` did.
    fs::write(directory.join("TIMES"), &before).unwrap();
    assert_eq!(known(), (number, vec![], true));
}

/// A migration only writes intact, live segments again. Damaged ones are for a repair, which says what is lost.
#[test]
fn a_migration_refuses_segments_that_are_damaged_or_not_live() {
    let intact = layout::segment(NEWEST, &sample(), &SMALLEST);
    let mut damaged = intact.clone();
    damage_first_block(&mut damaged);
    let directory = store(&[damaged]);
    fs::write(path(directory.path(), 2), &intact).unwrap();
    let before = files(directory.path());
    let migrate = |number| {
        let path = path(directory.path(), number);
        migrate_segment(directory.path(), &path, DeletedPoints::NONE).unwrap_err()
    };
    let error = migrate(1);
    assert!(matches!(error, StorageError::Damaged { .. }), "{error}");
    let error = migrate(2);
    assert!(matches!(error, StorageError::InvalidInput(_)), "{error}");
    assert_eq!(files(directory.path()), before);
}

/// A migration leaves out points that were deleted one by one, also where no single range covers their block, and a
/// segment all of whose points were deleted goes, with nothing in its place and nothing left behind.
#[test]
fn a_migration_removes_a_segment_whose_points_were_all_deleted() {
    let cpu = vec![(key("cpu", &[]), vec![points(&[(1, 1.0), (3, 2.0)])])];
    let directory = store(&[layout::segment(NEWEST, &cpu, &SMALLEST)]);
    let ranges = |_: &Segment, _: &SeriesKey| vec![1..=1, 3..=3];
    let deleted = DeletedPoints {
        next_segment: 2,
        ranges: &ranges,
    };
    assert!(format!("{deleted:?}").contains("next_segment: 2"));
    let migrated = migrate_segment(directory.path(), &path(directory.path(), 1), deleted).unwrap();
    assert_eq!(migrated.replacement, None);
    assert_eq!((migrated.points, migrated.deleted), (0, 2));
    let store = SegmentStore::open(directory.path()).unwrap();
    assert!(store.segments().is_empty());
    drop(store);
    let left: Vec<_> = names(directory.path());
    let is_unfinished = |name: &String| {
        Path::new(name)
            .extension()
            .is_some_and(|found| found == "tmp")
    };
    assert!(!left.iter().any(is_unfinished), "{left:?}");
}

/// A segment whose file lost its end, and that opens with the copy of its index, loses only the blocks that are gone. A
/// repair notes them as missing, not as damaged, which says that the disk lost them rather than changed them.
#[test]
fn a_repair_notes_the_blocks_that_a_shortened_segment_lost_as_missing() {
    let contents = layout::segment(NEWEST, &sample(), &SMALLEST);
    let directory = store(std::slice::from_ref(&contents));
    let directory = directory.path();
    let segment = path(directory, 1);
    Segment::open(&segment).unwrap().write_index_copy().unwrap();
    fs::write(
        &segment,
        &contents[..layout::blocks_range(&contents).end - 1],
    )
    .unwrap();
    assert_eq!(repair(directory, check(directory)).unwrap().len(), 1);
    let (_, notes) = load_gaps(directory).unwrap();
    assert!(!notes.is_empty());
    for note in notes {
        assert_eq!((note.block, note.fault), (None, GapFault::Missing));
        assert!(note.points > 0 && note.start <= note.end);
    }
}

#[test]
fn a_segment_without_intact_blocks_is_removed() {
    let cpu = |value| vec![(key("cpu", &[]), vec![points(&[(7, value)])])];
    let mut contents = layout::segment(NEWEST, &cpu(2.0), &SMALLEST);
    damage_first_block(&mut contents);
    let directory = store(&[layout::segment(NEWEST, &cpu(1.0), &SMALLEST), contents]);
    let repaired = repair(directory.path(), check(directory.path())).unwrap();
    assert!(repaired[0].replacement.is_none() && repaired[0].backup.exists());
    let store = SegmentStore::open(directory.path()).unwrap();
    assert_eq!(store.segments().len(), 1);
    assert!(store.orphans().is_empty());
    assert_eq!(visible(&store), merged([&cpu(1.0)]));
}

/// Builds a segment whose index describes other points than its blocks hold.
fn misdescribed(
    version: u32,
    described: &[Series],
    stored: &[Series],
    columns: &Columns,
) -> Vec<u8> {
    let blocks = layout::encode_blocks(stored, columns);
    layout::segment_with(version, described, &blocks, columns)
}

/// Checksums that match show that the points are what was written, also if the index is wrong about them.
#[test]
fn points_that_the_index_describes_wrongly_are_kept() {
    // All columns of these take different codecs, and one block is full.
    let regular: Vec<_> = (0..4096).map(|n| (i64::from(n) * 10, 0.5)).collect();
    let irregular: Vec<_> = (0..300_i32)
        .map(|n| (i64::from(n * n + n % 7), (f64::from(n) * 0.7).sin()))
        .collect();
    let stored = [
        &regular[..],
        &regular[..9],
        &irregular,
        &[(7, f64::NAN), (8, 2.0)],
    ];
    for stored in stored.map(points) {
        let last = stored.len() - 1;
        let [mut lower, mut higher] = [stored.clone(), stored.clone()];
        lower[0].value = -9.0;
        higher[last].value = 9.0;
        let one_less = [&stored[..last - 1], &stored[last..]].concat();
        let only_ends = [stored[0].clone(), stored[last].clone()].to_vec();
        // A point before the last time that was never there.
        let mut one_more = stored.clone();
        one_more.insert(last, Point::new(stored[last].timestamp - 1, 0.5));
        let has_room = last == 0 || stored[last - 1].timestamp < stored[last].timestamp - 1;

        let mut described = vec![lower, higher];
        if stored.len() > 2 {
            described.extend([one_less, only_ends]);
        }
        if has_room && stored.len() < 4096 {
            described.push(one_more);
        }
        for described in described {
            for columns in [&PLAIN, &SMALLEST] {
                let [described, stored] = [&described, &stored].map(|block| {
                    let other = points(&[(1, 1.0)]);
                    vec![
                        (key("cpu", &[]), vec![block.clone()]),
                        (key("mem", &[]), vec![other]),
                    ]
                });
                for version in VERSIONS {
                    let contents = misdescribed(version, &described, &stored, columns);
                    let directory = store(&[contents]);
                    let checked = check(directory.path());
                    let found = checked[0].result.as_ref().unwrap();
                    assert!(found.is_damaged() && found.lost.is_empty());
                    let block = &found.misdescribed[0];
                    let held = &stored[0].1[0];
                    assert_eq!((found.misdescribed.len(), block.damage.block), (1, 0));
                    assert_eq!(block.points, held.len() as u64);
                    assert_eq!(block.span, (held[0].timestamp, held[last].timestamp));
                    assert_eq!(found.points, held.len() as u64 + 1);

                    repair(directory.path(), checked).unwrap();
                    assert!(
                        !check(directory.path())[0]
                            .result
                            .as_ref()
                            .unwrap()
                            .is_damaged()
                    );
                    let store = SegmentStore::open(directory.path()).unwrap();
                    assert_eq!(visible(&store), merged([&stored]));
                }
            }
        }
    }
}

/// Only version 2 has a sum and a last value. Reads for queries don't notice if the sum is wrong.
#[test]
fn points_are_kept_if_only_the_sum_or_the_last_value_is_wrong() {
    let series = |values: &[(i64, f64)]| vec![(key("cpu", &[]), vec![points(values)])];
    let stored = series(&[(1, 1.0), (2, 2.0), (3, 3.0), (4, 1.5)]);
    for (described, is_readable) in [
        (series(&[(1, 1.0), (2, 2.5), (3, 3.0), (4, 1.5)]), true),
        // With the same sum.
        (series(&[(1, 1.0), (2, 1.5), (3, 3.0), (4, 2.0)]), false),
    ] {
        let directory = store(&[misdescribed(2, &described, &stored, &SMALLEST)]);
        let checked = check(directory.path());
        let found = checked[0].result.as_ref().unwrap();
        assert_eq!((found.lost.len(), found.misdescribed.len()), (0, 1));
        let mut store = SegmentStore::open(directory.path()).unwrap();
        let segments = store.segments().to_vec();
        let block = segments[0].series().next().unwrap().blocks(0, 9).next();
        let columns = block.unwrap().read_columns(&mut OpenFiles::default());
        assert_eq!(columns.is_ok(), is_readable);
        // A merge would hide the mistake, so only a repair describes the block again.
        let mut merge = store.start_merge(&segments).unwrap();
        assert!(merge.step(|_| i64::MIN).is_err());
        drop((merge, segments, store));

        repair(directory.path(), checked).unwrap();
        let store = SegmentStore::open(directory.path()).unwrap();
        assert_eq!(visible(&store), merged([&stored]));
        let series = store.segments()[0].series().next().unwrap();
        let stats = series.blocks(0, 9).next().unwrap().stats();
        assert_eq!((stats.sum, stats.last), (Some(7.5), Some(1.5)));
    }
}

/// Nothing shows how many points there are if their times are wrong as well, or if the bytes are.
#[test]
fn points_are_lost_if_their_times_or_bytes_do_not_match() {
    let series = |values: &[(i64, f64)]| vec![(key("cpu", &[]), vec![points(values)])];
    let stored = series(&[(1, 1.0), (2, 2.0), (4, 3.0)]);
    for described in [
        series(&[(1, 1.0), (2, 2.0), (5, 3.0)]),
        series(&[(0, 1.0), (2, 2.0), (4, 3.0)]),
        series(&[(1, 1.0), (2, 2.0)]),
    ] {
        let directory = store(&[misdescribed(NEWEST, &described, &stored, &SMALLEST)]);
        let checked = check(directory.path());
        let found = checked[0].result.as_ref().unwrap();
        assert_eq!((found.lost.len(), found.misdescribed.len()), (1, 0));
    }
    let other_value = series(&[(1, 1.0), (2, 2.0), (4, 9.0)]);
    let mut contents = misdescribed(NEWEST, &other_value, &stored, &SMALLEST);
    damage_first_block(&mut contents);
    let directory = store(&[contents]);
    let checked = check(directory.path());
    assert_eq!(checked[0].result.as_ref().unwrap().lost.len(), 1);
}

/// The index says that a marker is another NaN, so the number of markers and the sum are wrong.
#[test]
fn points_are_kept_if_the_number_of_markers_is_wrong() {
    let series = |value| {
        vec![(
            key("cpu", &[]),
            vec![points(&[(1, 1.0), (2, value), (3, 2.0)])],
        )]
    };
    let stored = series(layout::STALE_MARKER);
    let directory = store(&[misdescribed(2, &series(f64::NAN), &stored, &SMALLEST)]);
    let checked = check(directory.path());
    assert_eq!(checked[0].result.as_ref().unwrap().misdescribed.len(), 1);
    repair(directory.path(), checked).unwrap();
    let store = SegmentStore::open(directory.path()).unwrap();
    assert_eq!(visible(&store), merged([&stored]));
    let series = store.segments()[0].series().next().unwrap();
    let stats = series.blocks(0, 9).next().unwrap().stats();
    assert_eq!((stats.markers, stats.sum), (Some(1), Some(3.0)));
}

/// A newer version wrote them, whatever the index says about their number.
#[test]
fn a_wrong_number_of_points_does_not_hide_a_newer_codec() {
    let stored = [(1, 1.0), (2, 2.0), (4, 3.0)];
    let series = |values: &[(i64, f64)]| vec![(key("cpu", &[]), vec![points(values)])];
    let newer = Columns {
        values: |_| vec![0xEE],
        ..SMALLEST
    };
    // Only the blocks use it, as the index couldn't be read otherwise.
    let blocks = layout::encode_blocks(&series(&stored), &newer);
    for described in [&stored[..], &[stored[0], stored[2]]] {
        let contents = layout::segment_with(NEWEST, &series(described), &blocks, &SMALLEST);
        let directory = store(&[contents]);
        let checked = check(directory.path());
        assert!(
            checked[0]
                .result
                .as_ref()
                .unwrap_err()
                .needs_newer_version()
        );
    }
}

/// They are still there after the repair, so they keep replacing earlier ones, and come back if what
/// replaced them is lost.
#[test]
fn points_of_a_misdescribed_block_count_as_earlier_and_newer_values() {
    let cpu = |values: &[(i64, f64)]| vec![(key("cpu", &[]), vec![points(values)])];
    let oldest = layout::segment(NEWEST, &cpu(&[(1, 1.0), (2, 1.0), (3, 1.0)]), &SMALLEST);
    let wrong = |values: &[(i64, f64)]| {
        let mut described = values.to_vec();
        described[0].1 = 99.0;
        misdescribed(NEWEST, &cpu(&described), &cpu(values), &SMALLEST)
    };
    let mut lost = layout::segment(NEWEST, &cpu(&[(1, 3.0), (3, 3.0)]), &SMALLEST);
    damage_first_block(&mut lost);
    let directory = store(&[
        oldest,
        wrong(&[(1, 2.0), (2, 2.0)]),
        lost,
        wrong(&[(2, 4.0)]),
    ]);
    let checked = check(directory.path());
    let earlier = &checked[2].result.as_ref().unwrap().lost[0].earlier;
    assert_eq!(bits(&earlier.first), bits(&points(&[(1, 2.0), (3, 1.0)])));
    assert_eq!(repair(directory.path(), checked).unwrap().len(), 3);
    let store = SegmentStore::open(directory.path()).unwrap();
    assert_eq!(
        visible(&store),
        merged([&cpu(&[(1, 2.0), (2, 4.0), (3, 1.0)])])
    );
}

#[test]
fn only_points_that_have_not_expired_are_lost() {
    let cpu = key("cpu", &[]);
    let series = |values: &[(i64, f64)]| vec![(cpu.clone(), vec![points(values)])];
    let older = layout::segment(
        NEWEST,
        &series(&[(10, 1.0), (20, 2.0), (30, 3.0)]),
        &SMALLEST,
    );
    let mut damaged = layout::segment(NEWEST, &series(&[(10, 4.0), (40, 5.0)]), &SMALLEST);
    damage_first_block(&mut damaged);
    let directory = store(&[older, damaged]);

    for (keep_from, span, earlier) in [
        (i64::MIN, Some((10, 40)), 3),
        (20, Some((20, 40)), 2),
        (40, Some((40, 40)), 0),
        (41, None, 0),
    ] {
        let limit = |key: &SeriesKey| if *key == cpu { keep_from } else { 0 };
        let checked = check_segments(directory.path(), limit, DeletedPoints::NONE).unwrap();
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

    /// A repair leaves exactly the intact blocks, in the same order, and says which values that shows. Points that
    /// were deleted from the older segments are gone from those that it writes.
    #[test]
    fn agrees_with_a_model(
        input in prop::collection::vec((prop::sample::select(&VERSIONS[..]), any_segment()), 1..6),
        damage in prop::collection::vec(any::<(Index, Index)>(), 1..5),
        (until, start, length) in (0_usize..7, 1_i64..20, 0_i64..20),
    ) {
        // From the segments before this number.
        let deleted = start..=start + length;
        let keys = [key("a", &[]), key("a", &[("host", "1")]), key("b", &[])];
        let mut value = 0.0;
        let versions: Vec<_> = input.iter().map(|(version, _)| *version).collect();
        let mut segments: Vec<Vec<Series>> = Vec::new();
        for (_, series) in input {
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
        let mut contents: Vec<_> = segments.iter().zip(versions).map(|(series, version)| layout::segment(version, series, &SMALLEST)).collect();
        for (segment, position) in damage {
            let contents = segment.get_mut(&mut contents);
            let blocks = layout::blocks_range(contents);
            contents[blocks.start + position.index(blocks.len())] ^= 1;
        }
        let directory = store(&contents);
        let ranges = |segment: &Segment, _: &SeriesKey| {
            let is_older = segment_number(segment).unwrap() < until as u64;
            is_older.then(|| deleted.clone()).into_iter().collect()
        };
        let deleted_points = DeletedPoints { next_segment: 50, ranges: &ranges };
        let checked = check_segments(directory.path(), |_| i64::MIN, deleted_points).unwrap();

        // Take the lost blocks out of the model, last ones first so that positions stay right.
        let mut kept = segments.clone();
        let mut left = segments.clone();
        for (position, (segment, checked)) in kept.iter_mut().zip(&checked).enumerate() {
            let is_older = position + 1 < until;
            for lost in checked.result.as_ref().unwrap().lost.iter().rev() {
                let (_, blocks) = segment.iter_mut().find(|(key, _)| *key == lost.damage.series).unwrap();
                let block = blocks.remove(lost.damage.block);
                prop_assert_eq!(block.len(), lost.stats.count as usize);
                let (start, end) = (block[0].timestamp, block[block.len() - 1].timestamp);
                let is_deleted = is_older && deleted.contains(&start) && deleted.contains(&end);
                prop_assert_eq!(lost.span(), (!is_deleted).then_some((start, end)));
            }
            let is_repaired = !checked.result.as_ref().unwrap().lost.is_empty();
            if is_older {
                *segment = without_range(segment, &deleted);
            }
            if is_repaired {
                left[position].clone_from(segment);
            }
        }
        for (position, checked) in checked.iter().enumerate() {
            for lost in &checked.result.as_ref().unwrap().lost {
                if lost.span().is_none() {
                    prop_assert_eq!(lost.earlier.points, 0);
                    continue;
                }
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

        repair_segments(directory.path(), checked, deleted_points, notes(directory.path()), |_| {}).unwrap();
        let store = SegmentStore::open(directory.path()).unwrap();
        prop_assert_eq!(visible(&store), merged(&left));
        for segment in store.segments() {
            let number = segment_number(segment).unwrap();
            prop_assert!(number <= segments.len() as u64 || number >= 50);
        }
    }
}

/// Reads that the disk can't do, in the middle of a segment.
#[cfg(all(unix, feature = "test-hooks"))]
mod read_faults {
    use std::{fs, ops::Range, path::Path};

    use nova_storage::{
        BlockFault, DeletedPoints, GapFault, Segment, SegmentStore, StorageError,
        check_segments_with, load_gaps,
        read_faults::{Failing, fail_reads},
    };

    use super::{check, damage_first_block, merged, path, repair, store, visible, without};
    use crate::layout::{self, NEWEST, SMALLEST, key, points, sample};

    /// Where the first block of the first series is in a segment file.
    fn first_block(path: &Path) -> Range<u64> {
        let segment = Segment::open(path).unwrap();
        let mut series = segment.series();
        let block = series
            .next()
            .unwrap()
            .blocks(i64::MIN, i64::MAX)
            .next()
            .unwrap();
        block.file_range()
    }

    fn is_unreadable(error: &StorageError, file: &Path) -> bool {
        matches!(error, StorageError::Io { path, source } if path == file && source.raw_os_error() == Some(5))
    }

    /// A block that the disk can't read once, as over a loose cable, is read again, so the check finds nothing lost and
    /// a repair leaves out nothing. Whoever waits is told that it is read again, once for the segment.
    #[test]
    fn a_block_that_fails_to_read_once_is_read_again_before_it_counts_as_lost() {
        let directory = store(&[layout::segment(NEWEST, &sample(), &SMALLEST)]);
        let directory = directory.path();
        let segment = path(directory, 1);
        let fault = fail_reads(&segment, first_block(&segment), Failing::Once);
        let mut told = Vec::new();
        let checked = check_segments_with(
            directory,
            |_| i64::MIN,
            DeletedPoints::NONE,
            |path| {
                told.push(path.to_owned());
            },
        )
        .unwrap();
        assert_eq!(fault.failed(), 1);
        assert_eq!(told, [segment]);
        let found = checked[0].result.as_ref().unwrap();
        assert!(found.lost.is_empty(), "{:?}", found.lost);
        assert!(!found.is_damaged());
    }

    /// After three segments with a block that the disk never read, blocks of others are read again only once, at once.
    #[test]
    fn a_check_of_a_dying_disk_reads_again_only_once_after_three_segments() {
        // Of other series, so that nothing reads a block of another segment for the earlier values of a lost one.
        let segments: Vec<_> = (0..5)
            .map(|number| {
                let series = vec![(
                    key(&format!("disk{number}"), &[]),
                    vec![points(&[(1000, 1.0), (2000, 2.0)])],
                )];
                layout::segment(NEWEST, &series, &SMALLEST)
            })
            .collect();
        let directory = store(&segments);
        let directory = directory.path();
        let faults: Vec<_> = (1..=5)
            .map(|number| {
                let segment = path(directory, number);
                fail_reads(&segment, first_block(&segment), Failing::Always)
            })
            .collect();
        let mut told = 0;
        let checked =
            check_segments_with(directory, |_| i64::MIN, DeletedPoints::NONE, |_| told += 1)
                .unwrap();
        let lost: Vec<_> = checked
            .iter()
            .map(|found| found.result.as_ref().unwrap().lost.len())
            .collect();
        assert_eq!(lost, [1; 5]);
        let reads: Vec<_> = faults
            .iter()
            .map(nova_storage::read_faults::ReadFault::failed)
            .collect();
        assert_eq!(reads, [4, 4, 4, 2, 2]);
        assert_eq!(told, 5);
    }

    /// A block whose sector is gone is lost as unreadable, not as damaged, and a repair leaves out only that block and
    /// notes it so.
    #[test]
    fn a_block_that_the_disk_cant_read_is_left_out_as_unreadable() {
        let directory = store(&[layout::segment(NEWEST, &sample(), &SMALLEST)]);
        let directory = directory.path();
        let segment = path(directory, 1);
        let fault = fail_reads(&segment, first_block(&segment), Failing::Always);
        let checked = check(directory);
        let lost = &checked[0].result.as_ref().unwrap().lost;
        assert_eq!(lost.len(), 1);
        assert_eq!(
            (lost[0].damage.fault, lost[0].damage.block),
            (BlockFault::Unreadable, 0)
        );
        let series = lost[0].damage.series.clone();
        assert_eq!(repair(directory, checked).unwrap().len(), 1);
        // The first read, and one after each of the pauses that tests have.
        assert_eq!(fault.failed(), 4);
        let (_, notes) = load_gaps(directory).unwrap();
        let faults: Vec<_> = notes
            .iter()
            .map(|note| (note.fault, note.segment))
            .collect();
        assert_eq!(faults, [(GapFault::Unreadable, 1)]);
        let store = SegmentStore::open(directory).unwrap();
        assert_eq!(visible(&store), merged([&without(&sample(), (&series, 0))]));
        // The original stays, with the block, until a person deletes it.
        let kept = directory.join(format!(
            "{}.damaged-1",
            segment.file_name().unwrap().to_str().unwrap()
        ));
        assert_eq!(
            fs::read(kept).unwrap(),
            layout::segment(NEWEST, &sample(), &SMALLEST)
        );
    }

    /// A sector that goes bad after the check stops the repair before anything changes, and names the file. Once the
    /// disk reads it again, the repair goes on.
    #[test]
    fn a_read_that_fails_during_a_repair_changes_nothing() {
        let mut contents = layout::segment(NEWEST, &sample(), &SMALLEST);
        damage_first_block(&mut contents);
        let directory = store(&[contents.clone()]);
        let directory = directory.path();
        let segment = path(directory, 1);
        let checked = check(directory);
        let second = {
            let opened = Segment::open(&segment).unwrap();
            let mut blocks = opened
                .series()
                .flat_map(|series| series.blocks(i64::MIN, i64::MAX));
            blocks.nth(1).unwrap().file_range()
        };
        let fault = fail_reads(&segment, second, Failing::Always);
        let error = repair(directory, checked).unwrap_err();
        assert!(is_unreadable(&error, &segment), "{error}");
        assert_eq!(fs::read(&segment).unwrap(), contents);
        assert!(load_gaps(directory).unwrap().1.is_empty());
        drop(fault);
        assert_eq!(repair(directory, check(directory)).unwrap().len(), 1);
    }

    /// Points of an older segment that a lost block would show again are counted only if the disk can read them: a
    /// block it can't is lost as well, and promises nothing.
    #[test]
    fn earlier_values_that_the_disk_cant_read_are_not_counted() {
        let cpu = |values: &[(i64, f64)]| vec![(key("cpu", &[]), vec![points(values)])];
        let older = layout::segment(NEWEST, &cpu(&[(1, 1.0), (3, 1.0)]), &SMALLEST);
        let mut newer = layout::segment(NEWEST, &cpu(&[(1, 3.0), (3, 3.0)]), &SMALLEST);
        damage_first_block(&mut newer);
        let directory = store(&[older, newer]);
        let directory = directory.path();
        let earlier = |checked: &[nova_storage::CheckedSegment]| {
            checked[1].result.as_ref().unwrap().lost[0].earlier.points
        };
        assert_eq!(earlier(&check(directory)), 2);
        let oldest = path(directory, 1);
        let _fault = fail_reads(&oldest, first_block(&oldest), Failing::Always);
        let checked = check(directory);
        let lost = &checked[0].result.as_ref().unwrap().lost;
        assert_eq!(lost[0].damage.fault, BlockFault::Unreadable);
        assert_eq!(earlier(&checked), 0);
    }
}
