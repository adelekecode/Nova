//! Votes and leases for automatic failover, as [RFC 0026](../../../../docs/rfcs/0026-automatic-failover.md) describes.
//!
//! [`Node`] is one voter. It has no network, no disk, and no clock of its own: the server gives it the time and the
//! messages that arrive, and carries out what it returns, in order. Storing [`Votes`] must be durable before any later
//! message leaves. So the same code runs in a simulation that cuts, drops, and delays messages, crashes and pauses
//! voters, and lets their clocks run at different speeds.

mod messages;
pub(crate) mod votes;

use std::collections::VecDeque;

pub use messages::{
    Age, Ask, Beat, DataAge, Envelope, History, Reason, VoterMessage, decode_voter, encode_voter,
};
pub use votes::{VOTES_FILE_NAME, VotersChecksum, Votes};

use crate::{MAX_TERM, MAX_TERM_STEP, Refusal, ServerId, StreamId, TermId};

/// The most that a term which a voter takes from a message is above the term of its own data: half of
/// [`MAX_TERM_STEP`], which a server begins at most, so that after a term at that edge, as many elections that nobody
/// won can follow, and the winner can still begin its term. No election raises a term this far: at ten a second, it
/// would take more than 6 years.
pub const REACH: u64 = MAX_TERM_STEP / 2;

/// Milliseconds of a clock that can't be set, from any moment on. Every voter has its own, and never compares it with
/// another's.
pub type Millis = u64;

/// How soon a candidate asks again a voter that refused it because it still owed a primary its lease.
const ASK_AGAIN_MS: Millis = 100;

/// How long things take. All voters need the same.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Timing {
    /// How long a primary's lease lasts, counted from when it sent the round that a majority confirmed.
    pub lease_ms: Millis,
    /// How much longer a voter waits than the lease before it votes for another server.
    pub extra_ms: Millis,
    /// How often servers with data send `BEAT`.
    pub beat_ms: Millis,
    /// How long a candidate waits for a majority.
    pub ask_ms: Millis,
    /// How long a voter remembers that a replica has a longer history.
    pub prefer_ms: Millis,
    /// The longest random wait before a replica asks for votes.
    pub jitter_ms: Millis,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            lease_ms: 4_000,
            extra_ms: 1_000,
            beat_ms: 500,
            ask_ms: 2_000,
            prefer_ms: 2_000,
            jitter_ms: 500,
        }
    }
}

/// What a voter is, and what it knows of the others.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Setup {
    /// Its place in the list of voters.
    pub me: usize,
    /// How many voters there are.
    pub voters: usize,
    pub server: ServerId,
    pub stream: StreamId,
    pub checksum: VotersChecksum,
    /// The address at which clients reach it, which it sends when it wins.
    pub address: String,
    /// Whether it only votes, and has no data.
    pub witness: bool,
    pub timing: Timing,
}

/// What the server does for a [`Node`], in the order given.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Output {
    /// Store `VOTES`, durably, before anything that follows.
    Store(Votes),
    /// Send a message to the voter at this place in the list.
    Send {
        to: usize,
        envelope: Envelope,
        message: VoterMessage,
    },
    /// It won an election: begin `term` with this ID, as a planned promotion does from its step 5.
    Promote { term: u64, term_id: TermId },
    /// It was the primary, and learned of the newer term `term`. It must stop confirming writes at once.
    StepDown { term: u64 },
    /// The voter at this place is the primary of `term`, as far as this one knows. `address` is the one that the
    /// primary sent when it won, and empty when this voter learned of the primary from a beat.
    Follow {
        voter: usize,
        term: u64,
        address: String,
    },
    /// It gave up its lease, nobody took over, and it is the primary of `term` again: it may accept writes, once it
    /// holds a lease.
    Resume { term: u64 },
    /// It answered a request for its vote differently than it last answered that candidate, which the server logs.
    Decided {
        candidate: usize,
        pre: bool,
        term: u64,
        reason: Reason,
    },
}

/// A primary's rounds of `BEAT`, and what the voters confirmed.
#[derive(Clone, Debug)]
struct Leases {
    term: u64,
    round: u64,
    /// The rounds that were sent less than a lease ago, with when.
    sent: VecDeque<(u64, Millis)>,
    /// For each voter, when the newest round that it confirmed was sent.
    confirmed: Vec<Option<Millis>>,
}

/// A lease that a primary gave up.
#[derive(Clone, Copy, Debug)]
struct Released {
    term: u64,
    round: u64,
    at: Millis,
    /// Whether it is to be the primary again once it may, since nobody took over.
    resume: bool,
}

/// A server that handed over its writes to a replica, and isn't the primary now.
#[derive(Clone, Copy, Debug, Default)]
struct HandedOver {
    /// The voter that stood in the term right after this server's history, as far as it knows.
    next_term_by: Option<usize>,
}

/// The term right after a server's history, which another voter stood in, so that the server that handed over
/// doesn't stand by itself anymore.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NextTermTaken {
    pub term: u64,
    /// The voter that stood in it, if this one knows.
    pub by: Option<usize>,
}

/// A replica that asks for votes.
#[derive(Clone, Debug)]
struct Candidacy {
    pre: bool,
    term: u64,
    term_id: TermId,
    yes: Vec<bool>,
    /// The voters that refused it because they still owed a primary its lease, to be asked again at `ask_again_at`.
    lease_held: Vec<bool>,
    ask_again_at: Option<Millis>,
    until: Millis,
}

#[derive(Clone, Debug)]
enum Role {
    Follower,
    Candidate(Candidacy),
    Primary(Leases),
}

/// What a server with data last said about itself.
#[derive(Clone, Copy, Debug)]
struct Report {
    history: History,
    may_stand: bool,
    at: Millis,
}

/// A mistake that the tests plant, to show that the simulation finds it.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Mistake {
    /// Count a lease from when the answer came, not from when the round was sent.
    LeaseFromAnswer,
    /// Vote, also for itself, as soon as the lease is over, without the extra second.
    NoExtraWait,
    /// Stand at once when asked, and count its own vote, while a lease that it confirmed may last.
    StandDespiteLease,
    /// Follow a `RELEASE` even if it is older than a round that it answered since.
    ReleaseWithoutRound,
    /// After handing over, stand for any term, and not only for the one right after its history's.
    StandAfterNextTerm,
}

/// One voter.
#[derive(Clone, Debug)]
pub struct Node {
    setup: Setup,
    votes: Votes,
    role: Role,
    history: History,
    may_stand: bool,
    /// It votes for nobody before this, since it confirmed a lease or started.
    no_vote_until: Millis,
    /// Until when `REPLICA PROMOTE` asked this voter to stand, so that it stands again at once when the primary
    /// releases its lease, in case its first `ASK` came before the release.
    asked_until: Millis,
    /// Whether `REPLICA PROMOTE` asked it to stand while it still owed a primary its lease: it stands once that is
    /// over.
    stand_waiting: bool,
    /// The last answer that it gave each voter: the term, whether it was a trial, and the reason. A candidate that it
    /// refused for a lease asks again ten times a second, so it reports only an answer that changed.
    last_answers: Vec<Option<(u64, bool, Reason)>>,
    /// Whether this primary keeps quiet, since its disk keeps writes waiting: it asks for no lease meanwhile.
    quiet: bool,
    /// The term and the last round of a lease that it gave up, and when.
    released: Option<Released>,
    /// Set while the server hands over, or handed over: it then stands only for the term right after its history's.
    handed_over: Option<HandedOver>,
    /// The newest round that it answered, of which voter, in which term. A `RELEASE` of an older round came late.
    answered: Option<(usize, u64, u64)>,
    /// When it last heard from a primary of its newest term.
    primary_seen_at: Millis,
    /// When a `BEAT` of a primary last arrived, or it sent one, as the primary. `None` until then: after a start, it
    /// can't tell how old a candidate's data is.
    heard_primary_at: Option<Millis>,
    /// How old this server's data may be, as the server last said, and when it said so.
    age: (Age, Millis),
    /// Why each voter refused it in its last candidacy, if it did, until it wins or follows a primary.
    refused: Vec<Option<Reason>>,
    /// Until when it asks for votes without the limit of the age of its data, since `REPLICA PROMOTE FORCE` asked it to
    /// stand.
    forced_until: Millis,
    primary: Option<usize>,
    /// When it asks for votes, once it decided to.
    election_at: Option<Millis>,
    next_beat: Millis,
    reports: Vec<Option<Report>>,
    random: u64,
    pending: Vec<Output>,
    #[cfg(test)]
    pub(crate) mistake: Option<Mistake>,
}

impl Node {
    /// Starts a voter with what it stored, at the time `now`. It was the primary if `primary` is true, and its term
    /// is the term of its history. It votes for nobody until a lease could be over.
    ///
    /// `seed` makes its random waits and the IDs of terms that it wins. It should differ between voters.
    #[must_use]
    pub fn new(
        setup: Setup,
        mut votes: Votes,
        primary: bool,
        history: History,
        seed: u64,
        now: Millis,
    ) -> Self {
        let mut pending = Vec::new();
        if history.term > votes.term && !setup.witness {
            votes.term = history.term;
            votes.term_id = TermId::NONE;
            votes.voted_for = None;
            pending.push(Output::Store(votes));
        }
        let role = if primary && history.term == votes.term {
            Role::Primary(Leases {
                term: votes.term,
                round: 0,
                sent: VecDeque::new(),
                confirmed: vec![None; setup.voters],
            })
        } else {
            if primary {
                pending.push(Output::StepDown { term: votes.term });
            }
            Role::Follower
        };
        let timing = setup.timing;
        let count = setup.voters;
        Self {
            setup,
            votes,
            role,
            history,
            may_stand: false,
            no_vote_until: now + timing.lease_ms + timing.extra_ms,
            asked_until: 0,
            stand_waiting: false,
            last_answers: vec![None; count],
            quiet: false,
            released: None,
            handed_over: None,
            answered: None,
            primary_seen_at: now,
            heard_primary_at: None,
            refused: vec![None; count],
            age: (Age::Unknown, now),
            forced_until: 0,
            primary: None,
            election_at: None,
            next_beat: now,
            reports: vec![None; count],
            random: seed | 1,
            pending,
            #[cfg(test)]
            mistake: None,
        }
    }

    /// Returns what it stores in `VOTES`.
    #[must_use]
    pub const fn votes(&self) -> &Votes {
        &self.votes
    }

    /// Returns the stream that it votes for. A new witness knows none until a voter sends a message.
    #[must_use]
    pub const fn stream(&self) -> StreamId {
        self.setup.stream
    }

    /// Returns whether it is the primary, with or without a lease.
    #[must_use]
    pub const fn is_primary(&self) -> bool {
        matches!(self.role, Role::Primary(_))
    }

    /// Returns whether it asks for votes now.
    #[must_use]
    pub const fn is_candidate(&self) -> bool {
        matches!(self.role, Role::Candidate(_))
    }

    /// Returns whether a primary other than this voter reached it within the lease and the extra second, so that it
    /// may still hold a lease that rests on this voter.
    #[must_use]
    pub fn hears_primary(&self, now: Millis) -> bool {
        let timing = self.setup.timing;
        self.primary.is_some_and(|primary| primary != self.setup.me)
            && now < self.primary_seen_at + timing.lease_ms + timing.extra_ms
    }

    /// Returns for how long no primary reached this voter, which is the time since it started if none did.
    #[must_use]
    pub const fn primary_silent_ms(&self, now: Millis) -> Millis {
        now.saturating_sub(self.primary_seen_at)
    }

    /// Returns the voters that refused it in its last candidacy, and why, until it wins or follows a primary.
    pub fn refusals(&self) -> impl Iterator<Item = (usize, Reason)> + '_ {
        self.refused
            .iter()
            .enumerate()
            .filter_map(|(voter, reason)| reason.map(|reason| (voter, reason)))
    }

    /// Returns the voter that it takes for the primary of its newest term.
    #[must_use]
    pub const fn primary(&self) -> Option<usize> {
        self.primary
    }

    /// Notes how much of the stream this server has, and whether it may stand in an election.
    pub const fn set_history(&mut self, history: History, may_stand: bool) {
        if history.term != self.history.term
            && let Some(handed_over) = &mut self.handed_over
        {
            handed_over.next_term_by = None;
        }
        self.history = history;
        self.may_stand = may_stand;
    }

    /// Notes how old this server's data may be, at the time `now`, for the voters to judge when it asks for votes.
    pub const fn set_age(&mut self, age: Age, now: Millis) {
        self.age = (age, now);
    }

    /// The age of its data, to send with a request for votes, as of `now`.
    fn age_now(&self, now: Millis) -> Age {
        if now < self.forced_until {
            return Age::Forced;
        }
        match self.age {
            (Age::Known(age), at) => Age::Known(DataAge {
                since_contact_ms: age.since_contact_ms.saturating_add(now.saturating_sub(at)),
                ..age
            }),
            (age, _) => age,
        }
    }

    /// Whether a candidate's data is older than its limit, by what this voter heard from the primary: its lag at its
    /// last contact with the primary, and the time that the primary went on after that. A voter that heard from no
    /// primary since it started can't tell.
    fn too_old(&self, age: Age, now: Millis) -> bool {
        let Some(heard) = self.heard_primary_at else {
            return false;
        };
        match age {
            Age::Forced | Age::NotReplica => false,
            Age::Unknown => true,
            Age::Known(age) => age.age_ms(now.saturating_sub(heard)) > age.limit_ms,
        }
    }

    /// Notes whether the server hands over, or handed over, its writes to a replica, and isn't the primary. It then
    /// stands by itself only for the term right after its history's, and not at all once it gave up its lease, as long
    /// as it knows: the replica may win then, and this server goes on by itself if it asked to and the replica doesn't.
    /// After a restart, it doesn't know, and may stand. Winning that term proves that nobody else won it, and nobody
    /// won a later one before, since every majority shares a voter with this one, which would have refused it. So it
    /// lacks nothing that another primary confirmed. In a later term, it could.
    pub fn set_handed_over(&mut self, handed_over: bool) {
        if !handed_over {
            self.handed_over = None;
        } else if self.handed_over.is_none() {
            self.handed_over = Some(HandedOver::default());
        }
    }

    /// Returns the term right after this server's history, if it handed over, and another voter stood in that term,
    /// so that this one doesn't stand by itself, and waits for that one or a primary to follow.
    #[must_use]
    pub fn next_term_taken(&self) -> Option<NextTermTaken> {
        let handed_over = self.handed_over?;
        (matches!(self.role, Role::Follower)
            && self.primary.is_none()
            && self.votes.term > self.history.term)
            .then_some(NextTermTaken {
                term: self.history.term + 1,
                by: handed_over.next_term_by,
            })
    }

    /// Notes that `voter` stood in `term`, if that is the term right after the history of this server, which handed
    /// over.
    fn note_next_term_by(&mut self, term: u64, voter: usize) {
        if term == self.history.term + 1
            && let Some(handed_over) = &mut self.handed_over
            && handed_over.next_term_by.is_none()
        {
            handed_over.next_term_by = Some(voter);
        }
    }

    /// Whether it may stand by itself now.
    fn may_stand_now(&self) -> bool {
        if !self.may_stand
            || self.votes.term >= MAX_TERM
            || self.beyond_its_data(self.votes.term.saturating_add(1))
        {
            return false;
        }
        if self.handed_over.is_none() {
            return true;
        }
        if self.released.is_some() {
            // The replica may still win, and this server goes on if it asked to and the replica doesn't.
            return false;
        }
        #[cfg(test)]
        if self.mistake == Some(Mistake::StandAfterNextTerm) {
            return true;
        }
        self.votes.term == self.history.term
    }

    /// Returns how much longer the primary holds its lease at `now`, or 0 if it holds none. A primary confirms a
    /// write only while this is above 0, checked when the write is confirmed.
    #[must_use]
    pub fn lease_left(&self, now: Millis) -> Millis {
        let Role::Primary(leases) = &self.role else {
            return 0;
        };
        if leases.term != self.votes.term {
            return 0;
        }
        // Its own vote counts, so it needs one fewer of the others.
        let needed = self.setup.voters / 2;
        let mut times: Vec<Millis> = leases
            .confirmed
            .iter()
            .enumerate()
            .filter(|&(voter, _)| voter != self.setup.me)
            .filter_map(|(_, sent)| *sent)
            .collect();
        times.sort_unstable_by(|a, b| b.cmp(a));
        let from = if needed == 0 {
            Some(now)
        } else {
            times.get(needed - 1).copied()
        };
        from.map_or(0, |sent| {
            (sent + self.setup.timing.lease_ms).saturating_sub(now)
        })
    }

    /// Returns whether the primary holds a lease at `now`.
    #[must_use]
    pub fn holds_lease(&self, now: Millis) -> bool {
        self.lease_left(now) > 0
    }

    /// Keeps a primary quiet, or lets it speak again: while it is quiet, it sends no rounds, so its lease runs out as
    /// if it were paused, and a replica may take over. Its `BEAT` still says whom it reaches. Once it speaks again, it
    /// holds a lease as soon as a majority still takes it for the primary. Unlike [`Node::release`], this tells the
    /// voters nothing, so that nothing they receive late can make them vote while it holds a lease again.
    pub const fn set_quiet(&mut self, quiet: bool) {
        self.quiet = quiet;
    }

    /// Votes for nobody for a lease and the extra wait from `now`, as after a start: its clock jumped ahead, or it didn't
    /// run for a while, so a promise that it gave may have been measured across the gap. A lease that it holds itself
    /// counts by the same clock, so a jump only makes it end sooner.
    pub fn hold_votes(&mut self, now: Millis) {
        let timing = self.setup.timing;
        self.no_vote_until = self
            .no_vote_until
            .max(now + timing.lease_ms + timing.extra_ms);
    }

    /// Gives up the lease, for a planned promotion: it confirms no writes from now on, and tells the voters that they
    /// needn't wait.
    pub fn release(&mut self, now: Millis) -> Vec<Output> {
        let mut out = std::mem::take(&mut self.pending);
        if let Role::Primary(leases) = &mut self.role {
            let (term, round) = (leases.term, leases.round);
            self.role = Role::Follower;
            self.no_vote_until = now;
            self.released = Some(Released {
                term,
                round,
                at: now,
                resume: false,
            });
            self.broadcast(&mut out, &VoterMessage::Release { round });
        }
        out
    }

    /// Asks to be the primary again after it gave up its lease, since nobody took over. It asks the voters for leases
    /// in its term again once the replica that it gave up its lease for could have been elected: twice the lease and
    /// the extra second after it gave it up, as long as the replica waits for its election. Its rounds are newer than
    /// the one in its `RELEASE`, so a voter that answers one ignores that `RELEASE` if it arrives later. A voter that
    /// voted in a newer term meanwhile refuses it, and it learns that term. Does nothing unless it gave up a lease in
    /// its newest term.
    pub const fn resume(&mut self) {
        if let Some(released) = &mut self.released {
            released.resume = true;
        }
    }

    /// Becomes the primary again, if it asked to and may now.
    fn resume_now(&mut self, out: &mut Vec<Output>, now: Millis) {
        let Some(released) = self.released.filter(|released| released.resume) else {
            return;
        };
        let timing = self.setup.timing;
        if released.term != self.votes.term || released.term != self.history.term {
            // Another was elected meanwhile, or this one voted for it.
            self.released = None;
            return;
        }
        if !matches!(self.role, Role::Follower)
            || now < released.at + 2 * (timing.lease_ms + timing.extra_ms)
        {
            return;
        }
        self.released = None;
        self.role = Role::Primary(Leases {
            term: released.term,
            round: released.round,
            sent: VecDeque::new(),
            confirmed: vec![None; self.setup.voters],
        });
        self.primary = Some(self.setup.me);
        self.election_at = None;
        self.next_beat = now;
        out.push(Output::Resume {
            term: released.term,
        });
    }

    /// Stands at once, for `REPLICA PROMOTE`: without the random wait, and with `force` even if this replica may not
    /// stand by itself. The others still vote only once the primary's lease is gone or released, and so does this voter
    /// itself: while a lease that it confirmed may last, it waits, and stands once that is over. Does nothing on a
    /// witness, on the primary, or while this voter stands already.
    pub fn stand_now(&mut self, now: Millis, force: bool) -> Vec<Output> {
        let mut out = std::mem::take(&mut self.pending);
        if !self.setup.witness && (self.may_stand_now() || force) {
            let timing = self.setup.timing;
            self.asked_until = now.max(self.no_vote_until) + timing.lease_ms + timing.extra_ms;
            self.forced_until = if force { self.asked_until } else { 0 };
            if matches!(self.role, Role::Follower) {
                self.election_at = None;
                #[cfg(test)]
                let free =
                    self.mistake == Some(Mistake::StandDespiteLease) || now >= self.no_vote_until;
                #[cfg(not(test))]
                let free = now >= self.no_vote_until;
                if free {
                    self.stand(&mut out, now, true);
                } else {
                    self.stand_waiting = true;
                }
            }
        }
        out
    }

    /// Lets time pass, and returns what to do.
    pub fn tick(&mut self, now: Millis) -> Vec<Output> {
        let mut out = std::mem::take(&mut self.pending);
        let timing = self.setup.timing;
        if let Role::Candidate(candidacy) = &self.role
            && now >= candidacy.until
        {
            self.role = Role::Follower;
            self.election_at = Some(now + self.jitter(now));
        }
        self.ask_again(&mut out, now);
        self.resume_now(&mut out, now);
        if self.stand_waiting && now >= self.no_vote_until {
            self.stand_waiting = false;
            if now < self.asked_until && matches!(self.role, Role::Follower) {
                self.election_at = None;
                self.stand(&mut out, now, true);
            }
        }
        // A witness sends `BEAT` too, though it has no history, so that every voter knows which ones it can reach.
        if now >= self.next_beat {
            self.next_beat = now + timing.beat_ms;
            self.beat(&mut out, now);
        }
        if self.wants_election(now) {
            match self.election_at {
                None => self.election_at = Some(now + self.jitter(now)),
                Some(at) if now >= at => {
                    self.election_at = None;
                    self.stand(&mut out, now, true);
                }
                Some(_) => {}
            }
        } else if !self.is_candidate() {
            self.election_at = None;
        }
        out
    }

    fn wants_election(&self, now: Millis) -> bool {
        let timing = self.setup.timing;
        #[cfg(test)]
        let extra_ms = if self.mistake == Some(Mistake::NoExtraWait) {
            0
        } else {
            timing.extra_ms
        };
        #[cfg(not(test))]
        let extra_ms = timing.extra_ms;
        matches!(self.role, Role::Follower)
            && !self.setup.witness
            && self.may_stand_now()
            && now >= self.primary_seen_at + timing.lease_ms + extra_ms
            && now + timing.extra_ms - extra_ms >= self.no_vote_until
    }

    fn beat(&mut self, out: &mut Vec<Output>, now: Millis) {
        let timing = self.setup.timing;
        let beat = match &mut self.role {
            // It still says that it is there, though not as the primary, so that the others know whom it reaches.
            Role::Primary(_) if self.quiet => Beat {
                primary: false,
                history: self.history,
                round: 0,
                may_stand: false,
            },
            Role::Primary(leases) => {
                leases.round += 1;
                leases.sent.push_back((leases.round, now));
                while leases
                    .sent
                    .front()
                    .is_some_and(|&(_, at)| at + timing.lease_ms <= now)
                {
                    leases.sent.pop_front();
                }
                // While it sends rounds, it is alive, and votes for nobody else.
                self.no_vote_until = now + timing.lease_ms + timing.extra_ms;
                self.heard_primary_at = Some(now);
                Beat {
                    primary: true,
                    history: self.history,
                    round: leases.round,
                    may_stand: false,
                }
            }
            Role::Follower | Role::Candidate(_) => Beat {
                primary: false,
                history: self.history,
                round: 0,
                may_stand: self.may_stand_now(),
            },
        };
        self.broadcast(out, &VoterMessage::Beat(beat));
        // A primary that gave up its lease says so again with every beat, until a newer term begins or it goes on: a
        // voter that missed the first `RELEASE` would otherwise wait for the whole lease, and so would a replica that
        // was asked to stand. Its round keeps a late copy from counting once it went on.
        if let Some(released) = self.released
            && released.term == self.votes.term
            && matches!(self.role, Role::Follower)
        {
            self.broadcast(
                out,
                &VoterMessage::Release {
                    round: released.round,
                },
            );
        }
    }

    /// Asks the others for votes in the next term: first only whether they would, then for real.
    fn stand(&mut self, out: &mut Vec<Output>, now: Millis, pre: bool) {
        self.stand_waiting = false;
        let (term, term_id) = if let Role::Candidate(candidacy) = &self.role {
            (candidacy.term, candidacy.term_id)
        } else {
            // There is no term after the last one: it doesn't stand.
            let Some(next) = self
                .votes
                .term
                .checked_add(1)
                .filter(|&next| next <= MAX_TERM && !self.beyond_its_data(next))
            else {
                return;
            };
            (next, self.random_term_id())
        };
        if !pre {
            self.votes.term = term;
            self.votes.term_id = term_id;
            self.votes.voted_for = Some(self.setup.server);
            out.push(Output::Store(self.votes));
            self.note_next_term_by(term, self.setup.me);
        }
        if pre {
            self.refused = vec![None; self.setup.voters];
        }
        let mut yes = vec![false; self.setup.voters];
        yes[self.setup.me] = true;
        self.role = Role::Candidate(Candidacy {
            pre,
            term,
            term_id,
            yes,
            lease_held: vec![false; self.setup.voters],
            ask_again_at: None,
            until: now + self.setup.timing.ask_ms,
        });
        let ask = Ask {
            pre,
            term,
            term_id,
            history: self.history,
            age: self.age_now(now),
        };
        // It judges the age of its own data as the others do: it may know that the primary went on, though another
        // voter, which just restarted, can't tell.
        if self.too_old(ask.age, now)
            && let Role::Candidate(candidacy) = &mut self.role
        {
            candidacy.yes[self.setup.me] = false;
            self.refused[self.setup.me] = Some(Reason::OldData);
        }
        self.broadcast(out, &VoterMessage::Ask(ask));
        self.count_votes(out, now);
    }

    fn count_votes(&mut self, out: &mut Vec<Output>, now: Millis) {
        let Role::Candidate(candidacy) = &self.role else {
            return;
        };
        let count = candidacy.yes.iter().filter(|&&yes| yes).count();
        if count <= self.setup.voters / 2 {
            return;
        }
        if candidacy.pre {
            self.stand(out, now, false);
            return;
        }
        let (term, term_id) = (candidacy.term, candidacy.term_id);
        self.role = Role::Primary(Leases {
            term,
            round: 0,
            sent: VecDeque::new(),
            confirmed: vec![None; self.setup.voters],
        });
        self.primary = Some(self.setup.me);
        self.refused.fill(None);
        self.history.term = term;
        out.push(Output::Promote { term, term_id });
        let address = self.setup.address.clone();
        self.broadcast(
            out,
            &VoterMessage::NewPrimary {
                term,
                term_id,
                address,
            },
        );
        // It asks for its first lease at once.
        self.next_beat = now + self.setup.timing.beat_ms;
        self.beat(out, now);
    }

    /// Handles a message from the voter at place `from`, and returns what to do.
    pub fn receive(
        &mut self,
        from: usize,
        envelope: &Envelope,
        message: VoterMessage,
        now: Millis,
    ) -> Vec<Output> {
        let mut out = std::mem::take(&mut self.pending);
        if from >= self.setup.voters || from == self.setup.me {
            return out;
        }
        // A new witness learns the stream from the first voter with the same list.
        if self.setup.witness
            && self.setup.stream.is_none()
            && !envelope.stream.is_none()
            && envelope.voters == self.setup.checksum
        {
            self.setup.stream = envelope.stream;
            self.votes.stream = envelope.stream;
            out.push(Output::Store(self.votes));
        }
        if envelope.stream != self.setup.stream || envelope.voters != self.setup.checksum {
            if !matches!(message, VoterMessage::Refused { .. }) {
                let text = "this voter belongs to another stream, or has another list of voters"
                    .to_owned();
                self.send(
                    &mut out,
                    from,
                    VoterMessage::Refused {
                        refusal: Refusal::OtherStream,
                        text,
                    },
                );
            }
            return out;
        }
        if let VoterMessage::Ask(ask) = message {
            self.answer(&mut out, from, envelope.sender, ask, now);
            return out;
        }
        if envelope.term > self.votes.term {
            if envelope.term > self.reach() {
                // No election raises a term this far, so the message is damaged or forged, or its voter took such a
                // term from one. It is ignored like a lost one, so that it neither uses up the terms nor makes the
                // primary step down.
                return out;
            }
            self.learn_term(&mut out, envelope.term);
        }
        match message {
            VoterMessage::Beat(beat) => self.on_beat(&mut out, from, envelope.term, beat, now),
            VoterMessage::Lease { round } => self.on_lease(from, envelope.term, round, now),
            VoterMessage::Voted { pre, term, reason } => {
                if let Role::Candidate(candidacy) = &mut self.role
                    && candidacy.pre == pre
                    && candidacy.term == term
                {
                    self.refused[from] = (reason != Reason::Yes).then_some(reason);
                    match reason {
                        Reason::Yes => {
                            candidacy.yes[from] = true;
                            self.count_votes(&mut out, now);
                        }
                        Reason::LeaseHeld => {
                            candidacy.lease_held[from] = true;
                            candidacy.ask_again_at.get_or_insert(now + ASK_AGAIN_MS);
                        }
                        _ => {}
                    }
                }
            }
            VoterMessage::NewPrimary { term, address, .. } => {
                if term == self.votes.term {
                    self.follow(&mut out, from, address, now);
                }
            }
            VoterMessage::Release { round } => {
                // A `RELEASE` that arrives after the primary went on with newer rounds, and this voter answered one, is
                // over: the primary may hold a lease from this voter again.
                let late = self.answered.is_some_and(|answered| {
                    answered.0 == from && answered.1 == envelope.term && answered.2 > round
                });
                #[cfg(test)]
                let late = late && self.mistake != Some(Mistake::ReleaseWithoutRound);
                // A copy of one that this voter took already changes nothing, and doesn't make it stand again.
                let taken = self.primary_seen_at == 0 && self.no_vote_until <= now;
                if envelope.term == self.votes.term && self.primary == Some(from) && !late && !taken
                {
                    self.no_vote_until = now;
                    self.primary_seen_at = 0;
                    let trying = match &self.role {
                        Role::Follower => true,
                        Role::Candidate(candidacy) => candidacy.pre,
                        Role::Primary(_) => false,
                    };
                    if now < self.asked_until && trying {
                        self.election_at = None;
                        self.stand(&mut out, now, true);
                    }
                }
            }
            VoterMessage::Ask(_) | VoterMessage::Refused { .. } => {}
        }
        out
    }

    /// The highest term that this voter takes from a message: at most [`REACH`] above the term of its own data, never
    /// from what a sender says about its data. A server begins a term up to [`MAX_TERM_STEP`] above its data, and
    /// stands only for such a term, so every server with current data can begin each term that it takes, also after
    /// [`REACH`] elections that nobody won, and only its own data moves the bound. A witness, which has no data,
    /// measures from its own term instead: what it takes, it can't pass on beyond the bound of a server with data, which
    /// ignores the rest. The term after its own always counts, and none above [`MAX_TERM`]. A voter that was away takes
    /// the others' term from their first message, as in Raft, so that the primary steps down once at most.
    const fn reach(&self) -> u64 {
        let base = if self.setup.witness {
            self.votes.term
        } else {
            self.history.term
        };
        let mut reach = base.saturating_add(REACH);
        let next = self.votes.term.saturating_add(1);
        if next > reach {
            reach = next;
        }
        if reach > MAX_TERM { MAX_TERM } else { reach }
    }

    /// Whether a term is too far above this server's data for it to begin, so that it doesn't stand in it.
    const fn beyond_its_data(&self, term: u64) -> bool {
        term > self.history.term.saturating_add(MAX_TERM_STEP)
    }

    /// Stores a newer term, and stops being the primary or a candidate of an older one.
    fn learn_term(&mut self, out: &mut Vec<Output>, term: u64) {
        self.votes.term = term;
        self.votes.term_id = TermId::NONE;
        self.votes.voted_for = None;
        out.push(Output::Store(self.votes));
        if matches!(self.role, Role::Primary(_)) {
            out.push(Output::StepDown { term });
        }
        if !matches!(self.role, Role::Follower) {
            self.role = Role::Follower;
        }
        self.primary = None;
    }

    fn on_beat(&mut self, out: &mut Vec<Output>, from: usize, term: u64, beat: Beat, now: Millis) {
        self.reports[from] = Some(Report {
            history: beat.history,
            may_stand: beat.may_stand && !beat.primary,
            at: now,
        });
        if !beat.primary {
            return;
        }
        if term < self.votes.term {
            let text = format!(
                "term {term} is over; this voter knows term {}",
                self.votes.term
            );
            self.send(
                out,
                from,
                VoterMessage::Refused {
                    refusal: Refusal::NotPrimary,
                    text,
                },
            );
            return;
        }
        if matches!(self.role, Role::Primary(_)) {
            // Two primaries in one term can't be: one of them didn't win it.
            return;
        }
        let timing = self.setup.timing;
        self.no_vote_until = self
            .no_vote_until
            .max(now + timing.lease_ms + timing.extra_ms);
        if self.primary != Some(from) {
            out.push(Output::Follow {
                voter: from,
                term,
                address: String::new(),
            });
        }
        self.primary = Some(from);
        self.primary_seen_at = now;
        self.heard_primary_at = Some(now);
        self.refused.fill(None);
        self.election_at = None;
        self.role = Role::Follower;
        self.answered = Some(match self.answered {
            Some((voter, answered_term, round)) if voter == from && answered_term == term => {
                (from, term, round.max(beat.round))
            }
            _ => (from, term, beat.round),
        });
        self.send(out, from, VoterMessage::Lease { round: beat.round });
    }

    fn on_lease(&mut self, from: usize, term: u64, round: u64, now: Millis) {
        let Role::Primary(leases) = &mut self.role else {
            return;
        };
        if term != leases.term {
            return;
        }
        let Some(&(_, sent)) = leases.sent.iter().find(|&&(sent, _)| sent == round) else {
            return;
        };
        #[cfg(test)]
        let sent = if self.mistake == Some(Mistake::LeaseFromAnswer) {
            now
        } else {
            sent
        };
        #[cfg(not(test))]
        let _ = now;
        let confirmed = &mut leases.confirmed[from];
        *confirmed = Some(confirmed.map_or(sent, |earlier| earlier.max(sent)));
    }

    fn follow(&mut self, out: &mut Vec<Output>, from: usize, address: String, now: Millis) {
        if matches!(self.role, Role::Candidate(_)) {
            self.role = Role::Follower;
        }
        self.primary = Some(from);
        self.primary_seen_at = now;
        self.election_at = None;
        out.push(Output::Follow {
            voter: from,
            term: self.votes.term,
            address,
        });
    }

    /// Answers a candidate. A no stores nothing, not even the newer term, so that a server that can't win doesn't
    /// disturb the others.
    fn answer(
        &mut self,
        out: &mut Vec<Output>,
        from: usize,
        sender: ServerId,
        ask: Ask,
        now: Millis,
    ) {
        if ask.term > self.reach() {
            // No election raises a term this far: it neither votes in it nor learns it, as for any other message.
            return;
        }
        if !ask.pre {
            self.note_next_term_by(ask.term, from);
        }
        let reason = self.judge(from, sender, &ask, now);
        if reason == Reason::Yes && !ask.pre {
            let changed = self.votes.voted_for != Some(sender) || self.votes.term != ask.term;
            if self.votes.term < ask.term && matches!(self.role, Role::Primary(_)) {
                out.push(Output::StepDown { term: ask.term });
            }
            self.votes.term = ask.term;
            self.votes.term_id = ask.term_id;
            self.votes.voted_for = Some(sender);
            if changed {
                out.push(Output::Store(self.votes));
            }
            self.role = Role::Follower;
            self.primary = None;
            self.primary_seen_at = now;
            self.election_at = None;
        }
        let answer = Some((ask.term, ask.pre, reason));
        if std::mem::replace(&mut self.last_answers[from], answer) != answer {
            out.push(Output::Decided {
                candidate: from,
                pre: ask.pre,
                term: ask.term,
                reason,
            });
        }
        self.send(
            out,
            from,
            VoterMessage::Voted {
                pre: ask.pre,
                term: ask.term,
                reason,
            },
        );
    }

    /// Asks the voters that refused this candidate because they owed a primary its lease once more, with the same term:
    /// their wait may have ended since. Otherwise the candidate would wait for the end of its candidacy, 2 seconds,
    /// though the lease often ends a few milliseconds after the voter refused, and lose the time when another candidate,
    /// such as a replica with less data that it would refuse, stood meanwhile.
    fn ask_again(&mut self, out: &mut Vec<Output>, now: Millis) {
        let age = self.age_now(now);
        let Role::Candidate(candidacy) = &mut self.role else {
            return;
        };
        if candidacy.ask_again_at.is_none_or(|at| now < at) {
            return;
        }
        candidacy.ask_again_at = None;
        let voters = std::mem::replace(&mut candidacy.lease_held, vec![false; self.setup.voters]);
        let ask = Ask {
            pre: candidacy.pre,
            term: candidacy.term,
            term_id: candidacy.term_id,
            history: self.history,
            age,
        };
        for (to, _) in voters.iter().enumerate().filter(|&(_, &held)| held) {
            self.send(out, to, VoterMessage::Ask(ask));
        }
    }

    fn judge(&self, from: usize, sender: ServerId, ask: &Ask, now: Millis) -> Reason {
        if ask.term < self.votes.term {
            return Reason::OldTerm;
        }
        if ask.term == self.votes.term {
            match self.votes.voted_for {
                Some(voted) if voted == sender && !ask.pre => return Reason::Yes,
                Some(_) => return Reason::VotedElsewhere,
                None => {}
            }
        }
        #[cfg(test)]
        let until = if self.mistake == Some(Mistake::NoExtraWait) {
            self.no_vote_until
                .saturating_sub(self.setup.timing.extra_ms)
        } else {
            self.no_vote_until
        };
        #[cfg(not(test))]
        let until = self.no_vote_until;
        if now < until {
            return Reason::LeaseHeld;
        }
        if !self.setup.witness && ask.history < self.history {
            return Reason::ShorterHistory;
        }
        let prefer_ms = self.setup.timing.prefer_ms;
        let better = self.reports.iter().enumerate().any(|(voter, report)| {
            voter != from
                && voter != self.setup.me
                && report.is_some_and(|report| {
                    report.may_stand && report.at + prefer_ms > now && report.history > ask.history
                })
        });
        if better {
            return Reason::BetterReplica;
        }
        if self.too_old(ask.age, now) {
            return Reason::OldData;
        }
        Reason::Yes
    }

    fn envelope(&self) -> Envelope {
        Envelope {
            stream: self.setup.stream,
            voters: self.setup.checksum,
            term: self.votes.term,
            sender: self.setup.server,
        }
    }

    fn send(&self, out: &mut Vec<Output>, to: usize, message: VoterMessage) {
        out.push(Output::Send {
            to,
            envelope: self.envelope(),
            message,
        });
    }

    fn broadcast(&self, out: &mut Vec<Output>, message: &VoterMessage) {
        for to in (0..self.setup.voters).filter(|&to| to != self.setup.me) {
            self.send(out, to, message.clone());
        }
    }

    /// A wait before it asks for votes: random, up to half of `jitter_ms`, after a whole `jitter_ms` for each replica
    /// that should go first. That is one that may stand and told this one, within `prefer_ms`, of a longer history, or
    /// of the same one from an earlier place. Replicas with the same history then don't stand at the same moment, which
    /// could split the votes so that nobody wins until the next try.
    fn jitter(&mut self, now: Millis) -> Millis {
        let span = self.setup.timing.jitter_ms.max(2);
        let prefer_ms = self.setup.timing.prefer_ms;
        let ahead = self
            .reports
            .iter()
            .enumerate()
            .filter(|&(voter, report)| {
                voter != self.setup.me
                    && report.is_some_and(|report| {
                        report.may_stand
                            && report.at + prefer_ms > now
                            && (report.history > self.history
                                || (report.history == self.history && voter < self.setup.me))
                    })
            })
            .count();
        ahead as Millis * span + self.next_random() % (span / 2)
    }

    fn random_term_id(&mut self) -> TermId {
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&self.next_random().to_le_bytes());
        bytes[8..].copy_from_slice(&self.next_random().to_le_bytes());
        bytes[0] |= 1;
        TermId::from_bytes(bytes)
    }

    /// xorshift64*: enough to spread waits, and to tell terms apart.
    const fn next_random(&mut self) -> u64 {
        self.random ^= self.random >> 12;
        self.random ^= self.random << 25;
        self.random ^= self.random >> 27;
        self.random.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

#[cfg(test)]
mod tests;
