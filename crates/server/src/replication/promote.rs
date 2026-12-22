//! Promoting a replica ([RFC 0021, part 4](../../../../docs/rfcs/0021-replication.md#part-4-promoting-a-replica-n-44)),
//! and the command `REPLICA`, which shows where replication stands and starts a promotion.
//!
//! A planned promotion is a conversation between the replica's task that follows its primary and the primary's task
//! that serves this replica. The command only hands the request to the task that follows, through a channel, and waits
//! for its answer. So a promotion never competes with the changes that arrive: the same task decides when the last of
//! them is stored.

use std::{fmt::Write as _, sync::Arc, time::Duration};

use anyhow::{Context, bail, ensure};
use nova_engine::UtcTime;
use nova_protocol::resp::Reply;
use nova_replication::{Position, Role, Term, TermId, Terms};
use tokio::sync::oneshot;
use tracing::{info, warn};

use super::{Hub, Report, fit::Fit, save};
use crate::commands::Refusal;

/// How long a replica waits for the last changes of its primary before it gives up a planned promotion.
pub const TAKE_OVER_TIME: Duration = Duration::from_secs(30);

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
    answer: Answer,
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
                let message = self.promote(force).await?;
                info!(message, "promoted");
                Ok(promoted(warning))
            }
            ReplicaCommand::PromoteAlone => {
                let warning = self.promotion_warning();
                let message = self.promote_alone().await?;
                warn!(message, "promoted without the voters");
                Ok(promoted(warning))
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
    async fn promote_alone(self: &Arc<Self>) -> Result<String, Refusal> {
        match self.role() {
            Role::Primary => {
                return if self.turn_failover_off().await? {
                    Ok(
                        "failover is off on this server, so it accepts writes without the voters"
                            .to_owned(),
                    )
                } else {
                    Err(Refusal::new(
                        "NOT_REPLICA",
                        "this server is the primary already, and failover is off",
                    ))
                };
            }
            Role::Replica if self.lacks_data() => {
                return Err(copy_incomplete());
            }
            Role::Replica | Role::HandingOver | Role::Replaced => {}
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
        self.promote(true).await
    }

    async fn promote(self: &Arc<Self>, force: bool) -> Result<String, Refusal> {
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
            Role::HandingOver | Role::Replaced if force => return self.promote_now(None).await,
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
        if self.lacks_data() {
            return Err(copy_incomplete());
        }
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
        if through_voters && force {
            // The primary is gone, or the person decided not to wait for it: the voters still choose.
            let (term, id) = self.stand(true).await?;
            let elected = self.elect(term, id).await;
            if elected.is_err() {
                // The voters needn't wait for a lease that this server can't use.
                self.release_lease();
            }
            return elected;
        }
        let (sender, receiver) = oneshot::channel();
        let promotion = Promotion {
            force,
            elected: None,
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

    /// Becomes the primary because the voters of automatic failover elected this replica in `term`, with this ID.
    ///
    /// # Errors
    ///
    /// Says why it can't.
    pub(super) async fn elect(self: &Arc<Self>, term: u64, id: TermId) -> Result<String, Refusal> {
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
        let mut state = self.lock_state();
        let at = Position::new(self.engine.durable_position()?.unwrap_or(0));
        let mut promoted = state.clone();
        let term = if let Some((number, id)) = elected {
            promoted
                .terms
                .begin_numbered(number, id, at)
                .map_err(|error| anyhow::anyhow!(error))?
        } else {
            let id = TermId::random().context("the system has no random numbers")?;
            promoted.terms.begin(id, at)
        };
        promoted.role = Role::Primary;
        if state.role != Role::Replica {
            promoted.address = String::new();
        }
        // From here on, it has been promoted: the file says so before anything is written in the new term.
        save(&self.path, &promoted)?;
        *state = promoted;
        drop(state);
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
        let mut state = self.lock_state();
        if state.role != Role::Primary {
            return Ok(None);
        }
        self.set_read_only(true);
        let mut handing_over = state.clone();
        handing_over.role = Role::HandingOver;
        save(&self.path, &handing_over)?;
        *state = handing_over;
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
        save(&self.path, &primary)?;
        *state = primary;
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
        name.clone_into(&mut replaced.address);
        save(&self.path, &replaced)?;
        *state = replaced;
        info!(
            replica = name,
            "a replica took over, so this server refuses writes"
        );
        Ok(())
    }
}

impl Hub {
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
                save(&self.path, &named)?;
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
        address.clone_into(&mut replaced.address);
        save(&self.path, &replaced)?;
        *state = replaced;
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
        if let (Some(changes), Some(ms)) = (primary.behind_changes, primary.behind_ms) {
            field("behind_changes", &changes);
            field("behind_ms", &ms);
        }
        field("copies", &report.copies);
        if let Some(off) = primary.clock_off_ms {
            field("clock_off_ms", &off);
        }
        if primary.unfit.is_some() {
            field("fits_primary", &false);
        }
        failure = primary.failure.as_deref();
    }
    for replica in &report.replicas {
        let name: String = replica
            .name
            .chars()
            .map(|character| {
                if character.is_whitespace() || character == ',' {
                    '_'
                } else {
                    character
                }
            })
            .collect();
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
    if let Some(failure) = failure {
        field("failure", &failure.replace(['\r', '\n'], " "));
    }
    text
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

/// Answers a promotion that succeeded, with its warning.
fn promoted(warning: Option<String>) -> Reply {
    if let Some(text) = &warning {
        warn!(
            warning = text.as_str(),
            "promoted with a clock or default limit that may be wrong"
        );
    }
    with_warning(warning)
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
            copies: 0,
            replicas: Vec::new(),
            primary: None,
            failover: Some(failover),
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
