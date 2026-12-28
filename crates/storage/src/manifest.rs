//! The manifest: the single source of truth for which segments are live.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use crate::{
    StorageError, copies, deletions, descriptions,
    format::{self, ByteReader, HEADER_BYTES},
    gaps,
    rollups::RollupProgress,
    rules,
    store::MAX_START_NUMBER,
};

pub const FILE_NAME: &str = "MANIFEST";
const MAGIC: [u8; 4] = *b"NVMF";
const VERSION: u32 = 1;
/// Starts with the files that the database needs. Builds that only know the first version would show deleted points, or
/// delete some too early, so they must not open it.
const VERSION_WITH_REQUIRED_FILES: u32 = 2;
/// Ends with how far each rollup is. Other builds would delete points that a rollup still needs.
const VERSION_WITH_ROLLUPS: u32 = 3;
/// The newest version that this build writes. See [`crate::WRITTEN_FORMATS`].
pub(crate) const NEWEST_VERSION: u32 = VERSION_WITH_ROLLUPS;
/// Most live segments, which bounds how much memory reading a manifest can use.
const MAX_SEGMENTS: usize = 1 << 20;
/// The highest generation that a manifest can have, as unreachable as [`MAX_START_NUMBER`].
const MAX_GENERATION: u64 = 1 << 60;
/// Most rollups, for the same reason.
const MAX_ROLLUPS: usize = 1 << 12;
/// Length of the longest manifest.
const MAX_BYTES: usize = HEADER_BYTES + 32 + MAX_SEGMENTS * 8 + MAX_ROLLUPS * RollupProgress::BYTES;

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
            if copies::exists(&directory.join(name))? {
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
    /// How far each rollup is, in the order of their numbers. If there are any, the file of rules is required.
    pub rollups: Vec<RollupProgress>,
}

impl Manifest {
    /// Returns the generation of the manifest that replaces this one, or an error if a manifest can't have it: it would
    /// be written, and never be read again.
    pub fn next_generation(&self) -> Result<u64, StorageError> {
        if self.generation >= MAX_GENERATION {
            return Err(StorageError::InvalidInput("generations are used up"));
        }
        Ok(self.generation + 1)
    }

    /// Reads the newer intact copy of the manifest of a directory without changing anything, or returns `None` if
    /// there is none.
    pub fn load(directory: &Path) -> Result<Option<Self>, StorageError> {
        Ok(read(directory)?.value)
    }

    /// Atomically and durably replaces the manifest of a directory, in both copies. Files that only the earlier
    /// version names may be deleted once this returns.
    pub fn store(&self, directory: &Path) -> Result<(), StorageError> {
        self.store_noting(directory, &mut false)
    }

    /// Does the same, and sets `may_be_in_place` once a copy of this version can be in place, even if this fails then.
    pub fn store_noting(
        &self,
        directory: &Path,
        may_be_in_place: &mut bool,
    ) -> Result<(), StorageError> {
        if self.segments.len() > MAX_SEGMENTS {
            return Err(StorageError::InvalidInput("too many live segments"));
        }
        self.check_rollups().map_err(StorageError::InvalidInput)?;
        copies::publish_noting(&path(directory), &self.encode(), may_be_in_place)
    }

    /// Returns what is wrong with the list of rollups.
    fn check_rollups(&self) -> Result<(), &'static str> {
        if self.rollups.is_empty() {
            return Ok(());
        }
        let live = self.segments.len() as u64;
        if self.rollups.len() > MAX_ROLLUPS {
            Err("too many rollups")
        } else if !self.required.contains(RequiredFiles::RULES) {
            Err("the rules of the rollups aren't required")
        } else if !self.rollups.is_sorted_by(|a, b| a.number < b.number) {
            Err("the rollups are out of order")
        } else if self
            .rollups
            .iter()
            .any(|rollup| rollup.done_segments > live)
        {
            Err("a rollup is done with more segments than there are")
        } else {
            Ok(())
        }
    }

    fn encode(&self) -> Vec<u8> {
        let has_rollups = !self.rollups.is_empty();
        let mut bytes = if self.required.is_empty() {
            // Every build can read this.
            format::header(MAGIC, VERSION).to_vec()
        } else {
            let version = if has_rollups {
                VERSION_WITH_ROLLUPS
            } else {
                VERSION_WITH_REQUIRED_FILES
            };
            let header = format::header(MAGIC, version);
            [&header[..], &self.required.0.to_le_bytes()].concat()
        };
        bytes.extend_from_slice(&self.generation.to_le_bytes());
        bytes.extend_from_slice(&self.first_log.to_le_bytes());
        if has_rollups {
            bytes.extend_from_slice(&(self.segments.len() as u64).to_le_bytes());
        }
        for segment in &self.segments {
            bytes.extend_from_slice(&segment.to_le_bytes());
        }
        for rollup in &self.rollups {
            rollup.encode(&mut bytes);
        }
        let checksum = crc32fast::hash(&bytes[HEADER_BYTES..]);
        bytes.extend_from_slice(&checksum.to_le_bytes());
        bytes
    }
}

fn path(directory: &Path) -> PathBuf {
    directory.join(FILE_NAME)
}

pub(crate) fn read(directory: &Path) -> Result<copies::Copies<Manifest>, StorageError> {
    let max_bytes = MAX_BYTES as u64;
    let is_newer = |new: &Manifest, old: &Manifest| new.generation > old.generation;
    copies::read(&path(directory), max_bytes, decode, is_newer)
}

fn decode(path: &Path, bytes: &[u8]) -> Result<Manifest, StorageError> {
    let damaged = |reason| StorageError::damaged(path, reason);
    let (header, rest) = bytes
        .split_first_chunk::<HEADER_BYTES>()
        .ok_or_else(|| damaged("file is too short to be a manifest"))?;
    let versions = [VERSION, VERSION_WITH_REQUIRED_FILES, VERSION_WITH_ROLLUPS];
    let version = format::check_header(path, *header, MAGIC, &versions)?;
    let (body, checksum) = rest
        .split_last_chunk::<4>()
        .ok_or_else(|| damaged("file is too short to be a manifest"))?;
    if crc32fast::hash(body) != u32::from_le_bytes(*checksum) {
        return Err(damaged("checksum mismatch"));
    }
    let mut reader = ByteReader::new(body);
    let mut required = RequiredFiles::default();
    if version != VERSION {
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
    let manifest = decode_body(reader, version == VERSION_WITH_ROLLUPS).map_err(damaged)?;
    let manifest = Manifest {
        required,
        ..manifest
    };
    manifest.check_rollups().map_err(damaged)?;
    Ok(manifest)
}

fn decode_body(mut reader: ByteReader<'_>, has_rollups: bool) -> Result<Manifest, &'static str> {
    let mut manifest = Manifest {
        generation: reader.u64()?,
        first_log: reader.u64()?,
        segments: Vec::new(),
        ..Manifest::default()
    };
    // Each change of the manifest adds one, so it never gets anywhere near this.
    if manifest.generation > MAX_GENERATION {
        return Err("the generation is higher than any manifest gets");
    }
    let mut left = if has_rollups { reader.u64()? } else { u64::MAX };
    let mut seen = HashSet::new();
    while left > 0 && !reader.is_empty() {
        let segment = reader.u64()?;
        if segment > MAX_START_NUMBER {
            return Err("a segment has a number that no store gives");
        }
        if !seen.insert(segment) {
            return Err("a segment is listed twice");
        }
        manifest.segments.push(segment);
        left -= 1;
    }
    if has_rollups {
        if reader.is_empty() {
            return Err("there are no rollups");
        }
        while !reader.is_empty() {
            manifest.rollups.push(RollupProgress::decode(&mut reader)?);
        }
    }
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A manifest that could not be read again, or would say something that can't be, is not stored, and the one before
    /// stays.
    #[test]
    fn a_manifest_that_cant_be_is_not_stored() {
        let directory = tempfile::tempdir().unwrap();
        let rollup = RollupProgress::new;
        let valid = || Manifest {
            generation: 1,
            segments: vec![1, 2],
            required: RequiredFiles::RULES,
            rollups: vec![rollup(1), rollup(2)],
            ..Manifest::default()
        };
        valid().store(directory.path()).unwrap();

        let too_many = MAX_ROLLUPS as u64 + 1;
        let done = RollupProgress {
            done_segments: 3,
            ..rollup(1)
        };
        let cases = [
            (
                "too many live segments",
                Manifest {
                    segments: (0..=MAX_SEGMENTS as u64).collect(),
                    ..valid()
                },
            ),
            (
                "too many rollups",
                Manifest {
                    rollups: (0..too_many).map(rollup).collect(),
                    ..valid()
                },
            ),
            (
                "the rules of the rollups aren't required",
                Manifest {
                    required: RequiredFiles::default(),
                    ..valid()
                },
            ),
            (
                "the rollups are out of order",
                Manifest {
                    rollups: vec![rollup(2), rollup(1)],
                    ..valid()
                },
            ),
            (
                "a rollup is done with more segments than there are",
                Manifest {
                    rollups: vec![done],
                    ..valid()
                },
            ),
        ];
        for (reason, manifest) in cases {
            let error = manifest.store(directory.path()).unwrap_err();
            assert!(
                matches!(error, StorageError::InvalidInput(found) if found == reason),
                "{error}, not {reason}"
            );
            let stored = Manifest::load(directory.path()).unwrap();
            assert_eq!(stored, Some(valid()), "{reason}");
        }
    }
}
