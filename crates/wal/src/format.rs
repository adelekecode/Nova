//! The two formats of a log, and how to tell them apart. RFC 0003 specifies both.
//!
//! A plain log begins with its first write. A salted log begins with a start of fixed length, which holds a random
//! number, the salt. Each frame of it has a checksum over its header, which begins from the salt. Earlier versions of
//! Nova wrote plain logs. They can still be read, but nothing is added to them.

use std::io;

use crc32fast::Hasher;

use crate::{HEADER_BYTES, MAGIC, MAX_PAYLOAD_BYTES, payload};

/// Maximum length of a payload in a plain log, in bytes.
///
/// With a larger one, a damaged length could look like a write that was cut off.
pub const MAX_PLAIN_PAYLOAD_BYTES: u32 = 16 * 1024;
/// Length of the start of a salted log, in bytes.
///
/// It is a plain frame with a marker that earlier versions don't know, so that they refuse to open the log.
pub const START_BYTES: usize = HEADER_BYTES + START_PAYLOAD_BYTES as usize;
/// What the payload of the start begins with. No write in a plain log can begin with it.
pub const START_MARKER: [u8; 2] = [0xFB, 0xFF];

const START_PAYLOAD_BYTES: u32 = 4096;
/// The checksum of the start is the same for every salt and version, because each copy ends with its own. So it says
/// nothing about whether the copies are right.
const START_CHECKSUM: u32 = 0xFE27_96F5;
pub(crate) const VERSION: u16 = 2;
/// The marker, the version, the salt, and a checksum over these.
const COPY_BYTES: usize = 12;
/// Where the start has them. One damaged block of 4 KiB never hits both.
const COPIES: [usize; 2] = [HEADER_BYTES, START_BYTES - COPY_BYTES];

/// How the frames of a log are written.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Format {
    /// Each header begins with magic bytes, and has no checksum of its own.
    Plain,
    /// The checksum over each header begins from this salt.
    ///
    /// Only Nova knows it. It must never be in an answer, a message, or a report, and neither must the checksum of a
    /// header.
    Salted(u32),
}

impl Format {
    pub const fn max_payload_bytes(self) -> u32 {
        match self {
            Self::Plain => MAX_PLAIN_PAYLOAD_BYTES,
            Self::Salted(_) => MAX_PAYLOAD_BYTES,
        }
    }

    /// Returns the header of a frame with a payload of this length and checksum.
    pub fn header(self, payload_len: u32, payload_checksum: u32) -> [u8; HEADER_BYTES] {
        let mut header = [0; HEADER_BYTES];
        match self {
            Self::Plain => {
                header[..4].copy_from_slice(&MAGIC);
                header[4..8].copy_from_slice(&payload_len.to_le_bytes());
                header[8..].copy_from_slice(&payload_checksum.to_le_bytes());
            }
            Self::Salted(salt) => {
                header[..4].copy_from_slice(&payload_len.to_le_bytes());
                header[4..8].copy_from_slice(&payload_checksum.to_le_bytes());
                let checksum = header_checksum(&header[..8], salt);
                header[8..].copy_from_slice(&checksum.to_le_bytes());
            }
        }
        header
    }
}

/// Returns the checksum over the first two fields of a header in a salted log.
pub fn header_checksum(fields: &[u8], salt: u32) -> u32 {
    let mut hasher = Hasher::new_with_initial(salt);
    hasher.update(fields);
    hasher.finalize()
}

/// Returns a salt that nobody can predict.
pub fn random_salt() -> io::Result<u32> {
    let mut salt = [0; 4];
    getrandom::fill(&mut salt).map_err(io::Error::other)?;
    Ok(u32::from_le_bytes(salt))
}

/// Returns the start of a salted log.
pub fn encode_start(salt: u32) -> Vec<u8> {
    let mut copy = [0; COPY_BYTES];
    copy[..2].copy_from_slice(&START_MARKER);
    copy[2..4].copy_from_slice(&VERSION.to_le_bytes());
    copy[4..8].copy_from_slice(&salt.to_le_bytes());
    let checksum = crc32fast::hash(&copy[..8]);
    copy[8..].copy_from_slice(&checksum.to_le_bytes());

    let mut start = vec![0; START_BYTES];
    for position in COPIES {
        start[position..position + COPY_BYTES].copy_from_slice(&copy);
    }
    let header = Format::Plain.header(START_PAYLOAD_BYTES, START_CHECKSUM);
    start[..HEADER_BYTES].copy_from_slice(&header);
    start
}

/// What the first bytes of a log say about the rest.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Start {
    /// The intact start of a salted log.
    Salted(u32),
    /// A damaged start of a salted log, and the salt if the first copy is intact.
    Damaged(Option<u32>),
    /// A newer version of Nova wrote the log.
    Newer,
    /// A plain log. Its first write can be damaged or unfinished.
    Plain,
    /// So damaged that both formats are possible.
    ///
    /// The second copy of the salt can be intact. But a write in a plain log can also have such bytes there.
    Unclear(Option<u32>),
}

/// Looks at the beginning of a log. `window` has enough bytes for the longest plain frame, or the whole log if it is
/// shorter.
pub fn recognize(window: &[u8]) -> Start {
    let has_magic = window.starts_with(&MAGIC);
    let contents = &window[HEADER_BYTES.min(window.len())..];
    let is_marked = contents.starts_with(&START_MARKER);
    let [first, second] = COPIES.map(|position| read_copy(window, position));

    let payload = declared_len(window).and_then(|len| contents.get(..len));
    // Nova never writes an empty one, which zeros would match.
    let payload = payload
        .filter(|payload| !payload.is_empty() && crc32fast::hash(payload) == field(window, 8));
    if let Some(payload) = payload
        && has_magic
    {
        let version = payload.get(2..4);
        return match first {
            _ if !is_marked && payload::is_newer(payload) => Start::Newer,
            _ if !is_marked => Start::Plain,
            _ if version != Some(&VERSION.to_le_bytes()) => Start::Newer,
            Some((_, salt)) if window.starts_with(&encode_start(salt)) => Start::Salted(salt),
            _ => Start::Damaged(None),
        };
    }

    match (first, second) {
        (Some((VERSION, salt)), _) => Start::Damaged(Some(salt)),
        (Some(_), _) => Start::Newer,
        (None, Some((VERSION, salt))) => Start::Unclear(Some(salt)),
        // One damaged byte can also make this of a batch in a plain log.
        _ if has_magic && is_marked => Start::Unclear(None),
        // A salted log gets its name when its start is complete, so a shorter one lost all of its writes anyway.
        _ if window.len() < START_BYTES => Start::Plain,
        // Only the magic bytes are damaged.
        _ if payload.is_some() => Start::Plain,
        // This includes a first write that seems to be cut off. Removing it would leave nothing of the log, which is only
        // right if the length isn't damaged.
        _ => Start::Unclear(None),
    }
}

/// Returns how long the payload of a plain frame at the beginning claims to be, if that is valid.
fn declared_len(window: &[u8]) -> Option<usize> {
    (window.len() >= HEADER_BYTES)
        .then(|| field(window, 4))
        .filter(|&len| len <= MAX_PLAIN_PAYLOAD_BYTES)
        .map(|len| len as usize)
}

/// Returns the version and the salt of an intact copy.
fn read_copy(window: &[u8], position: usize) -> Option<(u16, u32)> {
    let copy: &[u8; COPY_BYTES] = window.get(position..)?.first_chunk()?;
    let is_intact =
        copy.starts_with(&START_MARKER) && crc32fast::hash(&copy[..8]) == field(copy, 8);
    is_intact.then(|| (u16::from_le_bytes([copy[2], copy[3]]), field(copy, 4)))
}

/// Reads a field of 4 bytes, which must be there.
pub fn field(bytes: &[u8], position: usize) -> u32 {
    let mut field = [0; 4];
    field.copy_from_slice(&bytes[position..position + 4]);
    u32::from_le_bytes(field)
}

#[cfg(test)]
mod tests;
