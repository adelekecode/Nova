//! The header every file starts with, and bounds-checked reading of untrusted bytes.

use std::path::Path;

use crate::StorageError;

/// Length of the header: magic, version, and a checksum of both.
pub const HEADER_BYTES: usize = 12;

const ENDS_EARLY: &str = "a field is cut short";

/// Encodes a file header. Its layout is the same in every format version.
pub fn header(magic: [u8; 4], version: u32) -> [u8; HEADER_BYTES] {
    let mut header = [0; HEADER_BYTES];
    header[..4].copy_from_slice(&magic);
    header[4..8].copy_from_slice(&version.to_le_bytes());
    let checksum = crc32fast::hash(&header[..8]);
    header[8..].copy_from_slice(&checksum.to_le_bytes());
    header
}

/// Checks that a file is of the expected kind, and returns its version, which must be one of these.
///
/// The checksum separates a damaged version number from a file written by a newer release.
pub fn check_header(
    path: &Path,
    found: [u8; HEADER_BYTES],
    magic: [u8; 4],
    versions: &[u32],
) -> Result<u32, StorageError> {
    if found[..4] != magic {
        return Err(StorageError::damaged(path, "invalid magic bytes"));
    }
    let found_version = u32::from_le_bytes([found[4], found[5], found[6], found[7]]);
    if found != header(magic, found_version) {
        return Err(StorageError::damaged(path, "header checksum mismatch"));
    }
    if !versions.contains(&found_version) {
        return Err(StorageError::UnsupportedVersion {
            path: path.to_owned(),
            version: found_version,
        });
    }
    Ok(found_version)
}

/// Reads fields from the front of a byte slice. Errors are reasons for a
/// [`StorageError::Damaged`].
pub struct ByteReader<'a>(&'a [u8]);

impl<'a> ByteReader<'a> {
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self(bytes)
    }

    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns how many bytes are left.
    pub const fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns everything that wasn't read yet.
    pub const fn rest(self) -> &'a [u8] {
        self.0
    }

    pub fn bytes(&mut self, len: usize) -> Result<&'a [u8], &'static str> {
        let (taken, rest) = self.0.split_at_checked(len).ok_or(ENDS_EARLY)?;
        self.0 = rest;
        Ok(taken)
    }

    pub fn array<const N: usize>(&mut self) -> Result<[u8; N], &'static str> {
        let (taken, rest) = self.0.split_first_chunk().ok_or(ENDS_EARLY)?;
        self.0 = rest;
        Ok(*taken)
    }

    pub fn u16(&mut self) -> Result<u16, &'static str> {
        self.array().map(u16::from_le_bytes)
    }

    pub fn u32(&mut self) -> Result<u32, &'static str> {
        self.array().map(u32::from_le_bytes)
    }

    pub fn u64(&mut self) -> Result<u64, &'static str> {
        self.array().map(u64::from_le_bytes)
    }

    pub fn i64(&mut self) -> Result<i64, &'static str> {
        self.array().map(i64::from_le_bytes)
    }
}
