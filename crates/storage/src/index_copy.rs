//! A second copy of the index of a segment, in a small file next to it.
//!
//! The points of a segment whose start or index is damaged are mostly intact. With the copy, the segment can
//! still be opened, and only blocks that are damaged themselves are lost. The copy holds the start of the
//! segment and everything after its blocks, byte for byte, so the same code reads and checks both.
//!
//! | Offset | Size | Field |
//! | ---: | ---: | --- |
//! | 0 | 4 | `NVIX` |
//! | 4 | 4 | Version, 1 |
//! | 8 | 8 | Length of the segment |
//! | 16 | 4 | Length of its start |
//! | 20 | 8 | Length of what follows its blocks |
//! | 28 | 4 | Checksum of bytes 0 to 27 |
//! | 32 | | The start, then what follows the blocks |
//! | | 4 | Checksum of both |
//!
//! A copy is published before its segment, and removed after it. So a crash can leave one without a segment,
//! which the next start removes, but a live segment can only miss its copy if it was written by an older version
//! or the copy was lost. Then it is written again from the segment, and so is one that isn't exactly what the segment
//! says, which the engine looks for after a start.

use std::{
    fmt,
    fs::{self, File},
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

use crate::{
    StorageError,
    files::{self, UnpublishedFile},
    repair::is_unreadable,
};

const MAGIC: [u8; 4] = *b"NVIX";
pub(crate) const VERSION: u32 = 1;
const HEADER_BYTES: usize = 32;
/// Length of the longest copy of the index of a segment that is missing. The index of a segment of version 1 has a
/// length with 32 bits, and the names in one of version 2 have the same bound.
pub const MAX_BYTES: u64 = 2 * u32::MAX as u64;
/// The extension that a copy has instead of the segment's.
pub const EXTENSION: &str = "index";

/// Returns where the copy of a segment's index is.
pub fn copy_path(segment: &Path) -> PathBuf {
    segment.with_extension(EXTENSION)
}

/// The parts of a segment that hold its index. Reading other parts fails.
#[derive(Debug)]
pub struct Image {
    len: u64,
    head: Vec<u8>,
    tail_start: u64,
    tail: Vec<u8>,
}

impl Image {
    /// The start of a segment, and what follows its blocks up to its end at `len`. Returns `None` if they
    /// overlap.
    pub fn new(len: u64, head: Vec<u8>, tail: Vec<u8>) -> Option<Self> {
        let tail_start = len.checked_sub(tail.len() as u64)?;
        (head.len() as u64 <= tail_start).then_some(Self {
            len,
            head,
            tail_start,
            tail,
        })
    }

    /// The length of the segment.
    pub const fn segment_len(&self) -> u64 {
        self.len
    }

    /// Returns whether the bytes from `start` to `end` are all in the start or all in the end that this holds.
    #[must_use]
    pub fn holds(&self, start: u64, end: u64) -> bool {
        let within = |from: u64, len: usize| start >= from && end - from <= len as u64;
        start <= end && (within(0, self.head.len()) || within(self.tail_start, self.tail.len()))
    }

    /// Fills a buffer from a position in the segment.
    pub fn read_exact_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
        let len = buffer.len();
        let part = if offset < self.head.len() as u64 {
            part(&self.head, offset, len)
        } else {
            offset
                .checked_sub(self.tail_start)
                .and_then(|start| part(&self.tail, start, len))
        };
        buffer.copy_from_slice(part.ok_or(io::ErrorKind::UnexpectedEof)?);
        Ok(())
    }
}

/// Returns `len` bytes from a position, if there are as many.
fn part(bytes: &[u8], start: u64, len: usize) -> Option<&[u8]> {
    let start = usize::try_from(start).ok()?;
    bytes.get(start..start.checked_add(len)?)
}

/// Returns the size of the copy of an index, from the lengths of the start and the end of the segment that it keeps.
#[must_use]
pub const fn copy_bytes(head: u64, tail: u64) -> u64 {
    // The header, both parts, and the checksum of the parts.
    HEADER_BYTES as u64 + head + tail + 4
}

/// Durably writes the copy of a segment's index, replacing one that is there.
///
/// # Errors
///
/// Returns an error if the file can't be written.
pub fn write(segment: &Path, image: &Image) -> Result<(), StorageError> {
    let path = copy_path(segment);
    let header = header(image.len, image.head.len() as u64, image.tail.len() as u64)?;
    let mut contents = crc32fast::Hasher::new();
    contents.update(&image.head);
    contents.update(&image.tail);

    let mut file = UnpublishedFile::create(path)?;
    file.write(&header)?;
    file.write(&image.head)?;
    file.write(&image.tail)?;
    file.write(&contents.finalize().to_le_bytes())?;
    file.publish()
}

/// Returns the header of a copy, from the lengths of the segment and of the parts that the copy keeps.
fn header(len: u64, head: u64, tail: u64) -> Result<[u8; HEADER_BYTES], StorageError> {
    let head = u32::try_from(head)
        .map_err(|_| StorageError::InvalidInput("the start of a segment is too long"))?;
    let mut header = [0; HEADER_BYTES];
    header[..4].copy_from_slice(&MAGIC);
    header[4..8].copy_from_slice(&VERSION.to_le_bytes());
    header[8..16].copy_from_slice(&len.to_le_bytes());
    header[16..20].copy_from_slice(&head.to_le_bytes());
    header[20..28].copy_from_slice(&tail.to_le_bytes());
    let checksum = crc32fast::hash(&header[..28]);
    header[28..].copy_from_slice(&checksum.to_le_bytes());
    Ok(header)
}

/// Why the copy of a segment's index would be of no use.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CopyFault {
    /// An older version wrote none, or it was lost.
    Missing,
    /// It isn't exactly what the segment says: it is damaged, or of another segment.
    Different,
}

impl fmt::Display for CopyFault {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Missing => "it is missing",
            Self::Different => "it is damaged, or of another segment",
        })
    }
}

/// How much of a copy is compared at once.
const PART_BYTES: usize = 64 * 1024;

/// How far a copy has been compared with its segment. A long comparison can stop and go on later. No file stays open
/// in between, so one that is deleted meanwhile takes no space.
#[derive(Debug, Default)]
pub struct CopyCheck {
    /// How many bytes of the contents, which are the start of the segment and what follows its blocks, are the same.
    checked: u64,
    /// The checksum of those.
    contents: crc32fast::Hasher,
}

/// What a comparison of a copy with its segment has found.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CopyState {
    /// Nothing is wrong so far, but there is more to compare.
    Unfinished,
    /// It is exactly what the segment says, or nothing can be said about it.
    Intact,
    /// It would be of no use.
    Faulty(CopyFault),
}

/// Compares the copy of a segment's index with the segment, which has `len` bytes. Its start up to `head` and what
/// follows from `tail` on are what the copy has to hold. `read` reads the segment. Goes on where `check` stopped, and
/// stops again once `is_over` says so, but not before it has compared one more part. Takes little memory, however long
/// the index is.
///
/// A copy that a later version wrote is left alone, since this build can't tell what it holds.
///
/// # Errors
///
/// Returns an error if the segment can't be read, or if it isn't clear whether the copy can.
pub fn compare(
    segment: &Path,
    (len, head, tail): (u64, u64, u64),
    check: &mut CopyCheck,
    mut is_over: impl FnMut() -> bool,
    mut read: impl FnMut(&mut [u8], u64) -> Result<(), StorageError>,
) -> Result<CopyState, StorageError> {
    let path = copy_path(segment);
    // Errors such as too many open files say nothing about the copy.
    let state_of = |error: io::Error| match error.kind() {
        ErrorKind::NotFound => Ok(CopyState::Faulty(CopyFault::Missing)),
        ErrorKind::UnexpectedEof | ErrorKind::InvalidData | ErrorKind::IsADirectory => {
            Ok(CopyState::Faulty(CopyFault::Different))
        }
        _ if is_unreadable(&error) => Ok(CopyState::Faulty(CopyFault::Different)),
        _ => Err(StorageError::io(&path, error)),
    };
    let opened = crate::watch::on_disk(|| {
        // Only a regular file: a pipe would make this wait. Anything else in its place is rewritten.
        let copy = nova_wal::sync::open_regular(File::options().read(true), &path)?;
        let bytes = copy.metadata()?.len();
        Ok((copy, bytes))
    });
    let (copy, copy_len) = match opened {
        Ok(opened) => opened,
        Err(error) => return state_of(error),
    };
    let mut found = [0; HEADER_BYTES];
    if let Err(error) = files::read_exact_at(&copy, &mut found, 0) {
        return state_of(error);
    }
    if found != header(len, head, len - tail)? {
        let is_later = found[..4] == MAGIC
            && found[28..] == crc32fast::hash(&found[..28]).to_le_bytes()
            && found[4..8] != VERSION.to_le_bytes();
        return Ok(if is_later {
            CopyState::Intact
        } else {
            CopyState::Faulty(CopyFault::Different)
        });
    }
    if copy_len != copy_bytes(head, len - tail) {
        return Ok(CopyState::Faulty(CopyFault::Different));
    }
    let (mut expected, mut found) = (vec![0; PART_BYTES], vec![0; PART_BYTES]);
    let contents_len = head + (len - tail);
    let mut is_first = true;
    while check.checked < contents_len {
        if !is_first && is_over() {
            return Ok(CopyState::Unfinished);
        }
        is_first = false;
        // Where that is in the segment, and what is left of this part of it.
        let (at, left) = match check.checked.checked_sub(head) {
            None => (check.checked, head - check.checked),
            Some(after_head) => (tail + after_head, contents_len - check.checked),
        };
        let bytes = usize::try_from(left).map_or(PART_BYTES, |left| left.min(PART_BYTES));
        read(&mut expected[..bytes], at)?;
        let at = HEADER_BYTES as u64 + check.checked;
        if let Err(error) = files::read_exact_at(&copy, &mut found[..bytes], at) {
            return state_of(error);
        }
        if expected[..bytes] != found[..bytes] {
            return Ok(CopyState::Faulty(CopyFault::Different));
        }
        check.contents.update(&found[..bytes]);
        check.checked += bytes as u64;
    }
    let mut checksum = [0; 4];
    let at = HEADER_BYTES as u64 + contents_len;
    if let Err(error) = files::read_exact_at(&copy, &mut checksum, at) {
        return state_of(error);
    }
    Ok(
        if checksum == check.contents.clone().finalize().to_le_bytes() {
            CopyState::Intact
        } else {
            CopyState::Faulty(CopyFault::Different)
        },
    )
}

/// Reads the copy of a segment's index. The file is checked part by part before it is read into memory, so that a
/// damaged or foreign one takes no more memory than a part.
///
/// # Errors
///
/// Returns an error if it can't be read or is damaged, or has a version this build doesn't know.
pub fn read(segment: &Path, max_bytes: u64) -> Result<Image, StorageError> {
    let path = copy_path(segment);
    let (file, file_len) = crate::files::open_regular_or_damaged(&path, max_bytes)?;
    let damaged = |reason| StorageError::damaged(&path, reason);
    let read_at = |buffer: &mut [u8], offset: u64| {
        crate::files::read_exact_at(&file, buffer, offset).map_err(|error| {
            if error.kind() == io::ErrorKind::UnexpectedEof {
                damaged("file is shorter than it was a moment ago")
            } else {
                StorageError::io(&path, error)
            }
        })
    };
    if file_len < copy_bytes(0, 0) {
        return Err(damaged("file is too short to be a copy of an index"));
    }
    let mut header = [0; HEADER_BYTES];
    read_at(&mut header, 0)?;
    let number = |range: std::ops::Range<usize>| {
        let mut found = [0; 8];
        found[..range.len()].copy_from_slice(&header[range]);
        u64::from_le_bytes(found)
    };
    if header[..4] != MAGIC {
        return Err(damaged("invalid magic bytes"));
    }
    if number(28..32) != u64::from(crc32fast::hash(&header[..28])) {
        return Err(damaged("header checksum mismatch"));
    }
    let version = number(4..8);
    if version != u64::from(VERSION) {
        return Err(StorageError::UnsupportedVersion {
            path,
            version: u32::try_from(version).unwrap_or(u32::MAX),
        });
    }
    let (len, head_len, tail_len) = (number(8..16), number(16..20), number(20..28));
    let contents_len = file_len - copy_bytes(0, 0);
    if Some(contents_len) != head_len.checked_add(tail_len) {
        return Err(damaged("file does not have the length it was written with"));
    }
    if len
        .checked_sub(tail_len)
        .is_none_or(|tail_start| head_len > tail_start)
    {
        return Err(damaged("the parts of the segment overlap"));
    }
    let mut checksum = [0; 4];
    read_at(&mut checksum, file_len - 4)?;
    let checksum = u32::from_le_bytes(checksum);
    // First in parts, so that nothing is kept unless all of it is right.
    let mut hasher = crc32fast::Hasher::new();
    let mut part = vec![0; usize::try_from(contents_len.min(READ_PART_BYTES)).unwrap_or(0)];
    let mut offset = 0;
    while offset < contents_len {
        let count = usize::try_from((contents_len - offset).min(READ_PART_BYTES)).unwrap_or(0);
        read_at(&mut part[..count], HEADER_BYTES as u64 + offset)?;
        hasher.update(&part[..count]);
        offset += count as u64;
    }
    if hasher.finalize() != checksum {
        return Err(damaged("checksum mismatch"));
    }
    drop(part);
    // The lengths fit in memory, as the parts have been read. They are checked again, since the file could change.
    let as_len = |len: u64| usize::try_from(len).map_err(|_| damaged("file is too long"));
    let mut head = vec![0; as_len(head_len)?];
    let mut tail = vec![0; as_len(tail_len)?];
    read_at(&mut head, HEADER_BYTES as u64)?;
    read_at(&mut tail, HEADER_BYTES as u64 + head_len)?;
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&head);
    hasher.update(&tail);
    if hasher.finalize() != checksum {
        return Err(damaged("file changed while it was read"));
    }
    Image::new(len, head, tail).ok_or_else(|| damaged("the parts of the segment overlap"))
}

/// How much of a copy is read at once to check it before it is read into memory.
const READ_PART_BYTES: u64 = 1 << 20;

/// Removes the copy of a segment's index, if there is one.
pub fn remove(segment: &Path) {
    // If this fails, the copy is an orphan that the next start removes.
    let _ = crate::watch::on_disk(|| fs::remove_file(copy_path(segment)));
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    use tempfile::tempdir;

    use super::{
        CopyCheck, CopyFault, CopyState, HEADER_BYTES, Image, MAX_BYTES, PART_BYTES, compare,
        copy_bytes, copy_path, read, write,
    };
    use crate::StorageError;

    #[test]
    fn a_copy_reads_back_only_what_it_holds() {
        let directory = tempdir().unwrap();
        let segment = directory.path().join("00000000000000000001.seg");
        assert_eq!(
            copy_path(&segment),
            directory.path().join("00000000000000000001.index")
        );
        let image = Image::new(20, vec![1, 2, 3], vec![7, 8, 9, 10]).unwrap();
        write(&segment, &image).unwrap();
        let written = std::fs::metadata(copy_path(&segment)).unwrap().len();
        assert_eq!(written, copy_bytes(3, 4));
        let copy = read(&segment, MAX_BYTES).unwrap();
        assert_eq!(copy.segment_len(), 20);
        let mut buffer = [0; 3];
        copy.read_exact_at(&mut buffer, 0).unwrap();
        assert_eq!(buffer, [1, 2, 3]);
        copy.read_exact_at(&mut buffer, 17).unwrap();
        assert_eq!(buffer, [8, 9, 10]);
        for offset in [1, 3, 10, 15, 18, u64::MAX] {
            let error = copy.read_exact_at(&mut buffer, offset).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::UnexpectedEof, "{offset}");
        }
        assert!(Image::new(5, vec![1, 2, 3], vec![4, 5, 6]).is_none());
        assert!(Image::new(2, vec![], vec![4, 5, 6]).is_none());
    }

    #[test]
    fn every_damaged_byte_of_a_copy_is_noticed() {
        let directory = tempdir().unwrap();
        let segment = directory.path().join("00000000000000000001.seg");
        write(&segment, &Image::new(9, vec![1, 2], vec![3, 4, 5]).unwrap()).unwrap();
        let path = copy_path(&segment);
        let intact = std::fs::read(&path).unwrap();
        for position in 0..intact.len() {
            let mut bytes = intact.clone();
            bytes[position] ^= 0x10;
            std::fs::write(&path, &bytes).unwrap();
            let error = read(&segment, MAX_BYTES).unwrap_err();
            let is_damage = matches!(error, StorageError::Damaged { .. });
            assert!(is_damage, "{position}: {error}");
        }
        for len in 0..intact.len() {
            std::fs::write(&path, &intact[..len]).unwrap();
            let error = read(&segment, MAX_BYTES).unwrap_err();
            let is_damage = matches!(error, StorageError::Damaged { .. });
            assert!(is_damage, "{len}: {error}");
        }
        std::fs::remove_file(&path).unwrap();
        assert!(matches!(
            read(&segment, MAX_BYTES),
            Err(StorageError::Io { .. })
        ));
    }

    #[test]
    fn a_comparison_that_stops_after_each_part_finds_the_same() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("00000000000000000001.seg");
        let (head, blocks) = (100_usize, 5_usize);
        let segment: Vec<u8> = (0..head + blocks + 2 * PART_BYTES + 10)
            .map(|position| u8::try_from(position % 251).unwrap())
            .collect();
        let tail = head + blocks;
        let len = segment.len() as u64;
        let image = Image::new(len, segment[..head].to_vec(), segment[tail..].to_vec()).unwrap();
        write(&path, &image).unwrap();
        let intact = std::fs::read(copy_path(&path)).unwrap();
        // Compares until the end, and returns how often that stopped.
        let check = |stops: bool| {
            let mut check = CopyCheck::default();
            let mut stopped = 0;
            loop {
                let mut reads = 0;
                let state = compare(
                    &path,
                    (len, head as u64, tail as u64),
                    &mut check,
                    || stops,
                    |bytes, at| {
                        reads += 1;
                        let at = usize::try_from(at).unwrap();
                        bytes.copy_from_slice(&segment[at..at + bytes.len()]);
                        Ok(())
                    },
                );
                assert!(!stops || reads <= 1, "{reads}");
                let state = state.unwrap();
                if state != CopyState::Unfinished {
                    return (state, stopped);
                }
                stopped += 1;
            }
        };
        // The start, two full parts, and the rest.
        assert_eq!(check(true), (CopyState::Intact, 3));
        assert_eq!(check(false), (CopyState::Intact, 0));
        let contents = HEADER_BYTES + head;
        for position in [
            0,
            HEADER_BYTES,
            contents - 1,
            contents,
            contents + PART_BYTES - 1,
            contents + PART_BYTES,
            contents + 2 * PART_BYTES,
            intact.len() - 4,
            intact.len() - 1,
        ] {
            let mut damaged = intact.clone();
            damaged[position] ^= 0x01;
            std::fs::write(copy_path(&path), &damaged).unwrap();
            for stops in [true, false] {
                let faulty = CopyState::Faulty(CopyFault::Different);
                assert_eq!(check(stops).0, faulty, "{position} {stops}");
            }
        }
    }

    #[test]
    fn a_comparison_says_what_is_wrong_and_other_errors_say_nothing_about_the_copy() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("00000000000000000001.seg");
        let segment = [1, 2, 9, 9, 3, 4, 5];
        let image = Image::new(7, segment[..2].to_vec(), segment[4..].to_vec()).unwrap();
        let copy = copy_path(&path);
        let check = || {
            let read = |bytes: &mut [u8], at| {
                let at = usize::try_from(at).unwrap();
                bytes.copy_from_slice(&segment[at..at + bytes.len()]);
                Ok(())
            };
            compare(&path, (7, 2, 4), &mut CopyCheck::default(), || false, read)
        };
        let missing = CopyState::Faulty(CopyFault::Missing);
        assert_eq!(check().unwrap(), missing);
        assert_eq!(CopyFault::Missing.to_string(), "it is missing");
        write(&path, &image).unwrap();
        assert_eq!(check().unwrap(), CopyState::Intact);
        let intact = std::fs::read(&copy).unwrap();
        for len in 0..intact.len() {
            std::fs::write(&copy, &intact[..len]).unwrap();
            let different = CopyState::Faulty(CopyFault::Different);
            assert_eq!(check().unwrap(), different, "{len}");
        }
        assert_eq!(
            CopyFault::Different.to_string(),
            "it is damaged, or of another segment"
        );
        // Links in a circle can't be opened, which isn't damage, so nothing takes the place of the copy.
        #[cfg(unix)]
        {
            std::fs::remove_file(&copy).unwrap();
            std::os::unix::fs::symlink(&copy, &copy).unwrap();
            let error = check().unwrap_err();
            assert!(matches!(error, StorageError::Io { .. }), "{error}");
        }
    }

    #[test]
    fn a_newer_copy_and_one_whose_parts_overlap_are_refused() {
        let directory = tempdir().unwrap();
        let segment = directory.path().join("00000000000000000001.seg");
        let path = copy_path(&segment);
        let rewrite = |change: &dyn Fn(&mut Vec<u8>)| {
            write(&segment, &Image::new(9, vec![1, 2], vec![3, 4, 5]).unwrap()).unwrap();
            let mut bytes = std::fs::read(&path).unwrap();
            change(&mut bytes);
            let checksum = crc32fast::hash(&bytes[..28]);
            bytes[28..HEADER_BYTES].copy_from_slice(&checksum.to_le_bytes());
            std::fs::write(&path, &bytes).unwrap();
            read(&segment, MAX_BYTES).unwrap_err()
        };
        let newer = rewrite(&|bytes| bytes[4] = 2);
        assert!(matches!(
            newer,
            StorageError::UnsupportedVersion { version: 2, .. }
        ));
        let overlapping = rewrite(&|bytes| bytes[8] = 4);
        assert!(overlapping.to_string().contains("overlap"), "{overlapping}");
    }

    /// A copy longer than a part is checked in parts, wherever the damage is, and one whose lengths claim more than
    /// the file has is refused before anything is read.
    #[test]
    fn a_long_copy_is_checked_in_parts() {
        let directory = tempdir().unwrap();
        let segment = directory.path().join("00000000000000000001.seg");
        let path = copy_path(&segment);
        let head: Vec<u8> = (0..3_000_000_u32)
            .map(|value| value.to_le_bytes()[0])
            .collect();
        let tail = vec![7; 1_500_000];
        let len = 10_000_000;
        write(
            &segment,
            &Image::new(len, head.clone(), tail.clone()).unwrap(),
        )
        .unwrap();
        let copy = read(&segment, MAX_BYTES).unwrap();
        let mut found = vec![0; 4];
        copy.read_exact_at(&mut found, 2_999_996).unwrap();
        assert_eq!(found, head[2_999_996..]);
        copy.read_exact_at(&mut found, len - 4).unwrap();
        assert_eq!(found, tail[..4]);
        let intact = std::fs::read(&path).unwrap();
        for position in [HEADER_BYTES, 1 << 20, (5 << 20) / 2, intact.len() - 5] {
            let mut bytes = intact.clone();
            bytes[position] ^= 1;
            std::fs::write(&path, &bytes).unwrap();
            let error = read(&segment, MAX_BYTES).unwrap_err();
            let is_checksum = error.to_string().contains("checksum");
            assert!(is_checksum, "{position}: {error}");
        }
        // The header says that the parts are as long as they can be.
        let mut bytes = intact[..HEADER_BYTES].to_vec();
        bytes[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
        bytes[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        bytes[20..28].copy_from_slice(&(u64::MAX - u64::from(u32::MAX)).to_le_bytes());
        let checksum = crc32fast::hash(&bytes[..28]);
        bytes[28..].copy_from_slice(&checksum.to_le_bytes());
        bytes.extend_from_slice(&[0; 64]);
        std::fs::write(&path, &bytes).unwrap();
        let error = read(&segment, MAX_BYTES).unwrap_err();
        assert!(error.to_string().contains("length"), "{error}");
        // A file longer than any copy isn't opened to be read.
        let error = read(&segment, 63).unwrap_err();
        assert!(error.to_string().contains("too long"), "{error}");
    }
}
