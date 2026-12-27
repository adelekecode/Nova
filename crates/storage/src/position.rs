//! The file `POSITION` of a backup: where in the history of the database its logs begin.
//!
//! A database that archives logs gives every log a position in a stream, as replication does. A backup holds the
//! points of every log before its first one, and notes here the stream, the term, and the position where that log
//! begins. A restore to a chosen moment replays archived logs from there, and refuses logs of another stream or a gap.
//!
//! The file isn't listed in the backup, as `NEEDS` isn't, so earlier builds ignore it. It has a checksum of its own:
//! a damaged one counts as missing, since a wrong position could replay logs that don't fit.

use std::{
    fs,
    io::{self, ErrorKind, Write},
    path::Path,
};

use crate::{
    format::{self, ByteReader, HEADER_BYTES},
    sync,
};

/// The name of the file, in a backup.
pub const FILE_NAME: &str = "POSITION";
const MAGIC: [u8; 4] = *b"NPOS";
pub(crate) const VERSION: u32 = 1;
/// Header, stream, term number, term ID, position, and checksum.
const FILE_BYTES: usize = HEADER_BYTES + 16 + 8 + 16 + 8 + 4;

/// Where the first log of a backup begins.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LogStart {
    /// The ID of the stream.
    pub stream: [u8; 16],
    /// The number and ID of the term in which the log began.
    pub term: (u64, [u8; 16]),
    /// How many changes the stream had before the first one of the log.
    pub position: u64,
}

/// What a backup says about where its logs begin.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Noted {
    /// The database didn't archive logs when the backup was made, or the backup is from a build without archives.
    Missing,
    /// The file is there, but can't be read. It counts as missing, and only the backup alone can be restored.
    Damaged(&'static str),
    /// Where the logs begin.
    At(LogStart),
}

/// Writes the file into a directory, synchronized with the directory before this returns.
///
/// # Errors
///
/// Returns an error if it can't be written.
pub fn write(directory: &Path, start: &LogStart) -> io::Result<()> {
    let new = directory.join(format!("{FILE_NAME}.new"));
    let mut file = sync::create_replacing(&new)?;
    file.write_all(&encode(start))?;
    sync::file(&file)?;
    drop(file);
    fs::rename(&new, directory.join(FILE_NAME))?;
    sync::directory(directory)
}

/// Reads the file in a directory.
///
/// # Errors
///
/// Returns an error only if the file is there but can't be read for another reason than damage.
pub fn read(directory: &Path) -> io::Result<Noted> {
    let path = directory.join(FILE_NAME);
    let bytes = match crate::files::read_whole(&path, FILE_BYTES as u64) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Noted::Missing),
        Err(error) if error.kind() == ErrorKind::InvalidData => {
            return Ok(Noted::Damaged(
                "it isn't a regular file of the right length",
            ));
        }
        Err(error) => return Err(error),
    };
    Ok(match decode(&path, &bytes) {
        Ok(start) => Noted::At(start),
        Err(reason) => Noted::Damaged(reason),
    })
}

fn encode(start: &LogStart) -> Vec<u8> {
    let mut bytes = format::header(MAGIC, VERSION).to_vec();
    bytes.extend_from_slice(&start.stream);
    bytes.extend_from_slice(&start.term.0.to_le_bytes());
    bytes.extend_from_slice(&start.term.1);
    bytes.extend_from_slice(&start.position.to_le_bytes());
    let checksum = crc32fast::hash(&bytes[HEADER_BYTES..]);
    bytes.extend_from_slice(&checksum.to_le_bytes());
    bytes
}

fn decode(path: &Path, bytes: &[u8]) -> Result<LogStart, &'static str> {
    if bytes.len() != FILE_BYTES {
        return Err("the file has the wrong length");
    }
    let (header, rest) = bytes
        .split_first_chunk::<HEADER_BYTES>()
        .ok_or("the file is too short")?;
    // A later version that this build can't read counts as damaged too: the position can't be trusted.
    format::check_header(path, *header, MAGIC, &[VERSION]).map_err(|_| "the header is wrong")?;
    let (body, checksum) = rest
        .split_last_chunk::<4>()
        .ok_or("the file is too short")?;
    if crc32fast::hash(body) != u32::from_le_bytes(*checksum) {
        return Err("checksum mismatch");
    }
    let mut reader = ByteReader::new(body);
    let stream = reader.array()?;
    let term = (reader.u64()?, reader.array()?);
    let position = reader.u64()?;
    Ok(LogStart {
        stream,
        term,
        position,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::{FILE_NAME, LogStart, Noted, read, write};

    const START: LogStart = LogStart {
        stream: [7; 16],
        term: (3, [8; 16]),
        position: 42,
    };

    #[test]
    fn a_position_is_read_as_it_was_written() {
        let directory = tempdir().unwrap();
        assert_eq!(read(directory.path()).unwrap(), Noted::Missing);
        write(directory.path(), &START).unwrap();
        assert_eq!(read(directory.path()).unwrap(), Noted::At(START));
    }

    /// Every changed byte, a shorter file and a longer one are damage, never another position.
    #[test]
    fn any_damage_counts_as_damaged() {
        let directory = tempdir().unwrap();
        write(directory.path(), &START).unwrap();
        let path = directory.path().join(FILE_NAME);
        let intact = fs::read(&path).unwrap();
        let mut damaged: Vec<Vec<u8>> = (0..intact.len())
            .map(|at| {
                let mut bytes = intact.clone();
                bytes[at] ^= 0x10;
                bytes
            })
            .collect();
        damaged.push(intact[..intact.len() - 1].to_vec());
        damaged.push([&intact[..], &[0]].concat());
        damaged.push(Vec::new());
        for bytes in damaged {
            fs::write(&path, &bytes).unwrap();
            let noted = read(directory.path()).unwrap();
            assert!(matches!(noted, Noted::Damaged(_)), "{bytes:?}: {noted:?}");
        }
    }
}
