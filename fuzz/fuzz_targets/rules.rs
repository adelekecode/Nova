//! Retention rules must be read exactly as they were stored, or not at all. A wrong one deletes data.

#![no_main]

use std::str;

use libfuzzer_sys::fuzz_target;
use nova_fuzz::{Input, contents, layout, write_file};
use nova_storage::{
    RollupFunctions, RollupOutput, StoredRollup, StoredRule, StoredRules, load_rules, store_rules,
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
        [&layout::header(*b"NVRL", version), input.0, &checksum].concat()
    };
    let path = write_file("RULES", &file);
    let directory = path.parent().expect("a file has a directory");
    let Some(rules) = read(&file) else {
        let error = load_rules(directory).expect_err("the file is not intact");
        assert!(
            matches!(error.code(), "CORRUPT" | "UNSUPPORTED_VERSION"),
            "{error}"
        );
        assert_eq!(contents(&path), file);
        return;
    };
    assert_eq!(load_rules(directory).expect("the file is intact"), rules);

    // There is only one way to store the same rules.
    store_rules(directory, &rules).expect("store the rules");
    assert_eq!(contents(&path), file);
});

/// Reads the file as RFCs 0008 and 0019 describe it, or returns `None` if any part of it is wrong.
fn read(file: &[u8]) -> Option<StoredRules> {
    let header = |version| layout::header(*b"NVRL", version);
    let has_kinds = file.starts_with(&header(2));
    let body = file.strip_prefix(&header(if has_kinds { 2 } else { 1 })[..])?;
    let (mut body, checksum) = body.split_last_chunk()?;
    if u32::from_le_bytes(*checksum) != crc32fast::hash(body) {
        return None;
    }
    let mut rules = StoredRules::default();
    if has_kinds {
        let (next, rest) = body.split_first_chunk()?;
        rules.next_rollup = u64::from_le_bytes(*next);
        body = rest;
    }
    let (mut last_kind, mut last_position) = (0, None);
    while !body.is_empty() {
        if has_kinds {
            let (&kind, rest) = body.split_first()?;
            body = rest;
            // First the limits, then the rollups, then the default limit, then the positions of rollups.
            if kind < last_kind {
                return None;
            }
            last_kind = kind;
            match kind {
                1 => (),
                2 => {
                    let (rollup, rest) = read_rollup(body)?;
                    rules.rollups.push(rollup);
                    body = rest;
                    continue;
                }
                3 if rules.default_ms.is_none() => {
                    let (default, rest) = body.split_first_chunk()?;
                    rules.default_ms = Some(u64::from_le_bytes(*default));
                    body = rest;
                    continue;
                }
                4 => {
                    let (number, rest) = body.split_first_chunk()?;
                    let (set_at, rest) = rest.split_first_chunk()?;
                    let number = u64::from_le_bytes(*number);
                    // In the order of the rollups, each at most once, and only those that have one.
                    if last_position.is_some_and(|last| last >= number) || *set_at == [0; 8] {
                        return None;
                    }
                    last_position = Some(number);
                    let mut rollups = rules.rollups.iter_mut();
                    let rollup = rollups.find(|rollup| rollup.number == number)?;
                    rollup.set_at = u64::from_le_bytes(*set_at);
                    body = rest;
                    continue;
                }
                _ => return None,
            }
        }
        let (retention, rest) = body.split_first_chunk()?;
        let (len, rest) = rest.split_first_chunk()?;
        let (selector, rest) = rest.split_at_checked(u32::from_le_bytes(*len) as usize)?;
        rules.limits.push(StoredRule {
            selector: str::from_utf8(selector).ok()?.to_owned(),
            retention_ms: u64::from_le_bytes(*retention),
        });
        body = rest;
    }
    // Each number is higher than the one before, and the next one is higher than all. Without rollups, it is zero.
    let mut least = 0;
    for rollup in &rules.rollups {
        if rollup.number < least {
            return None;
        }
        least = rollup.number.checked_add(1)?;
    }
    let is_next_right = if rules.rollups.is_empty() {
        rules.next_rollup == 0
    } else {
        rules.next_rollup >= least
    };
    // Only what needs this version is stored in it.
    let is_needed = !rules.rollups.is_empty() || rules.default_ms.is_some();
    (is_next_right && is_needed == has_kinds).then_some(rules)
}

/// Reads a rollup after its kind, and returns the rest too.
fn read_rollup(entry: &[u8]) -> Option<(StoredRollup, &[u8])> {
    let (number, entry) = entry.split_first_chunk()?;
    let (&removed, entry) = entry.split_first()?;
    let (width, entry) = entry.split_first_chunk()?;
    let (retention, entry) = entry.split_first_chunk()?;
    let (created, entry) = entry.split_first_chunk()?;
    let (bits, entry) = entry.split_first_chunk()?;
    let (&output, entry) = entry.split_first()?;
    let (selector, entry) = read_text(entry)?;
    let (name, entry) = read_text(entry)?;
    let bits = u32::from_le_bytes(*bits);
    let known = [
        (1, RollupFunctions::MIN),
        (2, RollupFunctions::MAX),
        (4, RollupFunctions::SUM),
        (8, RollupFunctions::COUNT),
        (16, RollupFunctions::AVG),
    ];
    // Named series have any functions except the average, and a single series has exactly one.
    let (output, fits) = match output {
        0 => (RollupOutput::Named, (1..16).contains(&bits)),
        1 => (RollupOutput::Series, bits < 32 && bits.count_ones() == 1),
        _ => return None,
    };
    let functions = known.into_iter().filter(|(bit, _)| bits & bit != 0);
    let rollup = StoredRollup {
        number: u64::from_le_bytes(*number),
        is_removed: removed == 1,
        width_ms: u64::from_le_bytes(*width),
        retention_ms: u64::from_le_bytes(*retention),
        created: i64::from_le_bytes(*created),
        set_at: 0,
        functions: functions.fold(RollupFunctions::default(), |all, (_, one)| all.with(one)),
        output,
        selector,
        name,
    };
    let is_right = removed <= 1 && rollup.width_ms > 0 && fits;
    is_right.then_some((rollup, entry))
}

fn read_text(bytes: &[u8]) -> Option<(String, &[u8])> {
    let (len, bytes) = bytes.split_first_chunk()?;
    let (text, rest) = bytes.split_at_checked(u32::from_le_bytes(*len) as usize)?;
    Some((str::from_utf8(text).ok()?.to_owned(), rest))
}
