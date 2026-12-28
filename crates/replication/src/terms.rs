//! Terms, the times during which one server was the primary, and what they say about two histories.

use crate::{Position, StreamId, TermId, stream::JoinRequest, stream::Refusal};

/// The time during which one server was the primary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Term {
    /// Rises by one with each promotion.
    pub number: u64,
    /// Tells apart two terms that two promotions at the same time gave the same number.
    pub id: TermId,
    /// The position before its first change.
    pub start: Position,
}

/// The highest number of a term, far above what elections reach: at ten a second, it would take billions of years.
pub const MAX_TERM: u64 = 1 << 63;

/// The most that the number of a term rises by at once. Numbers that the voters choose may rise by much, after many
/// elections that nobody won, but not by this much: at ten elections a second, it would take more than 13 years. So a
/// voter takes a term from a message only up to this far above what it knows, and a list of terms that rises further at
/// once is damaged. A list with a few thousand terms that each rise by this much still ends far below [`MAX_TERM`].
pub const MAX_TERM_STEP: u64 = 1 << 32;

/// The most that the number of a term rose by at once in builds before version 3 of the protocol and of
/// `REPLICATION`, which took a list that rises further for damage. Such a list is written and sent only in version 3.
pub const MAX_TERM_JUMP: u64 = 1_000;

/// Says that no term follows [`MAX_TERM`].
pub const NO_TERM_LEFT: &str =
    "the terms have run out: no term follows the last one that Nova uses";

/// Every term of a stream, in order. Every server keeps the whole list.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Terms(Vec<Term>);

impl Terms {
    /// The list of a stream that begins now, with its first term.
    #[must_use]
    pub fn first(id: TermId) -> Self {
        Self(vec![Term {
            number: 1,
            id,
            start: Position::ZERO,
        }])
    }

    /// Checks a list that was read or received.
    ///
    /// # Errors
    ///
    /// Returns an error unless it begins at position 0, its numbers rise by [`MAX_TERM_STEP`] at most each time, up to
    /// [`MAX_TERM`] at most, and its positions don't fall.
    pub fn new(terms: Vec<Term>) -> Result<Self, &'static str> {
        let first = terms.first().ok_or("a stream has at least one term")?;
        if first.start != Position::ZERO || first.number == 0 {
            return Err("the first term doesn't begin the stream");
        }
        if terms.last().is_some_and(|last| last.number > MAX_TERM) {
            return Err("the number of a term is higher than any that Nova uses");
        }
        for pair in terms.windows(2) {
            let [earlier, later] = [pair[0], pair[1]];
            if later.number <= earlier.number {
                return Err("the numbers of terms don't rise");
            }
            if later.number - earlier.number > MAX_TERM_STEP {
                return Err(
                    "the number of a term rises further at once than elections can raise it",
                );
            }
            if later.start < earlier.start {
                return Err("a term begins before the one before it");
            }
        }
        Ok(Self(terms))
    }

    #[must_use]
    pub fn as_slice(&self) -> &[Term] {
        &self.0
    }

    /// Returns the current term.
    ///
    /// # Panics
    ///
    /// Never, because [`Terms::new`] refuses an empty list.
    #[must_use]
    pub fn last(&self) -> Term {
        *self.0.last().expect("a list of terms is never empty")
    }

    /// Returns the term in which the change at `position` was made, the last of the first `position` changes. That is the
    /// first term for position 0, before any change.
    #[must_use]
    pub fn term_of(&self, position: Position) -> Term {
        let made = |term: &&Term| term.start < position;
        self.0.iter().rev().find(made).copied().unwrap_or(self.0[0])
    }

    /// Whether the numbers rise by more than [`MAX_TERM_JUMP`] at once somewhere, which builds before version 3 of
    /// the protocol and of `REPLICATION` take for damage.
    #[must_use]
    pub fn rise_far(&self) -> bool {
        self.0
            .windows(2)
            .any(|pair| pair[1].number - pair[0].number > MAX_TERM_JUMP)
    }

    /// Adds the term of a promotion at `start`, and returns it.
    ///
    /// # Errors
    ///
    /// Fails at [`MAX_TERM`], after which there is no term.
    pub fn begin(&mut self, id: TermId, start: Position) -> Result<Term, &'static str> {
        let last = self.last();
        if last.number >= MAX_TERM {
            return Err(NO_TERM_LEFT);
        }
        let term = Term {
            number: last.number + 1,
            id,
            start: start.max(last.start),
        };
        self.0.push(term);
        Ok(term)
    }

    /// Adds the term that the voters of automatic failover chose, with their number, at `start`, and returns it. Fails
    /// unless the number is higher than the last one, by [`MAX_TERM_STEP`] at most, and [`MAX_TERM`] at most. It may be
    /// far higher: elections that nobody won count too.
    ///
    /// # Errors
    ///
    /// Says why the number can't follow the last term.
    pub fn begin_numbered(
        &mut self,
        number: u64,
        id: TermId,
        start: Position,
    ) -> Result<Term, &'static str> {
        let last = self.last();
        if number <= last.number || number - last.number > MAX_TERM_STEP {
            return Err(
                "the voters chose a term whose number doesn't follow the last term of this server",
            );
        }
        if number > MAX_TERM {
            return Err(NO_TERM_LEFT);
        }
        let term = Term {
            number,
            id,
            start: start.max(last.start),
        };
        self.0.push(term);
        Ok(term)
    }

    /// Returns the term with this number and ID, and where the next one begins, if there is one.
    fn find(&self, number: u64, id: TermId) -> Option<(Term, Option<Position>)> {
        let index = self.0.iter().position(|term| term.number == number)?;
        let term = self.0[index];
        (term.id == id).then(|| (term, self.0.get(index + 1).map(|next| next.start)))
    }

    /// Returns the last position that this history and `other` share: the changes after it in a log of this history
    /// may be missing in `other`. That is where the first term that differs begins, in either history. Two histories
    /// without a common first term share nothing.
    #[must_use]
    pub fn shared_with(&self, other: &Self) -> Position {
        let common = self
            .0
            .iter()
            .zip(&other.0)
            .take_while(|(own, theirs)| own.number == theirs.number && own.id == theirs.id)
            .count();
        if common == 0 {
            return Position::ZERO;
        }
        let next = |terms: &Self| terms.0.get(common).map(|term| term.start);
        match (next(self), next(other)) {
            (Some(own), Some(theirs)) => own.min(theirs),
            (Some(start), None) | (None, Some(start)) => start,
            // The same terms: only the payloads differ, so nothing after the last term's beginning is shared.
            (None, None) => self.0[common - 1].start,
        }
    }

    /// Returns whether a server whose last change has this term and position has nothing that this history lacks, up
    /// to `end`, the last position of this history.
    #[must_use]
    pub fn contains(&self, number: u64, id: TermId, position: Position, end: Position) -> bool {
        match self.find(number, id) {
            Some((term, next)) => {
                position >= term.start
                    && next.is_none_or(|next| position <= next)
                    && position <= end
            }
            None => false,
        }
    }
}

/// What a primary answers a replica that joins.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Decision {
    /// Send the changes after `after`. If `check` is set, the payload of the change at `after` must have that CRC-32,
    /// or the two histories split and the answer is [`Refusal::Diverged`] instead.
    Continue { after: Position, check: Option<u32> },
    /// The replica needs a copy of the whole database.
    Copy,
    /// It may not follow.
    Refuse(Refusal),
}

/// Decides how a replica that sent `JOIN` goes on, as
/// [RFC 0021](../../../docs/rfcs/0021-replication.md#the-protocol) says. `end` is the last position that may be sent,
/// and `kept` the earliest position after which the primary still has every change in its logs.
#[must_use]
pub fn decide_join(
    stream: StreamId,
    terms: &Terms,
    end: Position,
    kept: Option<Position>,
    join: &JoinRequest,
) -> Decision {
    let can_send_from = |after: Position| kept.is_some_and(|kept| kept <= after && after <= end);
    // Its own changes split from these, and are set aside: whatever it has goes.
    if join.wants_copy {
        if join.stream != stream && !join.stream.is_none() {
            return Decision::Refuse(Refusal::OtherStream);
        }
        return Decision::Copy;
    }
    let Some(last) = join.last else {
        // A new replica: it can only follow a stream that the logs have from its beginning.
        if !join.stream.is_none() && join.stream != stream {
            return Decision::Refuse(Refusal::OtherStream);
        }
        return if can_send_from(Position::ZERO) {
            Decision::Continue {
                after: Position::ZERO,
                check: None,
            }
        } else {
            Decision::Copy
        };
    };
    if join.stream != stream {
        return Decision::Refuse(Refusal::OtherStream);
    }
    if !terms.contains(last.term, last.term_id, last.position, end) {
        return Decision::Refuse(Refusal::Diverged);
    }
    if can_send_from(last.position) {
        let check = (last.position > Position::ZERO).then_some(last.checksum);
        Decision::Continue {
            after: last.position,
            check,
        }
    } else {
        Decision::Copy
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ServerId, stream::LastChange};

    fn id(byte: u8) -> TermId {
        TermId::from_bytes([byte; 16])
    }

    fn history() -> Terms {
        let mut terms = Terms::first(id(1));
        terms.begin(id(2), Position::new(48_210)).unwrap();
        terms
    }

    fn join(stream: StreamId, last: Option<(u64, TermId, u64)>) -> JoinRequest {
        JoinRequest {
            server: ServerId::from_bytes([9; 16]),
            name: "replica".to_owned(),
            stream,
            last: last.map(|(term, term_id, position)| LastChange {
                term,
                term_id,
                position: Position::new(position),
                checksum: 7,
            }),
            newest_record: 1,
            wants_copy: false,
        }
    }

    #[test]
    fn the_voters_number_may_skip_terms_but_never_go_back() {
        let mut terms = history();
        assert!(
            terms
                .begin_numbered(2, id(3), Position::new(50_000))
                .is_err()
        );
        let term = terms
            .begin_numbered(5, id(3), Position::new(50_000))
            .unwrap();
        assert_eq!((term.number, term.start), (5, Position::new(50_000)));
        assert_eq!(Terms::new(terms.as_slice().to_vec()).unwrap(), terms);
        assert_eq!(terms.term_of(Position::new(50_001)).number, 5);
        assert!(!terms.rise_far());
    }

    /// Elections that nobody won may raise the voters' term far, though not by more than an election can, and the
    /// server that they elect begins it, up to the last term there is.
    #[test]
    fn the_voters_number_may_rise_far_up_to_the_last_term() {
        let mut terms = history();
        let far = 3 + 5 * MAX_TERM_JUMP;
        terms
            .begin_numbered(far, id(3), Position::new(50_000))
            .unwrap();
        assert!(terms.rise_far());
        assert_eq!(Terms::new(terms.as_slice().to_vec()).unwrap(), terms);
        let step = far + MAX_TERM_STEP;
        assert!(
            terms
                .begin_numbered(step + 1, id(4), Position::new(50_001))
                .is_err()
        );
        terms
            .begin_numbered(step, id(4), Position::new(50_001))
            .unwrap();
        assert_eq!(Terms::new(terms.as_slice().to_vec()).unwrap(), terms);
        // Terms near the last one, as in a list that rose this far step by step.
        let last = Term {
            number: MAX_TERM - 1,
            id: id(5),
            start: Position::new(50_002),
        };
        let mut near = Terms::new(vec![Term {
            start: Position::ZERO,
            ..last
        }])
        .unwrap();
        assert_eq!(
            near.begin_numbered(MAX_TERM + 1, id(6), Position::new(1)),
            Err(NO_TERM_LEFT)
        );
        near.begin_numbered(MAX_TERM, id(6), Position::new(1))
            .unwrap();
        assert_eq!(near.begin(id(7), Position::new(2)), Err(NO_TERM_LEFT));
        let mut beyond = near.as_slice().to_vec();
        beyond.push(Term {
            number: MAX_TERM + 1,
            id: id(7),
            start: Position::new(2),
        });
        assert!(Terms::new(beyond).is_err());
    }

    #[test]
    fn each_change_has_the_term_that_made_it() {
        let terms = history();
        assert_eq!(terms.term_of(Position::ZERO).number, 1);
        assert_eq!(terms.term_of(Position::new(48_210)).number, 1);
        assert_eq!(terms.term_of(Position::new(48_211)).number, 2);
    }

    #[test]
    fn a_list_of_terms_is_checked() {
        let term = |number, start| Term {
            number,
            id: id(1),
            start: Position::new(start),
        };
        assert!(Terms::new(vec![term(1, 0), term(2, 5), term(4, 5)]).is_ok());
        assert!(Terms::new(vec![]).is_err());
        assert!(Terms::new(vec![term(1, 3)]).is_err());
        assert!(Terms::new(vec![term(1, 0), term(1, 5)]).is_err());
        assert!(Terms::new(vec![term(1, 0), term(2, 5), term(3, 4)]).is_err());
        // Elections that nobody won may raise the number far, though not by more than elections can, up to the last
        // one.
        assert!(Terms::new(vec![term(1, 0), term(1_002, 5)]).is_ok());
        assert!(Terms::new(vec![term(1, 0), term(1 + MAX_TERM_STEP, 5)]).is_ok());
        assert!(Terms::new(vec![term(1, 0), term(2 + MAX_TERM_STEP, 5)]).is_err());
        assert!(Terms::new(vec![term(MAX_TERM - 1, 0), term(MAX_TERM, 5)]).is_ok());
        assert!(Terms::new(vec![term(MAX_TERM, 0), term(MAX_TERM + 1, 5)]).is_err());
    }

    #[test]
    fn a_history_contains_what_lies_within_its_terms() {
        let terms = history();
        let end = Position::new(50_000);
        // The example of RFC 0021: A comes back at 48,200 or 48,215 of term 1.
        assert!(terms.contains(1, id(1), Position::new(48_200), end));
        assert!(terms.contains(1, id(1), Position::new(48_210), end));
        assert!(!terms.contains(1, id(1), Position::new(48_215), end));
        assert!(terms.contains(2, id(2), Position::new(49_000), end));
        assert!(!terms.contains(2, id(2), Position::new(50_001), end));
        // Another promotion with the same number.
        assert!(!terms.contains(2, id(3), Position::new(49_000), end));
        assert!(!terms.contains(3, id(2), Position::new(49_000), end));
    }

    #[test]
    fn a_join_is_answered_as_the_rfc_says() {
        let stream = StreamId::from_bytes([5; 16]);
        let terms = history();
        let end = Position::new(50_000);
        let decide = |kept: Option<u64>, join: &JoinRequest| {
            decide_join(stream, &terms, end, kept.map(Position::new), join)
        };
        let continue_after = |after, check| Decision::Continue {
            after: Position::new(after),
            check,
        };

        let new = join(StreamId::NONE, None);
        assert_eq!(decide(Some(0), &new), continue_after(0, None));
        assert_eq!(decide(Some(10), &new), Decision::Copy);
        assert_eq!(decide(None, &new), Decision::Copy);
        let other = join(StreamId::from_bytes([6; 16]), None);
        assert_eq!(
            decide(Some(0), &other),
            Decision::Refuse(Refusal::OtherStream)
        );

        let behind = join(stream, Some((2, id(2), 49_000)));
        assert_eq!(
            decide(Some(48_000), &behind),
            continue_after(49_000, Some(7))
        );
        assert_eq!(decide(Some(49_500), &behind), Decision::Copy);
        let ahead = join(stream, Some((2, id(2), 50_001)));
        assert_eq!(decide(Some(0), &ahead), Decision::Refuse(Refusal::Diverged));
        let split = join(stream, Some((1, id(1), 48_215)));
        assert_eq!(decide(Some(0), &split), Decision::Refuse(Refusal::Diverged));
        let foreign = join(StreamId::from_bytes([6; 16]), Some((2, id(2), 49_000)));
        assert_eq!(
            decide(Some(0), &foreign),
            Decision::Refuse(Refusal::OtherStream)
        );
        // A replica that set its own changes aside gets a copy, however much the logs still have.
        for (stream, last) in [(stream, Some((1, id(1), 48_215))), (StreamId::NONE, None)] {
            let mut wants = join(stream, last);
            wants.wants_copy = true;
            assert_eq!(decide(Some(0), &wants), Decision::Copy);
        }
        let mut foreign = foreign;
        foreign.wants_copy = true;
        assert_eq!(
            decide(Some(0), &foreign),
            Decision::Refuse(Refusal::OtherStream)
        );
    }

    #[test]
    fn two_histories_share_the_changes_up_to_the_first_term_that_differs() {
        let mut own = Terms::first(id(1));
        own.begin(id(2), Position::new(100)).unwrap();
        let mut theirs = own.clone();
        assert_eq!(own.shared_with(&theirs), Position::new(100));
        // The voters chose another server at 80, and this one went on writing in term 2 from 100.
        theirs = Terms::first(id(1));
        theirs.begin_numbered(3, id(3), Position::new(80)).unwrap();
        assert_eq!(own.shared_with(&theirs), Position::new(80));
        assert_eq!(theirs.shared_with(&own), Position::new(80));
        // The other one went on in term 1 for longer.
        let mut later = Terms::first(id(1));
        later.begin(id(4), Position::new(150)).unwrap();
        assert_eq!(own.shared_with(&later), Position::new(100));
        // The other one is behind, in the same first term.
        assert_eq!(own.shared_with(&Terms::first(id(1))), Position::new(100));
        assert_eq!(own.shared_with(&Terms::first(id(9))), Position::ZERO);
    }
}
