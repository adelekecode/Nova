//! The list of files in a backup must be read exactly as it was stored, or not at all.

#![no_main]

use std::{collections::HashSet, str};

use libfuzzer_sys::fuzz_target;
use nova_fuzz::{Input, contents, layout, write_file};
use nova_storage::{Backup, BackupEntry, BackupFile};

/// The paths that are valid, besides those of segments.
const FILES: [(&str, BackupFile); 5] = [
    ("RULES", BackupFile::Rules),
    ("DELETIONS", BackupFile::Deletions),
    ("DESCRIPTIONS", BackupFile::Descriptions),
    ("segments/MANIFEST", BackupFile::Manifest),
    ("GAPS", BackupFile::Gaps),
];
/// The version of a list with notes of gaps. Others have version 1.
const WITH_GAPS: u32 = 2;

fuzz_target!(|input: &[u8]| {
    let mut input = Input(input);
    let kind = input.byte();
    let version = match input.byte() {
        255 => 3,
        byte if byte % 8 == 7 => WITH_GAPS,
        _ => 1,
    };

    let file = match kind % 4 {
        3 => input.0.to_vec(),
        // Random bytes rarely have a valid path, so most inputs choose between some.
        0 => with_checksums(version, input.0),
        _ => with_checksums(version, &body(version, &mut input)),
    };
    let path = write_file("BACKUP", &file);
    let directory = path.parent().expect("a file has a directory");
    let Some(backup) = read(&file) else {
        let error = Backup::load(directory).expect_err("the file is not intact");
        assert!(
            matches!(error.code(), "CORRUPT" | "UNSUPPORTED_VERSION"),
            "{error}"
        );
        assert_eq!(contents(&path), file);
        return;
    };
    assert_eq!(Backup::load(directory).expect("the file is intact"), backup);
    for entry in &backup.files {
        let path = entry.file.path(directory);
        let inside = path.strip_prefix(directory).expect("a path in the backup");
        assert!(inside.components().count() <= 2 && !path.ends_with(".."));
    }

    // There is only one way to store the same list.
    backup.store(directory).expect("store the list");
    assert_eq!(contents(&path), file);
});

fn with_checksums(version: u32, body: &[u8]) -> Vec<u8> {
    let checksum = crc32fast::hash(body).to_le_bytes();
    [&layout::header(*b"NVBK", version), body, &checksum].concat()
}

fn text(body: &mut Vec<u8>, text: &[u8]) {
    let len = u16::try_from(text.len()).expect("the text is short");
    body.extend(len.to_le_bytes());
    body.extend(text);
}

/// Builds a list that is mostly valid.
fn body(version: u32, input: &mut Input) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend(input.number().to_le_bytes());
    body.extend(input.number().to_le_bytes());
    text(&mut body, input.bytes());
    body.extend(input.number().to_le_bytes());
    let count = input.byte() % 6;
    let wrong = input.byte() / 250;
    body.extend(u32::from(count + wrong).to_le_bytes());
    for position in 0..count {
        let kind = input.byte() % 8;
        let path = match kind {
            _ if position == 0 => b"segments/MANIFEST".to_vec(),
            0 => input.bytes().to_vec(),
            1..=4 => FILES[usize::from(kind) - 1].0.as_bytes().to_vec(),
            5 if version == WITH_GAPS => b"GAPS".to_vec(),
            _ => format!("segments/{:020}.seg", input.number()).into_bytes(),
        };
        text(&mut body, &path);
        body.extend(input.number().to_le_bytes());
        body.extend([input.byte(); 4]);
        body.extend(u32::from(input.byte() / 128).to_le_bytes());
    }
    if version == WITH_GAPS {
        body.extend(u64::from(input.byte() / 64).to_le_bytes());
    }
    if input.byte() % 8 == 7 {
        body.push(input.byte());
    }
    body
}

/// Takes bytes from the front of a list.
fn take<'a>(body: &mut &'a [u8], len: usize) -> Option<&'a [u8]> {
    let (taken, rest) = body.split_at_checked(len)?;
    *body = rest;
    Some(taken)
}

fn number(body: &mut &[u8]) -> Option<u64> {
    Some(u64::from_le_bytes(take(body, 8)?.try_into().ok()?))
}

fn short_number(body: &mut &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(take(body, 4)?.try_into().ok()?))
}

fn read_text<'a>(body: &mut &'a [u8]) -> Option<&'a str> {
    let len = u16::from_le_bytes(take(body, 2)?.try_into().ok()?);
    str::from_utf8(take(body, len.into())?).ok()
}

/// Reads the file as RFC 0020 describes it, or returns `None` if any part of it is wrong.
fn read(file: &[u8]) -> Option<Backup> {
    let read_as = |version| {
        let body = file.strip_prefix(&layout::header(*b"NVBK", version)[..])?;
        Some((version, body))
    };
    let (format, body) = read_as(1).or_else(|| read_as(WITH_GAPS))?;
    let (mut body, checksum) = body.split_last_chunk()?;
    if u32::from_le_bytes(*checksum) != crc32fast::hash(body) {
        return None;
    }
    let body = &mut body;
    let timestamp = number(body)?.cast_signed();
    let retention_ms = number(body)?;
    let version = read_text(body)?.to_owned();
    let points = number(body)?;
    let mut paths = HashSet::new();
    let mut files = Vec::new();
    for _ in 0..short_number(body)? {
        let path = read_text(body)?;
        let entry = BackupEntry {
            file: file_at(path)?,
            bytes: number(body)?,
            checksum: short_number(body)?,
            damaged_blocks: short_number(body)?,
        };
        let has_blocks = path.ends_with(".seg");
        if !paths.insert(path) || (entry.damaged_blocks > 0 && !has_blocks) {
            return None;
        }
        files.push(entry);
    }
    let has_gaps = format == WITH_GAPS;
    let left_out_segments = if has_gaps { number(body)? } else { 0 };
    let is_valid = body.is_empty()
        && paths.contains("GAPS") == has_gaps
        && paths.contains("segments/MANIFEST")
        && !version.chars().any(char::is_control);
    is_valid.then_some(Backup {
        timestamp,
        retention_ms,
        version,
        points,
        files,
        left_out_segments,
    })
}

fn file_at(path: &str) -> Option<BackupFile> {
    if let Some((_, file)) = FILES.iter().find(|(name, _)| *name == path) {
        return Some(*file);
    }
    let digits = path.strip_prefix("segments/")?.strip_suffix(".seg")?;
    let number: u64 = digits.parse().ok()?;
    (format!("{number:020}") == digits).then_some(BackupFile::Segment(number))
}
