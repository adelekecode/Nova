//! A segment whose start or index is damaged opens from the copy of its index with exactly its points, or not at all.
//! A copy that is damaged as well, or that belongs to another segment, is never taken for the right one. Without its
//! segment, a store opens anyway and says that the segment is missing, whatever length the copy claims for it.

#![no_main]

use std::fs;

use libfuzzer_sys::fuzz_target;
use nova_fuzz::{
    Input, claim_segment_len,
    layout::{self, PLAIN, VERSIONS},
    write_file,
};
use nova_storage::{Segment, SegmentStore, StorageError};

/// The header of a copy, before its checksum.
const FIELDS: usize = 28;

fuzz_target!(|input: &[u8]| {
    let mut input = Input(input);
    let version = VERSIONS[usize::from(input.byte()) % VERSIONS.len()];
    let series = layout::sample();
    let mut segment = layout::segment(version, &series, &PLAIN);
    let blocks = layout::blocks_range(&segment);
    let index = layout::index_range(&segment);
    let head = segment[..blocks.start].to_vec();
    let tail = segment[blocks.end..].to_vec();
    let segment_len = segment.len() as u64;

    // Damage only ever touches the start or what follows the blocks, so the blocks stay readable.
    let at = |input: &mut Input, len: usize| usize::try_from(input.number()).unwrap_or(0) % len;
    let damage = input.byte() % 5;
    match damage {
        0 => {
            let position = at(&mut input, blocks.start);
            segment[position] ^= input.byte() | 1;
        }
        1 => {
            let position = index.start + at(&mut input, index.len());
            segment[position] ^= input.byte() | 1;
        }
        2 => {
            let len = blocks.end + at(&mut input, segment.len() - blocks.end);
            segment.truncate(len);
        }
        _ => {}
    }
    let is_damaged = damage != 3;

    let kind = input.byte();
    let (mut copy, mut is_pristine) = if kind == 255 {
        (input.0.to_vec(), false)
    } else {
        copy(&mut input, kind, segment_len, &head, &tail)
    };
    if kind != 255 && kind & 128 != 0 {
        // Any length, believed: every checksum is right, also that of the segment's own header in the copy.
        claim_segment_len(version, &mut copy, input.number());
        is_pristine = false;
    }
    if damage == 4 {
        let path = write_file("00000000000000000001.index", &copy);
        let directory = path.parent().expect("a file has a directory");
        fs::write(directory.join("MANIFEST"), layout::manifest(1, 0, &[1]))
            .expect("write the manifest");
        let store = SegmentStore::open(directory).expect("a store opens without a segment");
        let [unusable] = store.unusable() else {
            panic!("{:?}", store.unusable());
        };
        assert!(
            matches!(&unusable.error, StorageError::MissingSegment(_)),
            "{}",
            unusable.error
        );
        // A copy as it was written still tells what the segment held.
        assert!(!is_pristine || unusable.index.is_some());
        return;
    }
    let path = write_file("00000000000000000001.seg", &segment);
    fs::write(path.with_extension("index"), &copy).expect("write the copy");

    let opened = Segment::open(&path);
    if !is_damaged {
        // The copy isn't even read.
        let segment = opened.expect("an intact segment opens");
        assert!(!segment.uses_index_copy());
        layout::assert_holds(&segment, &series);
        return;
    }
    match opened {
        Ok(opened) => {
            // Only the copy can have given its index.
            assert!(opened.uses_index_copy());
            if is_pristine {
                layout::assert_holds(&opened, &series);
            } else {
                read_all(&opened);
            }
        }
        // A copy that is as it was written always helps, unless the damage turned the segment into one of a newer
        // version, which is no damage.
        Err(error) => assert!(
            !is_pristine || matches!(error, StorageError::UnsupportedVersion { .. }),
            "{error}"
        ),
    }
});

/// Builds a copy of the index from the parts of the segment, mostly as it is written, but with changes that the input
/// chooses. Also returns whether there are none.
fn copy(input: &mut Input, kind: u8, len: u64, head: &[u8], tail: &[u8]) -> (Vec<u8>, bool) {
    let mut fields = [0; FIELDS];
    fields[..4].copy_from_slice(b"NVIX");
    fields[4..8].copy_from_slice(&1_u32.to_le_bytes());
    fields[8..16].copy_from_slice(&len.to_le_bytes());
    fields[16..20].copy_from_slice(
        &u32::try_from(head.len())
            .expect("a short start")
            .to_le_bytes(),
    );
    fields[20..28].copy_from_slice(&(tail.len() as u64).to_le_bytes());
    let original = fields;
    // The lengths are what a reader has to be most careful about.
    if kind & 1 != 0 {
        fields[8..16].copy_from_slice(&input.number().to_le_bytes());
    }
    if kind & 2 != 0 {
        fields[16..20].copy_from_slice(&input.number().to_le_bytes()[..4]);
    }
    if kind & 4 != 0 {
        fields[20..28].copy_from_slice(&input.number().to_le_bytes());
    }
    if kind & 8 != 0 {
        input.edits().apply(&mut fields);
    }
    let mut body = [head, tail].concat();
    let is_edited = input.edits().apply(&mut body);
    if kind & 16 != 0 {
        // A part that is too short or too long.
        let len = usize::try_from(input.number() % (body.len() as u64 * 2 + 1)).unwrap_or(0);
        body.resize(len, input.byte());
    }
    let mut header_checksum = crc32fast::hash(&fields);
    let mut checksum = crc32fast::hash(&body);
    if kind & 32 != 0 {
        header_checksum ^= u32::from(input.byte()) | 1;
    }
    if kind & 64 != 0 {
        checksum ^= u32::from(input.byte()) | 1;
    }
    let is_pristine = fields == original && !is_edited && kind & (16 | 32 | 64) == 0;
    let copy = [
        &fields[..],
        &header_checksum.to_le_bytes(),
        &body,
        &checksum.to_le_bytes(),
    ]
    .concat();
    (copy, is_pristine)
}

/// Reads every block. Each one gives its points or says that it is damaged.
fn read_all(segment: &Segment) {
    for series in segment.series() {
        for block in series.blocks(i64::MIN, i64::MAX) {
            match block.read() {
                Ok(points) => assert_eq!(points.len() as u64, u64::from(block.stats().count)),
                Err(StorageError::DamagedBlock(_)) => {}
                Err(error) => panic!("{error}"),
            }
        }
    }
}
