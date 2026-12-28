//! The copy of each segment's index, which opens a segment whose start or index is damaged.

use std::{fs, path::Path, sync::Arc};

use nova_storage::{BlockFault, CopyFault, OpenFiles, Segment, SegmentStore, StorageError};
use tempfile::tempdir;

use crate::layout::{
    self, SMALLEST, Series, VERSIONS, assert_holds, bits, index_range, sample, write_segment,
};

/// Writes a segment of a version and the copy of its index, and returns the bytes of the segment.
fn with_copy(path: &Path, version: u32) -> Vec<u8> {
    let bytes = layout::segment(version, &sample(), &SMALLEST);
    fs::write(path, &bytes).unwrap();
    let segment = Segment::open(path).unwrap();
    assert!(!segment.uses_index_copy());
    segment.write_index_copy().unwrap();
    let written = fs::metadata(copy_of(path)).unwrap().len();
    assert_eq!(written, segment.index_copy_bytes());
    bytes
}

fn copy_of(path: &Path) -> std::path::PathBuf {
    path.with_extension("index")
}

/// Reads every block, and returns the points of each, or the fault if it is damaged.
fn blocks(segment: &Segment) -> Vec<Result<Vec<(i64, u64)>, BlockFault>> {
    let mut files = OpenFiles::default();
    let blocks = segment
        .series()
        .flat_map(|series| series.blocks(i64::MIN, i64::MAX));
    let blocks: Vec<_> = blocks.collect();
    blocks
        .iter()
        .map(|block| match block.read_columns(&mut files) {
            Ok((timestamps, values)) => Ok(timestamps
                .into_iter()
                .zip(values.into_iter().map(f64::to_bits))
                .collect()),
            Err(StorageError::DamagedBlock(damage)) => Err(damage.fault),
            Err(error) => panic!("{error}"),
        })
        .collect()
}

fn expected_blocks(series: &[Series]) -> Vec<Vec<(i64, u64)>> {
    let blocks = series.iter().flat_map(|(_, blocks)| blocks);
    blocks.map(|points| bits(points)).collect()
}

#[test]
fn a_segment_whose_start_or_index_is_damaged_opens_with_the_copy() {
    for version in VERSIONS {
        let directory = tempdir().unwrap();
        let path = directory.path().join("00000000000000000001.seg");
        let intact = with_copy(&path, version);
        let header_bytes = if version == 1 { 12 } else { 88 };
        let index = index_range(&intact);
        let mut used = 0;
        for position in 0..intact.len() {
            let mut bytes = intact.clone();
            bytes[position] ^= 0x01;
            fs::write(&path, &bytes).unwrap();
            let segment = Segment::open(&path).unwrap();
            let is_outside_blocks = position < header_bytes || position >= index.start;
            if is_outside_blocks {
                assert!(segment.uses_index_copy(), "{version} {position}");
                assert_holds(&segment, &sample());
                assert_eq!(segment.file_bytes(), intact.len() as u64);
                used += 1;
                // The copy keeps what it has.
                let error = segment.write_index_copy().unwrap_err();
                assert!(error.to_string().contains("only its copy"), "{error}");
            }
        }
        assert!(used > header_bytes, "{version}: {used}");
    }
}

#[test]
fn a_shortened_segment_loses_only_the_blocks_that_are_missing() {
    for version in VERSIONS {
        let directory = tempdir().unwrap();
        let path = directory.path().join("00000000000000000001.seg");
        let intact = with_copy(&path, version);
        let expected = expected_blocks(&sample());
        for len in 0..intact.len() {
            fs::write(&path, &intact[..len]).unwrap();
            let segment = Segment::open(&path).unwrap();
            assert!(segment.uses_index_copy(), "{version} {len}");
            let found = blocks(&segment);
            assert_eq!(found.len(), expected.len());
            for (found, expected) in found.iter().zip(&expected) {
                match found {
                    Ok(points) => assert_eq!(points, expected, "{version} {len}"),
                    Err(fault) => assert_eq!(*fault, BlockFault::Missing, "{version} {len}"),
                }
            }
            if len <= 12 {
                assert!(found.iter().all(Result::is_err), "{version} {len}");
            }
        }
    }
}

#[test]
fn the_copy_is_only_used_if_the_segment_needs_it() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("00000000000000000001.seg");
    let intact = with_copy(&path, 2);
    let copy = fs::read(copy_of(&path)).unwrap();

    // A damaged copy changes nothing while the segment is intact.
    let mut damaged_copy = copy.clone();
    damaged_copy[40] ^= 0x01;
    fs::write(copy_of(&path), &damaged_copy).unwrap();
    let segment = Segment::open(&path).unwrap();
    assert!(!segment.uses_index_copy());
    // It is written again from the segment.
    segment.write_index_copy().unwrap();
    assert_eq!(fs::read(copy_of(&path)).unwrap(), copy);

    // If both are damaged, the error is that of the segment.
    let mut damaged = intact.clone();
    let last = damaged.len() - 1;
    damaged[last] ^= 0x01;
    fs::write(&path, &damaged).unwrap();
    fs::write(copy_of(&path), &damaged_copy).unwrap();
    let error = Segment::open(&path).unwrap_err();
    assert!(matches!(&error, StorageError::Damaged { path: found, .. } if *found == path));
    fs::remove_file(copy_of(&path)).unwrap();
    let error = Segment::open(&path).unwrap_err();
    assert!(matches!(&error, StorageError::Damaged { path: found, .. } if *found == path));

    // A copy of a shorter segment is of another one.
    let other = directory.path().join("00000000000000000002.seg");
    let mut sample = sample();
    sample.truncate(1);
    fs::write(&other, layout::segment(2, &sample, &SMALLEST)).unwrap();
    Segment::open(&other).unwrap().write_index_copy().unwrap();
    fs::rename(copy_of(&other), copy_of(&path)).unwrap();
    assert!(Segment::open(&path).is_err());
}

#[test]
fn a_newer_version_is_never_opened_with_the_copy() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("00000000000000000001.seg");
    let mut bytes = with_copy(&path, 2);
    bytes[4..8].copy_from_slice(&3_u32.to_le_bytes());
    let checksum = crc32fast::hash(&bytes[..8]);
    bytes[8..12].copy_from_slice(&checksum.to_le_bytes());
    fs::write(&path, &bytes).unwrap();
    let error = Segment::open(&path).unwrap_err();
    assert!(
        matches!(error, StorageError::UnsupportedVersion { version: 3, .. }),
        "{error}"
    );
}

#[test]
fn errors_that_say_nothing_about_the_data_are_not_damage() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("00000000000000000001.seg");
    fs::create_dir(&path).unwrap();
    assert!(matches!(Segment::open(&path), Err(StorageError::Io { .. })));
}

#[test]
fn stores_write_copies_and_remove_them_with_their_segments() {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let mut series = sample();
    series.truncate(2);
    let first = Arc::new(write_segment(&mut store, &series));
    let second = Arc::new(write_segment(&mut store, &series));
    store
        .commit(&[Arc::clone(&first), Arc::clone(&second)], 0)
        .unwrap();
    let copies = [first.path(), second.path()].map(copy_of);
    assert!(copies.iter().all(|copy| copy.exists()));
    assert!(store.take_without_index_copy().is_empty());

    // What the writer wrote is what the segment holds.
    let written = fs::read(&copies[0]).unwrap();
    first.write_index_copy().unwrap();
    assert_eq!(fs::read(&copies[0]).unwrap(), written);

    store.remove(&[Arc::clone(&first)]).unwrap();
    let first_path = first.path().to_owned();
    drop(first);
    assert!(!first_path.exists() && !copies[0].exists());

    // Copies without a live segment are orphans, and so are those that weren't complete.
    let orphan = directory.path().join("00000000000000000009.index");
    let incomplete = directory.path().join("00000000000000000002.index.tmp");
    fs::write(&orphan, b"").unwrap();
    fs::write(&incomplete, b"").unwrap();
    fs::remove_file(&copies[1]).unwrap();
    drop((store, second));
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let mut orphans = store.orphans().to_vec();
    orphans.sort();
    assert_eq!(orphans, [incomplete.clone(), orphan.clone()]);
    store.remove_orphans().unwrap();
    assert!(!orphan.exists() && !incomplete.exists());

    // A live segment without a copy gets it again.
    let without = store.take_without_index_copy();
    assert_eq!(without.len(), 1);
    assert!(store.take_without_index_copy().is_empty());
    without[0].write_index_copy().unwrap();
    assert!(copies[1].exists());
    let next = write_segment(&mut store, &series);
    assert!(next.path().ends_with("00000000000000000010.seg"));
}

/// Changes the length of the segment that a copy gives, with every checksum that covers it, which damage doesn't do.
pub fn claim_length(copy: &Path, version: u32, len: u64) {
    let mut bytes = fs::read(copy).unwrap();
    bytes[8..16].copy_from_slice(&len.to_le_bytes());
    let checksum = crc32fast::hash(&bytes[..28]);
    bytes[28..32].copy_from_slice(&checksum.to_le_bytes());
    if version != 1 {
        // The header of version 2, at the start that the copy holds, gives the length too.
        let head = 32;
        bytes[head + 12..head + 20].copy_from_slice(&len.to_le_bytes());
        let checksum = crc32fast::hash(&bytes[head..head + 84]);
        bytes[head + 84..head + 88].copy_from_slice(&checksum.to_le_bytes());
    }
    let end = bytes.len() - 4;
    let checksum = crc32fast::hash(&bytes[32..end]);
    bytes[end..].copy_from_slice(&checksum.to_le_bytes());
    fs::write(copy, bytes).unwrap();
}

#[test]
fn a_copy_that_gives_its_segment_an_impossible_length_is_damaged() {
    for version in VERSIONS {
        let directory = tempdir().unwrap();
        let path = directory.path().join("00000000000000000001.seg");
        let mut intact = with_copy(&path, version);
        claim_length(&copy_of(&path), version, 1 << 60);
        // A damaged start makes the segment use the copy, which is of no use either.
        intact[1] ^= 0x01;
        fs::write(&path, &intact).unwrap();
        let error = Segment::open(&path).unwrap_err();
        assert!(
            matches!(error, StorageError::Damaged { .. }),
            "{version}: {error}"
        );
    }

    // Without the segment, the store opens, and only the copy is of no use.
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    let segment = Arc::new(write_segment(&mut store, &sample()));
    store.commit(&[Arc::clone(&segment)], 0).unwrap();
    let path = segment.path().to_owned();
    drop((store, segment));
    claim_length(&copy_of(&path), 2, 1 << 60);
    fs::remove_file(&path).unwrap();
    let store = SegmentStore::open(directory.path()).unwrap();
    let [unusable] = store.unusable() else {
        panic!("{:?}", store.unusable());
    };
    assert!(matches!(&unusable.error, StorageError::MissingSegment(_)));
    assert!(unusable.index.is_none());
}

/// Whatever is wrong with a copy is found, and it is written again as it was. The segment itself stays as it is.
#[test]
fn a_copy_that_differs_from_its_segment_is_found_and_written_again() {
    for version in VERSIONS {
        let directory = tempdir().unwrap();
        let path = directory.path().join("00000000000000000001.seg");
        let intact = with_copy(&path, version);
        let segment = Segment::open(&path).unwrap();
        assert_eq!(segment.index_copy_fault().unwrap(), None);
        let copy = fs::read(copy_of(&path)).unwrap();

        let mut wrong = Vec::new();
        for position in 0..copy.len() {
            let mut damaged = copy.clone();
            damaged[position] ^= 0x01;
            wrong.push(damaged);
            wrong.push(copy[..position].to_vec());
        }
        wrong.push([&copy[..], &[0]].concat());
        // The copy of another segment is whole, but says other things.
        let other = directory.path().join("00000000000000000002.seg");
        fs::write(&other, layout::segment(version, &sample()[..1], &SMALLEST)).unwrap();
        Segment::open(&other).unwrap().write_index_copy().unwrap();
        wrong.push(fs::read(copy_of(&other)).unwrap());
        for bytes in wrong {
            fs::write(copy_of(&path), &bytes).unwrap();
            let fault = segment.index_copy_fault().unwrap();
            assert_eq!(fault, Some(CopyFault::Different), "{version}");
        }
        segment.write_index_copy().unwrap();
        assert_eq!(segment.index_copy_fault().unwrap(), None);
        assert_eq!(fs::read(copy_of(&path)).unwrap(), copy);
        fs::remove_file(copy_of(&path)).unwrap();
        let fault = segment.index_copy_fault().unwrap();
        assert_eq!(fault, Some(CopyFault::Missing));
        assert_eq!(fs::read(&path).unwrap(), intact);
    }
}

/// If the start or the index of the segment is damaged, before it was opened or since, its copy is all there is.
#[test]
fn the_copy_of_a_damaged_index_is_never_touched() {
    for version in VERSIONS {
        let directory = tempdir().unwrap();
        let path = directory.path().join("00000000000000000001.seg");
        let intact = with_copy(&path, version);
        let copy = fs::read(copy_of(&path)).unwrap();
        let opened_before = Segment::open(&path).unwrap();
        let header_bytes = if version == 1 { 12 } else { 88 };
        for position in (0..header_bytes).chain(index_range(&intact).start..intact.len()) {
            let mut bytes = intact.clone();
            bytes[position] ^= 0x01;
            fs::write(&path, &bytes).unwrap();
            let segment = Segment::open(&path).unwrap();
            assert_eq!(segment.index_copy_fault().unwrap(), None);
            assert!(segment.write_index_copy().is_err());
            // This one differs from the copy, but it can't be written from what is there now.
            let fault = opened_before.index_copy_fault().unwrap();
            assert_eq!(fault, Some(CopyFault::Different));
            let error = opened_before.write_index_copy().unwrap_err();
            assert!(matches!(error, StorageError::Damaged { .. }), "{error}");
            assert_eq!(fs::read(copy_of(&path)).unwrap(), copy);
        }
    }
}

/// This build can't tell what a copy in a newer format holds.
#[test]
fn the_copy_of_a_later_version_is_left_alone() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("00000000000000000001.seg");
    with_copy(&path, 2);
    let mut copy = fs::read(copy_of(&path)).unwrap();
    copy[4..8].copy_from_slice(&9_u32.to_le_bytes());
    let checksum = crc32fast::hash(&copy[..28]);
    copy[28..32].copy_from_slice(&checksum.to_le_bytes());
    fs::write(copy_of(&path), &copy).unwrap();
    let segment = Segment::open(&path).unwrap();
    assert_eq!(segment.index_copy_fault().unwrap(), None);
}

/// Reads that the disk can't do, in a segment or in the copy of its index.
#[cfg(all(unix, feature = "test-hooks"))]
mod read_faults {
    use std::{fs, path::Path};

    use nova_storage::{
        CopyFault, Segment, StorageError,
        read_faults::{Failing, fail_reads},
    };
    use tempfile::tempdir;

    use super::{copy_of, with_copy};
    use crate::layout::{NEWEST, assert_holds, index_range, sample};

    /// Where the copy's parts of the segment start, after its header.
    const COPY_HEADER_BYTES: u64 = 32;

    fn is_unreadable(error: &StorageError, file: &Path) -> bool {
        matches!(error, StorageError::Io { path, source } if path == file && source.raw_os_error() == Some(5))
    }

    /// A copy that the disk can't read, in its parts or in its checksum, can't be trusted, so it is written again,
    /// and the new one can be read.
    #[test]
    fn a_copy_that_the_disk_cant_read_is_written_again() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("00000000000000000001.seg");
        with_copy(&path, NEWEST);
        let segment = Segment::open(&path).unwrap();
        let len = fs::metadata(copy_of(&path)).unwrap().len();
        for bytes in [COPY_HEADER_BYTES..COPY_HEADER_BYTES + 1, len - 4..len] {
            let fault = fail_reads(&copy_of(&path), bytes, Failing::Always);
            assert_eq!(
                segment.index_copy_fault().unwrap(),
                Some(CopyFault::Different)
            );
            assert_eq!(fault.failed(), 1);
            segment.write_index_copy().unwrap();
            assert_eq!(segment.index_copy_fault().unwrap(), None);
            assert_eq!(fault.failed(), 1);
        }
    }

    /// The segment itself failing to read says nothing about the copy, which is left as it is.
    #[test]
    fn a_segment_the_disk_cant_read_leaves_its_copy_alone() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("00000000000000000001.seg");
        with_copy(&path, NEWEST);
        let segment = Segment::open(&path).unwrap();
        let copy = fs::read(copy_of(&path)).unwrap();
        let _fault = fail_reads(&path, 0..1, Failing::Always);
        let error = segment.index_copy_fault().unwrap_err();
        assert!(is_unreadable(&error, &path), "{error}");
        assert_eq!(fs::read(copy_of(&path)).unwrap(), copy);
    }

    /// An index that the disk can't read is taken from the copy, as a damaged one is. If the copy can't be read
    /// either, the segment doesn't open, rather than open without its points.
    #[test]
    fn an_index_the_disk_cant_read_is_taken_from_the_copy_if_that_can_be_read() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("00000000000000000001.seg");
        let intact = with_copy(&path, NEWEST);
        let index = index_range(&intact);
        let index = index.start as u64..index.end as u64;
        let _index_fault = fail_reads(&path, index, Failing::Always);
        let segment = Segment::open(&path).unwrap();
        assert!(segment.uses_index_copy());
        assert_holds(&segment, &sample());
        drop(segment);

        let _copy_fault = fail_reads(
            &copy_of(&path),
            COPY_HEADER_BYTES..COPY_HEADER_BYTES + 1,
            Failing::Always,
        );
        let error = Segment::open(&path).unwrap_err();
        assert!(is_unreadable(&error, &path), "{error}");
    }
}
