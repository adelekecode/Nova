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

/// Takes words until the input is used up. Most of them come from `known`, and the others are any text.
#[must_use]
pub fn words(input: &mut Input, known: &[&str]) -> Vec<String> {
    let mut words = Vec::new();
    while !input.is_empty() {
        let choice = input.byte();
        words.push(if choice < 192 {
            known[usize::from(choice) % known.len()].to_owned()
        } else {
            String::from_utf8_lossy(input.bytes()).into_owned()
        });
    }
    words
}

/// Checks the text of an error. It is sent to clients and written to terminals and logs, and can repeat a part of
/// what a client sent.
///
/// # Panics
///
/// Panics if the text is long, or has characters that control a terminal.
pub fn check_message(error: &impl ToString) {
    let text = error.to_string();
    let is_harmless = !text.is_empty() && !text.contains(char::is_control);
    assert!(is_harmless && text.len() < 1_000, "{text:?}");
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
/// copied as they are. If the first kind is 255, its part becomes the salt of a salted log.
///
/// # Panics
///
/// Panics if the log cannot be written.
#[must_use]
pub fn write_log(mut input: &[u8]) -> (PathBuf, Vec<u8>) {
    let mut log = Vec::new();
    let mut salt = None;
    while let [kind, len, rest @ ..] = input {
        let (part, rest) = rest.split_at(rest.len().min(usize::from(*len)));
        if *kind == 255 && log.is_empty() {
            let chosen = Input(part).array();
            salt = Some(u32::from_le_bytes(chosen));
            log = salted_start(chosen);
        } else {
            if kind.is_multiple_of(2) {
                log.extend_from_slice(&header(salt, u32::from(*len), crc32fast::hash(part)));
            }
            log.extend_from_slice(part);
        }
        input = rest;
    }

    let path = write_file("nova.wal", &log);
    (path, log)
}

fn salted_start(salt: [u8; 4]) -> Vec<u8> {
    let mut copy = [&[0xFB, 0xFF, 2, 0][..], &salt].concat();
    copy.extend_from_slice(&crc32fast::hash(&copy).to_le_bytes());
    let payload = [&copy[..], &[0; 4072], &copy].concat();
    let header = header(None, 4096, crc32fast::hash(&payload));
    [&header[..], &payload].concat()
}

fn header(salt: Option<u32>, len: u32, payload_checksum: u32) -> [u8; 12] {
    let fields = [len, payload_checksum].map(u32::to_le_bytes);
    let mut header = [0; 12];
    if let Some(salt) = salt {
        header[..8].copy_from_slice(fields.as_flattened());
        let mut hasher = crc32fast::Hasher::new_with_initial(salt);
        hasher.update(&header[..8]);
        header[8..].copy_from_slice(&hasher.finalize().to_le_bytes());
    } else {
        header[..4].copy_from_slice(b"NVW1");
        header[4..].copy_from_slice(fields.as_flattened());
    }
    header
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

/// The header of the copy of a segment's index, with its checksum.
const COPY_HEADER: usize = 32;
/// The header of a segment of version 2 and later, which ends with its own checksum.
const SEGMENT_HEADER: usize = 88;

/// Returns the copy of a segment's index as Nova writes it next to the segment: a header with the length of the segment
/// and of the parts it keeps, its checksum, the start and the end of the segment, and their checksum.
#[must_use]
pub fn index_copy(segment_len: u64, head: &[u8], tail: &[u8]) -> Vec<u8> {
    let mut copy = b"NVIX".to_vec();
    copy.extend(1_u32.to_le_bytes());
    copy.extend(segment_len.to_le_bytes());
    copy.extend(
        u32::try_from(head.len())
            .expect("a short start")
            .to_le_bytes(),
    );
    copy.extend((tail.len() as u64).to_le_bytes());
    copy.extend(crc32fast::hash(&copy).to_le_bytes());
    let parts = [head, tail].concat();
    copy.extend(crc32fast::hash(&parts).to_le_bytes());
    [&copy[..COPY_HEADER], &parts, &copy[COPY_HEADER..]].concat()
}

/// Makes a copy of a segment's index say that the segment has `len` bytes: in the copy's header, and in the header of
/// the segment inside it if that is of version 2 or later. Then the checksums of both headers and of the parts are made
/// right again, so that a reader believes the length.
pub fn claim_segment_len(version: u32, copy: &mut [u8], len: u64) {
    if copy.len() < COPY_HEADER + 4 {
        return;
    }
    copy[8..16].copy_from_slice(&len.to_le_bytes());
    if version != 1 && copy.len() >= COPY_HEADER + SEGMENT_HEADER + 4 {
        copy[COPY_HEADER + 12..COPY_HEADER + 20].copy_from_slice(&len.to_le_bytes());
    }
    reseal_index_copy(version, copy);
}

/// Makes every checksum in a copy of a segment's index right again after changes: that of the copy's header, that of the
/// segment's header inside it if that is of version 2 or later, and that of the parts.
pub fn reseal_index_copy(version: u32, copy: &mut [u8]) {
    if copy.len() < COPY_HEADER + 4 {
        return;
    }
    let checksum = crc32fast::hash(&copy[..COPY_HEADER - 4]);
    copy[COPY_HEADER - 4..COPY_HEADER].copy_from_slice(&checksum.to_le_bytes());
    if version != 1 && copy.len() >= COPY_HEADER + SEGMENT_HEADER + 4 {
        let header = COPY_HEADER..COPY_HEADER + SEGMENT_HEADER - 4;
        let checksum = crc32fast::hash(&copy[header.clone()]);
        copy[header.end..header.end + 4].copy_from_slice(&checksum.to_le_bytes());
    }
    let end = copy.len() - 4;
    let checksum = crc32fast::hash(&copy[COPY_HEADER..end]);
    copy[end..].copy_from_slice(&checksum.to_le_bytes());
}
