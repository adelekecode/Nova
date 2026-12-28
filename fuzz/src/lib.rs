//! Turns fuzzer input into files that get past the checksums.

#![forbid(unsafe_code)]

use std::{
    fs,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use nova_types::{MAX_STORED_LABELS, MAX_STORED_SERIES_BYTES, STORED_LABEL_BYTES, SeriesKey};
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

/// The first kind of a part of a log makes it the salt.
const SALT: u8 = 255;
/// A part of this kind describes a frame with a long series.
const LONG_FRAME: u8 = 253;
/// Frames with a long series that a log can have. More would only make every input slow.
const MOST_LONG_FRAMES: usize = 4;

/// Replaces the contents of the scratch directory with one log, and returns its path and contents.
///
/// Random bytes almost never have a valid checksum, so nearly all of them would be rejected at the
/// first frame. The input is therefore read as a list of parts, each a kind, a length, and that
/// many bytes. Even kinds become the payload of a frame with a correct header, and odd kinds are
/// copied as they are. If the first kind is 255, its part becomes the salt of a salted log.
///
/// Such a frame has at most 255 bytes. The first parts of the kind 253 become frames with a series as long as readers
/// accept, as [`long_batch`] says.
///
/// # Panics
///
/// Panics if the log cannot be written.
#[must_use]
pub fn write_log(mut input: &[u8]) -> (PathBuf, Vec<u8>) {
    let mut log = Vec::new();
    let mut salt = None;
    let mut long_frames = 0;
    while let [kind, len, rest @ ..] = input {
        let (part, rest) = rest.split_at(rest.len().min(usize::from(*len)));
        if *kind == LONG_FRAME && long_frames < MOST_LONG_FRAMES {
            long_frames += 1;
            let payload = long_batch(&mut Input(part));
            let len = u32::try_from(payload.len()).expect("a short payload");
            log.extend_from_slice(&header(salt, len, crc32fast::hash(&payload)));
            log.extend_from_slice(&payload);
        } else if *kind == SALT && log.is_empty() {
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

/// Returns the payload of a batch whose lengths take two bytes, as RFC 0003 describes it, with a series of 12,800 bytes.
///
/// Readers accept no longer one. The bits of the first byte choose whether it has 256 labels, the most that readers
/// accept, or only one, whether it is longer than that by one label or one byte, and whether a short series follows.
/// Then come the time and the value of its point, and changes to the payload, which happen before its checksum.
fn long_batch(input: &mut Input) -> Vec<u8> {
    let choices = input.byte();
    let (has_many, is_too_long, has_another) = (choices & 1 > 0, choices & 6 == 6, choices & 8 > 0);
    let count = if has_many {
        MAX_STORED_LABELS + usize::from(is_too_long)
    } else {
        1
    };
    let names: Vec<_> = (0..count).map(|n| format!("{n:03}")).collect();
    // All values have one byte, but the first has what is left.
    let used = 1 + count * ("000".len() + STORED_LABEL_BYTES) + (count - 1);
    let longest = MAX_STORED_SERIES_BYTES - used + usize::from(is_too_long && !has_many);
    let first = "v".repeat(longest);
    let values = std::iter::once(first.as_str()).chain(std::iter::repeat("v"));
    let labels: Vec<_> = names.iter().map(String::as_str).zip(values).collect();

    let mut payload = vec![0xFC, 0xFF, 1 + u8::from(has_another), 0];
    let point = [input.array::<8>(), input.array()].concat();
    add_record(&mut payload, "m", &labels, &point);
    if has_another {
        add_record(&mut payload, "cpu", &[("host", "a")], &point);
    }
    input.edits().apply(&mut payload);
    payload
}

fn add_record(payload: &mut Vec<u8>, metric: &str, labels: &[(&str, &str)], point: &[u8]) {
    let length = |length: usize| u16::try_from(length).expect("a short text").to_le_bytes();
    payload.extend_from_slice(&length(metric.len()));
    payload.extend_from_slice(metric.as_bytes());
    payload.extend_from_slice(&length(labels.len()));
    for text in labels.iter().flat_map(|(name, value)| [name, value]) {
        payload.extend_from_slice(&length(text.len()));
        payload.extend_from_slice(text.as_bytes());
    }
    payload.extend_from_slice(point);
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

#[cfg(test)]
mod tests {
    use std::fs;

    use nova_wal::{Wal, WalError};

    use super::*;

    const SALTED: [u8; 6] = [SALT, 4, 1, 2, 3, 4];

    fn replay(parts: &[&[u8]]) -> (Vec<u8>, Result<Vec<WalRecord>, WalError>) {
        let (path, log) = write_log(&parts.concat());
        (log, Wal::replay(path))
    }

    /// A part with a long frame: what `long_batch` chooses, the time 7, and the value 1.5.
    fn long(choices: u8, edits: &[u8]) -> Vec<u8> {
        let point = [7_i64.to_le_bytes(), 1.5_f64.to_le_bytes()].concat();
        let part = [&[choices][..], &point, edits].concat();
        [&[LONG_FRAME, u8::try_from(part.len()).unwrap()][..], &part].concat()
    }

    // The tests share the scratch directory, so this is one test.
    #[test]
    fn logs_have_the_longest_series_that_readers_accept() {
        for (choices, labels, series) in [(0, 1, 1), (1, 256, 1), (8, 1, 2), (9, 256, 2)] {
            let (_, records) = replay(&[&SALTED, &long(choices, &[])]);
            let records = records.unwrap();
            assert_eq!(records.len(), series);
            assert_eq!(records[0].series.stored_bytes(), 12_800);
            assert_eq!(records[0].series.labels.len(), labels);
            for record in records {
                assert_eq!((record.point.timestamp, record.point.value), (7, 1.5));
            }
        }
        // One byte or one label more is refused, and so is a change that has a right checksum.
        for part in [long(6, &[]), long(7, &[]), long(0, &[1, 2, 0, 2])] {
            let (_, records) = replay(&[&SALTED, &part]);
            let error = records.unwrap_err();
            assert!(
                error.is_damage() || matches!(error, WalError::UnsupportedRecord),
                "{error}"
            );
        }

        // Short frames are as before, also after long ones, and there are only so many of those.
        let mark = [&[0, 19, 0xFA, 0xFF, 1][..], &[0; 16]].concat();
        let (log, records) = replay(&[&SALTED, &long(0, &[]), &mark, &long(1, &[])]);
        assert_eq!(records.unwrap().len(), 2);
        let (with_more, _) = replay(&[&SALTED, &long(0, &[]).repeat(5)]);
        let (with_most, _) = replay(&[&SALTED, &long(0, &[]).repeat(4)]);
        assert_eq!(with_more.len(), with_most.len() + 17);
        assert!(log.len() < with_most.len());
    }

    /// The inputs in `seeds` bring the fuzzer to long frames at once.
    #[test]
    fn the_seeds_have_long_series() {
        for target in ["wal_replay", "wal_repair"] {
            let seeds = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("seeds")
                .join(target);
            for (name, choices) in [("one-long-label", 8), ("256-labels", 1)] {
                let seed = [&SALTED[..], &long(choices, &[])].concat();
                assert_eq!(fs::read(seeds.join(name)).unwrap(), seed, "{target}/{name}");
            }
        }
    }
}
