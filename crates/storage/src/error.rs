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
    /// A directory has no file `BACKUP`, so it is no backup, or not a complete one.
    #[error("{} is not a complete backup, because it has no file BACKUP", .0.display())]
    NoBackup(PathBuf),
    /// There is a backup with this name.
    #[error("{} exists already; backups are never replaced", .0.display())]
    BackupExists(PathBuf),
    /// Another backup is being written to this directory.
    #[error("another backup or a copy for a replica is being made, so none can start in {}", .0.display())]
    BackupRunning(PathBuf),
    /// The caller passed something that cannot be stored.
    #[error("invalid input: {0}")]
    InvalidInput(&'static str),

    /// A segment that couldn't be read isn't tried again yet, because reading its index needs more memory than is
    /// free. It is tried again later.
    #[error(
        "{} isn't read again yet: there isn't room in memory for its index, which needs about {needed} bytes while \
         {free} are free",
        .path.display()
    )]
    NoMemory {
        /// The segment file.
        path: PathBuf,
        /// About how many bytes reading its index takes.
        needed: u64,
        /// How many bytes were free.
        free: u64,
    },
}

impl StorageError {
    /// A stable, machine-readable identifier for this error. Unlike the [`fmt::Display`] message,
    /// this string does not change across releases.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Io { source, .. } if nova_wal::is_disk_full(source) => "DISK_FULL",
            Self::Io { .. } => "IO",
            Self::Damaged { .. } | Self::DamagedBlock(_) => "CORRUPT",
            Self::UnsupportedVersion { .. } => "UNSUPPORTED_VERSION",
            Self::MissingSegment(_) => "MISSING_SEGMENT",
            Self::MissingManifest(_) => "MISSING_MANIFEST",
            Self::NoBackup(_) => "NO_BACKUP",
            Self::BackupExists(_) => "BACKUP_EXISTS",
            Self::BackupRunning(_) => "BACKUP_RUNNING",
            Self::InvalidInput(_) => "INVALID_INPUT",
            Self::NoMemory { .. } => "MEMORY_LIMIT",
        }
    }

    /// Returns the file or directory that the text of this error names, with its whole path.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::Io { path, .. }
            | Self::Damaged { path, .. }
            | Self::DamagedBlock(DamagedBlock { path, .. })
            | Self::UnsupportedVersion { path, .. }
            | Self::MissingSegment(path)
            | Self::MissingManifest(path)
            | Self::NoBackup(path)
            | Self::BackupExists(path)
            | Self::BackupRunning(path)
            | Self::NoMemory { path, .. } => Some(path),
            Self::InvalidInput(_) => None,
        }
    }

    /// Returns whether the file is intact, but only a newer build can read it.
    #[must_use]
    pub fn needs_newer_version(&self) -> bool {
        match self {
            Self::UnsupportedVersion { .. } => true,
            Self::DamagedBlock(damage) => {
                damage.fault == BlockFault::Column(CodecError::UnknownCodec)
            }
            _ => false,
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
    /// The file ends before the block. Only a segment whose index was taken from its copy can have that.
    Missing,
    /// The disk reports that it can't read the bytes. Only a check for a repair returns this. Other reads
    /// fail with [`StorageError::Io`].
    Unreadable,
}

impl fmt::Display for BlockFault {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Checksum => formatter.write_str("checksum mismatch"),
            Self::Column(error) => error.fmt(formatter),
            Self::Points => formatter.write_str("points do not match the index"),
            Self::Missing => formatter.write_str("the file ends before it"),
            Self::Unreadable => formatter.write_str("the disk can't read it"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{io, path::Path};

    use super::{BlockFault, DamagedBlock, StorageError};

    #[test]
    fn each_fault_of_a_block_says_what_is_wrong() {
        let texts = [
            (BlockFault::Checksum, "checksum mismatch"),
            (BlockFault::Points, "points do not match the index"),
            (BlockFault::Missing, "the file ends before it"),
            (BlockFault::Unreadable, "the disk can't read it"),
        ];
        for (fault, text) in texts {
            assert_eq!(fault.to_string(), text);
        }
    }

    #[test]
    fn a_full_disk_has_a_code_of_its_own() {
        let code = |kind| StorageError::io(Path::new("segments"), io::Error::from(kind)).code();
        assert_eq!(code(io::ErrorKind::StorageFull), "DISK_FULL");
        assert_eq!(code(io::ErrorKind::QuotaExceeded), "DISK_FULL");
        assert_eq!(code(io::ErrorKind::PermissionDenied), "IO");
    }

    #[test]
    fn an_error_about_a_file_names_it_with_its_whole_path() {
        let path = Path::new("data/segments/1.seg");
        let block = DamagedBlock {
            path: path.to_owned(),
            series: "cpu".parse().unwrap(),
            block: 0,
            bytes: 0..1,
            fault: BlockFault::Checksum,
        };
        let version = 9;
        let errors = [
            StorageError::io(path, io::Error::from(io::ErrorKind::NotFound)),
            StorageError::damaged(path, "checksum mismatch"),
            StorageError::DamagedBlock(block),
            StorageError::UnsupportedVersion {
                path: path.to_owned(),
                version,
            },
            StorageError::MissingSegment(path.to_owned()),
            StorageError::MissingManifest(path.to_owned()),
            StorageError::NoBackup(path.to_owned()),
            StorageError::BackupExists(path.to_owned()),
            StorageError::BackupRunning(path.to_owned()),
        ];
        for error in errors {
            assert_eq!(error.path(), Some(path), "{error}");
        }
        assert_eq!(StorageError::InvalidInput("no points").path(), None);
    }
}
