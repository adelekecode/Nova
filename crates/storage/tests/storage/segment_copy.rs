//! Copies of segments: every intact block arrives, and whatever is damaged is counted and never spreads.

use std::{
    fs,
    path::{Path, PathBuf},
};

use nova_storage::{
    BackupFile, CopiedSegment, Segment, SegmentSeries, copy_segment, verify_segment,
};
use nova_types::SeriesKey;
use proptest::{prelude::*, sample::Index};
use tempfile::{TempDir, tempdir};

use crate::layout::{
    self, NEWEST, PLAIN, SMALLEST, VERSIONS, assert_holds, bits, blocks_range, index_range, names,
    sample,
};

/// Which segment all tests use.
const NUMBER: u64 = 7;

/// An open segment, which can be damaged on the disk, and an empty backup.
struct Setup {
    directory: TempDir,
    segment: Segment,
    contents: Vec<u8>,
}

impl Setup {
    fn new(contents: Vec<u8>) -> Self {
        let directory = tempdir().unwrap();
        fs::create_dir(directory.path().join("segments")).unwrap();
        let path = directory.path().join(format!("{NUMBER:020}.seg"));
        fs::write(&path, &contents).unwrap();
        Self {
            segment: Segment::open(path).unwrap(),
            directory,
            contents,
        }
    }

    fn damage(&self, contents: &[u8]) {
        fs::write(self.segment.path(), contents).unwrap();
    }

    fn copy(&self, keep_from: impl Fn(&SeriesKey) -> i64) -> CopiedSegment {
        let mut seen = 0;
        let count = |bytes| {
            seen += bytes;
            true
        };
        let copied = copy_segment(&self.segment, self.directory.path(), keep_from, count);
        let copied = copied.unwrap().unwrap();
        assert_eq!(seen, blocks_range(&self.contents).len() as u64);
        // The list has what the file has.
        let contents = self.copied();
        assert_eq!(copied.entry.file, BackupFile::Segment(NUMBER));
        assert_eq!(copied.entry.bytes, contents.len() as u64);
        assert_eq!(copied.entry.checksum, crc32fast::hash(&contents));
        copied
    }

    fn path(&self) -> PathBuf {
        BackupFile::Segment(NUMBER).path(self.directory.path())
    }

    fn copied(&self) -> Vec<u8> {
        fs::read(self.path()).unwrap()
    }
}

fn never_expired(_: &SeriesKey) -> i64 {
    i64::MIN
}

/// Compares what two segments say about each block, which is what queries use instead of its points. This includes
/// the sum, the last value, and where the block is.
fn assert_same_index(copy: &Segment, original: &Segment) {
    assert_eq!(copy.series().len(), original.series().len());
    for (copy, original) in copy.series().zip(original.series()) {
        assert_eq!(copy.key(), original.key());
        let describe = |series: SegmentSeries| -> Vec<_> {
            let blocks = series.blocks(i64::MIN, i64::MAX);
            let described = blocks.map(|block| {
                let stats = block.stats();
                let numbers = [Some(stats.min), Some(stats.max), stats.sum, stats.last];
                (
                    (stats.start, stats.end, stats.count, stats.markers),
                    numbers.map(|number| number.map(f64::to_bits)),
                    block.file_range(),
                )
            });
            described.collect()
        };
        assert_eq!(describe(copy), describe(original));
    }
}

#[test]
fn a_copy_is_the_same_file() {
    let contents = VERSIONS.map(|version| {
        [&PLAIN, &SMALLEST].map(|columns| layout::segment(version, &sample(), columns))
    });
    // Only version 1 allowed this.
    let empty = layout::segment(1, &[], &PLAIN);
    for contents in contents.into_iter().flatten().chain([empty]) {
        let setup = Setup::new(contents);
        let copied = setup.copy(never_expired);
        assert!(copied.is_original_usable);
        assert_eq!(copied.entry.damaged_blocks, 0);
        assert!(setup.copied() == setup.contents);
        assert_eq!(fs::read(setup.segment.path()).unwrap(), setup.contents);
        assert_eq!(names(&setup.directory.path().join("segments")).len(), 1);
    }
}

/// The index is longer than what is written at once.
#[test]
fn a_copy_of_many_series_is_the_same_file() {
    let points = layout::points(&[(1, 1.0)]);
    let many: Vec<_> = (0..5000)
        .map(|number| {
            let key = layout::key("cpu", &[("host", &format!("{number:05}"))]);
            (key, vec![points.clone()])
        })
        .collect();
    for version in VERSIONS {
        let setup = Setup::new(layout::segment(version, &many, &SMALLEST));
        assert!(version != 1 || index_range(&setup.contents).len() > 3 * 64 * 1024);
        assert!(setup.copy(never_expired).is_original_usable);
        assert!(setup.copied() == setup.contents);

        // Written again from memory, it is the same too.
        let mut damaged = setup.contents.clone();
        damaged[index_range(&setup.contents).start] ^= 1;
        setup.damage(&damaged);
        assert!(!setup.copy(never_expired).is_original_usable);
        assert!(setup.copied() == setup.contents);
        let copy = Segment::open(setup.path()).unwrap();
        assert_same_index(&copy, &setup.segment);
        assert_holds(&copy, &many);
    }
}

#[test]
fn damaged_blocks_are_copied_as_they_are_and_counted() {
    for version in VERSIONS {
        let setup = Setup::new(layout::segment(version, &sample(), &PLAIN));
        let mut damaged = setup.contents.clone();
        // The first block, which ends at 3000.
        damaged[blocks_range(&setup.contents).start + 3] ^= 1;
        setup.damage(&damaged);
        let copied = setup.copy(never_expired);
        assert!(copied.is_original_usable);
        assert_eq!(copied.entry.damaged_blocks, 1);
        assert!(setup.copied() == damaged);
        // It only counts while something in it has not expired.
        assert_eq!(setup.copy(|_| 3000).entry.damaged_blocks, 1);
        assert_eq!(setup.copy(|_| 3001).entry.damaged_blocks, 0);
        assert!(setup.copied() == damaged);
    }
}

#[test]
fn an_index_that_was_damaged_comes_from_memory() {
    for version in VERSIONS {
        // Of version 2, the index is written again as the writer does it.
        let setup = Setup::new(layout::segment(version, &sample(), &SMALLEST));
        let intact = setup.contents.clone();
        let blocks = blocks_range(&intact);
        let changed = (0..blocks.start).chain(blocks.end..intact.len());
        for position in changed {
            let mut damaged = intact.clone();
            damaged[position] ^= 1;
            setup.damage(&damaged);
            assert!(Segment::open(setup.segment.path()).is_err());
            let copied = setup.copy(never_expired);
            assert!(!copied.is_original_usable, "{position}");
            assert_eq!(copied.entry.damaged_blocks, 0);
            assert!(setup.copied() == intact, "{position}");
        }
        // Something at the end, where version 1 has its footer.
        setup.damage(&[&intact[..], b"x"].concat());
        assert!(!setup.copy(never_expired).is_original_usable);
        assert!(setup.copied() == intact);
    }
}

/// The original is only lost if the copy of its index is damaged as well.
#[test]
fn a_segment_with_a_copy_of_its_index_can_be_opened_again() {
    let setup = Setup::new(layout::segment(NEWEST, &sample(), &PLAIN));
    setup.segment.write_index_copy().unwrap();
    let mut damaged = setup.contents.clone();
    *damaged.last_mut().unwrap() ^= 1;
    setup.damage(&damaged);
    assert!(setup.copy(never_expired).is_original_usable);
    let copy = setup.segment.path().with_extension("index");
    let mut contents = fs::read(&copy).unwrap();
    *contents.last_mut().unwrap() ^= 1;
    fs::write(&copy, contents).unwrap();
    assert!(!setup.copy(never_expired).is_original_usable);
}

/// An index can have other bytes than this build would write. They are only replaced if they are damaged.
#[test]
fn an_index_of_another_build_is_copied_as_it_is() {
    let setup = Setup::new(layout::segment(NEWEST, &sample(), &PLAIN));
    assert!(setup.copy(never_expired).is_original_usable);
    assert!(setup.copied() == setup.contents);

    let mut damaged = setup.contents.clone();
    *damaged.last_mut().unwrap() ^= 1;
    setup.damage(&damaged);
    assert!(!setup.copy(never_expired).is_original_usable);
    assert!(setup.copied() != setup.contents);
    let copy = Segment::open(setup.path()).unwrap();
    assert_same_index(&copy, &setup.segment);
    assert_holds(&copy, &sample());
}

#[test]
fn blocks_that_can_not_be_read_become_zeros() {
    for version in VERSIONS {
        let setup = Setup::new(layout::segment(version, &sample(), &SMALLEST));
        let index = index_range(&setup.contents).start;
        // The last block is cut off in its middle, together with everything behind it.
        setup.damage(&setup.contents[..index - 5]);
        let copied = setup.copy(never_expired);
        assert!(!copied.is_original_usable);
        assert_eq!(copied.entry.damaged_blocks, 1);

        let report = verify_segment(&setup.path()).unwrap();
        assert_eq!((report.blocks, report.damage.len()), (4, 1));
        let block = &report.damage[0].bytes;
        assert_eq!(block.end, index as u64);
        let contents = setup.copied();
        let start = usize::try_from(block.start).unwrap();
        assert!(contents[start..index].iter().all(|&byte| byte == 0));
        assert!(contents[..start] == setup.contents[..start]);
        assert!(contents[index..] == setup.contents[index..]);
    }
}

#[test]
fn a_copy_that_is_given_up_leaves_nothing() {
    let setup = Setup::new(layout::segment(NEWEST, &sample(), &PLAIN));
    let mut blocks = 0;
    let stop = |_| {
        blocks += 1;
        blocks < 3
    };
    let copied = copy_segment(&setup.segment, setup.directory.path(), never_expired, stop);
    assert!(copied.unwrap().is_none());
    assert_eq!(blocks, 3);
    let is_empty = |directory: &Path| names(&directory.join("segments")).is_empty();
    assert!(is_empty(setup.directory.path()));

    fs::remove_file(setup.segment.path()).unwrap();
    let copied = copy_segment(
        &setup.segment,
        setup.directory.path(),
        never_expired,
        |_| true,
    );
    assert_eq!(copied.unwrap_err().code(), "IO");
    assert!(is_empty(setup.directory.path()));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    /// Whatever happens to the file, the copy opens, and has every block that is still intact.
    #[test]
    fn any_damage_stays_where_it_is(
        version in prop::sample::select(&VERSIONS[..]),
        position in any::<Index>(),
        mask in 1..=u8::MAX,
        cut in proptest::option::of(any::<Index>()),
    ) {
        let setup = Setup::new(layout::segment(version, &sample(), &PLAIN));
        let mut damaged = setup.contents.clone();
        damaged[position.index(setup.contents.len())] ^= mask;
        if let Some(cut) = cut {
            damaged.truncate(cut.index(damaged.len()));
        }
        setup.damage(&damaged);
        let is_usable = Segment::open(setup.segment.path()).is_ok();
        let copied = setup.copy(never_expired);
        prop_assert_eq!(copied.is_original_usable, is_usable);

        let copy = Segment::open(setup.path()).unwrap();
        assert_same_index(&copy, &setup.segment);
        let mut lost = 0;
        for (series, expected) in copy.series().zip(setup.segment.series()) {
            prop_assert_eq!(series.key(), expected.key());
            let both = series
                .blocks(i64::MIN, i64::MAX)
                .zip(expected.blocks(i64::MIN, i64::MAX));
            for (block, original) in both {
                if let Ok(points) = original.read() {
                    prop_assert_eq!(bits(&block.read().unwrap()), bits(&points));
                } else {
                    prop_assert!(block.read().is_err());
                    lost += 1;
                }
            }
        }
        prop_assert_eq!(copied.entry.damaged_blocks, lost);
        if lost == 0 {
            assert_holds(&copy, &sample());
        }
    }
}

/// Reads that the disk can't do, in the middle of the segment that is copied.
#[cfg(all(unix, feature = "test-hooks"))]
mod read_faults {
    use std::{fs, ops::Range};

    use nova_storage::{
        BackupWriter, Segment, StorageError, copy_segment,
        read_faults::{Failing, NO_DEVICE, fail_reads, fail_reads_with},
        verify_segment,
    };

    use super::{NUMBER, Setup, never_expired};
    use crate::layout::{self, NEWEST, PLAIN, VERSIONS, sample};

    fn first_block(setup: &Setup) -> Range<u64> {
        let mut series = setup.segment.series();
        let block = series
            .next()
            .unwrap()
            .blocks(i64::MIN, i64::MAX)
            .next()
            .unwrap();
        block.file_range()
    }

    /// Every block of a segment, in the order of the file.
    fn blocks(setup: &Setup) -> Vec<Range<u64>> {
        let series = setup.segment.series();
        let blocks = series.flat_map(|series| series.blocks(i64::MIN, i64::MAX));
        let mut blocks: Vec<_> = blocks.map(|block| block.file_range()).collect();
        blocks.sort_by_key(|block| block.start);
        blocks
    }

    /// Reads of a part that the disk can't read: the first, and one after each of the pauses that tests have.
    const TRIES: usize = 4;

    /// Once three segments had a part that the disk never read, a backup reads parts of the others again only once, at
    /// once, so that a dying disk keeps it waiting for seconds and not for minutes.
    #[test]
    fn a_backup_of_a_dying_disk_reads_again_only_once_after_three_segments() {
        let (directory, backups) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut writer = BackupWriter::start(backups.path(), "dying").unwrap();
        let mut reads = Vec::new();
        for number in 1..=5_u64 {
            let path = directory.path().join(format!("{number:020}.seg"));
            fs::write(&path, layout::segment(NEWEST, &sample(), &PLAIN)).unwrap();
            let segment = Segment::open(&path).unwrap();
            let first = segment.series().next().unwrap();
            let first = first
                .blocks(i64::MIN, i64::MAX)
                .next()
                .unwrap()
                .file_range();
            let fault = fail_reads(&path, first, Failing::Always);
            let copied = writer
                .add_segment(&segment, never_expired, |_| true)
                .unwrap()
                .unwrap();
            assert!(copied.has_unread_part);
            assert_eq!(copied.entry.damaged_blocks, 1);
            reads.push(fault.failed());
            assert_eq!(writer.reads_again_only_once(), number >= 3);
        }
        assert_eq!(reads, [TRIES, TRIES, TRIES, 2, 2]);
    }

    /// A block that the disk can't read once, as over a loose cable, is read again, and the copy is whole.
    #[test]
    fn a_block_that_fails_to_read_once_is_read_again() {
        for version in VERSIONS {
            let setup = Setup::new(layout::segment(version, &sample(), &PLAIN));
            let fault = fail_reads(setup.segment.path(), first_block(&setup), Failing::Once);
            let copied = setup.copy(never_expired);
            assert_eq!((copied.entry.damaged_blocks, fault.failed()), (0, 1));
            assert!(setup.copied() == setup.contents);
        }
    }

    /// A block the disk never reads becomes zeros in the copy, so that every other block keeps its place, and it is
    /// counted. The copy says what it lacks: it never counts as whole.
    #[test]
    fn a_block_the_disk_cant_read_is_copied_as_zeros_and_counted() {
        for version in VERSIONS {
            let setup = Setup::new(layout::segment(version, &sample(), &PLAIN));
            let block = first_block(&setup);
            let fault = fail_reads(setup.segment.path(), block.clone(), Failing::Always);
            let copied = setup.copy(never_expired);
            assert_eq!(copied.entry.damaged_blocks, 1);
            assert_eq!(fault.failed(), TRIES);
            let contents = setup.copied();
            let range = usize::try_from(block.start).unwrap()..usize::try_from(block.end).unwrap();
            assert!(contents[range.clone()].iter().all(|&byte| byte == 0));
            let mut expected = setup.contents.clone();
            expected[range].fill(0);
            assert!(contents == expected);
            let report = verify_segment(&setup.path()).unwrap();
            assert_eq!(report.damage.len(), 1);
        }
    }

    /// After a block that never read, the next one that fails is read again only once, so that a disk with many bad
    /// sectors doesn't keep the copy waiting. Both are counted, and all others arrive.
    #[test]
    fn after_a_block_that_never_reads_others_are_read_again_once() {
        let setup = Setup::new(layout::segment(NEWEST, &sample(), &PLAIN));
        let blocks = blocks(&setup);
        let path = setup.segment.path().to_owned();
        let first = fail_reads(&path, blocks[0].clone(), Failing::Always);
        let second = fail_reads(&path, blocks[1].clone(), Failing::Always);
        let copied = setup.copy(never_expired);
        assert_eq!(copied.entry.damaged_blocks, 2);
        assert_eq!((first.failed(), second.failed()), (TRIES, 2));
        let report = verify_segment(&setup.path()).unwrap();
        assert_eq!(report.damage.len(), 2);
    }

    /// A segment whose file ends early reads short. What is missing becomes zeros and is counted, as a block that
    /// can't be read is, and the blocks before it arrive.
    #[test]
    fn a_read_that_comes_back_short_is_counted() {
        let setup = Setup::new(layout::segment(NEWEST, &sample(), &PLAIN));
        let blocks = blocks(&setup);
        let (first, last) = (blocks[0].start, blocks[blocks.len() - 1].start);
        let (first, last) = (
            usize::try_from(first).unwrap(),
            usize::try_from(last).unwrap(),
        );
        setup.damage(&setup.contents[..=last]);
        let copied = setup.copy(never_expired);
        assert_eq!(copied.entry.damaged_blocks, 1);
        // The header and the index are written again from memory, as the file has another length.
        assert!(setup.copied()[first..last] == setup.contents[first..last]);
        let report = verify_segment(&setup.path()).unwrap();
        assert_eq!(report.damage.len(), 1);
    }

    /// Any other error of the disk, such as one that is gone, ends the copy. It names the segment, and no part of a
    /// copy is left behind as if it were one.
    #[test]
    fn another_error_of_the_disk_ends_the_copy_and_leaves_none() {
        let setup = Setup::new(layout::segment(NEWEST, &sample(), &PLAIN));
        let path = setup.segment.path().to_owned();
        let _fault = fail_reads_with(&path, first_block(&setup), Failing::Always, NO_DEVICE);
        let copied = copy_segment(
            &setup.segment,
            setup.directory.path(),
            never_expired,
            |_| true,
        );
        let error = copied.unwrap_err();
        let is_gone = matches!(&error, StorageError::Io { path: named, source }
            if *named == path && source.raw_os_error() == Some(NO_DEVICE));
        assert!(is_gone, "{error}");
        let left = fs::read_dir(setup.directory.path().join("segments"))
            .unwrap()
            .count();
        assert_eq!(left, 0);
        assert!(!setup.path().exists(), "{NUMBER}");
    }
}
