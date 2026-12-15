//! The manifest: the single source of truth for which segments are live.

use std::{
    collections::HashSet,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use crate::{
    StorageError, deletions, descriptions,
    files::UnpublishedFile,
    format::{self, ByteReader, HEADER_BYTES},
    gaps, rules,
};

pub const FILE_NAME: &str = "MANIFEST";
const MAGIC: [u8; 4] = *b"NVMF";
const VERSION: u32 = 1;
/// Starts with the files that the database needs. Builds that only know the first version would show deleted points, or
/// delete some too early, so they must not open it.
const VERSION_WITH_REQUIRED_FILES: u32 = 2;
/// Most live segments, which bounds how much memory reading a manifest can use.
const MAX_SEGMENTS: usize = 1 << 20;
/// Length of the longest manifest that lists no segments.
const FIXED_BYTES: usize = HEADER_BYTES + 24;

/// Files next to the segments without which a database must not be opened, because it would show or delete
/// the wrong points.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RequiredFiles(u32);

impl RequiredFiles {
    /// The file that [`crate::store_deletions`] writes.
    pub const DELETIONS: Self = Self(1);
    /// The file that [`crate::store_rules`] writes.
    pub const RULES: Self = Self(2);
    /// The file that a [`crate::DescriptionFile`] writes.
    pub const DESCRIPTIONS: Self = Self(4);
    /// The file that [`crate::store_gaps`] writes.
    pub const GAPS: Self = Self(8);

    const KNOWN: Self = Self::DELETIONS
        .with(Self::RULES)
        .with(Self::DESCRIPTIONS)
        .with(Self::GAPS);
    const NAMES: [(Self, &str); Self::KNOWN.0.count_ones() as usize] = [
        (Self::DELETIONS, deletions::FILE_NAME),
        (Self::RULES, rules::FILE_NAME),
        (Self::DESCRIPTIONS, descriptions::FILE_NAME),
        (Self::GAPS, gaps::FILE_NAME),
    ];

    /// Returns the names of these files.
    pub(crate) fn names(self) -> impl Iterator<Item = &'static str> {
        let names = Self::NAMES.into_iter();
        names.filter_map(move |(file, name)| self.contains(file).then_some(name))
    }

    /// Returns whether all of some files are among these.
    #[must_use]
    pub const fn contains(self, files: Self) -> bool {
        self.0 & files.0 == files.0
    }

    /// Returns these files and others.
    #[must_use]
    pub const fn with(self, files: Self) -> Self {
        Self(self.0 | files.0)
    }

    /// Returns those that a data directory has, whatever is in them.
    ///
    /// # Errors
    ///
    /// Returns an error if the system can't tell.
    pub fn existing(directory: &Path) -> Result<Self, StorageError> {
        let mut existing = Self::default();
        for (file, name) in Self::NAMES {
            let path = directory.join(name);
            let exists = path.try_exists();
            if exists.map_err(|error| StorageError::io(&path, error))? {
                existing = existing.with(file);
            }
        }
        Ok(existing)
    }

    /// Returns whether a database can be opened without any of them.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

#[derive(Debug, Default, Eq, PartialEq)]
pub struct Manifest {
    /// Increases by one with every replacement.
    pub generation: u64,
    /// Number of the first log that may hold points missing from the segments.
    pub first_log: u64,
    /// Numbers of the live segments. Where segments overlap, later ones win.
    pub segments: Vec<u64>,
    /// The files that must exist.
    pub required: RequiredFiles,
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
        let mut bytes = if self.required.is_empty() {
            // Every build can read this.
            format::header(MAGIC, VERSION).to_vec()
        } else {
            let header = format::header(MAGIC, VERSION_WITH_REQUIRED_FILES);
            [&header[..], &self.required.0.to_le_bytes()].concat()
        };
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
    let versions = [VERSION, VERSION_WITH_REQUIRED_FILES];
    let version = format::check_header(path, *header, MAGIC, &versions)?;
    let has_required_files = version == VERSION_WITH_REQUIRED_FILES;
    let (body, checksum) = rest
        .split_last_chunk::<4>()
        .ok_or_else(|| damaged("file is too short to be a manifest"))?;
    if crc32fast::hash(body) != u32::from_le_bytes(*checksum) {
        return Err(damaged("checksum mismatch"));
    }
    let mut reader = ByteReader::new(body);
    let mut required = RequiredFiles::default();
    if has_required_files {
        required = RequiredFiles(reader.u32().map_err(damaged)?);
        if required.is_empty() {
            return Err(damaged("no file is required"));
        }
        if !RequiredFiles::KNOWN.contains(required) {
            // Without that file, this build might do what the newer one wanted to prevent.
            return Err(StorageError::UnsupportedVersion {
                path: path.to_owned(),
                version,
            });
        }
    }
    let manifest = decode_body(reader).map_err(damaged)?;
    Ok(Manifest {
        required,
        ..manifest
    })
}

fn decode_body(mut reader: ByteReader<'_>) -> Result<Manifest, &'static str> {
    let mut manifest = Manifest {
        generation: reader.u64()?,
        first_log: reader.u64()?,
        segments: Vec::new(),
        required: RequiredFiles::default(),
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
