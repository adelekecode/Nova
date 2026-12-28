//! A check of a backup reads every file that its list names, and names each one that isn't as listed or can't be
//! used, without changing anything. It never takes a damaged backup for an intact one. A segment whose start is
//! damaged can have the copy of its index next to it, which the list doesn't name, with any lengths in it.

#![no_main]

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use libfuzzer_sys::fuzz_target;
use nova_fuzz::{
    Input, check_message, claim_segment_len, index_copy,
    layout::{self, PLAIN, VERSIONS},
};
use nova_storage::{Backup, BackupEntry, BackupFile, FaultReason, check_backup};
use tempfile::TempDir;

/// Reused for every input.
static DIRECTORY: LazyLock<TempDir> =
    LazyLock::new(|| tempfile::tempdir().expect("create a temporary directory"));

/// The files besides segments and the manifest, with the magic bytes they start with.
const OTHERS: [(BackupFile, [u8; 4]); 4] = [
    (BackupFile::Rules, *b"NVRL"),
    (BackupFile::Deletions, *b"NVDL"),
    (BackupFile::Descriptions, *b"NVDS"),
    (BackupFile::Gaps, *b"NVGP"),
];

/// How a file differs from what the list says.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Listed {
    Right,
    Missing,
    Length,
    Checksum,
}

fuzz_target!(|input: &[u8]| {
    let mut input = Input(input);
    // First, so that even short inputs list a file wrongly: which one, and how. Most list them all rightly.
    let wrong = input.byte();
    let directory = fresh_directory();
    let mut files = Vec::new();

    let count = input.byte() % 4;
    let mut is_segment_edited = false;
    let mut copies = Vec::new();
    let numbers: Vec<u64> = (1..=u64::from(count)).collect();
    for &number in &numbers {
        let version = VERSIONS[usize::from(input.byte()) % VERSIONS.len()];
        let mut segment = layout::segment(version, &layout::sample(), &PLAIN);
        let choice = input.byte();
        if choice % 4 == 0 {
            // The copy of its index as it was written, maybe with another length, and then its start is damaged.
            let blocks = layout::blocks_range(&segment);
            let len = segment.len() as u64;
            let mut copy = index_copy(len, &segment[..blocks.start], &segment[blocks.end..]);
            if choice & 4 != 0 {
                claim_segment_len(version, &mut copy, input.number());
            }
            segment[1] ^= 1;
            is_segment_edited = true;
            copies.push((BackupFile::Segment(number), copy));
        }
        // The target `segment` finds out more about damage in segments, also behind correct checksums.
        is_segment_edited |= input.edits().apply(&mut segment);
        files.push((BackupFile::Segment(number), segment));
    }
    // The manifest can name other segments than the list.
    let mut live = numbers.clone();
    match input.byte() % 8 {
        6 => drop(live.pop()),
        7 => live.push(u64::from(count) + 1),
        _ => {}
    }
    let generation = input.number();
    let mut manifest = layout::manifest(generation, input.number(), &live);
    let is_edited = input.edits().apply(&mut manifest);
    // A manifest with a higher generation than any store gets to is damaged.
    let manifest_is_right = live == numbers && !is_edited && generation <= 1 << 60;
    files.push((BackupFile::Manifest, manifest));
    let mut has_others = false;
    for (file, magic) in OTHERS {
        let choice = input.byte();
        if choice % 4 != 0 {
            continue;
        }
        has_others = true;
        let body = input.bytes().to_vec();
        let contents = if choice % 8 == 4 {
            body
        } else {
            // Random bytes behind a correct header and checksum, so that the reader of the file sees them.
            let version = 1 + u32::from(choice >> 6);
            let checksum = crc32fast::hash(&body).to_le_bytes();
            [&layout::header(magic, version)[..], &body, &checksum].concat()
        };
        files.push((file, contents));
    }

    let mut entries = Vec::new();
    let mut listed = BTreeMap::new();
    let wrong_file = usize::from(wrong >> 2) % files.len();
    for (position, &(file, ref contents)) in files.iter().enumerate() {
        let how = match wrong & 3 {
            _ if position != wrong_file => Listed::Right,
            1 => Listed::Missing,
            2 => Listed::Length,
            3 => Listed::Checksum,
            _ => Listed::Right,
        };
        let path = file.path(directory);
        if how != Listed::Missing {
            fs::create_dir_all(path.parent().expect("a file has a directory"))
                .expect("create a directory");
            fs::write(&path, contents).expect("write a file");
        }
        let bytes = contents.len() as u64 + u64::from(how == Listed::Length);
        let checksum = crc32fast::hash(contents) ^ u32::from(how == Listed::Checksum);
        let damaged_blocks = match file {
            BackupFile::Segment(_) => u32::from(input.byte() / 128),
            _ => 0,
        };
        entries.push(BackupEntry {
            file,
            bytes,
            checksum,
            damaged_blocks,
        });
        listed.insert(path, how);
    }
    // Copies of indexes aren't listed, and are there whatever the list says of their segments.
    let mut copy_paths = Vec::new();
    for (file, copy) in &copies {
        let path = file.path(directory).with_extension("index");
        fs::create_dir_all(path.parent().expect("a file has a directory"))
            .expect("create a directory");
        fs::write(&path, copy).expect("write a copy");
        copy_paths.push(path);
    }
    let has_gaps = files.iter().any(|(file, _)| *file == BackupFile::Gaps);
    let backup = Backup {
        timestamp: input.number().cast_signed(),
        retention_ms: input.number(),
        version: "0.1.0".to_owned(),
        points: input.number(),
        files: entries,
        left_out_segments: if has_gaps { input.number() % 3 } else { 0 },
    };
    backup.store(directory).expect("store the list");
    let before = snapshot(directory);

    let checked = check_backup(directory).expect("the list is intact");
    assert_eq!(checked.backup, backup);
    assert_eq!(snapshot(directory), before, "a check changes nothing");
    let list = directory.join(Backup::FILE_NAME);
    for fault in &checked.faults {
        check_message(fault);
        let how = listed.get(&fault.path);
        assert!(
            how.is_some() || fault.path == list || copy_paths.contains(&fault.path),
            "{fault}"
        );
        match (&fault.reason, how) {
            (FaultReason::Missing, Some(Listed::Missing))
            | (FaultReason::Checksum, Some(Listed::Checksum)) => {}
            (FaultReason::Length { found, expected }, Some(Listed::Length)) => {
                assert_eq!(found + 1, *expected);
            }
            // The file is as listed, but can't be used.
            (FaultReason::Unusable(_), Some(Listed::Right) | None) => {}
            (reason, how) => panic!("{reason} for a file that is {how:?}"),
        }
    }
    // Every file that isn't as listed is named.
    for (path, how) in &listed {
        let is_named = checked.faults.iter().any(|fault| &fault.path == path);
        assert!(
            *how == Listed::Right || is_named,
            "{} is {how:?}",
            path.display()
        );
    }
    let is_all_right = listed.values().all(|how| *how == Listed::Right);
    if is_all_right && manifest_is_right && !has_others && !is_segment_edited {
        assert!(checked.is_intact(), "{:?}", checked.faults);
    }
});

/// Empties the scratch directory and returns it.
fn fresh_directory() -> &'static Path {
    let directory = DIRECTORY.path();
    for entry in fs::read_dir(directory).expect("list the scratch directory") {
        let path = entry.expect("list the scratch directory").path();
        if path.is_dir() {
            fs::remove_dir_all(&path).expect("remove a directory");
        } else {
            fs::remove_file(&path).expect("remove a file");
        }
    }
    directory
}

/// Returns every file in a directory and its contents.
fn snapshot(directory: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut directories = vec![directory.to_path_buf()];
    while let Some(next) = directories.pop() {
        for entry in fs::read_dir(next).expect("list a directory") {
            let path = entry.expect("list a directory").path();
            if path.is_dir() {
                directories.push(path);
            } else {
                found.insert(path.clone(), fs::read(&path).expect("read a file"));
            }
        }
    }
    found
}
