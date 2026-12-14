//! Copies of segments: every intact block arrives, and whatever is damaged is counted and never spreads.

use std::{
    fs,
    path::{Path, PathBuf},
};

use nova_storage::{BackupFile, CopiedSegment, Segment, copy_segment, verify_segment};
use nova_types::SeriesKey;
use proptest::{prelude::*, sample::Index};
use tempfile::{TempDir, tempdir};

use crate::layout::{self, HEADER_BYTES, PLAIN, SMALLEST, assert_holds, bits, names, sample};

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
        let blocks = layout::index_range(&self.contents).start - HEADER_BYTES;
        assert_eq!(seen, blocks as u64);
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

#[test]
fn a_copy_is_the_same_file() {
    for contents in [
        layout::segment(&sample(), &PLAIN),
        layout::segment(&sample(), &SMALLEST),
        layout::segment(&[], &PLAIN),
    ] {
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
    let setup = Setup::new(layout::segment(&many, &SMALLEST));
    assert!(layout::index_range(&setup.contents).len() > 3 * 64 * 1024);
    assert!(setup.copy(never_expired).is_original_usable);
    assert!(setup.copied() == setup.contents);
}

#[test]
fn damaged_blocks_are_copied_as_they_are_and_counted() {
    let setup = Setup::new(layout::segment(&sample(), &PLAIN));
    let mut damaged = setup.contents.clone();
    // The first block, which ends at 3000.
    damaged[HEADER_BYTES + 3] ^= 1;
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

#[test]
fn an_index_that_was_damaged_comes_from_memory() {
    let setup = Setup::new(layout::segment(&sample(), &PLAIN));
    let intact = setup.contents.clone();
    let index = layout::index_range(&intact).start;
    for position in [0, 5, index, intact.len() - 14, intact.len() - 1] {
        let mut damaged = intact.clone();
        damaged[position] ^= 1;
        setup.damage(&damaged);
        assert!(Segment::open(setup.segment.path()).is_err());
        let copied = setup.copy(never_expired);
        assert!(!copied.is_original_usable, "{position}");
        assert_eq!(copied.entry.damaged_blocks, 0);
        assert!(setup.copied() == intact);
    }
    // Bytes at the end hide the footer.
    setup.damage(&[&intact[..], b"x"].concat());
    assert!(!setup.copy(never_expired).is_original_usable);
    assert!(setup.copied() == intact);
}

#[test]
fn blocks_that_can_not_be_read_become_zeros() {
    let setup = Setup::new(layout::segment(&sample(), &PLAIN));
    let index = layout::index_range(&setup.contents).start;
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

#[test]
fn a_copy_that_is_given_up_leaves_nothing() {
    let setup = Setup::new(layout::segment(&sample(), &PLAIN));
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
        position in any::<Index>(),
        mask in 1..=u8::MAX,
        cut in proptest::option::of(any::<Index>()),
    ) {
        let setup = Setup::new(layout::segment(&sample(), &PLAIN));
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
