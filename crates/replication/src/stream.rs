//! The messages of a stream between a primary and a replica, and how they are framed.
//!
//! Each message has a length, a kind, its contents, and the CRC-32 of all of that. The length counts the kind and the
//! contents, and is at most [`MAX_MESSAGE_BYTES`].

use thiserror::Error;

use crate::{
    Position, ServerId, StreamId, TermId,
    terms::{Term, Terms},
    wire::{Damaged, Reader, Writer, count},
};

/// The longest message, kind and contents, in bytes.
pub const MAX_MESSAGE_BYTES: u32 = 1024 * 1024;
/// The length before a message, and its checksum after it.
pub(crate) const FRAME_BYTES: usize = 8;
/// What a primary may put into one `CHANGES`, so that the message stays within its limit.
pub const MAX_CHANGES_BYTES: usize = MAX_MESSAGE_BYTES as usize - 64;

/// The last change that a replica has.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LastChange {
    pub term: u64,
    pub term_id: TermId,
    pub position: Position,
    /// The CRC-32 of its payload.
    pub checksum: u32,
}

/// `JOIN`: a replica begins to follow.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JoinRequest {
    pub server: ServerId,
    /// How the primary shows it.
    pub name: String,
    /// [`StreamId::NONE`] for a replica without data.
    pub stream: StreamId,
    /// `None` if it has no change yet.
    pub last: Option<LastChange>,
    /// The highest kind of record in a log that it understands.
    pub newest_record: u8,
    /// It asks for a new copy whatever it has, since its own changes split from the primary's and were set aside.
    /// Sent only when set, so that an older primary reads every other `JOIN`.
    pub wants_copy: bool,
}

/// `STATE`: what the primary sends every second, also while nothing is written.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StreamState {
    /// The primary's clock, in milliseconds since 1970.
    pub clock_ms: i64,
    /// The last position that it may send.
    pub position: Position,
    /// The position of the last change of a limit of how long points are kept.
    pub last_limit_change: Position,
    /// Its default limit, in milliseconds. 0 means forever.
    pub default_limit_ms: u64,
}

/// A file of a copy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CopiedFile {
    /// Relative to the data directory, with `/` between parts.
    pub path: String,
    pub len: u64,
    pub checksum: u32,
}

/// Why a primary refuses a replica.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    /// The two histories split.
    Diverged,
    /// The replica belongs to another stream.
    OtherStream,
    /// This server isn't the primary of the stream.
    NotPrimary,
    /// The replica understands too few kinds of records: it has to be upgraded before it can follow.
    TooOld,
    /// The primary can't go on, for example because a disk failed.
    Failed,
    /// The answer to `SUCCESSOR` of a primary that never began to hand over: it goes on accepting writes.
    StillPrimary,
    /// A code that a newer version sent.
    Other(u8),
}

impl Refusal {
    pub(crate) const fn to_byte(self) -> u8 {
        match self {
            Self::Diverged => 1,
            Self::OtherStream => 2,
            Self::NotPrimary => 3,
            Self::TooOld => 4,
            Self::Failed => 5,
            Self::StillPrimary => 6,
            Self::Other(code) => code,
        }
    }

    pub(crate) const fn from_byte(code: u8) -> Self {
        match code {
            1 => Self::Diverged,
            2 => Self::OtherStream,
            3 => Self::NotPrimary,
            4 => Self::TooOld,
            5 => Self::Failed,
            6 => Self::StillPrimary,
            code => Self::Other(code),
        }
    }

    /// The stable code that answers and logs show.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Diverged => "DIVERGED",
            Self::OtherStream => "OTHER_STREAM",
            Self::NotPrimary => "NOT_PRIMARY",
            Self::TooOld => "REPLICA_TOO_OLD",
            Self::Failed => "FAILED",
            Self::StillPrimary => "STILL_PRIMARY",
            Self::Other(_) => "REFUSED",
        }
    }
}

/// A message of a stream.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Message {
    /// 1, from the replica.
    Join(JoinRequest),
    /// 2, from the replica: everything up to this position is on its disk. Also the answer to `SUCCESSOR`: the server
    /// that was the primary refuses writes now, and this is its last change.
    Confirm(Position),
    /// 3, from the replica: what it has of an interrupted copy.
    Have(Vec<CopiedFile>),
    /// 4, from the replica: it is about to be promoted.
    TakeOver,
    /// 5, from the replica: it was promoted.
    Replaced(Terms),
    /// 6, from a server that became the primary, as the first message to the primary that it followed before, which
    /// may not know: its stream, its terms, and its name. Version 2 of the protocol.
    Successor {
        stream: StreamId,
        terms: Terms,
        name: String,
    },
    /// 10: changes after `after` follow, in this stream.
    Continue {
        stream: StreamId,
        terms: Terms,
        after: Position,
    },
    /// 11: a copy follows. The stream goes on after `position`, the last change in the copy, whose CRC-32 is
    /// `checksum`, or 0 if there is none.
    Copy {
        stream: StreamId,
        terms: Terms,
        position: Position,
        checksum: u32,
        files: Vec<CopiedFile>,
    },
    /// 12: part of a file of a copy.
    Data {
        file: u32,
        offset: u64,
        bytes: Vec<u8>,
    },
    /// 13: all files were sent. Queries are right from this position on.
    Copied { queries_from: Position },
    /// 14: the payloads of the changes after `before`, in order.
    Changes {
        before: Position,
        payloads: Vec<Vec<u8>>,
    },
    /// 15
    State(StreamState),
    /// 16: the primary accepts no more writes, and this is its last position.
    Last(Position),
    /// 17
    Refused { refusal: Refusal, text: String },
    /// 18: the two histories split, and these are the primary's terms, so that the replica can tell where.
    Diverged { terms: Terms, text: String },
}

impl Message {
    const fn kind(&self) -> u8 {
        match self {
            Self::Join(_) => 1,
            Self::Confirm(_) => 2,
            Self::Have(_) => 3,
            Self::TakeOver => 4,
            Self::Replaced(_) => 5,
            Self::Successor { .. } => 6,
            Self::Continue { .. } => 10,
            Self::Copy { .. } => 11,
            Self::Data { .. } => 12,
            Self::Copied { .. } => 13,
            Self::Changes { .. } => 14,
            Self::State(_) => 15,
            Self::Last(_) => 16,
            Self::Refused { .. } => 17,
            Self::Diverged { .. } => 18,
        }
    }
}

/// Why bytes aren't a message.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum DecodeError {
    #[error("a message claims {0} bytes, more than the {MAX_MESSAGE_BYTES} that any may have")]
    TooLong(u32),
    #[error("the checksum of a message doesn't match")]
    Checksum,
    #[error("a message of kind {0}, which this version doesn't know")]
    UnknownKind(u8),
    #[error("a message is damaged: {0}")]
    Damaged(#[from] Damaged),
}

/// Adds a message to the end of `buffer`.
///
/// # Panics
///
/// Panics if the message is longer than [`MAX_MESSAGE_BYTES`] in a debug build. Each of its parts has a limit so that
/// this can't happen.
pub fn encode(message: &Message, buffer: &mut Vec<u8>) {
    let begin = buffer.len();
    buffer.extend_from_slice(&[0; 4]);
    buffer.push(message.kind());
    let mut out = Writer(buffer);
    match message {
        Message::Join(join) => {
            out.bytes16(join.server.to_bytes())
                .text(&join.name)
                .bytes16(join.stream.to_bytes())
                .u8(join.newest_record);
            match join.last {
                None => out.u8(0),
                Some(last) => out
                    .u8(1)
                    .u64(last.term)
                    .bytes16(last.term_id.to_bytes())
                    .position(last.position)
                    .u32(last.checksum),
            };
            if join.wants_copy {
                out.u8(1);
            }
        }
        Message::Confirm(position) | Message::Last(position) => {
            out.position(*position);
        }
        Message::Have(files) => add_files(&mut out, files),
        Message::TakeOver => {}
        Message::Replaced(terms) => add_terms(&mut out, terms),
        Message::Successor {
            stream,
            terms,
            name,
        } => {
            out.bytes16(stream.to_bytes());
            add_terms(&mut out, terms);
            out.text(name);
        }
        Message::Continue {
            stream,
            terms,
            after,
        } => {
            out.bytes16(stream.to_bytes());
            add_terms(&mut out, terms);
            out.position(*after);
        }
        Message::Copy {
            stream,
            terms,
            position,
            checksum,
            files,
        } => {
            out.bytes16(stream.to_bytes());
            add_terms(&mut out, terms);
            out.position(*position).u32(*checksum);
            add_files(&mut out, files);
        }
        Message::Data {
            file,
            offset,
            bytes,
        } => {
            out.u32(*file).u64(*offset).bytes(bytes);
        }
        Message::Copied { queries_from } => {
            out.position(*queries_from);
        }
        Message::Changes { before, payloads } => {
            out.position(*before).u32(count(payloads.len()));
            for payload in payloads {
                out.bytes(payload);
            }
        }
        Message::State(state) => {
            out.i64(state.clock_ms)
                .position(state.position)
                .position(state.last_limit_change)
                .u64(state.default_limit_ms);
        }
        Message::Refused { refusal, text } => {
            out.u8(refusal.to_byte()).text(text);
        }
        Message::Diverged { terms, text } => {
            add_terms(&mut out, terms);
            out.text(text);
        }
    }
    let len = count(buffer.len() - begin - 4);
    debug_assert!(len <= MAX_MESSAGE_BYTES, "a message of {len} bytes");
    buffer.splice(begin..begin + 4, len.to_le_bytes());
    let checksum = crc32fast::hash(&buffer[begin..]);
    buffer.extend_from_slice(&checksum.to_le_bytes());
}

fn add_terms(out: &mut Writer<'_>, terms: &Terms) {
    out.u32(count(terms.as_slice().len()));
    for term in terms.as_slice() {
        out.u64(term.number)
            .bytes16(term.id.to_bytes())
            .position(term.start);
    }
}

fn add_files(out: &mut Writer<'_>, files: &[CopiedFile]) {
    out.u32(count(files.len()));
    for file in files {
        out.text(&file.path).u64(file.len).u32(file.checksum);
    }
}

/// Reads the message at the beginning of `bytes`, and returns it with how many bytes it took. Returns `None` if the
/// bytes end before it does.
///
/// # Errors
///
/// Returns an error if the bytes can't be a message. A stream that sent one can't be trusted to go on.
pub fn decode(bytes: &[u8]) -> Result<Option<(Message, usize)>, DecodeError> {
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
    let mut input = Reader::new(body);
    input.u32()?;
    let message = read_message(&mut input)?;
    input.finish()?;
    Ok(Some((message, total)))
}

fn read_message(input: &mut Reader<'_>) -> Result<Message, DecodeError> {
    let kind = input.u8()?;
    Ok(match kind {
        1 => {
            let server = input.server()?;
            let name = input.text()?.to_owned();
            let stream = input.stream()?;
            let newest_record = input.u8()?;
            let last = if input.flag()? {
                Some(LastChange {
                    term: input.u64()?,
                    term_id: input.term_id()?,
                    position: input.position()?,
                    checksum: input.u32()?,
                })
            } else {
                None
            };
            // Only sent when set, so that each `JOIN` is written in one way.
            let wants_copy = if input.is_empty() {
                false
            } else if input.u8()? == 1 {
                true
            } else {
                return Err(
                    Damaged("a JOIN ends with something other than asking for a copy").into(),
                );
            };
            Message::Join(JoinRequest {
                server,
                name,
                stream,
                last,
                newest_record,
                wants_copy,
            })
        }
        2 => Message::Confirm(input.position()?),
        3 => Message::Have(read_files(input)?),
        4 => Message::TakeOver,
        5 => Message::Replaced(read_terms(input)?),
        6 => Message::Successor {
            stream: input.stream()?,
            terms: read_terms(input)?,
            name: input.text()?.to_owned(),
        },
        10 => Message::Continue {
            stream: input.stream()?,
            terms: read_terms(input)?,
            after: input.position()?,
        },
        11 => Message::Copy {
            stream: input.stream()?,
            terms: read_terms(input)?,
            position: input.position()?,
            checksum: input.u32()?,
            files: read_files(input)?,
        },
        12 => Message::Data {
            file: input.u32()?,
            offset: input.u64()?,
            bytes: input.bytes()?.to_vec(),
        },
        13 => Message::Copied {
            queries_from: input.position()?,
        },
        14 => {
            let before = input.position()?;
            let count = input.count(4)?;
            let mut payloads = Vec::with_capacity(count);
            for _ in 0..count {
                payloads.push(input.bytes()?.to_vec());
            }
            Message::Changes { before, payloads }
        }
        15 => Message::State(StreamState {
            clock_ms: input.i64()?,
            position: input.position()?,
            last_limit_change: input.position()?,
            default_limit_ms: input.u64()?,
        }),
        16 => Message::Last(input.position()?),
        17 => Message::Refused {
            refusal: Refusal::from_byte(input.u8()?),
            text: input.text()?.to_owned(),
        },
        18 => Message::Diverged {
            terms: read_terms(input)?,
            text: input.text()?.to_owned(),
        },
        kind => return Err(DecodeError::UnknownKind(kind)),
    })
}

fn read_terms(input: &mut Reader<'_>) -> Result<Terms, DecodeError> {
    let count = input.count(32)?;
    let mut terms = Vec::with_capacity(count);
    for _ in 0..count {
        terms.push(Term {
            number: input.u64()?,
            id: input.term_id()?,
            start: input.position()?,
        });
    }
    Ok(Terms::new(terms).map_err(Damaged)?)
}

fn read_files(input: &mut Reader<'_>) -> Result<Vec<CopiedFile>, DecodeError> {
    let count = input.count(16)?;
    let mut files = Vec::with_capacity(count);
    for _ in 0..count {
        files.push(CopiedFile {
            path: input.text()?.to_owned(),
            len: input.u64()?,
            checksum: input.u32()?,
        });
    }
    Ok(files)
}

#[cfg(test)]
pub(crate) mod tests;
