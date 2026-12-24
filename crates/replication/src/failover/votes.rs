//! The file `VOTES`, which a voter stores before it answers, so that it never votes twice in one term.
//!
//! [RFC 0026](../../../../docs/rfcs/0026-automatic-failover.md#the-voters) specifies it. The server stores it like the
//! manifest.

use sha2::{Digest, Sha256};

use crate::{
    ServerId, StreamId, TermId,
    state::StateError,
    wire::{Damaged, Reader, Writer},
};

/// The name of the file in the data directory.
pub const VOTES_FILE_NAME: &str = "VOTES";

const MAGIC: [u8; 4] = *b"NVVT";
pub(crate) const VERSION: u32 = 1;
const HEADER_BYTES: usize = 12;

/// The SHA-256 of the addresses of the voters, in order. Voters with different lists never vote for each other.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct VotersChecksum(pub [u8; 32]);

impl VotersChecksum {
    /// Returns the checksum of a list of addresses. Each ends with a newline, so that `["a", "b"]` and `["ab"]` differ.
    #[must_use]
    pub fn of<S: AsRef<str>>(addresses: &[S]) -> Self {
        let mut hasher = Sha256::new();
        for address in addresses {
            hasher.update(address.as_ref().as_bytes());
            hasher.update(b"\n");
        }
        Self(hasher.finalize().into())
    }
}

/// The contents of `VOTES`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Votes {
    pub stream: StreamId,
    pub voters: VotersChecksum,
    /// The highest term that this voter knows.
    pub term: u64,
    /// The ID of that term, or [`TermId::NONE`] while it knows only the number.
    pub term_id: TermId,
    /// Whom it voted for in that term.
    pub voted_for: Option<ServerId>,
}

impl Votes {
    /// The votes of a voter that knows the term `term` and voted in none.
    #[must_use]
    pub const fn new(stream: StreamId, voters: VotersChecksum, term: u64) -> Self {
        Self {
            stream,
            voters,
            term,
            term_id: TermId::NONE,
            voted_for: None,
        }
    }

    /// Returns the file's bytes.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(104);
        bytes.extend_from_slice(&MAGIC);
        bytes.extend_from_slice(&VERSION.to_le_bytes());
        let checksum = crc32fast::hash(&bytes);
        bytes.extend_from_slice(&checksum.to_le_bytes());
        bytes.extend_from_slice(&self.stream.to_bytes());
        bytes.extend_from_slice(&self.voters.0);
        Writer(&mut bytes)
            .u64(self.term)
            .bytes16(self.term_id.to_bytes())
            .bytes16(self.voted_for.unwrap_or(ServerId::NONE).to_bytes());
        let checksum = crc32fast::hash(&bytes[HEADER_BYTES..]);
        bytes.extend_from_slice(&checksum.to_le_bytes());
        bytes
    }

    /// Reads the file's bytes.
    ///
    /// # Errors
    ///
    /// Returns [`StateError::Newer`] for a version that this one doesn't know, and [`StateError::Damaged`] for
    /// anything else that isn't such a file.
    pub fn decode(bytes: &[u8]) -> Result<Self, StateError> {
        let (header, rest) = bytes
            .split_first_chunk::<HEADER_BYTES>()
            .ok_or(Damaged("the file is shorter than its header"))?;
        if header[..4] != MAGIC {
            return Err(Damaged("invalid magic bytes").into());
        }
        let mut fields = Reader::new(&header[4..]);
        let version = fields.u32()?;
        if crc32fast::hash(&header[..8]) != fields.u32()? {
            return Err(Damaged("header checksum mismatch").into());
        }
        if version != VERSION {
            return Err(StateError::Newer(version));
        }
        let (body, checksum) = rest
            .split_last_chunk::<4>()
            .ok_or(Damaged("the file ends before its checksum"))?;
        if crc32fast::hash(body) != u32::from_le_bytes(*checksum) {
            return Err(Damaged("checksum mismatch").into());
        }
        let mut input = Reader::new(body);
        let stream = input.stream()?;
        let voters = VotersChecksum(input.array()?);
        let term = input.u64()?;
        let term_id = input.term_id()?;
        let voted_for = Some(input.server()?).filter(|server| !server.is_none());
        input.finish()?;
        Ok(Self {
            stream,
            voters,
            term,
            term_id,
            voted_for,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn votes() -> Votes {
        Votes {
            stream: StreamId::from_bytes([1; 16]),
            voters: VotersChecksum::of(&["10.0.0.5:7422", "10.0.0.6:7422", "10.0.0.7:7422"]),
            term: 7,
            term_id: TermId::from_bytes([2; 16]),
            voted_for: Some(ServerId::from_bytes([3; 16])),
        }
    }

    #[test]
    fn the_file_comes_back_as_it_was_stored() {
        let votes = votes();
        assert_eq!(votes.encode().len(), 104);
        assert_eq!(Votes::decode(&votes.encode()), Ok(votes));
        let empty = Votes::new(votes.stream, votes.voters, 0);
        assert_eq!(Votes::decode(&empty.encode()), Ok(empty));
    }

    #[test]
    fn any_damaged_byte_is_noticed() {
        let bytes = votes().encode();
        for index in 0..bytes.len() {
            let mut damaged = bytes.clone();
            damaged[index] ^= 0x01;
            assert!(Votes::decode(&damaged).is_err(), "byte {index}");
        }
        for len in 0..bytes.len() {
            assert!(Votes::decode(&bytes[..len]).is_err(), "{len} bytes");
        }
        let mut longer = bytes;
        longer.insert(HEADER_BYTES, 0);
        assert!(Votes::decode(&longer).is_err());
    }

    #[test]
    fn a_changed_file_with_fitting_checksums_is_read_as_it_would_be_written_or_not_at_all() {
        let bytes = votes().encode();
        for index in HEADER_BYTES..bytes.len() - 4 {
            for mask in [0x01, 0x10, 0x80, 0xFF] {
                let mut changed = bytes.clone();
                changed[index] ^= mask;
                let end = changed.len() - 4;
                let checksum = crc32fast::hash(&changed[HEADER_BYTES..end]);
                changed[end..].copy_from_slice(&checksum.to_le_bytes());
                if let Ok(read) = Votes::decode(&changed) {
                    assert_eq!(read.encode(), changed, "byte {index}: {read:?}");
                }
            }
        }
    }

    #[test]
    fn a_newer_version_is_told_from_damage() {
        let mut bytes = votes().encode();
        bytes[4..8].copy_from_slice(&2_u32.to_le_bytes());
        let checksum = crc32fast::hash(&bytes[..8]);
        bytes[8..12].copy_from_slice(&checksum.to_le_bytes());
        assert_eq!(Votes::decode(&bytes), Err(StateError::Newer(2)));
    }

    #[test]
    fn the_order_and_the_borders_of_voters_count() {
        let checksum = VotersChecksum::of(&["a", "b"]);
        assert_ne!(checksum, VotersChecksum::of(&["b", "a"]));
        assert_ne!(checksum, VotersChecksum::of(&["ab"]));
        assert_eq!(
            checksum,
            VotersChecksum::of(&["a".to_owned(), "b".to_owned()])
        );
    }
}
