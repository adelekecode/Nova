//! The manifest: the single source of truth for which segments are live.

use std::{
    collections::HashSet,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use crate::{
    StorageError,
    files::UnpublishedFile,
    format::{self, ByteReader, HEADER_BYTES},
};

const FILE_NAME: &str = "MANIFEST";
const MAGIC: [u8; 4] = *b"NVMF";
const VERSION: u32 = 1;
/// Most live segments, which bounds how much memory reading a manifest can use.
const MAX_SEGMENTS: usize = 1 << 20;
/// Length of a manifest that lists no segments.
const FIXED_BYTES: usize = HEADER_BYTES + 20;

#[derive(Debug, Default, Eq, PartialEq)]
pub struct Manifest {
    /// Increases by one with every replacement.
    pub generation: u64,
    /// Number of the first log that may hold points missing from the segments.
    pub first_log: u64,
    /// Numbers of the live segments. Where segments overlap, later ones win.
    pub segments: Vec<u64>,
}

impl Manifest {
    /// Reads the manifest of a directory, or returns `None` if there is none.
    pub fn load(directory: &Path) -> Result<Option<Self>, StorageError> {
        let path = path(directory);
        let len = match fs::metadata(&path) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(StorageError::io(&path, error)),
        };
        if len > (FIXED_BYTES + MAX_SEGMENTS * 8) as u64 {
            return Err(StorageError::damaged(&path, "file is too long"));
        }
        let bytes = fs::read(&path).map_err(|error| StorageError::io(&path, error))?;
        decode(&path, &bytes).map(Some)
    }

    /// Atomically and durably replaces the manifest of a directory.
    pub fn store(&self, directory: &Path) -> Result<(), StorageError> {
        if self.segments.len() > MAX_SEGMENTS {
            return Err(StorageError::InvalidInput("too many live segments"));
        }
        let mut file = UnpublishedFile::create(path(directory))?;
        file.write(&self.encode())?;
        file.publish()
    }

    fn encode(&self) -> Vec<u8> {
        let mut bytes = format::header(MAGIC, VERSION).to_vec();
        bytes.extend_from_slice(&self.generation.to_le_bytes());
        bytes.extend_from_slice(&self.first_log.to_le_bytes());
        for segment in &self.segments {
            bytes.extend_from_slice(&segment.to_le_bytes());
        }
        let checksum = crc32fast::hash(&bytes[HEADER_BYTES..]);
        bytes.extend_from_slice(&checksum.to_le_bytes());
        bytes
    }
}

fn path(directory: &Path) -> PathBuf {
    directory.join(FILE_NAME)
}

fn decode(path: &Path, bytes: &[u8]) -> Result<Manifest, StorageError> {
    let damaged = |reason| StorageError::damaged(path, reason);
    let (header, rest) = bytes
        .split_first_chunk::<HEADER_BYTES>()
        .ok_or_else(|| damaged("file is too short to be a manifest"))?;
    format::check_header(path, *header, MAGIC, VERSION)?;
    let (body, checksum) = rest
        .split_last_chunk::<4>()
        .ok_or_else(|| damaged("file is too short to be a manifest"))?;
    if crc32fast::hash(body) != u32::from_le_bytes(*checksum) {
        return Err(damaged("checksum mismatch"));
    }
    decode_body(body).map_err(damaged)
}

fn decode_body(body: &[u8]) -> Result<Manifest, &'static str> {
    let mut reader = ByteReader::new(body);
    let mut manifest = Manifest {
        generation: reader.u64()?,
        first_log: reader.u64()?,
        segments: Vec::new(),
    };
    let mut seen = HashSet::new();
    while !reader.is_empty() {
        let segment = reader.u64()?;
        if !seen.insert(segment) {
            return Err("a segment is listed twice");
        }
        manifest.segments.push(segment);
    }
    Ok(manifest)
}
