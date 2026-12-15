//! The file of what clients said about series, such as their labels.
//!
//! After the header, there are records: the length of the body as a `u32`, the checksum of the body, and the
//! body. Records are only ever added, and each is durable before the next one is written. So if the last
//! one is incomplete, it was never acknowledged.
//!
//! A body holds one or more descriptions, which are stored together. Each has one byte that tells whether
//! there is a retention, the retention in milliseconds as a `u64`, the series, and the number of labels as a
//! `u32` followed by their names and values. Text is stored as its length as a `u32` and its bytes.

use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

use nova_wal::sync;

use crate::{
    StorageError,
    files::UnpublishedFile,
    format::{self, ByteReader, HEADER_BYTES},
};

pub const FILE_NAME: &str = "DESCRIPTIONS";
const MAGIC: [u8; 4] = *b"NVDS";
const VERSION: u32 = 1;
const RECORD_HEADER_BYTES: usize = 8;
/// Shortest body, with an empty name and no labels.
const MIN_BODY_BYTES: usize = 17;
const MAX_BODY_BYTES: usize = 1024 * 1024;

/// What a client said about one series. Whether it makes sense is up to the caller.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoredDescription {
    /// The series.
    pub series: String,
    /// How long to keep its points in milliseconds, with zero for forever, or `None` if the client didn't
    /// say.
    pub retention_ms: Option<u64>,
    /// Labels with their values.
    pub labels: Vec<(String, String)>,
}

/// The descriptions in a directory. The file only exists once there is one.
#[derive(Debug)]
pub struct DescriptionFile {
    path: PathBuf,
    output: Option<Output>,
    /// Set while it isn't known how much of the file is valid.
    is_uncertain: bool,
}

#[derive(Debug)]
struct Output {
    file: File,
    length: u64,
}

/// Returns where the descriptions of a database are.
#[must_use]
pub fn descriptions_path(directory: &Path) -> PathBuf {
    directory.join(FILE_NAME)
}

/// Atomically and durably creates a file without any descriptions, in place of any that is there.
///
/// # Errors
///
/// Returns an error if it can't be written.
pub fn store_no_descriptions(directory: &Path) -> Result<(), StorageError> {
    create(&descriptions_path(directory))
}

fn create(path: &Path) -> Result<(), StorageError> {
    let mut file = UnpublishedFile::create(path.to_owned())?;
    file.write(&format::header(MAGIC, VERSION))?;
    file.publish()
}

/// Returns what the file in a directory holds, from oldest to newest, without changing it.
///
/// # Errors
///
/// Returns an error if the file is damaged, has an unsupported version, or can't be read.
pub fn read_descriptions(directory: &Path) -> Result<Vec<StoredDescription>, StorageError> {
    let path = descriptions_path(directory);
    match fs::read(&path) {
        Ok(bytes) => Ok(decode(&path, &bytes)?.0),
        Err(missing) if missing.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(other) => Err(StorageError::io(&path, other)),
    }
}

impl DescriptionFile {
    /// Opens the file and returns what it holds, from oldest to newest. An incomplete record at the end is
    /// removed, and its length is returned too.
    ///
    /// # Errors
    ///
    /// Returns an error if the file is damaged, has an unsupported version, or can't be read or repaired.
    pub fn open(directory: &Path) -> Result<(Self, Vec<StoredDescription>, u64), StorageError> {
        let path = descriptions_path(directory);
        let error = |error| StorageError::io(&path, error);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(missing) if missing.kind() == ErrorKind::NotFound => {
                let file = Self {
                    path,
                    output: None,
                    is_uncertain: false,
                };
                return Ok((file, Vec::new(), 0));
            }
            Err(other) => return Err(error(other)),
        };
        let (descriptions, length) = decode(&path, &bytes)?;
        let file = OpenOptions::new().append(true).open(&path).map_err(error)?;
        let cut = (bytes.len() - length) as u64;
        let length = length as u64;
        if cut > 0 {
            file.set_len(length).map_err(error)?;
        }
        // The last process can have ended before it synchronized what it wrote. That is visible from now on.
        sync::file(&file).map_err(error)?;
        let file = Self {
            path,
            output: Some(Output { file, length }),
            is_uncertain: false,
        };
        Ok((file, descriptions, cut))
    }

    /// Adds as many of the descriptions as can be stored together, starting with the first, and returns how
    /// many. They are durable when this returns.
    ///
    /// # Errors
    ///
    /// Returns an error if the first is too long or they can't be written. None of them is stored then. If
    /// removing what was written fails too, all of them may be found after a restart, and nothing else is
    /// added before they are removed.
    pub fn add(&mut self, descriptions: &[StoredDescription]) -> Result<usize, StorageError> {
        let (record, count) = encode(descriptions);
        if count == 0 {
            if descriptions.is_empty() {
                return Ok(0);
            }
            return Err(StorageError::InvalidInput("the description is too long"));
        }
        if self.output.is_none() {
            create(&self.path)?;
        }
        let error = |error| StorageError::io(&self.path, error);
        let output = match &mut self.output {
            Some(output) => output,
            none => none.insert(Output {
                file: OpenOptions::new()
                    .append(true)
                    .open(&self.path)
                    .map_err(error)?,
                length: HEADER_BYTES as u64,
            }),
        };
        if self.is_uncertain {
            output.restore().map_err(error)?;
        }
        self.is_uncertain = true;
        let written = output
            .file
            .write_all(&record)
            .and_then(|()| sync::file(&output.file));
        if let Err(failure) = written {
            self.is_uncertain = output.restore().is_err();
            return Err(error(failure));
        }
        self.is_uncertain = false;
        output.length += record.len() as u64;
        Ok(count)
    }
}

impl Output {
    /// Removes everything that was not acknowledged.
    fn restore(&mut self) -> std::io::Result<()> {
        self.file.set_len(self.length)?;
        sync::file(&self.file)
    }
}

/// Returns a record with as many of the descriptions as fit, and how many these are.
fn encode(descriptions: &[StoredDescription]) -> (Vec<u8>, usize) {
    let mut record = vec![0; RECORD_HEADER_BYTES];
    let mut count = 0;
    for description in descriptions {
        let length = record.len();
        let is_complete = encode_one(description, &mut record).is_some();
        if !is_complete || record.len() > RECORD_HEADER_BYTES + MAX_BODY_BYTES {
            record.truncate(length);
            break;
        }
        count += 1;
    }
    let (header, body) = record.split_at_mut(RECORD_HEADER_BYTES);
    let length = u32::try_from(body.len()).unwrap_or(u32::MAX);
    header[..4].copy_from_slice(&length.to_le_bytes());
    header[4..].copy_from_slice(&crc32fast::hash(body).to_le_bytes());
    (record, count)
}

fn encode_one(description: &StoredDescription, output: &mut Vec<u8>) -> Option<()> {
    output.push(u8::from(description.retention_ms.is_some()));
    output.extend_from_slice(&description.retention_ms.unwrap_or_default().to_le_bytes());
    let add_text = |text: &str, output: &mut Vec<u8>| {
        output.extend_from_slice(&u32::try_from(text.len()).ok()?.to_le_bytes());
        output.extend_from_slice(text.as_bytes());
        Some(())
    };
    add_text(&description.series, output)?;
    let labels = u32::try_from(description.labels.len()).ok()?;
    output.extend_from_slice(&labels.to_le_bytes());
    for (name, value) in &description.labels {
        add_text(name, output)?;
        add_text(value, output)?;
    }
    Some(())
}

/// Returns the descriptions, and how many bytes of the file are valid.
fn decode(path: &Path, bytes: &[u8]) -> Result<(Vec<StoredDescription>, usize), StorageError> {
    let damaged = |reason| StorageError::damaged(path, reason);
    let (header, _) = bytes
        .split_first_chunk::<HEADER_BYTES>()
        .ok_or_else(|| damaged("file is too short to hold descriptions"))?;
    format::check_header(path, *header, MAGIC, &[VERSION])?;
    let mut descriptions = Vec::new();
    let mut position = HEADER_BYTES;
    while position < bytes.len() {
        let Some(body) = read_record(&bytes[position..]) else {
            // Nothing is written after a record that isn't durable, so what follows this one shows that it
            // was complete at some time.
            let mut later = position + 1..bytes.len();
            if later.any(|start| read_record(&bytes[start..]).is_some()) {
                return Err(damaged("a description is damaged"));
            }
            break;
        };
        let mut reader = ByteReader::new(body);
        while !reader.is_empty() {
            descriptions.push(decode_one(&mut reader).map_err(damaged)?);
        }
        position += RECORD_HEADER_BYTES + body.len();
    }
    Ok((descriptions, position))
}

/// Returns the body of the record at the start of some bytes, if there is an intact one.
fn read_record(bytes: &[u8]) -> Option<&[u8]> {
    let mut reader = ByteReader::new(bytes);
    let length = usize::try_from(reader.u32().ok()?).ok()?;
    let checksum = reader.u32().ok()?;
    if !(MIN_BODY_BYTES..=MAX_BODY_BYTES).contains(&length) {
        return None;
    }
    let body = reader.bytes(length).ok()?;
    (crc32fast::hash(body) == checksum).then_some(body)
}

fn decode_one(reader: &mut ByteReader) -> Result<StoredDescription, &'static str> {
    let [has_retention] = reader.array()?;
    let retention_ms = reader.u64()?;
    let retention_ms = match has_retention {
        0 => None,
        1 => Some(retention_ms),
        _ => return Err("a description has an unknown kind of retention"),
    };
    let series = text(reader)?;
    let mut labels = Vec::new();
    for _ in 0..reader.u32()? {
        labels.push((text(reader)?, text(reader)?));
    }
    Ok(StoredDescription {
        series,
        retention_ms,
        labels,
    })
}

fn text(reader: &mut ByteReader) -> Result<String, &'static str> {
    let length = usize::try_from(reader.u32()?).map_err(|_| "a text is too long")?;
    let text = std::str::from_utf8(reader.bytes(length)?);
    Ok(text.map_err(|_| "a description is not text")?.to_owned())
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use tempfile::tempdir;

    use super::{DescriptionFile, FILE_NAME, HEADER_BYTES, MAX_BODY_BYTES, StoredDescription};
    use crate::StorageError;

    fn describe(
        series: &str,
        retention_ms: Option<u64>,
        labels: &[(&str, &str)],
    ) -> StoredDescription {
        let labels = labels.iter();
        StoredDescription {
            series: series.to_owned(),
            retention_ms,
            labels: labels
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
        }
    }

    fn some() -> [StoredDescription; 3] {
        [
            describe("a", Some(5), &[]),
            describe("", None, &[("sensor id", "wéb"), ("", "")]),
            describe("b", Some(0), &[("x", "1")]),
        ]
    }

    fn load(directory: &Path) -> Result<(Vec<StoredDescription>, u64), StorageError> {
        DescriptionFile::open(directory).map(|(_, descriptions, cut)| (descriptions, cut))
    }

    #[test]
    fn descriptions_are_kept_in_order() {
        let directory = tempdir().unwrap();
        for description in some() {
            let (mut file, _, _) = DescriptionFile::open(directory.path()).unwrap();
            assert_eq!(file.add(&[description]).unwrap(), 1);
        }
        assert_eq!(load(directory.path()).unwrap(), (some().to_vec(), 0));
        let (mut file, _, _) = DescriptionFile::open(directory.path()).unwrap();
        let long = describe(&"x".repeat(MAX_BODY_BYTES), None, &[]);
        assert!(matches!(
            file.add(&[long]),
            Err(StorageError::InvalidInput(_))
        ));
        file.add(&[describe("c", None, &[])]).unwrap();
        assert_eq!(load(directory.path()).unwrap().0.len(), 4);
    }

    #[test]
    fn descriptions_are_stored_together() {
        let directory = tempdir().unwrap();
        let (mut file, _, _) = DescriptionFile::open(directory.path()).unwrap();
        assert_eq!(file.add(&[]).unwrap(), 0);
        assert_eq!(file.add(&some()).unwrap(), 3);
        let path = directory.path().join(FILE_NAME);
        let intact = fs::read(&path).unwrap();
        assert_eq!(load(directory.path()).unwrap(), (some().to_vec(), 0));

        // All of them are stored or none.
        let end = intact.len() - 1;
        fs::write(&path, &intact[..end]).unwrap();
        let cut = (end - HEADER_BYTES) as u64;
        assert_eq!(load(directory.path()).unwrap(), (Vec::new(), cut));

        // Those that don't fit are left for the next time.
        let (mut file, _, _) = DescriptionFile::open(directory.path()).unwrap();
        let many = vec![describe(&"x".repeat(MAX_BODY_BYTES / 3), None, &[]); 5];
        assert_eq!(file.add(&many).unwrap(), 2);
        assert_eq!(file.add(&many[2..]).unwrap(), 2);
        assert_eq!(file.add(&many[4..]).unwrap(), 1);
        assert_eq!(load(directory.path()).unwrap(), (many, 0));
    }

    /// The format is part of the database, so it can't change without a new version.
    #[test]
    fn the_layout_is_fixed() {
        let directory = tempdir().unwrap();
        assert_eq!(load(directory.path()).unwrap(), (Vec::new(), 0));
        assert!(!directory.path().join(FILE_NAME).exists());
        let (mut file, _, _) = DescriptionFile::open(directory.path()).unwrap();
        file.add(&some()[2..=2]).unwrap();
        let bytes = fs::read(directory.path().join(FILE_NAME)).unwrap();
        assert_eq!(&bytes[..8], b"NVDS\x01\0\0\0");
        assert_eq!(&bytes[12..16], b"\x1c\0\0\0");
        assert_eq!(
            &bytes[20..],
            b"\x01\0\0\0\0\0\0\0\0\x01\0\0\0b\x01\0\0\0\x01\0\0\0x\x01\0\0\x001"
        );
    }

    #[test]
    fn only_the_last_record_can_be_incomplete() {
        let directory = tempdir().unwrap();
        let path = directory.path().join(FILE_NAME);
        let mut ends = Vec::new();
        let (mut file, _, _) = DescriptionFile::open(directory.path()).unwrap();
        for description in some() {
            assert_eq!(file.add(&[description]).unwrap(), 1);
            ends.push(usize::try_from(fs::metadata(&path).unwrap().len()).unwrap());
        }
        let intact = fs::read(&path).unwrap();
        let without_last = &some()[..2];

        // A crash can leave a part of it, or zeros in place of some of it.
        for end in ends[1]..ends[2] {
            for is_filled in [false, true] {
                let mut bytes = intact[..end].to_vec();
                bytes.resize(if is_filled { ends[2] } else { end }, 0);
                if bytes == intact {
                    continue;
                }
                fs::write(&path, &bytes).unwrap();
                let (found, cut) = load(directory.path()).unwrap();
                assert_eq!(found, without_last);
                assert_eq!(cut, (bytes.len() - ends[1]) as u64);
                assert_eq!(fs::read(&path).unwrap(), intact[..ends[1]]);
            }
        }
        let mut bytes = intact.clone();
        bytes[ends[1]..ends[1] + 8].fill(0);
        fs::write(&path, &bytes).unwrap();
        assert_eq!(load(directory.path()).unwrap().0, without_last);

        // Any other damage means that something was lost.
        for position in 0..ends[1] {
            let mut bytes = intact.clone();
            bytes[position] ^= 1;
            fs::write(&path, &bytes).unwrap();
            let error = load(directory.path()).unwrap_err();
            assert!(matches!(error, StorageError::Damaged { .. }), "{position}");
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn a_record_that_was_not_acknowledged_is_removed_before_the_next() {
        let directory = tempdir().unwrap();
        let (mut file, _, _) = DescriptionFile::open(directory.path()).unwrap();
        // The file can't be created.
        let blocker = directory.path().join(format!("{FILE_NAME}.tmp"));
        fs::create_dir(&blocker).unwrap();
        assert!(file.add(&some()[0..=0]).is_err());
        fs::remove_dir(&blocker).unwrap();
        file.add(&some()[0..=0]).unwrap();

        // As if writing had failed halfway, and removing that too.
        let path = directory.path().join(FILE_NAME);
        let mut bytes = fs::read(&path).unwrap();
        bytes.extend_from_slice(b"\x1c\0\0");
        fs::write(&path, &bytes).unwrap();
        file.is_uncertain = true;
        file.add(&some()[1..=1]).unwrap();
        assert_eq!(load(directory.path()).unwrap(), (some()[..2].to_vec(), 0));
    }
}
