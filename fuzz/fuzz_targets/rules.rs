//! Retention rules must be read exactly as they were stored, or not at all. A wrong one deletes data.

#![no_main]

use std::str;

use libfuzzer_sys::fuzz_target;
use nova_fuzz::{Input, contents, layout, write_file};
use nova_storage::{StoredRule, StoredRules, load_rules, store_rules};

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

/// Reads the file as RFC 0008 describes it, or returns `None` if any part of it is wrong.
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
        // RFC 0019 describes this version. Without rollups, it is only there for the default limit, which is last.
        body = body.strip_prefix(&[0; 8])?;
        let (default, rest) = body.split_last_chunk().map(|(rest, last)| (last, rest))?;
        rules.default_ms = Some(u64::from_le_bytes(*default));
        body = rest.strip_suffix(&[3])?;
    }
    while !body.is_empty() {
        if has_kinds {
            body = body.strip_prefix(&[1])?;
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
    Some(rules)
}
