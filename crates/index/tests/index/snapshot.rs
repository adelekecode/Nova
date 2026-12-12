//! Snapshots: durability of identifiers, exact layout, and damage.

use std::{fs, path::Path};

use nova_index::{IndexError, IndexLimits, SeriesIndex};
use nova_types::SeriesId;
use tempfile::tempdir;

use crate::key;

/// Holds series 0 and 2. Series 1 and 3 were removed.
fn sample() -> SeriesIndex {
    let mut index = SeriesIndex::default();
    index.get_or_create(&key("cpu", &[])).unwrap();
    let second = index.get_or_create(&key("cpu", &[("host", "a")])).unwrap();
    index
        .get_or_create(&key("mem", &[("region", "são"), ("host", "b")]))
        .unwrap();
    let last = index.get_or_create(&key("disk", &[])).unwrap();
    index.remove(second);
    index.remove(last);
    index
}

/// Encodes a snapshot as `FORMAT.md` describes it, independently of the implementation.
fn encode(version: u32, next_id: u64, count: u64, series: &[Vec<u8>]) -> Vec<u8> {
    let mut header = b"NVIX".to_vec();
    header.extend(version.to_le_bytes());
    let header_checksum = crc32fast::hash(&header);
    header.extend(header_checksum.to_le_bytes());

    let mut body = next_id.to_le_bytes().to_vec();
    body.extend(count.to_le_bytes());
    body.extend(series.concat());
    let checksum = crc32fast::hash(&body);
    [header, body, checksum.to_le_bytes().to_vec()].concat()
}

/// Encodes a series from its identifier and its texts: the metric, then label names and values.
fn series(id: u64, texts: &[&[u8]]) -> Vec<u8> {
    let length = |len: usize| u8::try_from(len).unwrap();
    let mut bytes = id.to_le_bytes().to_vec();
    for (position, text) in texts.iter().enumerate() {
        bytes.push(length(text.len()));
        bytes.extend(*text);
        if position == 0 {
            bytes.push(length(texts.len() / 2));
        }
    }
    bytes
}

fn load_bytes(path: &Path, bytes: &[u8]) -> Result<SeriesIndex, IndexError> {
    fs::write(path, bytes).unwrap();
    SeriesIndex::load(path, IndexLimits::default())
}

#[test]
fn identifiers_survive_a_restart_and_are_never_reused() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("index");
    sample().save(&path).unwrap();

    let mut index = SeriesIndex::load(&path, IndexLimits::default()).unwrap();

    assert_eq!((index.len(), index.tombstones()), (2, 0));
    assert_eq!(index.key(SeriesId(0)), Some(&key("cpu", &[])));
    let labels = [("host", "b"), ("region", "são")];
    assert_eq!(index.id(&key("mem", &labels)), Some(SeriesId(2)));
    assert_eq!(index.key(SeriesId(1)), None);
    assert_eq!(index.key(SeriesId(3)), None);
    let recreated = index.get_or_create(&key("disk", &[])).unwrap();
    assert_eq!(recreated, SeriesId(4));
}

#[test]
fn layout_is_as_documented() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("index");
    let empty = SeriesIndex::default();
    empty.save(&path).unwrap();
    assert_eq!(fs::read(&path).unwrap(), encode(1, 0, 0, &[]));
    assert!(load_bytes(&path, &encode(1, 0, 0, &[])).unwrap().is_empty());

    sample().save(&path).unwrap();
    let expected = [
        series(0, &[b"cpu"]),
        series(2, &[b"mem", b"host", b"b", b"region", "são".as_bytes()]),
    ];
    assert_eq!(fs::read(&path).unwrap(), encode(1, 4, 2, &expected));
}

#[test]
fn damage_to_any_byte_is_an_error() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("index");
    sample().save(&path).unwrap();
    let intact = fs::read(&path).unwrap();
    load_bytes(&path, &intact).unwrap();

    for position in 0..intact.len() {
        for flipped in [0x01, 0x80, 0xFF] {
            let mut damaged = intact.clone();
            damaged[position] ^= flipped;
            let error = load_bytes(&path, &damaged).unwrap_err();
            assert_eq!(error.code(), "CORRUPT", "byte {position} ^ {flipped}");
        }
        let error = load_bytes(&path, &intact[..position]).unwrap_err();
        assert_eq!(error.code(), "CORRUPT", "cut at {position}");
    }
    let error = load_bytes(&path, &[&intact[..], &[0]].concat()).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "index snapshot {} is damaged: there is data after the end",
            path.display()
        )
    );
}

#[test]
fn invalid_contents_are_refused_despite_a_valid_checksum() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("index");
    let cpu = |id| series(id, &[b"cpu"]);
    let mem = |id| series(id, &[b"mem"]);
    let order = "series identifiers are out of order";
    let labels = "invalid labels";
    for (next_id, count, contents, expected) in [
        (5, 2, vec![cpu(2), mem(1)], order),
        (5, 2, vec![cpu(2), mem(2)], order),
        (2, 1, vec![cpu(2)], order),
        (5, 2, vec![cpu(1), cpu(2)], "a series is listed twice"),
        (5, 2, vec![cpu(1)], "the file is cut short"),
        (5, u64::MAX, vec![], "the file is cut short"),
        (5, 1, vec![series(1, &[b"a b"])], "invalid metric name"),
        (5, 1, vec![series(1, &[b""])], "invalid metric name"),
        (5, 1, vec![series(1, &[b"\xFF"])], "text is not UTF-8"),
        (5, 1, vec![series(1, &[b"cpu", b"1x", b"v"])], labels),
        (5, 1, vec![series(1, &[b"cpu", b"x", b""])], labels),
        (
            5,
            1,
            vec![series(1, &[b"cpu", b"x", b"1", b"x", b"2"])],
            labels,
        ),
        (u64::MAX, 0, vec![], "the next identifier is out of range"),
    ] {
        let bytes = encode(1, next_id, count, &contents);
        match load_bytes(&path, &bytes) {
            Err(IndexError::Damaged { reason, .. }) => assert_eq!(reason, expected),
            other => panic!("expected {expected:?}, got {other:?}"),
        }
    }
}

#[test]
fn newer_formats_are_not_mistaken_for_damage() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("index");
    let error = load_bytes(&path, &encode(2, 0, 0, &[])).unwrap_err();
    assert!(matches!(
        error,
        IndexError::UnsupportedVersion { version: 2, .. }
    ));
    assert_eq!(error.code(), "UNSUPPORTED_VERSION");
}

#[test]
fn missing_snapshot_is_not_an_empty_index() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("index");
    let error = SeriesIndex::load(&path, IndexLimits::default()).unwrap_err();
    assert_eq!(error.code(), "IO");
}

#[test]
fn a_failed_save_keeps_the_old_snapshot() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("index");
    let temporary = directory.path().join("index.tmp");
    sample().save(&path).unwrap();
    let old = fs::read(&path).unwrap();

    // A directory in the way makes it impossible to create the temporary file.
    fs::create_dir(&temporary).unwrap();
    let error = SeriesIndex::default().save(&path).unwrap_err();
    assert_eq!(error.code(), "IO");
    assert_eq!(fs::read(&path).unwrap(), old);
    fs::remove_dir(&temporary).unwrap();

    // Here the temporary file is complete, but cannot replace a directory.
    let occupied = directory.path().join("occupied");
    fs::create_dir(&occupied).unwrap();
    sample().save(&occupied).unwrap_err();
    assert!(!directory.path().join("occupied.tmp").exists());
}

#[test]
fn leftovers_of_an_interrupted_save_are_replaced() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("index");
    let temporary = directory.path().join("index.tmp");
    sample().save(&path).unwrap();
    fs::write(&temporary, [0xAA; 1_000]).unwrap();

    let mut index = SeriesIndex::load(&path, IndexLimits::default()).unwrap();
    index.get_or_create(&key("disk", &[])).unwrap();
    index.save(&path).unwrap();

    let index = SeriesIndex::load(&path, IndexLimits::default()).unwrap();
    assert_eq!(index.len(), 3);
    assert!(!temporary.exists());
}

#[test]
fn lowering_a_limit_does_not_prevent_loading() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("index");
    sample().save(&path).unwrap();
    let limits = IndexLimits {
        series: 1,
        ..IndexLimits::default()
    };

    let mut index = SeriesIndex::load(&path, limits).unwrap();

    assert_eq!(index.len(), 2);
    index.get_or_create(&key("cpu", &[])).unwrap();
    let error = index.get_or_create(&key("disk", &[])).unwrap_err();
    assert_eq!(error.code(), "SERIES_LIMIT");
}
