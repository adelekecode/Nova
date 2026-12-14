//! Turns fuzzer input into files that get past the checksums.

#![forbid(unsafe_code)]

use std::{
    fs,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use nova_types::SeriesKey;
use nova_wal::WalRecord;
use tempfile::TempDir;

/// The layout of segments and manifests, which the tests of `nova-storage` use too. It is written by
/// hand from the documentation, and doesn't depend on the code under test.
#[path = "../../crates/storage/tests/storage/layout.rs"]
pub mod layout;

/// Reused for every input. The fuzzer ends without cleaning up, which leaves this one directory.
static DIRECTORY: LazyLock<TempDir> =
    LazyLock::new(|| tempfile::tempdir().expect("create a temporary directory"));

/// Takes choices from the front of fuzzer input. Everything is zero once the input is used up.
pub struct Input<'a>(pub &'a [u8]);

impl Input<'_> {
    /// Returns whether the input is used up.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Takes the next byte.
    pub fn byte(&mut self) -> u8 {
        let [byte] = self.array();
        byte
    }

    /// Takes the next 8 bytes as a number.
    pub fn number(&mut self) -> u64 {
        u64::from_le_bytes(self.array())
    }

    /// Takes one byte as a length, and then up to that many bytes.
    pub fn bytes(&mut self) -> &[u8] {
        let length = self.byte().into();
        let (taken, rest) = self.0.split_at(self.0.len().min(length));
        self.0 = rest;
        taken
    }

    fn array<const N: usize>(&mut self) -> [u8; N] {
        let mut array = [0; N];
        let (taken, rest) = self.0.split_at(self.0.len().min(N));
        array[..taken.len()].copy_from_slice(taken);
        self.0 = rest;
        array
    }

    /// Takes a list of up to three changes to the contents of a file.
    pub fn edits(&mut self) -> Edits {
        let count = self.byte() % 4;
        let edits =
            (0..count).map(|_| (usize::from(u16::from_le_bytes(self.array())), self.byte()));
        Edits(edits.collect())
    }
}

/// Bytes to change, each with a position that wraps around and a mask.
pub struct Edits(Vec<(usize, u8)>);

impl Edits {
    /// Makes the changes, and returns whether the result is different.
    pub fn apply(&self, bytes: &mut [u8]) -> bool {
        let original = bytes.to_vec();
        for (position, mask) in &self.0 {
            if !bytes.is_empty() {
                bytes[position % original.len()] ^= mask;
            }
        }
        bytes != original
    }
}

/// Replaces the contents of the scratch directory with one file, and returns its path.
///
/// # Panics
///
/// Panics if the file cannot be written.
#[must_use]
pub fn write_file(name: &str, contents: &[u8]) -> PathBuf {
    for entry in fs::read_dir(DIRECTORY.path()).expect("list the scratch directory") {
        fs::remove_file(entry.expect("list the scratch directory").path()).expect("remove a file");
    }
    let path = DIRECTORY.path().join(name);
    fs::write(&path, contents).expect("write the file");
    path
}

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

    let path = write_file("nova.wal", &log);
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
