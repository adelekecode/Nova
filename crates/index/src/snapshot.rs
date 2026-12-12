//! Saving an index to a file and loading it again. `FORMAT.md` specifies the layout.

use std::{
    ffi::OsString,
    fs::{self, File},
    io::{self, BufReader, BufWriter, ErrorKind, Read, Write},
    path::{Path, PathBuf},
};

use crc32fast::Hasher;
use nova_types::{LabelSet, MetricName, SeriesId, SeriesKey};

use crate::{IndexError, IndexLimits, SeriesIndex};

const MAGIC: [u8; 4] = *b"NVIX";
const VERSION: u32 = 1;
const HEADER_BYTES: usize = 12;
/// Far more identifiers than can ever be assigned, and far from overflowing.
const MAX_NEXT_ID: u64 = 1 << 63;

impl SeriesIndex {
    /// Atomically and durably writes the index to a file, replacing any file already there.
    ///
    /// The snapshot is written next to `path` under a name ending in `.tmp` and renamed once it is
    /// complete, so a crash leaves either the old snapshot or the new one. Calls for the same path
    /// must not overlap.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Io`] if the file cannot be written. The old snapshot is then still in
    /// place, unless only the final synchronization of the directory failed. In that case the new
    /// one is in place but might not survive a crash.
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), IndexError> {
        let path = path.as_ref();
        let mut temporary = OsString::from(path);
        temporary.push(".tmp");
        let temporary = PathBuf::from(temporary);

        let replaced = self
            .write_file(&temporary)
            .and_then(|()| fs::rename(&temporary, path));
        if replaced.is_err() {
            // A leftover is harmless: nothing reads it, and the next save overwrites it.
            let _ = fs::remove_file(&temporary);
        }
        replaced
            .and_then(|()| sync_parent(path))
            .map_err(|source| IndexError::Io {
                path: path.to_owned(),
                source,
            })
    }

    /// Loads a snapshot written by [`SeriesIndex::save`].
    ///
    /// Series beyond the limits are still loaded, so that lowering a limit cannot prevent a
    /// restart. The limits apply to series created afterwards.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Damaged`] if any part of the file is not as it was written,
    /// [`IndexError::UnsupportedVersion`] if a newer release wrote it, or [`IndexError::Io`] if it
    /// cannot be read, including when it does not exist. Starting with an empty index instead
    /// would assign identifiers again that are already in use.
    pub fn load(path: impl AsRef<Path>, limits: IndexLimits) -> Result<Self, IndexError> {
        let path = path.as_ref();
        File::open(path)
            .map_err(Fault::Io)
            .and_then(|file| read_index(BufReader::new(file), limits))
            .map_err(|fault| {
                let path = path.to_owned();
                match fault {
                    Fault::Io(source) => IndexError::Io { path, source },
                    Fault::Damaged(reason) => IndexError::Damaged { path, reason },
                    Fault::Version(version) => IndexError::UnsupportedVersion { path, version },
                }
            })
    }

    fn write_file(&self, path: &Path) -> io::Result<()> {
        let mut output = BufWriter::new(File::create(path)?);
        self.write_index(&mut output)?;
        output
            .into_inner()
            .map_err(io::IntoInnerError::into_error)?
            .sync_all()
    }

    fn write_index(&self, output: &mut impl Write) -> io::Result<()> {
        output.write_all(&header(VERSION))?;
        let mut body = Checksummed::new(output);
        body.write_all(&self.next_id.to_le_bytes())?;
        body.write_all(&(self.len() as u64).to_le_bytes())?;
        let mut series: Vec<_> = self.keys.iter().collect();
        series.sort_unstable_by_key(|(id, _)| **id);
        for (id, key) in series {
            body.write_all(&id.0.to_le_bytes())?;
            write_text(&mut body, key.metric.as_str())?;
            write_length(&mut body, key.labels.len())?;
            for (name, value) in key.labels.iter() {
                write_text(&mut body, name)?;
                write_text(&mut body, value)?;
            }
        }
        let Checksummed { inner, hasher } = body;
        inner.write_all(&hasher.finalize().to_le_bytes())
    }
}

/// Why a snapshot could not be read.
enum Fault {
    Io(io::Error),
    Damaged(&'static str),
    Version(u32),
}

impl From<io::Error> for Fault {
    fn from(error: io::Error) -> Self {
        if error.kind() == ErrorKind::UnexpectedEof {
            Self::Damaged("the file is cut short")
        } else {
            Self::Io(error)
        }
    }
}

impl From<&'static str> for Fault {
    fn from(reason: &'static str) -> Self {
        Self::Damaged(reason)
    }
}

/// Reads a whole snapshot. Lengths in it are at most 255, and the number of series is not used to
/// reserve memory, so damage cannot cause allocations beyond what the file's size justifies.
fn read_index(mut input: impl Read, limits: IndexLimits) -> Result<SeriesIndex, Fault> {
    check_header(read_array(&mut input)?)?;
    let mut body = Checksummed::new(&mut input);
    let next_id = u64::from_le_bytes(read_array(&mut body)?);
    if next_id > MAX_NEXT_ID {
        return Err("the next identifier is out of range".into());
    }
    let count = u64::from_le_bytes(read_array(&mut body)?);
    let mut index = SeriesIndex::new(limits);
    for _ in 0..count {
        let id = u64::from_le_bytes(read_array(&mut body)?);
        if id < index.next_id || id >= next_id {
            return Err("series identifiers are out of order".into());
        }
        let key = read_key(&mut body)?;
        if index.id(&key).is_some() {
            return Err("a series is listed twice".into());
        }
        index.insert(SeriesId(id), key);
    }
    index.next_id = next_id;

    let checksum = body.hasher.finalize();
    if u32::from_le_bytes(read_array(&mut input)?) != checksum {
        return Err("checksum mismatch".into());
    }
    if input.take(1).read_to_end(&mut Vec::new())? > 0 {
        return Err("there is data after the end".into());
    }
    Ok(index)
}

/// Encodes the header. Its layout is the same in every format version.
fn header(version: u32) -> [u8; HEADER_BYTES] {
    let mut header = [0; HEADER_BYTES];
    header[..4].copy_from_slice(&MAGIC);
    header[4..8].copy_from_slice(&version.to_le_bytes());
    let checksum = crc32fast::hash(&header[..8]);
    header[8..].copy_from_slice(&checksum.to_le_bytes());
    header
}

/// The header's checksum separates a damaged version number from a newer format.
fn check_header(found: [u8; HEADER_BYTES]) -> Result<(), Fault> {
    if found[..4] != MAGIC {
        return Err("invalid magic bytes".into());
    }
    let version = u32::from_le_bytes([found[4], found[5], found[6], found[7]]);
    if found != header(version) {
        return Err("header checksum mismatch".into());
    }
    if version != VERSION {
        return Err(Fault::Version(version));
    }
    Ok(())
}

fn read_key(input: &mut impl Read) -> Result<SeriesKey, Fault> {
    let metric = MetricName::new(read_text(input)?).map_err(|_| "invalid metric name")?;
    let [count] = read_array(input)?;
    let mut labels = Vec::new();
    for _ in 0..count {
        labels.push((read_text(input)?, read_text(input)?));
    }
    let labels = LabelSet::new(labels).map_err(|_| "invalid labels")?;
    Ok(SeriesKey::new(metric, labels))
}

fn read_text(input: &mut impl Read) -> Result<String, Fault> {
    let [len] = read_array(input)?;
    let mut bytes = vec![0; usize::from(len)];
    input.read_exact(&mut bytes)?;
    String::from_utf8(bytes).map_err(|_| "text is not UTF-8".into())
}

fn read_array<const N: usize>(input: &mut impl Read) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    input.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn write_text(output: &mut impl Write, text: &str) -> io::Result<()> {
    write_length(output, text.len())?;
    output.write_all(text.as_bytes())
}

/// Every length fits in one byte because of the limits in `nova_types`.
fn write_length(output: &mut impl Write, len: usize) -> io::Result<()> {
    output.write_all(&[u8::try_from(len).map_err(io::Error::other)?])
}

/// Computes the checksum of everything read or written through it.
struct Checksummed<T> {
    inner: T,
    hasher: Hasher,
}

impl<T> Checksummed<T> {
    fn new(inner: T) -> Self {
        Self {
            inner,
            hasher: Hasher::new(),
        }
    }
}

impl<T: Read> Read for Checksummed<T> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buffer)?;
        self.hasher.update(&buffer[..read]);
        Ok(read)
    }
}

impl<T: Write> Write for Checksummed<T> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buffer)?;
        self.hasher.update(&buffer[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Makes a rename in a file's directory durable.
fn sync_parent(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let parent = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        File::open(parent)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}
