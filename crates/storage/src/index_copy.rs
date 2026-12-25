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
    io::{self, BufReader, ErrorKind, Read},
    path::{Path, PathBuf},
};

use crate::{StorageError, files::UnpublishedFile, repair::is_unreadable};

const MAGIC: [u8; 4] = *b"NVIX";
pub(crate) const VERSION: u32 = 1;
const HEADER_BYTES: usize = 32;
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

/// Compares the copy of a segment's index with the segment, which has `len` bytes. Its start up to `head` and what
/// follows from `tail` on are what the copy has to hold. `read` reads the segment. Takes little memory, however long
/// the index is.
///
/// A copy that a later version wrote is left alone, since this build can't tell what it holds.
///
/// # Errors
///
/// Returns an error if the segment can't be read, or if it isn't clear whether the copy can.
pub fn find_fault(
    segment: &Path,
    (len, head, tail): (u64, u64, u64),
    mut read: impl FnMut(&mut [u8], u64) -> Result<(), StorageError>,
) -> Result<Option<CopyFault>, StorageError> {
    let path = copy_path(segment);
    // Errors such as too many open files say nothing about the copy.
    let fault_of = |error: io::Error| match error.kind() {
        ErrorKind::NotFound => Ok(Some(CopyFault::Missing)),
        ErrorKind::UnexpectedEof => Ok(Some(CopyFault::Different)),
        _ if is_unreadable(&error) => Ok(Some(CopyFault::Different)),
        _ => Err(StorageError::io(&path, error)),
    };
    let copy = match crate::watch::on_disk(|| File::open(&path)) {
        Ok(copy) => copy,
        Err(error) => return fault_of(error),
    };
    let mut copy = BufReader::with_capacity(PART_BYTES, copy);
    let mut found = [0; HEADER_BYTES];
    if let Err(error) = copy.read_exact(&mut found) {
        return fault_of(error);
    }
    if found != header(len, head, len - tail)? {
        let is_later = found[..4] == MAGIC
            && found[28..] == crc32fast::hash(&found[..28]).to_le_bytes()
            && found[4..8] != VERSION.to_le_bytes();
        return Ok((!is_later).then_some(CopyFault::Different));
    }
    let mut contents = crc32fast::Hasher::new();
    let (mut expected, mut found) = (vec![0; PART_BYTES], vec![0; PART_BYTES]);
    for (start, end) in [(0, head), (tail, len)] {
        let mut at = start;
        while at < end {
            let bytes = usize::try_from(end - at).map_or(PART_BYTES, |left| left.min(PART_BYTES));
            read(&mut expected[..bytes], at)?;
            if let Err(error) = copy.read_exact(&mut found[..bytes]) {
                return fault_of(error);
            }
            if expected[..bytes] != found[..bytes] {
                return Ok(Some(CopyFault::Different));
            }
            contents.update(&found[..bytes]);
            at += bytes as u64;
        }
    }
    // The checksum, and nothing after it.
    let mut rest = Vec::new();
    if let Err(error) = copy.take(5).read_to_end(&mut rest) {
        return fault_of(error);
    }
    let is_exact = rest == contents.finalize().to_le_bytes();
    Ok((!is_exact).then_some(CopyFault::Different))
}

/// Reads the copy of a segment's index.
///
/// # Errors
///
/// Returns an error if it can't be read or is damaged, or has a version this build doesn't know.
pub fn read(segment: &Path) -> Result<Image, StorageError> {
    let path = copy_path(segment);
    let bytes = fs::read(&path).map_err(|error| StorageError::io(&path, error))?;
    let damaged = |reason| StorageError::damaged(&path, reason);
    let (header, rest) = bytes
        .split_first_chunk::<HEADER_BYTES>()
        .ok_or_else(|| damaged("file is too short to be a copy of an index"))?;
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
    let (contents, checksum) = rest
        .split_last_chunk::<4>()
        .ok_or_else(|| damaged("file is too short to be a copy of an index"))?;
    if Some(contents.len() as u64) != head_len.checked_add(tail_len) {
        return Err(damaged("file does not have the length it was written with"));
    }
    if u32::from_le_bytes(*checksum) != crc32fast::hash(contents) {
        return Err(damaged("checksum mismatch"));
    }
    // Both lengths add up to that of `contents`, so they fit.
    let (head, tail) = contents.split_at(usize::try_from(head_len).unwrap_or(usize::MAX));
    Image::new(len, head.to_vec(), tail.to_vec())
        .ok_or_else(|| damaged("the parts of the segment overlap"))
}

/// Removes the copy of a segment's index, if there is one.
pub fn remove(segment: &Path) {
    // If this fails, the copy is an orphan that the next start removes.
    let _ = crate::watch::on_disk(|| fs::remove_file(copy_path(segment)));
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    use tempfile::tempdir;

    use super::{HEADER_BYTES, Image, copy_bytes, copy_path, read, write};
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
        let copy = read(&segment).unwrap();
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
            let error = read(&segment).unwrap_err();
            assert!(
                matches!(error, StorageError::Damaged { .. }),
                "{position}: {error}"
            );
        }
        for len in 0..intact.len() {
            std::fs::write(&path, &intact[..len]).unwrap();
            let error = read(&segment).unwrap_err();
            assert!(
                matches!(error, StorageError::Damaged { .. }),
                "{len}: {error}"
            );
        }
        std::fs::remove_file(&path).unwrap();
        assert!(matches!(read(&segment), Err(StorageError::Io { .. })));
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
            read(&segment).unwrap_err()
        };
        let newer = rewrite(&|bytes| bytes[4] = 2);
        assert!(matches!(
            newer,
            StorageError::UnsupportedVersion { version: 2, .. }
        ));
        let overlapping = rewrite(&|bytes| bytes[8] = 4);
        assert!(overlapping.to_string().contains("overlap"), "{overlapping}");
    }
}
