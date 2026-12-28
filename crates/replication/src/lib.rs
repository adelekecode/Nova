//! Replication of a primary's log to replicas, as [RFC 0021](../../../docs/rfcs/0021-replication.md) describes.
//!
//! This crate has no network and no disk. It encodes and checks what servers send each other and store, and decides
//! what follows from it. The server moves the bytes, so the same code runs in tests that lose, cut, and delay them.

pub mod failover;
mod ids;
mod state;
mod stream;
mod terms;
mod wire;

pub use ids::{ServerId, StreamId, TermId};
pub use state::{ReplicationState, Role, STATE_FILE_NAME, StateError, Taker};
pub use stream::{
    CopiedFile, DecodeError, JoinRequest, LastChange, MAX_CHANGES_BYTES, MAX_MESSAGE_BYTES,
    Message, Refusal, StreamState, decode, encode,
};
pub use terms::{
    Decision, MAX_TERM, MAX_TERM_JUMP, MAX_TERM_STEP, NO_TERM_LEFT, Term, Terms, decide_join,
};
pub use wire::Damaged;

/// The files that replication keeps in a data directory, with the newest version of their format. See
/// `nova_storage::WRITTEN_FORMATS`, which says what a change of one of them asks for.
pub const WRITTEN_FORMATS: [(&str, u32); 2] = [
    (STATE_FILE_NAME, state::VERSION),
    (failover::VOTES_FILE_NAME, failover::votes::VERSION),
];

#[cfg(test)]
mod written_formats {
    /// If this fails, a format changed: see `nova_storage::WRITTEN_FORMATS`, and then change this copy.
    #[test]
    fn the_formats_that_replication_writes() {
        assert_eq!(super::WRITTEN_FORMATS, [("REPLICATION", 3), ("VOTES", 1)]);
    }
}

/// Number of changes since a stream began. The first change has position 1, and position 0 is before all of them.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Position(u64);

impl Position {
    /// Before the first change of a stream.
    pub const ZERO: Self = Self(0);

    /// Creates a position from its stored or sent form.
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Returns its stored or sent form.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }

    /// Returns the position after `changes` more changes.
    #[must_use]
    pub const fn after(self, changes: u64) -> Self {
        Self(self.0.saturating_add(changes))
    }

    /// Returns how many changes lie between an earlier position and this one.
    #[must_use]
    pub const fn since(self, earlier: Self) -> u64 {
        self.0.saturating_sub(earlier.0)
    }
}

impl std::fmt::Display for Position {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}
