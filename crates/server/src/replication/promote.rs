//! Promoting a replica ([RFC 0021, part 4](../../../../docs/rfcs/0021-replication.md#part-4-promoting-a-replica-n-44)),
//! and the command `REPLICA`, which shows where replication stands and starts a promotion.
//!
//! A planned promotion is a conversation between the replica's task that follows its primary and the primary's task
//! that serves this replica. The command only hands the request to the task that follows, through a channel, and waits
//! for its answer. So a promotion never competes with the changes that arrive: the same task decides when the last of
//! them is stored.

use std::{
    fmt::Write as _,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, bail, ensure};
use nova_engine::UtcTime;
use nova_protocol::resp::Reply;
use nova_replication::{
    Position, Refusal as WireRefusal, Role, StreamId, Taker, Term, TermId, Terms,
};
use tokio::sync::oneshot;
use tracing::{info, warn};

use super::{CopyingFrom, Hub, Report, RunningHandover, fit::Fit};
use crate::{
    admin::{self, Audit},
    commands::Refusal,
};

/// How long a replica waits for the last changes of its primary before it gives up a planned promotion.
pub const TAKE_OVER_TIME: Duration = Duration::from_secs(30);
/// How long a primary takes at most before a handover to calculate values again that deletions removed.
const DELETED_VALUES_TIME: Duration = Duration::from_secs(2);

/// The commands of replication that clients can send.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReplicaCommand {
    /// `REPLICA`: the role, the positions, and each replica with its distance.
    Show,
    /// `REPLICA PROMOTE [FORCE]`: become the primary. Without `FORCE`, only while the primary answers, so that nothing
    /// is lost.
    Promote { force: bool },
    /// `REPLICA PROMOTE ALONE`: become the primary without the voters of automatic failover, and turn failover off on
    /// this server for good. For when a majority of the voters is lost.
    PromoteAlone,
    /// `REPLICA OF <address>`: follow another primary of the same stream.
    Of(String),
}

const FORMS: &str = "REPLICA, REPLICA PROMOTE [FORCE | ALONE], or REPLICA OF <address>";

/// Parses `REPLICA [PROMOTE [FORCE | ALONE] | OF <address>]`, if the words are that command. The name has to be the whole first word, so
/// that `REPLICATE` is another command.
pub fn parse_replica(words: &[&str]) -> Option<Result<ReplicaCommand, Refusal>> {
    let (name, arguments) = words.split_first()?;
    if !name.eq_ignore_ascii_case("REPLICA") {
        return None;
    }
    let is = |word: &str, expected: &str| word.eq_ignore_ascii_case(expected);
    Some(match arguments {
        [] => Ok(ReplicaCommand::Show),
        [promote] if is(promote, "PROMOTE") => Ok(ReplicaCommand::Promote { force: false }),
        [promote, force] if is(promote, "PROMOTE") && is(force, "FORCE") => {
            Ok(ReplicaCommand::Promote { force: true })
        }
        [promote, alone] if is(promote, "PROMOTE") && is(alone, "ALONE") => {
            Ok(ReplicaCommand::PromoteAlone)
        }
        [of, address] if is(of, "OF") => Ok(ReplicaCommand::Of((*address).to_owned())),
        _ => Err(Refusal::new(
            "INVALID_ARGUMENT",
            format!("unknown form of REPLICA, expected {FORMS}"),
        )),
    })
}

/// A request to promote this replica, which the task that follows the primary carries out.
pub struct Promotion {
    pub force: bool,
    /// The term that the voters of automatic failover chose, with its ID, when they elected this replica. Such a
    /// promotion is forced: the old primary is gone, as far as a majority knows.
    pub elected: Option<(u64, TermId)>,
    /// A person promotes this replica with its old data, which a copy from the primary that is being received doesn't
    /// replace: see [`OldData`].
    pub old_data: bool,
    answer: Answer,
}

/// Held while a person promotes a replica: a copy from the primary that completes meanwhile isn't put in place, so that
/// the replica goes on with the data that it has. Once it is the primary, the copy is dropped; otherwise it goes on.
pub struct OldData(Arc<Hub>);

impl Drop for OldData {
    fn drop(&mut self) {
        *self.0.lock_gate() = false;
        self.0.copy_gate_opened.notify_all();
    }
}

/// Where the answer to a promotion goes. If the task that has it ends without answering, the client hears why.
pub struct Answer(Option<oneshot::Sender<Result<String, Refusal>>>);

impl Answer {
    pub fn send(mut self, result: Result<String, Refusal>) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(result);
        }
    }
}

impl Drop for Answer {
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(Err(Refusal::new(
                "PROMOTE_FAILED",
                "the connection to the primary ended during the handover, so the primary may refuse writes until an \
                 operator decides. REPLICA shows the role of this server; REPLICA PROMOTE FORCE makes it the primary",
            )));
        }
    }
}

impl Promotion {
    /// Takes the answer, so that the caller can send it once the promotion is over.
    pub fn into_answer(self) -> Answer {
        self.answer
    }
}

impl Hub {
    /// Says where to record that the voters made this server the primary.
    pub fn record_in(&self, audit: &Arc<Audit>) {
        let _ = self.audit.set(Arc::clone(audit));
    }

    /// Carries out `REPLICA` or `REPLICA PROMOTE`.
    ///
    /// # Errors
    ///
    /// Says why a promotion was refused or failed.
    pub async fn execute(self: &Arc<Self>, command: ReplicaCommand) -> Result<Reply, Refusal> {
        match command {
            ReplicaCommand::Show => Ok(Reply::Bulk(show(&self.report()))),
            ReplicaCommand::Promote { force } => {
                let warning = self.promotion_warning();
                let (message, lacking) = self.promote(force, None).await?;
                info!(message, "promoted");
                Ok(promoted(lacking, warning))
            }
            ReplicaCommand::PromoteAlone => {
                let warning = self.promotion_warning();
                let (message, lacking) = self.promote_alone().await?;
                warn!(message, "promoted without the voters");
                Ok(promoted(lacking, warning))
            }
            ReplicaCommand::Of(address) => {
                let (message, set_aside) = self.follow_other(&address).await?;
                info!(message, "REPLICA OF");
                Ok(with_warning(set_aside))
            }
        }
    }

    /// Becomes the primary without the voters, and turns failover off on this server for good. A primary that can't
    /// reach a majority only turns failover off, so that it accepts writes again.
    async fn promote_alone(self: &Arc<Self>) -> Result<(String, Option<String>), Refusal> {
        let mut held = None;
        match self.role() {
            Role::Primary => {
                return if self.turn_failover_off().await? {
                    Ok((
                        "failover is off on this server, so it accepts writes without the voters"
                            .to_owned(),
                        None,
                    ))
                } else {
                    Err(Refusal::new(
                        "NOT_REPLICA",
                        "this server is the primary already, and failover is off",
                    ))
                };
            }
            // Before failover is turned off, so that a copy that completes meanwhile doesn't leave it off for nothing.
            Role::Replica => held = Some(self.hold_old_data()?),
            Role::HandingOver | Role::Replaced => {}
            Role::Off => {
                return Err(Refusal::new(
                    "NOT_REPLICA",
                    "this server is the primary already",
                ));
            }
            Role::Installing => return Err(copy_incomplete()),
            Role::Witness => {
                return Err(Refusal::new(
                    "NOT_REPLICA",
                    "this server is a witness, which has no data",
                ));
            }
        }
        if self.turn_failover_off().await? {
            warn!(
                "REPLICA PROMOTE ALONE turned failover off on this server, which becomes the primary without votes"
            );
        }
        // Failover is off now, so this is a forced promotion of RFC 0021.
        self.promote(true, held).await
    }

    /// Tries on a thread for blocking work whether this server can store what taking over needs, and fails once the
    /// trial has run for as long as a healthy disk never takes.
    async fn try_storage_in_time(self: &Arc<Self>) -> Result<(), String> {
        let hub = Arc::clone(self);
        let limit = Duration::from_millis(super::failover::TRIAL_SLOW_MS);
        let trial = tokio::task::spawn_blocking(move || hub.try_storage());
        match tokio::time::timeout(limit, trial).await {
            Ok(ended) => ended
                .map_err(anyhow::Error::from)
                .and_then(|tried| tried)
                .map_err(|error| format!("{error:#}")),
            Err(_) => Err(format!(
                "the trial hasn't ended after {} ms, as on a disk that hangs",
                limit.as_millis()
            )),
        }
    }

    /// Promotes this server for a person, and returns what the log says and what the answer adds to `OK`: for a replica
    /// that goes on with its old data, what it lacks. A forced promotion of a replica holds its old data until it is
    /// over, also while a copy is being received.
    async fn promote(
        self: &Arc<Self>,
        force: bool,
        held: Option<OldData>,
    ) -> Result<(String, Option<String>), Refusal> {
        let through_voters = self.failover_promotes();
        match self.role() {
            Role::HandingOver | Role::Replaced if through_voters => {
                return Err(Refusal::new(
                    "FAILOVER_ON",
                    "with failover on, the voters choose the primary, and only a replica can ask them. If no server \
                     accepts writes, a replica takes over by itself",
                ));
            }
            Role::Replica => {}
            Role::HandingOver | Role::Replaced if force => {
                return self.promote_now(None).await.map(|message| (message, None));
            }
            role @ (Role::HandingOver | Role::Replaced) => {
                return Err(Refusal::new(
                    "NOT_REPLICA",
                    format!(
                        "this server is {}. If no other server accepts writes, REPLICA PROMOTE FORCE makes it the \
                         primary again",
                        role.name()
                    ),
                ));
            }
            Role::Primary | Role::Off => {
                return Err(Refusal::new(
                    "NOT_REPLICA",
                    "this server is the primary already",
                ));
            }
            Role::Installing => return Err(copy_incomplete()),
            Role::Witness => {
                return Err(Refusal::new(
                    "NOT_REPLICA",
                    "this server is a witness, which has no data",
                ));
            }
        }
        let held = match held {
            Some(held) => Some(held),
            None if force => Some(self.hold_old_data()?),
            None if self.lacks_data() => return Err(self.copy_incomplete_without_force()),
            // It goes on with its own data, which lacks only the segment that it can't read, and what the primary
            // confirmed since this replica asked for the copy.
            None if self.asks_for_lost() => Some(self.hold_old_data()?),
            None => None,
        };
        let old_data = held.is_some();
        if through_voters && !force {
            // The primary would hand over, and then nobody would take over.
            let reason = match self.fit() {
                Fit::Fits => None,
                Fit::Unknown => Some(
                    "this replica hasn't heard from its primary since it started, so it can't compare its clock and \
                     default limit with the primary's"
                        .to_owned(),
                ),
                Fit::Unfit(reasons) => Some(reasons),
            };
            if let Some(reason) = reason {
                return Err(Refusal::new(
                    "PROMOTE_FAILED",
                    format!(
                        "the voters wouldn't elect this replica: {reason}. REPLICA PROMOTE FORCE makes it stand all \
                         the same, once the primary's lease is over"
                    ),
                ));
            }
        }
        if !force {
            // The primary would hand over, and this replica couldn't take over: the primary stays the primary.
            let tried = self.try_storage_in_time().await;
            if let Some(voting) = self.voting.as_ref() {
                voting.note_trial(tried.as_ref().err().cloned());
            }
            if let Err(error) = tried {
                return Err(Refusal::new(
                    "PROMOTE_FAILED",
                    format!(
                        "this replica can't store what taking over needs, so the primary stays the primary: {error}"
                    ),
                ));
            }
        }
        if through_voters && force {
            // The primary is gone, or the person decided not to wait for it: the voters still choose.
            let (term, id) = self.stand(true).await?;
            let lacking = self.lacking();
            let elected = self.elect_with(term, id, old_data).await;
            if elected.is_err() {
                // The voters needn't wait for a lease that this server can't use.
                self.release_lease();
            }
            return elected.map(|message| (message, lacking));
        }
        let lacking = if old_data { self.lacking() } else { None };
        let promoted = self.hand_to_follower(force, old_data).await;
        drop(held);
        promoted.map(|message| (message, lacking))
    }

    /// Hands a promotion to the task that follows the primary, which carries it out between two of its messages, and
    /// waits for the answer. Without that task, a forced promotion happens at once.
    async fn hand_to_follower(
        self: &Arc<Self>,
        force: bool,
        old_data: bool,
    ) -> Result<String, Refusal> {
        let (sender, receiver) = oneshot::channel();
        let promotion = Promotion {
            force,
            elected: None,
            old_data,
            answer: Answer(Some(sender)),
        };
        if let Err(error) = self.promotions.try_send(promotion) {
            return match error {
                tokio::sync::mpsc::error::TrySendError::Full(_) => Err(Refusal::new(
                    "PROMOTE_FAILED",
                    "a promotion is under way already",
                )),
                // Nothing follows the primary.
                tokio::sync::mpsc::error::TrySendError::Closed(promotion) if force => {
                    // The answer comes from here.
                    promotion.into_answer().0 = None;
                    self.promote_now(None).await
                }
                tokio::sync::mpsc::error::TrySendError::Closed(_) => Err(self.unreachable()),
            };
        }
        receiver
            .await
            .unwrap_or_else(|_| Err(Refusal::new("PROMOTE_FAILED", "the server is stopping")))
    }

    /// Holds the old data of this replica for a person's forced promotion: a copy from the primary that completes
    /// meanwhile isn't put in place.
    ///
    /// # Errors
    ///
    /// `COPY_INCOMPLETE` if it has no data of the stream yet, or a copy is complete and goes in place now, and
    /// `PROMOTE_FAILED` if another promotion holds it.
    pub(super) fn hold_old_data(self: &Arc<Self>) -> Result<OldData, Refusal> {
        if self.lock_state().stream.is_none() {
            return Err(copy_incomplete());
        }
        let mut closed = self.lock_gate();
        if self.has_copy() || self.directory().join(super::copy::INCOMING_NAME).exists() {
            return Err(Refusal::new(
                "COPY_INCOMPLETE",
                "the copy from the primary is complete and goes in place of this replica's data now, so it can't be \
                 promoted with its old data. It can be once the copy is in place",
            ));
        }
        if *closed {
            return Err(Refusal::new(
                "PROMOTE_FAILED",
                "a promotion is under way already",
            ));
        }
        *closed = true;
        Ok(OldData(Arc::clone(self)))
    }

    /// Says what this replica lacks if it goes on with its old data, while it gets a copy from its primary or set its
    /// own changes aside for one. `None` if it does neither.
    fn lacking(&self) -> Option<String> {
        let copying_from = self.lock_copying_from().clone();
        if copying_from.is_none() && !self.wants_copy.load(std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        let (own_terms, address) = {
            let state = self.lock_state();
            (state.terms.clone(), state.address.clone())
        };
        let own = Position::new(self.engine.durable_position().ok()?.unwrap_or(0));
        let mut text = format!(
            "this server goes on with its own data, up to position {own} of term {}.",
            own_terms.last().number
        );
        let Some(CopyingFrom {
            address,
            terms,
            copy,
        }) = copying_from
        else {
            write!(
                text,
                " It lacks what {address} confirmed after this server's last change, or after their histories split, \
                 and can't say how much, since no copy from it has begun since this server started"
            )
            .ok()?;
            return Some(text);
        };
        // Where this server's history leaves the other's: at its own last change if the other has that, as for a
        // replica that is only behind.
        let last = own_terms.last();
        let end = copy.map_or(Position::new(u64::MAX), |(to, _)| to);
        let from = if terms.contains(last.number, last.id, own, end) {
            own
        } else {
            own_terms.shared_with(&terms).min(own)
        };
        write!(
            text,
            " It lacks what {address} confirmed after position {from}, in term {}",
            terms.last().number
        )
        .ok()?;
        if let Some((to, began)) = copy.filter(|(to, _)| *to > from) {
            write!(
                text,
                ", up to at least position {to}, {}, at {}",
                super::aside::counted(to.get() - from.get(), "change"),
                UtcTime::from_millis(began)
            )
            .ok()?;
        }
        write!(
            text,
            ". {address} keeps those changes, and sets them aside when it follows this server"
        )
        .ok()?;
        Some(text)
    }

    /// Becomes the primary because the voters of automatic failover elected this replica in `term`, with this ID.
    ///
    /// # Errors
    ///
    /// Says why it can't.
    pub(super) async fn elect(self: &Arc<Self>, term: u64, id: TermId) -> Result<String, Refusal> {
        self.elect_with(term, id, false).await
    }

    /// [`Hub::elect`], also for a person who promotes this replica with its `old_data`.
    async fn elect_with(
        self: &Arc<Self>,
        term: u64,
        id: TermId,
        old_data: bool,
    ) -> Result<String, Refusal> {
        if self.role() == Role::HandingOver {
            // Nothing follows a primary then. It takes over only in the term right after its history's, in which it
            // lacks nothing that another primary confirmed.
            let next = self.lock_state().terms.last().number + 1;
            if term != next {
                return Err(Refusal::new(
                    "PROMOTE_FAILED",
                    format!(
                        "this server handed over, so it takes over only in term {next}, not in term {term}: it could \
                         lack writes that another primary confirmed"
                    ),
                ));
            }
            return self.promote_now(Some((term, id))).await;
        }
        if self.role() != Role::Replica {
            return Err(Refusal::new(
                "NOT_REPLICA",
                format!(
                    "this server is {}, so it can't take over",
                    self.role().name()
                ),
            ));
        }
        let (sender, receiver) = oneshot::channel();
        let promotion = Promotion {
            force: true,
            elected: Some((term, id)),
            old_data,
            answer: Answer(Some(sender)),
        };
        match self.promotions.try_send(promotion) {
            Ok(()) => receiver
                .await
                .unwrap_or_else(|_| Err(Refusal::new("PROMOTE_FAILED", "the server is stopping"))),
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => Err(Refusal::new(
                "PROMOTE_FAILED",
                "a promotion is under way already",
            )),
            // Nothing follows the primary.
            Err(tokio::sync::mpsc::error::TrySendError::Closed(promotion)) => {
                promotion.into_answer().0 = None;
                self.promote_now(Some((term, id))).await
            }
        }
    }

    /// Becomes the primary at once, for a forced promotion or an election.
    async fn promote_now(
        self: &Arc<Self>,
        elected: Option<(u64, TermId)>,
    ) -> Result<String, Refusal> {
        let hub = Arc::clone(self);
        let promoted = tokio::task::spawn_blocking(move || hub.become_primary(elected)).await;
        let promoted = promoted
            .map_err(|error| anyhow::anyhow!(error))
            .and_then(|result| result);
        promoted
            .map(|term| promoted_message(&term))
            .map_err(|error| {
                warn!(error = format!("{error:#}"), "can't become the primary");
                // If the voters elected it, they needn't wait for a lease that it can't use.
                self.release_lease();
                Refusal::new("PROMOTE_FAILED", format!("{error:#}"))
            })
    }

    /// Says why a planned promotion can't happen without the primary, and how much this replica has.
    pub fn unreachable(&self) -> Refusal {
        let address = self.primary_address();
        let own = Position::new(self.engine.replication_position().unwrap_or(0));
        let reached = self.lock_following().lag.reached_at(own);
        let text = match reached {
            Some((reached, last)) => format!(
                "{address} doesn't answer. This replica has everything up to {}, {} seconds before the last contact. \
                 Make sure that the old server is off, then use REPLICA PROMOTE FORCE",
                UtcTime::from_millis(reached),
                last.saturating_sub(reached) / 1000,
            ),
            None => format!(
                "{address} doesn't answer, and this replica can't say what it lacks, because it hasn't heard from it \
                 since it started or is far behind. Make sure that the old server is off, then use REPLICA PROMOTE \
                 FORCE"
            ),
        };
        Refusal::new("PRIMARY_UNREACHABLE", text)
    }

    /// Holds a promotion before it stores the new term for as long as a test says, as a slow disk would.
    #[cfg(test)]
    fn hold_before_the_term_is_stored(&self) {
        let ms = self
            .test
            .promotion_save_delay_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }

    /// Makes this server the primary of a new term that begins at its last change, and accepts writes. The term is
    /// the next one, or the one that the voters `elected` it in. Synchronizes the log and writes files, so it runs on a
    /// thread for blocking work.
    ///
    /// # Errors
    ///
    /// Fails when the state of replication or the log can't be stored.
    pub fn become_primary(&self, elected: Option<(u64, TermId)>) -> anyhow::Result<Term> {
        #[cfg(test)]
        if self
            .promotion_fails
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            anyhow::bail!("a test makes the promotion fail");
        }
        // A copy isn't renamed meanwhile, and a replica whose copy was renamed puts it in place instead.
        let gate = self.lock_gate();
        let mut state = self.lock_state();
        let was = state.role;
        ensure!(
            was != Role::Replica
                || !self.has_copy() && !self.directory().join(super::copy::INCOMING_NAME).exists(),
            "the copy from the primary is complete and goes in place of this replica's data now"
        );
        #[cfg(test)]
        self.crash_at(1)?;
        let at = Position::new(self.engine.durable_position()?.unwrap_or(0));
        let mut promoted = state.clone();
        let term = if let Some((number, id)) = elected {
            #[cfg(test)]
            self.refuse_as_an_older_build(&promoted.terms, number)?;
            promoted
                .terms
                .begin_numbered(number, id, at)
                .map_err(|error| anyhow::anyhow!(error))?
        } else {
            let id = TermId::random().context("the system has no random numbers")?;
            promoted
                .terms
                .begin(id, at)
                .map_err(|error| anyhow::anyhow!(error))?
        };
        promoted.role = Role::Primary;
        promoted.handing_over_to = None;
        if state.role != Role::Replica {
            promoted.address = String::new();
        }
        #[cfg(test)]
        self.hold_before_the_term_is_stored();
        // From here on, it has been promoted: the file says so before anything is written in the new term.
        self.store_state(&promoted, &state)?;
        *state = promoted;
        self.note_handover(None);
        drop(state);
        drop(gate);
        if let (Some((number, _)), Some(audit)) = (elected, self.audit.get()) {
            let command = admin::Text::new(format_args!("PROMOTED BY VOTERS term={number}"));
            audit.record(admin::Client::default(), command, "OK");
        }
        {
            // It goes on with its old data: a copy is dropped, and changes that it set aside are in that data, also
            // when it was replaced or handed over. A crash leaves what the next start finishes.
            let mark = self
                .copy_mark
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let forgotten = super::rejoin::forget_copy(self.directory(), &mut |step| {
                #[cfg(test)]
                self.crash_at(step + 2)?;
                #[cfg(not(test))]
                let _ = step;
                Ok(())
            });
            #[cfg(test)]
            if let Err(error) = &forgotten
                && error.to_string().contains(CRASH)
            {
                anyhow::bail!(CRASH);
            }
            if let Err(error) = forgotten {
                warn!(
                    error = format!("{error:#}"),
                    "can't delete what a copy from the old primary left. The next start does"
                );
            }
            drop(mark);
            self.wants_copy
                .store(false, std::sync::atomic::Ordering::Relaxed);
            self.end_lost_copy();
            *self.lock_copying_from() = None;
            // A change that it refused belongs to the old primary.
            match super::diverged::Diverged::remove(self.directory()) {
                Ok(()) => self.note_following(|following| following.diverged = None),
                Err(error) => warn!(
                    error = format!("{error:#}"),
                    "can't delete the count of set-asides for a primary that refused this server. The next one does"
                ),
            }
            match super::refused::Refused::remove(self.directory()) {
                Ok(()) => self.note_following(|following| following.refused = None),
                Err(error) => warn!(
                    error = format!("{error:#}"),
                    "can't delete the note of a change that this server refused. It tries again"
                ),
            }
        }
        let start = self.engine.start_term(term.number, term.id.to_bytes())?;
        ensure!(
            start == at.get(),
            "the new term began at {start}, but the last change was {at}"
        );
        self.engine.set_following(false);
        self.engine.open_writes();
        self.set_read_only(false);
        info!(term = term.number, position = %at, "this server is the primary now");
        Ok(term)
    }

    /// Stops accepting writes because a replica takes over, and returns the last change, which is durable. Returns
    /// `None` if this server isn't the primary.
    ///
    /// # Errors
    ///
    /// Fails when the state of replication or the log can't be stored.
    pub fn begin_handover(&self) -> anyhow::Result<Option<Position>> {
        self.begin_handover_to(None)
    }

    /// [`Hub::begin_handover`], to the replica `to` that asked to take over. It is stored with the role, so that a
    /// restarted server knows that this replica didn't take over once it follows again in the same term.
    ///
    /// # Errors
    ///
    /// Fails when the state of replication or the log can't be stored.
    pub fn begin_handover_to(&self, to: Option<Taker>) -> anyhow::Result<Option<Position>> {
        let is_primary = self.lock_state().role == Role::Primary;
        // Writes go on meanwhile.
        if to.is_some() && is_primary && !self.engine.finish_deleted_values(DELETED_VALUES_TIME) {
            warn!(
                "values of rollups that a deletion removed aren't calculated again yet; the replica that takes over \
                 calculates them if it still has their points"
            );
        }
        let mut state = self.lock_state();
        if state.role != Role::Primary {
            return Ok(None);
        }
        #[cfg(test)]
        if self
            .test
            .handover_crashes_at
            .load(std::sync::atomic::Ordering::Relaxed)
            == 1
        {
            bail!(CRASH);
        }
        self.set_read_only(true);
        let connected = to.is_some();
        let mut handing_over = state.clone();
        handing_over.role = Role::HandingOver;
        handing_over.handing_over_to = to;
        #[cfg(test)]
        std::thread::sleep(std::time::Duration::from_millis(
            self.test
                .save_delay_ms
                .load(std::sync::atomic::Ordering::Relaxed),
        ));
        self.store_state(&handing_over, &state)?;
        *state = handing_over;
        self.note_handover(Some(RunningHandover {
            began: Instant::now(),
            connected,
        }));
        drop(state);
        // Rollups aren't calculated meanwhile, since they would write. The replica calculates what is missing.
        self.engine.set_following(true);
        let last = self.engine.close_writes()?;
        info!(position = last, "handing over to a replica");
        Ok(Some(Position::new(last)))
    }

    /// Accepts writes again after a replica gave up taking over.
    ///
    /// # Errors
    ///
    /// Fails when the state of replication or the log can't be stored.
    pub fn end_handover(&self) -> anyhow::Result<()> {
        let mut state = self.lock_state();
        if state.role != Role::HandingOver {
            return Ok(());
        }
        let mut primary = state.clone();
        primary.role = Role::Primary;
        primary.handing_over_to = None;
        self.store_state(&primary, &state)?;
        *state = primary;
        self.note_handover(None);
        drop(state);
        self.engine.set_following(false);
        self.engine.open_writes();
        self.set_read_only(false);
        warn!("the replica gave up taking over, so this server accepts writes again");
        Ok(())
    }

    /// Notes that the replica `name` took over with a new term after `last`, and refuses writes from now on, also after
    /// a restart.
    ///
    /// # Errors
    ///
    /// Fails when the state of replication or the log can't be stored.
    pub fn become_replaced(&self, terms: Terms, last: Position, name: &str) -> anyhow::Result<()> {
        let mut state = self.lock_state();
        if state.role == Role::Replaced && self.failover_promotes() {
            // The voters named the new primary first.
            return Ok(());
        }
        ensure!(
            state.role == Role::HandingOver,
            "a replica said that it took over, but this server isn't handing over"
        );
        let (own, new) = (state.terms.as_slice(), terms.as_slice());
        let Some((term, earlier)) = new.split_last() else {
            bail!("the replica sent no terms");
        };
        let own_number = own.last().map_or(0, |t| t.number);
        // The voters' term may be more than one above, since elections that nobody won count too.
        let follows = if self.failover_promotes() {
            term.number > own_number
        } else {
            term.number == own_number + 1
        };
        ensure!(
            earlier == own && term.start == last && follows,
            "the replica took over with terms that don't follow those of this server"
        );
        let mut replaced = state.clone();
        replaced.role = Role::Replaced;
        replaced.terms = terms;
        replaced.handing_over_to = None;
        name.clone_into(&mut replaced.address);
        self.store_state(&replaced, &state)?;
        *state = replaced;
        self.note_handover(None);
        info!(
            replica = name,
            "a replica took over, so this server refuses writes"
        );
        Ok(())
    }
}

impl Hub {
    /// Stores "replaced" because the server `name` says that it took over in a newer term, with `SUCCESSOR`: its terms
    /// are those of this server and one or more after them. Returns this server's last change, or why it refuses. Writes
    /// files, so it runs on a thread for blocking work.
    ///
    /// It counts only for a server that handed over and waits, which accepts no writes already: the call can only end
    /// the wait. A primary refuses it and goes on writing. A copy of a replica's disk promoted with `FORCE` on another
    /// machine has the same stream and fitting terms, and must not stop the real primary; only a person can tell the
    /// two apart, with `REPLICA OF`.
    ///
    /// # Errors
    ///
    /// Fails when the state of replication or the log can't be stored.
    pub fn become_replaced_by_successor(
        &self,
        stream: StreamId,
        terms: Terms,
        name: &str,
    ) -> anyhow::Result<Result<Position, (WireRefusal, String)>> {
        let mut state = self.lock_state();
        if self.failover_promotes() {
            return Ok(Err((
                WireRefusal::NotPrimary,
                "the voters of automatic failover decide which server is the primary".to_owned(),
            )));
        }
        // A primary answers that it accepts writes, whatever else doesn't fit: the caller has to know that. Every
        // other refusal comes from a server that accepts no writes.
        if state.role == Role::Primary {
            let text = format!(
                "this server is the primary of term {} and accepts writes, since it never began to hand over. Only \
                 REPLICA OF on it makes it follow {name}",
                state.terms.last().number
            );
            if !self
                .successor
                .refused
                .swap(true, std::sync::atomic::Ordering::Relaxed)
            {
                warn!(
                    successor = name,
                    "a server says that it took over, but this one never began to hand over, so it goes on accepting \
                     writes: two servers accept writes. REPLICA OF on one of them ends that"
                );
            }
            return Ok(Err((WireRefusal::StillPrimary, text)));
        }
        if state.role != Role::HandingOver || self.handover_running().is_some() {
            return Ok(Err((
                WireRefusal::NotPrimary,
                format!("this server is {}", state.role.name()),
            )));
        }
        if stream != state.stream {
            return Ok(Err((
                WireRefusal::OtherStream,
                "this server belongs to another stream".to_owned(),
            )));
        }
        let (own, new) = (state.terms.as_slice(), terms.as_slice());
        if new.len() <= own.len() || new[..own.len()] != *own {
            return Ok(Err((
                WireRefusal::Diverged,
                format!(
                    "the terms of {name} don't follow those of this server, whose last term is {}",
                    state.terms.last().number
                ),
            )));
        }
        let mut replaced = state.clone();
        replaced.role = Role::Replaced;
        replaced.terms = terms;
        replaced.handing_over_to = None;
        name.clone_into(&mut replaced.address);
        self.store_state(&replaced, &state)?;
        *state = replaced;
        self.note_handover(None);
        drop(state);
        self.engine.set_following(true);
        let last = self.engine.close_writes()?;
        warn!(
            primary = name,
            position = last,
            "the replica that this server handed over to called as the new primary, so this server is replaced"
        );
        Ok(Ok(Position::new(last)))
    }

    /// Stops accepting writes because the voters of automatic failover elected another server, at `address`, in a
    /// newer term, and refuses writes from now on, also after a restart. Returns whether it was the primary. Writes
    /// files, so it runs on a thread for blocking work.
    ///
    /// What it wrote after the new term began stays in its log. The new primary lacks it.
    ///
    /// # Errors
    ///
    /// Fails when the state of replication or the log can't be stored.
    pub fn become_replaced_by_voters(&self, address: &str, term: u64) -> anyhow::Result<bool> {
        let mut state = self.lock_state();
        // The replica may say that it took over before the voters do, and names itself then. The voters' address
        // replaces that name, but only theirs for the term in which it took over: a word of an older term comes late.
        if state.role == Role::Replaced {
            if term == state.terms.last().number && state.address != address {
                let mut named = state.clone();
                address.clone_into(&mut named.address);
                self.store_state(&named, &state)?;
                *state = named;
                info!(
                    term,
                    primary = address,
                    "the voters named the server that took over"
                );
            }
            return Ok(false);
        }
        if !matches!(state.role, Role::Primary | Role::HandingOver)
            || term <= state.terms.last().number
        {
            return Ok(false);
        }
        self.set_read_only(true);
        let mut replaced = state.clone();
        replaced.role = Role::Replaced;
        replaced.handing_over_to = None;
        address.clone_into(&mut replaced.address);
        self.store_state(&replaced, &state)?;
        *state = replaced;
        self.note_handover(None);
        drop(state);
        self.engine.set_following(true);
        let last = self.engine.close_writes()?;
        warn!(
            term,
            primary = address,
            position = last,
            "the voters chose another primary, so this server refuses writes"
        );
        Ok(true)
    }
}

/// Formats the answer to `REPLICA` on one line: `REPLICA`, then `<name>=<value>` for each fact. Each replica is
/// `replica=<name>,<confirmed position>,<changes behind>,<milliseconds behind>`. Why a replica can't follow its primary
/// comes last, as `failure=<text>`, because it is the only one with whitespace.
pub fn show(report: &Report) -> String {
    let mut text = format!("REPLICA role={}", report.role.name().replace(' ', "_"));
    let mut field = |name: &str, value: &dyn std::fmt::Display| {
        write!(text, " {name}={value}").expect("writing to a string never fails");
    };
    if let Some(position) = report.position {
        field("position", &position);
    }
    field("log_bytes", &report.kept_log_bytes);
    let mut failure = None;
    if let Some(primary) = &report.primary {
        field("primary", &primary.address);
        field("connected", &primary.connected);
        if let Some(position) = primary.position {
            field("primary_position", &position);
        }
        if let Some(ms) = primary.behind_ms {
            if let Some(changes) = primary.behind_changes {
                field("behind_changes", &changes);
            }
            field("behind_ms", &ms);
        }
        field("copies", &report.copies);
        if let Some(off) = primary.clock_off_ms {
            field("clock_off_ms", &off);
        }
        if primary.unfit.is_some() {
            field("fits_primary", &false);
        }
        copy_fields(primary, &mut field);
        failure = primary.failure.as_deref();
    }
    replica_fields(report, &mut field);
    if let Some(failure) = failure {
        field("failure", &failure.replace(['\r', '\n'], " "));
    }
    text
}

/// A name as one field of `REPLICA`: without spaces or commas.
fn without_spaces(name: &str) -> String {
    name.chars()
        .map(|character| {
            if character.is_whitespace() || character == ',' {
                '_'
            } else {
                character
            }
        })
        .collect()
}

/// The fields of `REPLICA` about a copy from the primary: one that comes, one that waits for room, and the wait after
/// copies that failed their check.
fn copy_fields(
    primary: &super::report::PrimaryReport,
    field: &mut impl FnMut(&str, &dyn std::fmt::Display),
) {
    if let Some((written, all)) = primary.copy {
        field("copy_received_bytes", &written);
        field("copy_bytes", &all);
    }
    if let Some(room) = &primary.room {
        field("copy_needs_bytes", &room.needed);
        field("copy_free_bytes", &room.free);
        if let Some(next) = room.next_try_ms {
            field("copy_next_try_ms", &next);
        }
    }
    if let Some((bad, next)) = &primary.bad_copies {
        field("copy_failed_checks", &bad.copies);
        field("copy_next_try_ms", next);
    }
}

/// The fields of `REPLICA` about the replicas, failover, and changes that were set aside.
fn replica_fields(report: &Report, field: &mut impl FnMut(&str, &dyn std::fmt::Display)) {
    for replica in &report.replicas {
        let name = without_spaces(&replica.name);
        let value = format!(
            "{name},{},{},{}",
            replica.confirmed, replica.behind_changes, replica.behind_ms
        );
        field("replica", &value);
    }
    if let Some(failover) = &report.failover {
        field("failover", &failover.mode);
        field("failover_term", &failover.term);
        if let Some(primary) = &failover.primary {
            field("failover_primary", primary);
        }
        if failover.is_primary {
            field("lease_ms", &failover.lease_left().as_millis());
        }
        field(
            "voters_reachable",
            &format!("{}/{}", failover.reachable, failover.voters),
        );
        // Why it fails is in /status, since this answer ends with the one text that has spaces.
        field("failover_failing", &failover.failing.is_some());
        if let Some(voter) = &failover.waits_for {
            field("failover_waits_for", voter);
        }
        if !failover.refused.is_empty() {
            let refused: Vec<_> = failover
                .refused
                .iter()
                .map(|(voter, code)| format!("{code}@{voter}"))
                .collect();
            field("failover_refused", &refused.join(","));
        }
    }
    if let Some(old) = &report.old_primary_writes {
        field("old_primary_writes", old);
    }
    if report.unstored.is_some() {
        field("state_unstored", &"true");
    }
    if let Some((old, _)) = &report.old_primary_unknown {
        field("old_primary_unknown", old);
    }
    if let Some(handover) = &report.handover {
        let state = if handover.running_s.is_some() {
            "running"
        } else {
            "waiting"
        };
        field("handover", &state);
        if let Some(to) = &handover.to {
            field("handover_to", &without_spaces(to));
        }
        field("handover_term", &handover.term);
    }
    if let Some(failing) = &report.rejoin_failing {
        field("rejoin_failing", &failing.code);
        if let Some(next) = failing.next_try_ms {
            field("rejoin_next_try_ms", &next);
        }
    }
    if report.set_aside.0 > 0 {
        field("replaced_changes", &report.set_aside.0);
    }
    if report.restored.0 > 0 {
        field("replaced_restored", &report.restored.0);
    }
    // What the file holds is in /status, since only the last field of this answer has spaces.
    if let Some((name, _)) = &report.lacked {
        field("copy_lacked", &format!("replaced/{name}"));
    }
}

/// What a promotion that tests crash fails with.
#[cfg(test)]
pub(super) const CRASH: &str = "a test crashes the promotion here";

impl Hub {
    /// Ends a promotion at `point` as if the server crashed there, when tests ask for that: 1 before the role is
    /// stored, 2 after, 3 once changes that were set aside are marked restored, and 4 once what a copy left is deleted.
    #[cfg(test)]
    fn crash_at(&self, point: u8) -> anyhow::Result<()> {
        let crashes = self
            .promotion_crashes_after
            .load(std::sync::atomic::Ordering::Relaxed);
        anyhow::ensure!(crashes != point, CRASH);
        Ok(())
    }

    /// Refuses the voters' term as a build before version 3 of the protocol did, when tests make this server speak
    /// only earlier versions: it took a list of terms that rises by more than `MAX_TERM_JUMP` at once for damage.
    #[cfg(test)]
    fn refuse_as_an_older_build(&self, terms: &Terms, number: u64) -> anyhow::Result<()> {
        let speaks = *self
            .test
            .speaks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let older = speaks.is_some_and(|speaks| speaks.highest < super::FAR_TERMS_VERSION);
        anyhow::ensure!(
            !older || number.saturating_sub(terms.last().number) <= nova_replication::MAX_TERM_JUMP,
            "the voters chose a term whose number doesn't follow the last term of this server"
        );
        Ok(())
    }
}

impl Hub {
    /// What a promotion without `FORCE` answers a replica that lacks data: that `FORCE` goes on with its old data, if
    /// it has data of the stream and no complete copy.
    fn copy_incomplete_without_force(&self) -> Refusal {
        let has_old_data = !self.lock_state().stream.is_none()
            && !self.has_copy()
            && !self.directory().join(super::copy::INCOMING_NAME).exists();
        if !has_old_data {
            return copy_incomplete();
        }
        Refusal::new(
            "COPY_INCOMPLETE",
            "this replica doesn't have the data of its primary yet, so it can't be promoted. REPLICA PROMOTE FORCE \
             promotes it with the data that it has, and says what it lacks",
        )
    }
}

fn copy_incomplete() -> Refusal {
    Refusal::new(
        "COPY_INCOMPLETE",
        "this replica doesn't have the data of its primary yet, so it can't be promoted",
    )
}

/// What a promotion answers.
/// `OK`, followed by a warning if there is one.
fn with_warning(warning: Option<String>) -> Reply {
    warning.map_or_else(Reply::ok, |text| Reply::Simple(format!("OK {text}")))
}

impl Hub {
    /// What a replica says when it is promoted although its clock or default limit differs from the primary's, or
    /// although it can't tell. A server that isn't a replica has no primary to compare with.
    fn promotion_warning(&self) -> Option<String> {
        (self.role() == Role::Replica)
            .then(|| self.fit().warning())
            .flatten()
    }
}

/// Answers a promotion that succeeded, with what the server lacks if it went on with its old data, and its warning.
fn promoted(lacking: Option<String>, warning: Option<String>) -> Reply {
    if let Some(text) = &lacking {
        warn!(lacking = text.as_str(), "promoted with the old data");
    }
    if let Some(text) = &warning {
        warn!(
            warning = text.as_str(),
            "promoted with a clock or default limit that may be wrong"
        );
    }
    with_warning(match (lacking, warning) {
        (Some(lacking), Some(warning)) => Some(format!("{lacking}. Also, {warning}")),
        (lacking, warning) => lacking.or(warning),
    })
}

pub fn promoted_message(term: &Term) -> String {
    format!(
        "this server is the primary of term {} from position {} on",
        term.number, term.start
    )
}

#[cfg(test)]
mod tests {
    use nova_replication::Role;

    use super::{ReplicaCommand, parse_replica, show};
    use crate::replication::{FailoverReport, Report};

    /// A server that handed over, and whose next term another voter took, names that voter.
    #[test]
    fn replica_names_the_voter_that_a_server_waits_for() {
        let mut failover = FailoverReport::default();
        failover.failing = Some("this server handed over".to_owned());
        failover.waits_for = Some("10.0.0.6:7422".to_owned());
        let report = Report {
            role: Role::HandingOver,
            position: Some(3),
            kept_log_bytes: 0,
            keep_log_bytes: 0,
            max_lag_ms: None,
            copies: 0,
            replicas: Vec::new(),
            primary: None,
            failover: Some(failover),
            rejoin_failing: None,
            handover: None,
            old_primary_writes: None,
            old_primary_unknown: None,
            set_aside: (0, 0),
            restored: (0, 0),
            replica_of: None,
            lacked: None,
            unstored: None,
        };
        let line = show(&report);
        assert!(
            line.contains(" failover_failing=true failover_waits_for=10.0.0.6:7422"),
            "{line}"
        );
    }

    #[test]
    fn replica_commands_are_recognised_in_any_case() {
        let parse = |line: &str| {
            let words: Vec<&str> = line.split_whitespace().collect();
            parse_replica(&words).map(|result| result.map_err(|refusal| refusal.code))
        };
        assert_eq!(parse("REPLICA"), Some(Ok(ReplicaCommand::Show)));
        assert_eq!(
            parse("replica Promote"),
            Some(Ok(ReplicaCommand::Promote { force: false }))
        );
        assert_eq!(
            parse("REPLICA PROMOTE force"),
            Some(Ok(ReplicaCommand::Promote { force: true }))
        );
        assert_eq!(
            parse("REPLICA PROMOTE alone"),
            Some(Ok(ReplicaCommand::PromoteAlone))
        );
        assert_eq!(
            parse("replica of 10.0.0.5:7422"),
            Some(Ok(ReplicaCommand::Of("10.0.0.5:7422".to_owned())))
        );
        for wrong in [
            "REPLICA PROMOTE ALONE FORCE",
            "REPLICA OF",
            "REPLICA OF a:1 b:2",
            "REPLICA PROMOTE NOW",
            "REPLICA PROMOTE FORCE NOW",
        ] {
            assert_eq!(parse(wrong), Some(Err("INVALID_ARGUMENT")), "{wrong}");
        }
        assert_eq!(parse("REPLICAS"), None);
        assert_eq!(parse("REPLICATE 1 1"), None);
        assert_eq!(parse(""), None);
    }
}
