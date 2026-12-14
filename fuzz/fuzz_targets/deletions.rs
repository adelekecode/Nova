//! Deletions must be read exactly as they were stored, or not at all. A wrong one hides and removes other points,
//! and without one, deleted points would be visible again.

#![no_main]

use std::str;

use libfuzzer_sys::fuzz_target;
use nova_fuzz::{Input, contents, layout, write_file};
use nova_storage::{StoredDeletion, StoredTarget, load_deletions, store_deletions};

fuzz_target!(|input: &[u8]| {
    let mut input = Input(input);
    let kind = input.byte();
    let version = u32::from(input.byte() % 8 == 7) + 1;

    // Three in four files have correct checksums.
    let file = if kind % 4 == 3 {
        input.0.to_vec()
    } else {
        let checksum = crc32fast::hash(input.0).to_le_bytes();
        [&layout::header(*b"NVDL", version), input.0, &checksum].concat()
    };
    let path = write_file("DELETIONS", &file);
    let directory = path.parent().expect("a file has a directory");
    let Some(deletions) = read(&file) else {
        let error = load_deletions(directory).expect_err("the file is not intact");
        assert!(
            matches!(error.code(), "CORRUPT" | "UNSUPPORTED_VERSION"),
            "{error}"
        );
        assert_eq!(contents(&path), file);
        return;
    };
    assert_eq!(
        load_deletions(directory).expect("the file is intact"),
        Some(deletions.clone())
    );

    // There is only one way to store the same deletions.
    store_deletions(directory, &deletions).expect("store the deletions");
    assert_eq!(contents(&path), file);
});

/// Reads the file as the RFC about deleting points describes it, or returns `None` if any part of it is wrong.
fn read(file: &[u8]) -> Option<Vec<StoredDeletion>> {
    let body = file.strip_prefix(&layout::header(*b"NVDL", 1)[..])?;
    let (mut body, checksum) = body.split_last_chunk()?;
    if u32::from_le_bytes(*checksum) != crc32fast::hash(body) {
        return None;
    }
    let mut deletions = Vec::new();
    // Each applies to at least as many logs and segments as the one before.
    let mut least = (0, 0);
    while !body.is_empty() {
        let (numbers, rest) = body.split_first_chunk::<40>()?;
        let (numbers, _) = numbers.as_chunks();
        let number = |index: usize| u64::from_le_bytes(numbers[index]);
        let time = |index: usize| i64::from_le_bytes(numbers[index]);
        let (&kind, rest) = rest.split_first()?;
        let (len, rest) = rest.split_first_chunk()?;
        let (text, rest) = rest.split_at_checked(u32::from_le_bytes(*len) as usize)?;
        let text = str::from_utf8(text).ok()?.to_owned();
        let (first_log, first_segment) = (number(0), number(1));
        if kind > 1 || time(3) > time(4) || first_log < least.0 || first_segment < least.1 {
            return None;
        }
        least = (first_log, first_segment);
        deletions.push(StoredDeletion {
            first_log,
            first_segment,
            time: time(2),
            start: time(3),
            end: time(4),
            target: if kind == 0 {
                StoredTarget::Series(text)
            } else {
                StoredTarget::Matching(text)
            },
        });
        body = rest;
    }
    Some(deletions)
}
