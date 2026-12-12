//! Errors that name the file, and where possible the block, that caused them.

use std::{
    fmt, io,
    ops::Range,
    path::{Path, PathBuf},
};

use nova_compression::CodecError;
use nova_types::SeriesKey;
use thiserror::Error;

/// Segment and manifest errors.
#[derive(Debug, Error)]
pub enum StorageError {
    /// An I/O operation failed.
    #[error("I/O error on {}: {source}", .path.display())]
    Io {
        /// The file or directory being accessed.
        path: PathBuf,
        /// What went wrong.
        source: io::Error,
    },
    /// A file's header, index, or footer is damaged, so nothing in the file can be trusted.
    #[error("{} is damaged: {reason}", .path.display())]
    Damaged {
        /// The damaged file.
        path: PathBuf,
        /// What is wrong with it.
        reason: &'static str,
    },
    /// One block of a segment is damaged. The other blocks may be intact.
    #[error(transparent)]
    DamagedBlock(#[from] DamagedBlock),
    /// An intact file uses a format version this build does not know.
    #[error("{} uses unsupported format version {version}", .path.display())]
    UnsupportedVersion {
        /// The file.
        path: PathBuf,
        /// The version in its header.
        version: u32,
    },
    /// The manifest lists a segment that does not exist.
    #[error("segment {} is listed in the manifest but missing", .0.display())]
    MissingSegment(PathBuf),
    /// A directory holds segments but no manifest, so which of them are live is unknown.
    #[error("{} holds segments but no manifest", .0.display())]
    MissingManifest(PathBuf),
    /// The caller passed something that cannot be stored.
    #[error("invalid input: {0}")]
    InvalidInput(&'static str),
}

impl StorageError {
    /// A stable, machine-readable identifier for this error. Unlike the [`fmt::Display`] message,
    /// this string does not change across releases.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Io { .. } => "IO",
            Self::Damaged { .. } | Self::DamagedBlock(_) => "CORRUPT",
            Self::UnsupportedVersion { .. } => "UNSUPPORTED_VERSION",
            Self::MissingSegment(_) => "MISSING_SEGMENT",
            Self::MissingManifest(_) => "MISSING_MANIFEST",
            Self::InvalidInput(_) => "INVALID_INPUT",
        }
    }

    pub(crate) fn io(path: &Path, source: io::Error) -> Self {
        Self::Io {
            path: path.to_owned(),
            source,
        }
    }

    pub(crate) fn damaged(path: &Path, reason: &'static str) -> Self {
        Self::Damaged {
            path: path.to_owned(),
            reason,
        }
    }
}

/// Identifies a damaged block.
#[derive(Debug)]
pub struct DamagedBlock {
    /// The segment file.
    pub path: PathBuf,
    /// The series whose points are affected.
    pub series: SeriesKey,
    /// Position of the block within its series, counting from zero.
    pub block: usize,
    /// Byte positions of the block in the file.
    pub bytes: Range<u64>,
    /// What is wrong with it.
    pub fault: BlockFault,
}

impl fmt::Display for DamagedBlock {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} is damaged: block {} of series {} at bytes {}..{}: {}",
            self.path.display(),
            self.block,
            self.series,
            self.bytes.start,
            self.bytes.end,
            self.fault
        )
    }
}

impl std::error::Error for DamagedBlock {}

/// What is wrong with a damaged block.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlockFault {
    /// The bytes do not match their checksum.
    Checksum,
    /// The checksum matches, but a column cannot be decoded. It may use a newer codec.
    Column(CodecError),
    /// The points are out of order or disagree with the block's statistics.
    Points,
}

impl fmt::Display for BlockFault {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Checksum => formatter.write_str("checksum mismatch"),
            Self::Column(error) => error.fmt(formatter),
            Self::Points => formatter.write_str("points do not match the index"),
        }
    }
}
