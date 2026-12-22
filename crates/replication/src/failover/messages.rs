//! What voters send each other: kinds 20 to 26 of [RFC 0026](../../../../docs/rfcs/0026-automatic-failover.md#messages),
//! framed as the messages of a stream are.

use crate::{
    DecodeError, MAX_MESSAGE_BYTES, Position, Refusal, ServerId, StreamId, TermId,
    failover::VotersChecksum,
    stream::FRAME_BYTES,
    wire::{Damaged, Reader, Writer, count},
};

/// What every message carries, so that voters of different setups never mix, and every voter learns of newer terms.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Envelope {
    pub stream: StreamId,
    pub voters: VotersChecksum,
    /// The highest term that the sender knows.
    pub term: u64,
    pub sender: ServerId,
}

/// How much of a stream a server has: the number of its last term, and its position. A longer history has a later
/// term, or the same and a higher position.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub struct History {
    pub term: u64,
    pub position: Position,
}

/// Sent twice a second by every server with data.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Beat {
    /// Whether it is the primary, which asks for a lease with this beat.
    pub primary: bool,
    pub history: History,
    /// The number of the round, which a voter returns with its lease. 0 from a replica.
    pub round: u64,
    /// Whether a replica would stand in an election: it has the whole copy, and isn't too far behind.
    pub may_stand: bool,
}

/// How old a candidate's data may be, for the voters to judge: they may have heard from the primary after the
/// candidate last did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DataAge {
    /// How many milliseconds of the primary's changes it lacked when it last heard from the primary.
    pub lag_ms: u64,
    /// How many milliseconds ago it last heard from the primary, less the longest gap between two messages that say
    /// where the primary is, with a margin for their delivery: voters hear from the primary more often, so a replica that
    /// has everything would otherwise seem that much older.
    pub since_contact_ms: u64,
    /// How old its data may be, and the candidate still take over by itself: `max_failover_lag_ms` on its server.
    pub limit_ms: u64,
}

impl DataAge {
    /// How many milliseconds of the primary's changes the candidate may lack, given that a voter last heard from the
    /// primary `heard_ms_ago`: its lag, and the time that the primary went on after its last contact.
    #[must_use]
    pub const fn age_ms(&self, heard_ms_ago: u64) -> u64 {
        self.lag_ms
            .saturating_add(self.since_contact_ms.saturating_sub(heard_ms_ago))
    }
}

/// A candidate asks for a vote in `term`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Ask {
    /// Only asks whether the voter would vote, without storing anything, so that a server that can't win doesn't
    /// raise the term of everyone.
    pub pre: bool,
    pub term: u64,
    pub term_id: TermId,
    pub history: History,
    /// How old its data may be.
    pub age: Age,
}

/// What a candidate says of the age of its data.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Age {
    /// `REPLICA PROMOTE FORCE`, which takes over without the limit: the voters don't judge it.
    Forced,
    /// It isn't a replica: it hands over, and has every change that it confirmed as the primary.
    NotReplica,
    /// A replica that heard from no primary since it started. A voter that heard from one refuses it.
    Unknown,
    Known(DataAge),
}

/// Why a voter said no, or yes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reason {
    Yes,
    /// It knows this term or a newer one.
    OldTerm,
    /// It voted for another server in this term.
    VotedElsewhere,
    /// The lease of the primary isn't over by its clock.
    LeaseHeld,
    /// Its own history is longer.
    ShorterHistory,
    /// A replica told it recently that it has a longer history.
    BetterReplica,
    /// It heard from the primary so long after the candidate last did that the candidate may lack more of the
    /// primary's changes than its limit.
    OldData,
    /// A code of a newer version.
    Other(u8),
}

impl Reason {
    const fn to_byte(self) -> u8 {
        match self {
            Self::Yes => 0,
            Self::OldTerm => 1,
            Self::VotedElsewhere => 2,
            Self::LeaseHeld => 3,
            Self::ShorterHistory => 4,
            Self::BetterReplica => 5,
            Self::OldData => 6,
            Self::Other(code) => code,
        }
    }

    const fn from_byte(code: u8) -> Self {
        match code {
            0 => Self::Yes,
            1 => Self::OldTerm,
            2 => Self::VotedElsewhere,
            3 => Self::LeaseHeld,
            4 => Self::ShorterHistory,
            5 => Self::BetterReplica,
            6 => Self::OldData,
            code => Self::Other(code),
        }
    }

    /// The stable code that logs show.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Yes => "YES",
            Self::OldTerm => "OLD_TERM",
            Self::VotedElsewhere => "VOTED_ELSEWHERE",
            Self::LeaseHeld => "LEASE_HELD",
            Self::ShorterHistory => "SHORTER_HISTORY",
            Self::BetterReplica => "BETTER_REPLICA",
            Self::OldData => "OLD_DATA",
            Self::Other(_) => "OTHER",
        }
    }
}

/// A message between voters.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VoterMessage {
    /// 20
    Beat(Beat),
    /// 21: the voter confirms the lease of this round.
    Lease { round: u64 },
    /// 22
    Ask(Ask),
    /// 23: the answer to an [`Ask`] for `term`.
    Voted {
        pre: bool,
        term: u64,
        reason: Reason,
    },
    /// 24: the sender won `term`, and clients reach it at `address`.
    NewPrimary {
        term: u64,
        term_id: TermId,
        address: String,
    },
    /// 25: the primary gives up its lease, so that a replica can take over at once. `round` is the last round that it
    /// sent, so that a voter that answered a newer one knows that this message came late.
    Release { round: u64 },
    /// 26
    Refused { refusal: Refusal, text: String },
}

impl VoterMessage {
    const fn kind(&self) -> u8 {
        match self {
            Self::Beat(_) => 20,
            Self::Lease { .. } => 21,
            Self::Ask(_) => 22,
            Self::Voted { .. } => 23,
            Self::NewPrimary { .. } => 24,
            Self::Release { .. } => 25,
            Self::Refused { .. } => 26,
        }
    }
}

/// Adds a message to the end of `buffer`.
pub fn encode_voter(envelope: &Envelope, message: &VoterMessage, buffer: &mut Vec<u8>) {
    let begin = buffer.len();
    buffer.extend_from_slice(&[0; 4]);
    buffer.push(message.kind());
    buffer.extend_from_slice(&envelope.stream.to_bytes());
    buffer.extend_from_slice(&envelope.voters.0);
    let mut out = Writer(buffer);
    out.u64(envelope.term).bytes16(envelope.sender.to_bytes());
    match message {
        VoterMessage::Beat(beat) => {
            out.u8(u8::from(beat.primary));
            add_history(&mut out, beat.history);
            out.u64(beat.round).u8(u8::from(beat.may_stand));
        }
        VoterMessage::Lease { round } | VoterMessage::Release { round } => {
            out.u64(*round);
        }
        VoterMessage::Ask(ask) => {
            out.u8(u8::from(ask.pre))
                .u64(ask.term)
                .bytes16(ask.term_id.to_bytes());
            add_history(&mut out, ask.history);
            match ask.age {
                Age::Forced => {
                    out.u8(0);
                }
                Age::Known(age) => {
                    out.u8(1)
                        .u64(age.lag_ms)
                        .u64(age.since_contact_ms)
                        .u64(age.limit_ms);
                }
                Age::NotReplica => {
                    out.u8(2);
                }
                Age::Unknown => {
                    out.u8(3);
                }
            }
        }
        VoterMessage::Voted { pre, term, reason } => {
            out.u8(u8::from(*pre)).u64(*term).u8(reason.to_byte());
        }
        VoterMessage::NewPrimary {
            term,
            term_id,
            address,
        } => {
            out.u64(*term).bytes16(term_id.to_bytes()).text(address);
        }
        VoterMessage::Refused { refusal, text } => {
            out.u8(refusal.to_byte()).text(text);
        }
    }
    let len = count(buffer.len() - begin - 4);
    debug_assert!(len <= MAX_MESSAGE_BYTES, "a message of {len} bytes");
    buffer.splice(begin..begin + 4, len.to_le_bytes());
    let checksum = crc32fast::hash(&buffer[begin..]);
    buffer.extend_from_slice(&checksum.to_le_bytes());
}

fn add_history(out: &mut Writer<'_>, history: History) {
    out.u64(history.term).position(history.position);
}

fn read_history(input: &mut Reader<'_>) -> Result<History, Damaged> {
    Ok(History {
        term: input.u64()?,
        position: input.position()?,
    })
}

/// Reads the message at the beginning of `bytes`, and returns it with how many bytes it took. Returns `None` if the
/// bytes end before it does.
///
/// # Errors
///
/// Returns an error if the bytes can't be a message between voters.
pub fn decode_voter(bytes: &[u8]) -> Result<Option<(Envelope, VoterMessage, usize)>, DecodeError> {
    let Some(len) = bytes.first_chunk::<4>().map(|len| u32::from_le_bytes(*len)) else {
        return Ok(None);
    };
    if len > MAX_MESSAGE_BYTES {
        return Err(DecodeError::TooLong(len));
    }
    if len == 0 {
        return Err(Damaged("a message has no kind").into());
    }
    let total = len as usize + FRAME_BYTES;
    let Some(frame) = bytes.get(..total) else {
        return Ok(None);
    };
    let Some((body, checksum)) = frame.split_last_chunk::<4>() else {
        return Ok(None);
    };
    if crc32fast::hash(body) != u32::from_le_bytes(*checksum) {
        return Err(DecodeError::Checksum);
    }
    let mut input = Reader::new(&body[4..]);
    let kind = input.u8()?;
    let envelope = Envelope {
        stream: input.stream()?,
        voters: VotersChecksum(input.array()?),
        term: input.u64()?,
        sender: input.server()?,
    };
    let message = match kind {
        20 => VoterMessage::Beat(Beat {
            primary: input.flag()?,
            history: read_history(&mut input)?,
            round: input.u64()?,
            may_stand: input.flag()?,
        }),
        21 => VoterMessage::Lease {
            round: input.u64()?,
        },
        22 => VoterMessage::Ask(Ask {
            pre: input.flag()?,
            term: input.u64()?,
            term_id: input.term_id()?,
            history: read_history(&mut input)?,
            age: match input.u8()? {
                0 => Age::Forced,
                1 => Age::Known(DataAge {
                    lag_ms: input.u64()?,
                    since_contact_ms: input.u64()?,
                    limit_ms: input.u64()?,
                }),
                2 => Age::NotReplica,
                3 => Age::Unknown,
                _ => return Err(Damaged("an unknown kind of age in ASK").into()),
            },
        }),
        23 => VoterMessage::Voted {
            pre: input.flag()?,
            term: input.u64()?,
            reason: Reason::from_byte(input.u8()?),
        },
        24 => VoterMessage::NewPrimary {
            term: input.u64()?,
            term_id: input.term_id()?,
            address: input.text()?.to_owned(),
        },
        25 => VoterMessage::Release {
            round: input.u64()?,
        },
        26 => VoterMessage::Refused {
            refusal: Refusal::from_byte(input.u8()?),
            text: input.text()?.to_owned(),
        },
        kind => return Err(DecodeError::UnknownKind(kind)),
    };
    input.finish()?;
    Ok(Some((envelope, message, total)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn envelope() -> Envelope {
        Envelope {
            stream: StreamId::from_bytes([1; 16]),
            voters: VotersChecksum([2; 32]),
            term: 9,
            sender: ServerId::from_bytes([3; 16]),
        }
    }

    fn messages() -> Vec<VoterMessage> {
        let history = History {
            term: 4,
            position: Position::new(1234),
        };
        vec![
            VoterMessage::Beat(Beat {
                primary: true,
                history,
                round: 77,
                may_stand: false,
            }),
            VoterMessage::Beat(Beat {
                primary: false,
                history,
                round: 0,
                may_stand: true,
            }),
            VoterMessage::Lease { round: 77 },
            VoterMessage::Ask(Ask {
                pre: true,
                term: 10,
                term_id: TermId::from_bytes([5; 16]),
                history,
                age: Age::Known(DataAge {
                    lag_ms: 12,
                    since_contact_ms: 3_456,
                    limit_ms: 10_000,
                }),
            }),
            VoterMessage::Ask(Ask {
                pre: false,
                term: 10,
                term_id: TermId::from_bytes([5; 16]),
                history,
                age: Age::Forced,
            }),
            VoterMessage::Ask(Ask {
                pre: false,
                term: 10,
                term_id: TermId::from_bytes([5; 16]),
                history,
                age: Age::NotReplica,
            }),
            VoterMessage::Ask(Ask {
                pre: false,
                term: 10,
                term_id: TermId::from_bytes([5; 16]),
                history,
                age: Age::Unknown,
            }),
            VoterMessage::Voted {
                pre: false,
                term: 10,
                reason: Reason::LeaseHeld,
            },
            VoterMessage::Voted {
                pre: true,
                term: 10,
                reason: Reason::Other(99),
            },
            VoterMessage::NewPrimary {
                term: 10,
                term_id: TermId::from_bytes([5; 16]),
                address: "10.0.0.6:7422".to_owned(),
            },
            VoterMessage::Release { round: 7 },
            VoterMessage::Refused {
                refusal: Refusal::OtherStream,
                text: "another setup".to_owned(),
            },
        ]
    }

    #[test]
    fn every_message_comes_back_as_it_was_sent() {
        let mut bytes = Vec::new();
        for message in messages() {
            encode_voter(&envelope(), &message, &mut bytes);
        }
        let mut rest = bytes.as_slice();
        for message in messages() {
            let (got_envelope, got, len) = decode_voter(rest).unwrap().unwrap();
            assert_eq!((got_envelope, got), (envelope(), message));
            rest = &rest[len..];
        }
        assert_eq!(decode_voter(rest), Ok(None));
    }

    #[test]
    fn a_changed_message_is_read_as_it_would_be_written_or_not_at_all() {
        for message in messages() {
            let mut bytes = Vec::new();
            encode_voter(&envelope(), &message, &mut bytes);
            for index in 4..bytes.len() - 4 {
                for mask in [0x01, 0x10, 0x80, 0xFF] {
                    let changed = crate::stream::tests::changed(&bytes, index, mask);
                    if let Ok(Some((envelope, read, len))) = decode_voter(&changed) {
                        let mut written = Vec::new();
                        encode_voter(&envelope, &read, &mut written);
                        assert_eq!(written, changed[..len], "{message:?} at {index}: {read:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn damaged_and_unfinished_messages_are_noticed() {
        for message in messages() {
            let mut bytes = Vec::new();
            encode_voter(&envelope(), &message, &mut bytes);
            for len in 0..bytes.len() {
                assert_eq!(
                    decode_voter(&bytes[..len]),
                    Ok(None),
                    "{message:?} cut at {len}"
                );
            }
            // A damaged length only makes the message look longer or shorter, which the checksum then shows.
            for index in 4..bytes.len() {
                let mut damaged = bytes.clone();
                damaged[index] ^= 0x10;
                assert!(decode_voter(&damaged).is_err(), "{message:?} at {index}");
            }
        }
        let mut bytes = Vec::new();
        encode_voter(&envelope(), &VoterMessage::Release { round: 1 }, &mut bytes);
        bytes[4] = 30;
        let checksum = crc32fast::hash(&bytes[..bytes.len() - 4]);
        let end = bytes.len() - 4;
        bytes[end..].copy_from_slice(&checksum.to_le_bytes());
        assert_eq!(decode_voter(&bytes), Err(DecodeError::UnknownKind(30)));
        assert_eq!(
            decode_voter(&[0, 0, 0, 0]),
            Err(DecodeError::Damaged(Damaged("a message has no kind")))
        );
        assert_eq!(
            decode_voter(&u32::MAX.to_le_bytes()),
            Err(DecodeError::TooLong(u32::MAX))
        );
    }

    #[test]
    fn reasons_keep_their_codes() {
        for code in 0..=255 {
            assert_eq!(Reason::from_byte(code).to_byte(), code);
        }
        assert_eq!(Reason::BetterReplica.code(), "BETTER_REPLICA");
        assert_eq!(Reason::Other(9).code(), "OTHER");
    }
}
