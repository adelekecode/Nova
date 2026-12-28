//! A store must open exactly as its manifest says, or not at all. Segments that are missing are named.

#![no_main]

use std::{fs, path::Path};

use libfuzzer_sys::fuzz_target;
use nova_fuzz::{Input, contents, layout, write_file};
use nova_storage::{MAX_START_NUMBER, RequiredFiles, SegmentStore, StorageError};

/// Most segment files to create for one input.
const MAX_FILES: usize = 16;
/// The highest generation of a manifest, far above any that a store gets to.
const MAX_GENERATION: u64 = 1 << 60;

/// What an intact manifest says: the files that must exist, the generation, the first log, the live segments, and the
/// rollups.
type State = (u32, u64, u64, Vec<u64>, Vec<layout::Rollup>);

fuzz_target!(|input: &[u8]| {
    let mut input = Input(input);
    let kind = input.byte();
    let version = u32::from(input.byte() % 5);
    let absent = usize::from(input.byte());

    // Three in four manifests have correct checksums.
    let manifest = if kind % 4 == 3 {
        input.0.to_vec()
    } else {
        let checksum = crc32fast::hash(input.0).to_le_bytes();
        [&layout::header(*b"NVMF", version), input.0, &checksum].concat()
    };
    let path = write_file("MANIFEST", &manifest);
    let directory = path.parent().expect("a file has a directory");
    let expected = read(&manifest);

    let first_log = SegmentStore::read_first_log(directory);
    assert_eq!(
        first_log.ok(),
        expected.as_ref().map(|(_, _, first_log, ..)| *first_log)
    );
    let Some((files, generation, first_log, segments, rollups)) = expected else {
        let error = SegmentStore::open(directory).expect_err("the manifest is not intact");
        assert!(
            matches!(error.code(), "CORRUPT" | "UNSUPPORTED_VERSION"),
            "{error}"
        );
        assert_eq!(contents(&path), manifest);
        return;
    };

    let names: Vec<_> = segments
        .iter()
        .map(|number| directory.join(format!("{number:020}.seg")))
        .collect();
    let (mut present, mut missing) = (Vec::new(), Vec::new());
    for (position, name) in names.into_iter().enumerate() {
        if position < MAX_FILES && position != absent {
            fs::write(&name, layout::segment(1, &[], &layout::PLAIN)).expect("write a segment");
            present.push(name);
        } else {
            missing.push(name);
        }
    }
    // A missing segment doesn't stop the store from opening. It is listed, and keeps its place in the manifest, which
    // the checks of the next manifest below show.
    let mut store = SegmentStore::open(directory).expect("the manifest is intact");
    let listed: Vec<_> = store
        .unusable()
        .iter()
        .map(|segment| {
            assert!(
                matches!(&segment.error, StorageError::MissingSegment(path) if *path == segment.path),
                "{}",
                segment.error
            );
            assert!(segment.index.is_none());
            segment.path.as_path()
        })
        .collect();
    assert_eq!(listed, missing);
    assert_eq!(
        (store.generation(), store.first_log()),
        (generation, first_log)
    );
    for (bit, file) in [
        (1, RequiredFiles::DELETIONS),
        (2, RequiredFiles::RULES),
        (4, RequiredFiles::DESCRIPTIONS),
        (8, RequiredFiles::GAPS),
    ] {
        assert_eq!(store.required_files().contains(file), files & bit != 0);
    }
    let found = store.rollups().iter().map(|found| {
        (
            found.number,
            found.done_segments,
            found.complete,
            found.frozen,
        )
    });
    assert_eq!(found.collect::<Vec<_>>(), rollups);
    let found: Vec<_> = store
        .segments()
        .iter()
        .map(|segment| segment.path())
        .collect();
    assert_eq!(found, present);
    assert!(store.orphans().is_empty());

    commit(&mut store, files, &path, &manifest, &segments, &rollups);
});

/// Reads a manifest as RFCs 0001 and 0019 describe it, or returns `None` if any part of it is wrong.
fn read(manifest: &[u8]) -> Option<State> {
    let body_of = |version| manifest.strip_prefix(&layout::header(*b"NVMF", version)[..]);
    let body = body_of(1).or_else(|| body_of(2)).or_else(|| body_of(3))?;
    let (body, checksum) = body.split_last_chunk()?;
    // Later versions start with the files that the database needs. There are four, and it needs at least one.
    let (files, fields) = if body_of(1).is_some() {
        (0, body)
    } else {
        let (files, fields) = body.split_first_chunk()?;
        let files = u32::from_le_bytes(*files);
        (1..16).contains(&files).then_some((files, fields))?
    };
    let (numbers, rest) = fields.as_chunks();
    let numbers: Vec<_> = numbers
        .iter()
        .map(|number| u64::from_le_bytes(*number))
        .collect();
    let [generation, first_log, segments @ ..] = &numbers[..] else {
        return None;
    };
    // The third version has the number of segments, and ends with at least one rollup.
    let (segments, rollups) = if body_of(3).is_some() {
        let (&count, rest) = segments.split_first()?;
        rest.split_at_checked(usize::try_from(count).ok()?)?
    } else {
        (segments, &[][..])
    };
    let (rollups, left) = rollups.as_chunks();
    let rollups: Vec<_> = rollups
        .iter()
        .map(|&[number, done, complete, frozen]| {
            (number, done, complete.cast_signed(), frozen.cast_signed())
        })
        .collect();
    let are_rollups_right = rollups.is_empty() != body_of(3).is_some()
        && left.is_empty()
        && (rollups.is_empty() || files & 2 != 0)
        && rollups.is_sorted_by(|earlier, later| earlier.0 < later.0)
        && rollups
            .iter()
            .all(|rollup| rollup.1 <= segments.len() as u64);
    let mut sorted = segments.to_vec();
    sorted.sort_unstable();
    let is_intact = u32::from_le_bytes(*checksum) == crc32fast::hash(body)
        && rest.is_empty()
        && are_rollups_right
        && *generation <= MAX_GENERATION
        && segments.iter().all(|number| *number <= MAX_START_NUMBER)
        && sorted.is_sorted_by(|earlier, later| earlier < later);
    is_intact.then(|| (files, *generation, *first_log, segments.to_vec(), rollups))
}

/// The next manifest must follow from this one, or leave it alone.
fn commit(
    store: &mut SegmentStore,
    files: u32,
    path: &Path,
    manifest: &[u8],
    segments: &[u64],
    rollups: &[layout::Rollup],
) {
    let (generation, first_log) = (store.generation(), store.first_log());
    if let Some(earlier) = first_log.checked_sub(1) {
        assert!(store.commit(&[], earlier).is_err());
        assert_eq!(contents(path), manifest);
    }
    let next_log = first_log.saturating_add(1);
    if store.commit(&[], next_log).is_ok() {
        assert_eq!(
            contents(path),
            layout::manifest_with_rollups(files, generation + 1, next_log, segments, rollups)
        );
    } else {
        assert_eq!(generation, MAX_GENERATION);
        assert_eq!(contents(path), manifest);
    }
}
