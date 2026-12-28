//! The file `REPLICATION`, which says what a server is in its stream.
//!
//! [RFC 0021](../../../docs/rfcs/0021-replication.md#the-file-replication) specifies it. The server stores it like the
//! manifest, in two copies.

use crate::{
    Position, ServerId, StreamId,
    terms::{Term, Terms},
    wire::{Damaged, Reader, Writer, count},
};

/// The name of the file in the data directory.
pub const STATE_FILE_NAME: &str = "REPLICATION";

const MAGIC: [u8; 4] = *b"NVRP";
/// The newest version: only a server whose terms rise by more than [`crate::MAX_TERM_JUMP`] at once writes it, which builds
/// before it took for damage, and it may hand over to a known replica. Every other server writes
/// [`HANDOVER_VERSION`] while it hands over to one, and [`FIRST_VERSION`] otherwise, so that an older build reads it.
pub(crate) const VERSION: u32 = 3;
const HANDOVER_VERSION: u32 = 2;
const FIRST_VERSION: u32 = 1;
const HEADER_BYTES: usize = 12;

/// What a server is in its stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Role {
    /// Replication isn't on.
    Off,
    /// It accepts writes and sends them.
    Primary,
    /// It follows a primary, and refuses writes.
    Replica,
    /// It was the primary, and is handing over to a replica.
    HandingOver,
    /// Another server took over. It refuses writes until a person decides.
    Replaced,
    /// Its files are being replaced by a copy.
    Installing,
    /// It only votes for automatic failover ([RFC 0026](../../../docs/rfcs/0026-automatic-failover.md)), and has no
    /// data.
    Witness,
}

impl Role {
    /// Returns the byte that stands for it in the file, and that [`Role::from_byte`] reads.
    #[must_use]
    pub const fn to_byte(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::Primary => 1,
            Self::Replica => 2,
            Self::HandingOver => 3,
            Self::Replaced => 4,
            Self::Installing => 5,
            Self::Witness => 6,
        }
    }

    /// Returns the role that a byte stands for, if any.
    #[must_use]
    pub const fn from_byte(byte: u8) -> Option<Self> {
        Some(match byte {
            0 => Self::Off,
            1 => Self::Primary,
            2 => Self::Replica,
            3 => Self::HandingOver,
            4 => Self::Replaced,
            5 => Self::Installing,
            6 => Self::Witness,
            _ => return None,
        })
    }

    /// Returns whether clients may write.
    #[must_use]
    pub const fn accepts_writes(self) -> bool {
        matches!(self, Self::Off | Self::Primary)
    }

    /// The name that answers, metrics, and logs use.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Primary => "primary",
            Self::Replica => "replica",
            Self::HandingOver => "handing over",
            Self::Replaced => "replaced",
            Self::Installing => "installing",
            Self::Witness => "witness",
        }
    }
}

/// The contents of `REPLICATION`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReplicationState {
    pub role: Role,
    /// Whether a replica connected since the last start. Such a primary waits for a moment at its next start, so it
    /// can learn of a successor first.
    pub had_replica: bool,
    pub server: ServerId,
    pub stream: StreamId,
    /// The address of the primary that it follows, or of the server that replaced it. Empty if there is none.
    pub address: String,
    pub terms: Terms,
    /// While it hands over: the replica that asked to take over, if one did. Once that replica follows again in the
    /// same term, it didn't take over.
    pub handing_over_to: Option<Taker>,
}

/// The replica that a primary hands over to.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Taker {
    pub server: ServerId,
    /// As it named itself in its `JOIN`.
    pub name: String,
}

impl ReplicationState {
    /// The state of a primary whose stream begins now.
    ///
    /// # Errors
    ///
    /// Returns an error if the system has no random numbers.
    pub fn new_primary() -> std::io::Result<Self> {
        Ok(Self {
            role: Role::Primary,
            had_replica: false,
            server: ServerId::random()?,
            stream: StreamId::random()?,
            address: String::new(),
            terms: Terms::first(crate::TermId::random()?),
            handing_over_to: None,
        })
    }

    /// Returns the term of the newest change.
    #[must_use]
    pub fn term(&self) -> Term {
        self.terms.last()
    }

    /// Returns the file's bytes.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let taker = self
            .handing_over_to
            .as_ref()
            .filter(|_| self.role == Role::HandingOver);
        let version = if self.terms.rise_far() {
            VERSION
        } else if taker.is_some() {
            HANDOVER_VERSION
        } else {
            FIRST_VERSION
        };
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&MAGIC);
        bytes.extend_from_slice(&version.to_le_bytes());
        let checksum = crc32fast::hash(&bytes);
        bytes.extend_from_slice(&checksum.to_le_bytes());
        let mut out = Writer(&mut bytes);
        out.u8(self.role.to_byte())
            .u8(u8::from(self.had_replica))
            .bytes16(self.server.to_bytes())
            .bytes16(self.stream.to_bytes())
            .text(&self.address)
            .u32(count(self.terms.as_slice().len()));
        for term in self.terms.as_slice() {
            out.u64(term.number)
                .bytes16(term.id.to_bytes())
                .position(term.start);
        }
        if version == VERSION {
            out.u8(u8::from(taker.is_some()));
        }
        if let Some(taker) = taker {
            out.bytes16(taker.server.to_bytes()).text(&taker.name);
        }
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
        if !(FIRST_VERSION..=VERSION).contains(&version) {
            return Err(StateError::Newer(version));
        }
        let (body, checksum) = rest
            .split_last_chunk::<4>()
            .ok_or(Damaged("the file ends before its checksum"))?;
        if crc32fast::hash(body) != u32::from_le_bytes(*checksum) {
            return Err(Damaged("checksum mismatch").into());
        }
        let mut input = Reader::new(body);
        let role = Role::from_byte(input.u8()?).ok_or(Damaged("unknown role"))?;
        let had_replica = input.flag()?;
        let server = input.server()?;
        let stream = input.stream()?;
        let address = input.text()?.to_owned();
        let count = input.count(32)?;
        let mut terms = Vec::with_capacity(count);
        for _ in 0..count {
            terms.push(Term {
                number: input.u64()?,
                id: input.term_id()?,
                start: input.position()?,
            });
        }
        let terms = Terms::new(terms).map_err(Damaged)?;
        // Each version is written for one kind of state only, so that an older build reads all others.
        if terms.rise_far() != (version == VERSION) {
            return Err(Damaged("the version doesn't fit how the numbers of terms rise").into());
        }
        // Only a server that hands over writes the second version, and the newest says whether it does.
        let hands_over = match version {
            HANDOVER_VERSION => true,
            VERSION => input.flag()?,
            _ => false,
        };
        let handing_over_to = if hands_over {
            if role != Role::HandingOver {
                return Err(
                    Damaged("a replica to hand over to, but the role isn't handing over").into(),
                );
            }
            Some(Taker {
                server: input.server()?,
                name: input.text()?.to_owned(),
            })
        } else {
            None
        };
        input.finish()?;
        Ok(Self {
            role,
            had_replica,
            server,
            stream,
            address,
            terms,
            handing_over_to,
        })
    }

    /// Returns where the current term began.
    #[must_use]
    pub fn term_start(&self) -> Position {
        self.term().start
    }
}

/// Why `REPLICATION` can't be read.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum StateError {
    #[error("{0}")]
    Damaged(#[from] Damaged),
    #[error("version {0} of the file is from a newer version of Nova")]
    Newer(u32),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TermId;

    fn state() -> ReplicationState {
        let mut terms = Terms::first(TermId::from_bytes([1; 16]));
        terms
            .begin(TermId::from_bytes([2; 16]), Position::new(10))
            .unwrap();
        ReplicationState {
            role: Role::Replica,
            had_replica: true,
            server: ServerId::from_bytes([3; 16]),
            stream: StreamId::from_bytes([4; 16]),
            address: "10.0.0.5:7422".to_owned(),
            terms,
            handing_over_to: None,
        }
    }

    fn handing_over() -> ReplicationState {
        ReplicationState {
            role: Role::HandingOver,
            address: String::new(),
            handing_over_to: Some(Taker {
                server: ServerId::from_bytes([5; 16]),
                name: "replica 1".to_owned(),
            }),
            ..state()
        }
    }

    #[test]
    fn the_file_comes_back_as_it_was_stored() {
        let state = state();
        assert_eq!(ReplicationState::decode(&state.encode()), Ok(state));
        let primary = ReplicationState::new_primary().unwrap();
        assert_eq!(ReplicationState::decode(&primary.encode()), Ok(primary));
        let handing_over = handing_over();
        assert_eq!(
            ReplicationState::decode(&handing_over.encode()),
            Ok(handing_over)
        );
    }

    /// Only a server that hands over to a known replica writes the second version, so an older build reads every other
    /// file, and refuses that one as newer rather than taking it for damaged.
    #[test]
    fn only_a_handover_to_a_known_replica_is_written_in_the_second_version() {
        let version =
            |state: &ReplicationState| u32::from_le_bytes(state.encode()[4..8].try_into().unwrap());
        assert_eq!(version(&state()), 1);
        assert_eq!(version(&handing_over()), 2);
        let without = ReplicationState {
            handing_over_to: None,
            ..handing_over()
        };
        assert_eq!(version(&without), 1);
        // Another role doesn't keep it.
        let replica = ReplicationState {
            role: Role::Replica,
            ..handing_over()
        };
        assert_eq!(version(&replica), 1);
        assert_eq!(
            ReplicationState::decode(&replica.encode())
                .unwrap()
                .handing_over_to,
            None
        );
    }

    #[test]
    fn any_damaged_byte_is_noticed() {
        for bytes in [
            state().encode(),
            handing_over().encode(),
            rising_far(state()).encode(),
            rising_far(handing_over()).encode(),
        ] {
            any_damaged_byte_of(&bytes);
        }
    }

    fn any_damaged_byte_of(bytes: &[u8]) {
        let bytes = bytes.to_vec();
        for index in 0..bytes.len() {
            let mut damaged = bytes.clone();
            damaged[index] ^= 0x01;
            assert!(ReplicationState::decode(&damaged).is_err(), "byte {index}");
        }
        for len in 0..bytes.len() {
            assert!(
                ReplicationState::decode(&bytes[..len]).is_err(),
                "{len} bytes"
            );
        }
    }

    #[test]
    fn a_changed_file_with_fitting_checksums_is_read_as_it_would_be_written_or_not_at_all() {
        for bytes in [
            state().encode(),
            handing_over().encode(),
            rising_far(state()).encode(),
            rising_far(handing_over()).encode(),
        ] {
            changed_with_fitting_checksums(&bytes);
        }
    }

    fn changed_with_fitting_checksums(bytes: &[u8]) {
        let bytes = bytes.to_vec();
        for index in HEADER_BYTES..bytes.len() - 4 {
            for mask in [0x01, 0x10, 0x80, 0xFF] {
                let mut changed = bytes.clone();
                changed[index] ^= mask;
                let end = changed.len() - 4;
                let checksum = crc32fast::hash(&changed[HEADER_BYTES..end]);
                changed[end..].copy_from_slice(&checksum.to_le_bytes());
                if let Ok(read) = ReplicationState::decode(&changed) {
                    assert_eq!(read.encode(), changed, "byte {index}: {read:?}");
                }
            }
        }
    }

    #[test]
    fn a_newer_version_is_told_from_damage() {
        let mut bytes = state().encode();
        bytes[4..8].copy_from_slice(&4_u32.to_le_bytes());
        let checksum = crc32fast::hash(&bytes[..8]);
        bytes[8..12].copy_from_slice(&checksum.to_le_bytes());
        assert_eq!(ReplicationState::decode(&bytes), Err(StateError::Newer(4)));
    }

    /// Terms whose numbers rise by more than [`crate::MAX_TERM_JUMP`] at once, which older builds took for damage.
    fn rising_far(state: ReplicationState) -> ReplicationState {
        let mut terms = state.terms.clone();
        let far = terms.last().number + 1 + crate::MAX_TERM_JUMP;
        terms
            .begin_numbered(far, TermId::from_bytes([6; 16]), Position::new(20))
            .unwrap();
        ReplicationState { terms, ..state }
    }

    /// Only a server whose terms rise far writes the third version, also while it hands over, so that an older build
    /// refuses that file as newer, and reads every other as before.
    #[test]
    fn only_terms_that_rise_far_are_written_in_the_third_version() {
        let version =
            |state: &ReplicationState| u32::from_le_bytes(state.encode()[4..8].try_into().unwrap());
        for state in [rising_far(state()), rising_far(handing_over())] {
            assert_eq!(version(&state), 3);
            assert_eq!(ReplicationState::decode(&state.encode()), Ok(state));
        }
        assert_eq!(version(&state()), 1);
        assert_eq!(version(&handing_over()), 2);
    }

    /// A file of an older version whose terms rise far, or of the third whose terms don't, is damaged: no build writes
    /// it.
    #[test]
    fn a_version_that_doesnt_fit_the_terms_is_damage() {
        let with_version = |state: &ReplicationState, version: u32| {
            let mut bytes = state.encode();
            bytes[4..8].copy_from_slice(&version.to_le_bytes());
            let checksum = crc32fast::hash(&bytes[..8]);
            bytes[8..12].copy_from_slice(&checksum.to_le_bytes());
            bytes
        };
        let far = rising_far(state());
        // The third version has one more byte, which says whether it hands over: without it, the first is otherwise
        // the same.
        let mut first = with_version(&far, 1);
        first.remove(first.len() - 5);
        let end = first.len() - 4;
        let checksum = crc32fast::hash(&first[HEADER_BYTES..end]);
        first[end..].copy_from_slice(&checksum.to_le_bytes());
        assert!(matches!(
            ReplicationState::decode(&first),
            Err(StateError::Damaged(_))
        ));
        let mut third = state().encode();
        let end = third.len() - 4;
        third.insert(end, 0);
        let third = {
            let mut bytes = third;
            bytes[4..8].copy_from_slice(&3_u32.to_le_bytes());
            let checksum = crc32fast::hash(&bytes[..8]);
            bytes[8..12].copy_from_slice(&checksum.to_le_bytes());
            let end = bytes.len() - 4;
            let checksum = crc32fast::hash(&bytes[HEADER_BYTES..end]);
            bytes[end..].copy_from_slice(&checksum.to_le_bytes());
            bytes
        };
        assert!(matches!(
            ReplicationState::decode(&third),
            Err(StateError::Damaged(_))
        ));
    }
}
