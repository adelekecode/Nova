//! The file `BACKUP`, which lists the files of a backup. `docs/rfcs/0020-backup-and-restore.md` specifies it.

use std::{
    collections::HashSet,
    fmt, fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use crate::{
    StorageError, deletions, descriptions,
    files::UnpublishedFile,
    format::{self, ByteReader, HEADER_BYTES},
    gaps,
    index::{decode_text, encode_text},
    manifest::{self, RequiredFiles},
    rules, store,
};

pub const FILE_NAME: &str = "BACKUP";
pub const SEGMENTS_DIRECTORY: &str = "segments";
const MAGIC: [u8; 4] = *b"NVBK";
/// The version of a backup without notes about lost points. One that has them is written in [`VERSION_WITH_GAPS`],
/// which earlier builds refuse as newer, since without the notes they would read the lost points as if they never
/// existed. Every other backup stays in this version, so that earlier builds can still restore it.
const VERSION: u32 = 1;
const VERSION_WITH_GAPS: u32 = 2;
/// The newest version that this build writes. See [`crate::WRITTEN_FORMATS`].
pub(crate) const NEWEST_VERSION: u32 = VERSION_WITH_GAPS;
/// Longest file that is read, which bounds the memory that this can use. It is enough for as many segments as a
/// manifest can have.
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// A file that a backup can have. There are no others, so a list can't name a path outside of the backup.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum BackupFile {
    /// The limits that operators have set.
    Rules,
    /// The deletions that still apply to points in its segments.
    Deletions,
    /// The descriptions of series.
    Descriptions,
    /// The notes about points that can't be read, also of segments that the backup lacks for that reason. Only a
    /// backup of version 2 has it.
    Gaps,
    /// The list of live segments. Every backup has one.
    Manifest,
    /// The segment with this number.
    Segment(u64),
}

impl BackupFile {
    /// Returns where the file is in a backup.
    #[must_use]
    pub fn path(self, backup: &Path) -> PathBuf {
        backup.join(self.to_string())
    }

    fn parse(path: &str) -> Option<Self> {
        let found = match path.strip_prefix(SEGMENTS_DIRECTORY) {
            Some(path) => match path.strip_prefix('/')? {
                manifest::FILE_NAME => Self::Manifest,
                name => Self::Segment(store::parse_segment_name(name)?),
            },
            None => match path {
                rules::FILE_NAME => Self::Rules,
                deletions::FILE_NAME => Self::Deletions,
                descriptions::FILE_NAME => Self::Descriptions,
                gaps::FILE_NAME => Self::Gaps,
                _ => return None,
            },
        };
        Some(found)
    }
}

/// Writes the path within the backup, with `/` on every system.
impl fmt::Display for BackupFile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let in_segments = |name: &str| format!("{SEGMENTS_DIRECTORY}/{name}");
        formatter.write_str(&match self {
            Self::Rules => rules::FILE_NAME.to_owned(),
            Self::Deletions => deletions::FILE_NAME.to_owned(),
            Self::Descriptions => descriptions::FILE_NAME.to_owned(),
            Self::Gaps => gaps::FILE_NAME.to_owned(),
            Self::Manifest => in_segments(manifest::FILE_NAME),
            Self::Segment(number) => in_segments(&store::segment_name(*number)),
        })
    }
}

/// A file as it was when the backup was made.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BackupEntry {
    /// Which file this is.
    pub file: BackupFile,
    /// Its length.
    pub bytes: u64,
    /// The CRC-32 of its contents.
    pub checksum: u32,
    /// How many blocks of a segment were damaged already. Zero for other files.
    pub damaged_blocks: u32,
}

/// What `BACKUP` says about a backup.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Backup {
    /// When the backup was made, in Unix milliseconds. It has everything that was confirmed before.
    pub timestamp: i64,
    /// How long points were kept if nothing else was set for them, in milliseconds. Zero means forever.
    pub retention_ms: u64,
    /// The version of Nova that made it.
    pub version: String,
    /// Number of points in its segments.
    pub points: u64,
    /// All files except `BACKUP` itself.
    pub files: Vec<BackupEntry>,
    /// How many segments of the database it lacks, because they couldn't be read when it was made, without those of
    /// which every point had expired. Notes in `GAPS` say what they had. Only a backup of version 2 has any.
    pub left_out_segments: u64,
}

impl Backup {
    /// The name of the file. Only backups have it.
    pub const FILE_NAME: &str = FILE_NAME;

    /// Reads `BACKUP` in a directory.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::NoBackup`] if there is none, or another error if it is damaged, has an unsupported
    /// version, or can't be read.
    pub fn load(directory: &Path) -> Result<Self, StorageError> {
        let path = directory.join(FILE_NAME);
        let len = match fs::metadata(&path) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Err(StorageError::NoBackup(directory.to_owned()));
            }
            Err(error) => return Err(StorageError::io(&path, error)),
        };
        if len > MAX_FILE_BYTES {
            return Err(StorageError::damaged(&path, "file is too long"));
        }
        let bytes = fs::read(&path).map_err(|error| StorageError::io(&path, error))?;
        decode(&path, &bytes)
    }

    /// Atomically and durably writes `BACKUP` to a directory. It comes last, when all files that it lists are
    /// complete.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::InvalidInput`] if the list is too long or couldn't be read again, or another
    /// error if it can't be written.
    pub fn store(&self, directory: &Path) -> Result<(), StorageError> {
        if let Some(problem) = self.problem() {
            return Err(StorageError::InvalidInput(problem));
        }
        let bytes = self
            .encode()
            .filter(|bytes| bytes.len() as u64 <= MAX_FILE_BYTES)
            .ok_or(StorageError::InvalidInput("the list of files is too long"))?;
        let mut file = UnpublishedFile::create(directory.join(FILE_NAME))?;
        file.write(&bytes)?;
        file.publish()
    }

    /// Returns the size of all files in the list.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        let sizes = self.files.iter().map(|entry| entry.bytes);
        sizes.fold(0, u64::saturating_add)
    }

    /// Returns how many blocks were damaged already when the backup was made.
    #[must_use]
    pub fn damaged_blocks(&self) -> u64 {
        let blocks = self.files.iter();
        blocks.map(|entry| u64::from(entry.damaged_blocks)).sum()
    }

    /// Returns whether the backup has notes about points that can't be read.
    #[must_use]
    pub fn has_gaps(&self) -> bool {
        self.files
            .iter()
            .any(|entry| entry.file == BackupFile::Gaps)
    }

    /// Returns why this can't be the list of a backup, or `None` if it can.
    fn problem(&self) -> Option<&'static str> {
        // People see it at their terminal.
        if self.version.chars().any(char::is_control) {
            return Some("the version of Nova has control characters");
        }
        let mut seen = HashSet::new();
        for entry in &self.files {
            if !seen.insert(entry.file) {
                return Some("a file is listed twice");
            }
            if entry.damaged_blocks > 0 && !matches!(entry.file, BackupFile::Segment(_)) {
                return Some("a file without blocks has damaged ones");
            }
        }
        if self.left_out_segments > 0 && !self.has_gaps() {
            return Some("segments are left out without notes about them");
        }
        (!seen.contains(&BackupFile::Manifest)).then_some("the manifest isn't listed")
    }

    fn encode(&self) -> Option<Vec<u8>> {
        let version = if self.has_gaps() {
            VERSION_WITH_GAPS
        } else {
            VERSION
        };
        let mut bytes = format::header(MAGIC, version).to_vec();
        bytes.extend_from_slice(&self.timestamp.to_le_bytes());
        bytes.extend_from_slice(&self.retention_ms.to_le_bytes());
        encode_text(&mut bytes, &self.version)?;
        bytes.extend_from_slice(&self.points.to_le_bytes());
        bytes.extend_from_slice(&u32::try_from(self.files.len()).ok()?.to_le_bytes());
        for entry in &self.files {
            encode_text(&mut bytes, &entry.file.to_string())?;
            bytes.extend_from_slice(&entry.bytes.to_le_bytes());
            bytes.extend_from_slice(&entry.checksum.to_le_bytes());
            bytes.extend_from_slice(&entry.damaged_blocks.to_le_bytes());
        }
        if version == VERSION_WITH_GAPS {
            bytes.extend_from_slice(&self.left_out_segments.to_le_bytes());
        }
        let checksum = crc32fast::hash(&bytes[HEADER_BYTES..]);
        bytes.extend_from_slice(&checksum.to_le_bytes());
        Some(bytes)
    }
}

/// Returns whether a list has all files without which a database must not be opened.
pub fn has_all(files: &[BackupEntry], required: RequiredFiles) -> bool {
    required.names().all(|name| {
        let required = BackupFile::parse(name);
        files.iter().any(|entry| Some(entry.file) == required)
    })
}

fn decode(path: &Path, bytes: &[u8]) -> Result<Backup, StorageError> {
    let damaged = |reason| StorageError::damaged(path, reason);
    let (header, rest) = bytes
        .split_first_chunk::<HEADER_BYTES>()
        .ok_or_else(|| damaged("file is too short to list a backup"))?;
    let version = format::check_header(path, *header, MAGIC, &[VERSION, VERSION_WITH_GAPS])?;
    let (body, checksum) = rest
        .split_last_chunk::<4>()
        .ok_or_else(|| damaged("file is too short to list a backup"))?;
    if crc32fast::hash(body) != u32::from_le_bytes(*checksum) {
        return Err(damaged("checksum mismatch"));
    }
    let backup = decode_body(body, version).map_err(damaged)?;
    // Each version is written for one case only, so the other is damage.
    if backup.has_gaps() != (version == VERSION_WITH_GAPS) {
        return Err(damaged(
            "the version doesn't fit whether the backup has notes of gaps",
        ));
    }
    match backup.problem() {
        Some(problem) => Err(damaged(problem)),
        None => Ok(backup),
    }
}

fn decode_body(body: &[u8], version: u32) -> Result<Backup, &'static str> {
    let mut reader = ByteReader::new(body);
    let mut backup = Backup {
        timestamp: reader.i64()?,
        retention_ms: reader.u64()?,
        version: decode_text(&mut reader)?.to_owned(),
        points: reader.u64()?,
        files: Vec::new(),
        left_out_segments: 0,
    };
    // The count alone must not decide how much memory is taken.
    for _ in 0..reader.u32()? {
        let path = decode_text(&mut reader)?;
        backup.files.push(BackupEntry {
            file: BackupFile::parse(path).ok_or("a path is not one of a backup")?,
            bytes: reader.u64()?,
            checksum: reader.u32()?,
            damaged_blocks: reader.u32()?,
        });
    }
    if version == VERSION_WITH_GAPS {
        backup.left_out_segments = reader.u64()?;
    }
    if !reader.is_empty() {
        return Err("there is more after the last file");
    }
    Ok(backup)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::{Backup, BackupEntry, BackupFile, FILE_NAME, MAGIC, VERSION, VERSION_WITH_GAPS};
    use crate::{
        StorageError,
        format::{self, HEADER_BYTES},
    };

    fn entry(file: BackupFile) -> BackupEntry {
        BackupEntry {
            file,
            bytes: 5,
            checksum: 6,
            damaged_blocks: 0,
        }
    }

    fn backup(files: &[BackupFile]) -> Backup {
        Backup {
            timestamp: 1000,
            retention_ms: 2,
            version: "0.1".to_owned(),
            points: 3,
            files: files.iter().copied().map(entry).collect(),
            left_out_segments: 0,
        }
    }

    /// The format is part of every backup, so it can't change without a new version.
    #[test]
    fn the_layout_is_fixed() {
        let directory = tempdir().unwrap();
        let mut backup = backup(&[BackupFile::Manifest, BackupFile::Segment(42)]);
        backup.files[1].damaged_blocks = 7;
        backup.store(directory.path()).unwrap();
        let bytes = fs::read(directory.path().join(FILE_NAME)).unwrap();
        assert_eq!(&bytes[..8], b"NVBK\x01\0\0\0");
        let fields = [
            &b"\xe8\x03\0\0\0\0\0\0\x02\0\0\0\0\0\0\0\x03\x000.1\x03\0\0\0\0\0\0\0\x02\0\0\0"[..],
            b"\x11\0segments/MANIFEST\x05\0\0\0\0\0\0\0\x06\0\0\0\0\0\0\0",
            b"\x21\0segments/00000000000000000042.seg\x05\0\0\0\0\0\0\0\x06\0\0\0\x07\0\0\0",
        ];
        assert_eq!(&bytes[12..bytes.len() - 4], fields.concat());
    }

    /// Only a backup with notes about lost points has another version, which an earlier build refuses as newer rather
    /// than restore it without them. Every other backup stays as `the_layout_is_fixed` says.
    #[test]
    fn notes_of_gaps_make_a_backup_of_version_2() {
        let directory = tempdir().unwrap();
        let path = directory.path().join(FILE_NAME);
        let without = backup(&[BackupFile::Manifest, BackupFile::Segment(42)]);
        without.store(directory.path()).unwrap();
        let bytes_without = fs::read(&path).unwrap();
        assert_eq!(&bytes_without[..8], b"NVBK\x01\0\0\0");
        assert!(!Backup::load(directory.path()).unwrap().has_gaps());

        // Only version 2 says how many segments the backup lacks.
        let with = Backup {
            left_out_segments: 3,
            ..backup(&[
                BackupFile::Manifest,
                BackupFile::Gaps,
                BackupFile::Segment(42),
            ])
        };
        with.store(directory.path()).unwrap();
        let bytes = fs::read(&path).unwrap();
        assert_eq!(&bytes[..8], b"NVBK\x02\0\0\0");
        assert_eq!(Backup::load(directory.path()).unwrap(), with);
        // An earlier build checks the header against the only version it knows.
        let header = *bytes.first_chunk::<HEADER_BYTES>().unwrap();
        let error = format::check_header(&path, header, MAGIC, &[VERSION]).unwrap_err();
        assert_eq!(error.code(), "UNSUPPORTED_VERSION", "{error}");

        // Each version fits only its own case.
        for (version, other) in [(VERSION, &bytes), (VERSION_WITH_GAPS, &bytes_without)] {
            let mut bytes = other.clone();
            bytes[..HEADER_BYTES].copy_from_slice(&format::header(MAGIC, version));
            fs::write(&path, bytes).unwrap();
            let error = Backup::load(directory.path()).unwrap_err();
            assert!(matches!(error, StorageError::Damaged { .. }), "{error}");
        }
    }

    #[test]
    fn only_known_paths_are_valid() {
        let files = [
            (BackupFile::Rules, "RULES"),
            (BackupFile::Deletions, "DELETIONS"),
            (BackupFile::Descriptions, "DESCRIPTIONS"),
            (BackupFile::Gaps, "GAPS"),
            (BackupFile::Manifest, "segments/MANIFEST"),
            (
                BackupFile::Segment(u64::MAX),
                "segments/18446744073709551615.seg",
            ),
        ];
        for (file, path) in files {
            assert_eq!(file.to_string(), path);
            assert_eq!(BackupFile::parse(path), Some(file));
        }
        for path in [
            "",
            "../RULES",
            "/RULES",
            "./RULES",
            "rules",
            "RULES/",
            "BACKUP",
            "MANIFEST",
            "segments",
            "segments/",
            "segments/RULES",
            "segments//MANIFEST",
            "segments\\MANIFEST",
            "segmentsMANIFEST",
            "segments/../MANIFEST",
            "segments/1.seg",
            "segments/00000000000000000001.seg.tmp",
            "segments/+0000000000000000001.seg",
            "segments/18446744073709551616.seg",
        ] {
            assert_eq!(BackupFile::parse(path), None, "{path}");
        }
    }

    #[test]
    fn a_list_that_could_not_be_read_again_is_not_written() {
        let directory = tempdir().unwrap();
        let good = backup(&[BackupFile::Manifest]);
        let with_version = |version: String| Backup {
            version,
            ..good.clone()
        };
        let mut with_damage = good.clone();
        with_damage.files[0].damaged_blocks = 1;
        let left_out_without_notes = Backup {
            left_out_segments: 1,
            ..good.clone()
        };
        for bad in [
            backup(&[]),
            backup(&[BackupFile::Manifest, BackupFile::Manifest]),
            with_damage,
            left_out_without_notes,
            with_version("0.1\x1b[2J".to_owned()),
            with_version("x".repeat(70_000)),
        ] {
            let error = bad.store(directory.path()).unwrap_err();
            assert_eq!(error.code(), "INVALID_INPUT");
        }
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
        let error = Backup::load(directory.path()).unwrap_err();
        assert_eq!(error.code(), "NO_BACKUP");
        good.store(directory.path()).unwrap();
        assert_eq!(Backup::load(directory.path()).unwrap(), good);
    }

    #[test]
    fn crafted_sizes_do_not_overflow() {
        let mut backup = backup(&[BackupFile::Manifest, BackupFile::Segment(1)]);
        backup.files[0].bytes = u64::MAX;
        assert_eq!(backup.bytes(), u64::MAX);
    }
}
