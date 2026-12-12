//! Turns fuzzer input into write-ahead logs.

#![forbid(unsafe_code)]

use std::{
    fs,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use nova_types::SeriesKey;
use nova_wal::WalRecord;
use tempfile::TempDir;

/// Reused for every input. The fuzzer ends without cleaning up, which leaves this one directory.
static DIRECTORY: LazyLock<TempDir> =
    LazyLock::new(|| tempfile::tempdir().expect("create a temporary directory"));

/// Replaces the contents of the scratch directory with one log, and returns its path and contents.
///
/// Random bytes almost never have a valid checksum, so nearly all of them would be rejected at the
/// first frame. The input is therefore read as a list of parts, each a kind, a length, and that
/// many bytes. Even kinds become the payload of a frame with a correct header, and odd kinds are
/// copied as they are.
///
/// # Panics
///
/// Panics if the log cannot be written.
#[must_use]
pub fn write_log(mut input: &[u8]) -> (PathBuf, Vec<u8>) {
    let mut log = Vec::new();
    while let [kind, len, rest @ ..] = input {
        let (part, rest) = rest.split_at(rest.len().min(usize::from(*len)));
        if kind.is_multiple_of(2) {
            log.extend_from_slice(b"NVW1");
            log.extend_from_slice(&u32::from(*len).to_le_bytes());
            log.extend_from_slice(&crc32fast::hash(part).to_le_bytes());
        }
        log.extend_from_slice(part);
        input = rest;
    }

    for entry in fs::read_dir(DIRECTORY.path()).expect("list the scratch directory") {
        fs::remove_file(entry.expect("list the scratch directory").path()).expect("remove a file");
    }
    let path = DIRECTORY.path().join("nova.wal");
    fs::write(&path, &log).expect("write the log");
    (path, log)
}

/// Reads a whole file.
///
/// # Panics
///
/// Panics if the file cannot be read.
#[must_use]
pub fn contents(path: &Path) -> Vec<u8> {
    fs::read(path).expect("read the file")
}

/// Makes records comparable, including those that hold NaN.
#[must_use]
pub fn comparable(records: &[WalRecord]) -> Vec<(&SeriesKey, i64, u64)> {
    records
        .iter()
        .map(|record| {
            (
                &record.series,
                record.point.timestamp,
                record.point.value.to_bits(),
            )
        })
        .collect()
}
