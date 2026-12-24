//! Deletions must be read exactly as they were stored, or not at all. A wrong one hides and removes other points,
//! and without one, deleted points would be visible again.

#![no_main]

use std::str;

use libfuzzer_sys::fuzz_target;
use nova_fuzz::{Input, contents, layout, write_file};
use nova_storage::{
    DeletedValues, RollupFunctions, RollupOutput, StoredDeletion, StoredTarget, load_deletions,
    store_deletions,
};

fuzz_target!(|input: &[u8]| {
    let mut input = Input(input);
    let kind = input.byte();
    let version = [1, 1, 1, 2, 2, 2, 2, 3][usize::from(input.byte() % 8)];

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

/// Reads the file as RFCs 0013 and 0019 describe it, or returns `None` if any part of it is wrong.
fn read(file: &[u8]) -> Option<Vec<StoredDeletion>> {
    let has_rollups = file.starts_with(&layout::header(*b"NVDL", 2));
    let version = if has_rollups { 2 } else { 1 };
    let body = file.strip_prefix(&layout::header(*b"NVDL", version)[..])?;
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
        let (text, mut rest) = rest.split_at_checked(u32::from_le_bytes(*len) as usize)?;
        let text = str::from_utf8(text).ok()?.to_owned();
        let mut rollups = Vec::new();
        if has_rollups {
            let (count, values) = rest.split_first_chunk()?;
            rest = values;
            for _ in 0..u32::from_le_bytes(*count) {
                let (values, after) = read_values(rest)?;
                rollups.push(values);
                rest = after;
            }
        }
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
            rollups,
        });
        body = rest;
    }
    // Only what needs the second version is stored in it.
    let is_needed = deletions
        .iter()
        .any(|deletion| !deletion.rollups.is_empty());
    (is_needed == has_rollups).then_some(deletions)
}

/// Reads the values that are deleted from one rollup, and returns the rest too.
fn read_values(entry: &[u8]) -> Option<(DeletedValues, &[u8])> {
    let (len, entry) = entry.split_first_chunk()?;
    let (name, entry) = entry.split_at_checked(u32::from_le_bytes(*len) as usize)?;
    let (bits, entry) = entry.split_first_chunk()?;
    let (start, entry) = entry.split_first_chunk()?;
    let (end, entry) = entry.split_first_chunk()?;
    let (&again, entry) = entry.split_first()?;
    let (bits, start) = (u32::from_le_bytes(*bits), i64::from_le_bytes(*start));
    let known = [
        (1, RollupFunctions::MIN),
        (2, RollupFunctions::MAX),
        (4, RollupFunctions::SUM),
        (8, RollupFunctions::COUNT),
        (16, RollupFunctions::AVG),
    ];
    let functions = known.into_iter().filter(|(bit, _)| bits & bit != 0);
    let values = DeletedValues {
        name: str::from_utf8(name).ok()?.to_owned(),
        functions: functions.fold(RollupFunctions::default(), |all, (_, one)| all.with(one)),
        start,
        end: i64::from_le_bytes(*end),
        recalculate_first: again & 1 != 0,
        recalculate_last: again & 2 != 0,
        output: if again & 4 == 0 {
            RollupOutput::Named
        } else {
            RollupOutput::Series
        },
    };
    let is_right = (1..32).contains(&bits) && start <= values.end && again < 8;
    is_right.then_some((values, entry))
}
