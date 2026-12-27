//! What a replica does: it connects to its primary, and stores the changes that arrive, in order.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, bail, ensure};
use nova_replication::{Message, Position, Role};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, watch},
    task::JoinHandle,
    time::{Instant, interval, sleep, sleep_until, timeout},
};
use tracing::{info, warn};

use super::{
    BEAT, Hub, PRIMARY_SILENCE, copy,
    diverged::Diverged,
    frames::{Messages, send},
    promote::{Answer, Promotion, TAKE_OVER_TIME, promoted_message},
    refused::{self, Refused},
};
use crate::commands::Refusal;

/// The first pause before connecting again, which doubles after each failure up to [`MAX_PAUSE`].
const FIRST_PAUSE: Duration = Duration::from_secs(1);
const MAX_PAUSE: Duration = Duration::from_secs(10);
/// The first pause before a replica asks again for a copy that the disk had no room for, which doubles up to
/// [`MAX_ROOM_PAUSE`]. Each request makes the primary prepare a copy.
pub(super) const FIRST_ROOM_PAUSE: Duration = Duration::from_secs(60);
pub(super) const MAX_ROOM_PAUSE: Duration = Duration::from_secs(60 * 60);
/// How long a replaced server waits at most before it tries again to set its own changes aside, after the disk had no
/// room for them. It doubles from [`FIRST_PAUSE`].
const MAX_ASIDE_ROOM_PAUSE: Duration = Duration::from_secs(60);
/// How often a replica that waits for room looks whether the disk has it now.
const ROOM_CHECK: Duration = Duration::from_secs(1);
/// How many messages of changes wait to be stored at most. The primary waits beyond that.
const WAITING_CHANGES: usize = 4;

/// Follows the primary while this server is a replica, until the server shuts down. Waits while it is the primary,
/// since `REPLICA OF` can make it a replica again.
pub async fn follow(hub: Arc<Hub>, mut shutdown: watch::Receiver<bool>) {
    if hub.is_witness() {
        return;
    }
    let Some(mut promotions) = hub.take_promotions() else {
        return;
    };
    let mut retarget = hub.retarget.subscribe();
    let directory = hub.directory().to_owned();
    match tokio::task::spawn_blocking(move || Refused::read(&directory)).await {
        Ok(Ok(refused)) => hub.note_following(|following| following.refused = refused),
        Ok(Err(error)) => warn!(
            error = format!("{error:#}"),
            "can't read which change this replica refused"
        ),
        Err(error) => warn!(%error, "can't read which change this replica refused"),
    }
    let directory = hub.directory().to_owned();
    match tokio::task::spawn_blocking(move || Diverged::read(&directory)).await {
        Ok(Ok(diverged)) => hub.note_following(|following| following.diverged = diverged),
        Ok(Err(error)) => warn!(
            error = format!("{error:#}"),
            "can't read when this replica set its changes aside last"
        ),
        Err(error) => warn!(%error, "can't read when this replica set its changes aside last"),
    }
    let mut rejoin_to = hub.rejoin_to.subscribe();
    // The takeover whose primary a rejoin gave up on, since only a person can go on. A later takeover is tried again.
    let mut gave_up_on = None;
    loop {
        // A server that was promoted refused nothing of a primary. If it follows one again later, it starts afresh.
        if hub.role() != Role::Replica {
            forget_refusal(&hub, "this server isn't a replica").await;
        }
        while hub.follow_options().is_none() || hub.role() != Role::Replica {
            let to = rejoin_to.borrow().clone();
            #[cfg(test)]
            let to = to.filter(|_| !hub.rejoin_held.load(Ordering::Relaxed));
            if hub.role() == Role::Replaced && to.is_some() && to != gave_up_on {
                let rejoined = rejoin(
                    &hub,
                    &mut rejoin_to,
                    &mut promotions,
                    &mut retarget,
                    &mut shutdown,
                )
                .await;
                match rejoined {
                    Rejoined::Stopped => return,
                    Rejoined::GaveUp(takeover) => gave_up_on = Some(takeover),
                    Rejoined::Follows | Rejoined::RoleChanged => {}
                }
                continue;
            }
            tokio::select! {
                changed = retarget.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
                _ = rejoin_to.changed() => {}
                Some(promotion) = promotions.recv() => {
                    // The role changed while it was asked.
                    if promotion.force {
                        promote_now(&hub, promotion).await;
                    } else {
                        promotion.into_answer().send(Err(Refusal::new("NOT_REPLICA", "this server isn't a replica")));
                    }
                }
                _ = shutdown.changed() => return,
            }
        }
        follow_while_replica(&hub, &mut promotions, &mut retarget, &mut shutdown).await;
        if hub.has_copy() || *shutdown.borrow() {
            return;
        }
    }
}

/// Follows the primary until the server shuts down, this replica is promoted, or it received a copy. Connects again
/// after a failure.
async fn follow_while_replica(
    hub: &Arc<Hub>,
    promotions: &mut mpsc::Receiver<Promotion>,
    retarget: &mut watch::Receiver<u64>,
    shutdown: &mut watch::Receiver<bool>,
) {
    let mut pause = FIRST_PAUSE;
    let mut room_pause = FIRST_ROOM_PAUSE;
    loop {
        #[cfg(test)]
        if hub.cut_from_primary.load(Ordering::Relaxed) {
            tokio::select! {
                () = sleep(Duration::from_millis(100)) => {}
                Some(promotion) = promotions.recv() => {
                    // As when the primary doesn't answer.
                    if promotion.force {
                        promote_now(hub, promotion).await;
                        if hub.role() != Role::Replica {
                            return;
                        }
                    } else {
                        promotion.into_answer().send(Err(hub.unreachable()));
                    }
                }
                _ = shutdown.changed() => return,
            }
            continue;
        }
        let Some(options) = hub.follow_options() else {
            return;
        };
        retarget.mark_unchanged();
        // After a copy that failed its check, the next one waits.
        match wait_after_bad_copies(hub, promotions, retarget, shutdown).await {
            Some(true) => continue,
            Some(false) => return,
            None => {}
        }
        // After a refusal that came back after a copy, the next copy waits, and so does joining, which would only bring
        // the change again.
        if let Some(wait) = copy_after_refusal(hub).await {
            if !pause_unless_stopped(hub, wait, None, promotions, retarget, shutdown).await {
                return;
            }
            continue;
        }
        let result = tokio::select! {
            result = follow_once(hub, &options, promotions, retarget) => result,
            _ = shutdown.changed() => return,
        };
        hub.note_following(|following| following.connected = false);
        if hub.has_copy() {
            return;
        }
        let mut is_refused = false;
        let mut no_room = None;
        match result {
            Ok(None) => {
                pause = FIRST_PAUSE;
                room_pause = FIRST_ROOM_PAUSE;
            }
            Ok(Some(promotion)) => {
                promote_now(hub, promotion).await;
            }
            Err(error) => {
                let refused = error.downcast_ref::<RefusedChange>().cloned();
                let diverged = error.downcast_ref::<DivergedFrom>().cloned();
                no_room = error.downcast_ref::<copy::NoRoom>().cloned();
                let error = format!("{error:#}");
                warn!(%error, "can't follow the primary");
                hub.note_following(|following| following.failure = Some(error));
                if let Some(refused) = refused {
                    note_refusal(hub, refused).await;
                    is_refused = true;
                }
                if let Some(diverged) = diverged {
                    is_refused = set_aside_after_divergence(hub, diverged).await;
                }
            }
        }
        if hub.role() != Role::Replica {
            return;
        }
        // The voters chose another primary: it is likely there already. After a refusal, joining again asks for a copy,
        // or waits until one is due.
        if is_refused || retarget.has_changed().unwrap_or(false) {
            pause = FIRST_PAUSE;
            continue;
        }
        // Asking for a copy again makes the primary prepare one: not before the disk has room, or after a long pause.
        let (wait, room) = if let Some(mut no_room) = no_room {
            no_room.next_try_ms = Some(
                super::primary::now_ms()
                    .saturating_add(i64::try_from(room_pause.as_millis()).unwrap_or(i64::MAX)),
            );
            let needed = no_room.needed;
            hub.note_following(|following| following.room = Some(no_room));
            let wait = room_pause;
            room_pause = (room_pause * 2).min(MAX_ROOM_PAUSE);
            (wait, Some(needed))
        } else {
            (pause, None)
        };
        if !pause_unless_stopped(hub, wait, room, promotions, retarget, shutdown).await {
            return;
        }
        pause = (pause * 2).min(MAX_PAUSE);
    }
}

/// Waits while copies that failed their check hold back the next one, if they do. Returns whether to go on then, or
/// `None` without a wait.
async fn wait_after_bad_copies(
    hub: &Arc<Hub>,
    promotions: &mut mpsc::Receiver<Promotion>,
    retarget: &mut watch::Receiver<u64>,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<bool> {
    let wait = hub.bad_copies.wait(refused::now_ms())?;
    let failure = hub.bad_copies.describe(refused::now_ms());
    hub.note_following(|following| following.failure = failure);
    if !pause_unless_stopped(hub, wait, None, promotions, retarget, shutdown).await {
        return Some(false);
    }
    // Joining says what goes on from here.
    hub.note_following(|following| following.failure = None);
    Some(true)
}

/// Waits for `pause` while not connected, and with `room`, no longer than until the disk has that many bytes free.
/// Returns `false` once the server shuts down or isn't a replica anymore.
async fn pause_unless_stopped(
    hub: &Arc<Hub>,
    pause: Duration,
    room: Option<u64>,
    promotions: &mut mpsc::Receiver<Promotion>,
    retarget: &mut watch::Receiver<u64>,
    shutdown: &mut watch::Receiver<bool>,
) -> bool {
    let paused = sleep(pause);
    tokio::pin!(paused);
    let mut checks = interval(ROOM_CHECK);
    loop {
        tokio::select! {
            () = &mut paused => return true,
            _ = checks.tick(), if room.is_some() => {
                if room.is_some_and(|needed| hub.free_bytes().is_ok_and(|free| free >= needed)) {
                    return true;
                }
            }
            Some(promotion) = promotions.recv() => {
                // Not connected: only a forced promotion can happen.
                if promotion.force {
                    promote_now(hub, promotion).await;
                    if hub.role() != Role::Replica {
                        return false;
                    }
                } else {
                    promotion.into_answer().send(Err(hub.unreachable()));
                }
            }
            _ = retarget.changed() => return true,
            _ = shutdown.changed() => return false,
        }
    }
}

/// A change of the primary that the engine refused, so that storing it again can never work.
#[derive(Clone, Debug)]
struct RefusedChange {
    /// The position before it, as far as the replica got.
    after: u64,
    code: &'static str,
    text: String,
}

impl std::fmt::Display for RefusedChange {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "the change after position {} is refused with {}: {}",
            self.after, self.code, self.text
        )
    }
}

impl std::error::Error for RefusedChange {}

/// The primary refused this replica with `DIVERGED`: the two histories split. Only the same database is refused so.
#[derive(Clone, Debug)]
struct DivergedFrom {
    /// The primary's terms.
    terms: nova_replication::Terms,
    text: String,
}

impl std::fmt::Display for DivergedFrom {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "the primary refused with DIVERGED: {}",
            self.text
        )
    }
}

impl std::error::Error for DivergedFrom {}

/// Sets the changes that only this replica has aside and asks for a new copy, as a server that the voters replaced
/// does, at most once a day for the same primary. Returns whether it did, so that the replica joins again at once.
async fn set_aside_after_divergence(hub: &Arc<Hub>, diverged: DivergedFrom) -> bool {
    let primary = hub.primary_address();
    let now = refused::now_ms();
    let mut previous = hub.lock_following().diverged.clone();
    if let Some(last) = previous.as_mut().filter(|last| last.primary == primary) {
        if last.correct_clock(now) {
            let corrected = last.clone();
            hub.note_following(|following| following.diverged = Some(corrected.clone()));
            if let Err(error) = store_divergence(hub, Some(corrected)).await {
                // Kept in memory all the same: it counts until the next start.
                warn!(
                    error = format!("{error:#}"),
                    "can't store when this replica set its changes aside"
                );
            }
        }
        if !last.is_due(now) {
            return false;
        }
    }
    // The count first: without it, the next start after the copy wouldn't know of this set-aside, and could set the
    // changes aside again at once. So nothing is set aside while it can't be stored.
    let counted = Diverged::after(previous.as_ref(), &primary, None, now);
    if let Err(error) = store_divergence(hub, Some(counted.clone())).await {
        let failure = format!(
            "the primary refused with DIVERGED, and this replica sets its own changes aside only once it can store when \
             it did, which it can't: {error:#}"
        );
        warn!(%failure, "can't follow the primary");
        hub.note_following(|following| following.failure = Some(failure));
        return false;
    }
    let (text, file) = match hub.set_aside(&primary, diverged.terms).await {
        Ok(set_aside) => set_aside,
        Err(refusal) => {
            // Nothing was set aside, so the count goes back to what it was.
            if let Err(error) = store_divergence(hub, previous.clone()).await {
                warn!(
                    error = format!("{error:#}"),
                    "can't store when this replica set its changes aside"
                );
            }
            let failure = format!(
                "the primary refused with DIVERGED, and this replica can't set its own changes aside: {}: {}",
                refusal.code, refusal.message
            );
            warn!(%failure, "can't follow the primary");
            hub.note_following(|following| following.failure = Some(failure));
            return false;
        }
    };
    let next = Diverged { file, ..counted };
    warn!(set_asides = next.set_asides, "{text}");
    hub.note_following(|following| following.diverged = Some(next.clone()));
    // Only the name of the file is new by now: the count is stored already.
    if let Err(error) = store_divergence(hub, Some(next)).await {
        warn!(
            error = format!("{error:#}"),
            "can't store the name of the file with the changes that this replica set aside"
        );
    }
    true
}

/// Stores when this replica set its changes aside last, in a file that outlives the copy and a restart, or deletes the
/// file for `None`.
async fn store_divergence(hub: &Arc<Hub>, diverged: Option<Diverged>) -> anyhow::Result<()> {
    let directory = hub.directory().to_owned();
    tokio::task::spawn_blocking(move || match diverged {
        Some(diverged) => diverged.write(&directory),
        None => Diverged::remove(&directory),
    })
    .await?
}

/// Keeps what was refused, and counts the copy that it costs, in a file that outlives the copy and a restart.
async fn note_refusal(hub: &Arc<Hub>, refused: RefusedChange) {
    let previous = hub.lock_following().refused.clone();
    let next = Refused::after_refusal(
        previous.as_ref(),
        &hub.primary_address(),
        refused.after,
        refused.code,
        &refused.text,
        refused::now_ms(),
    );
    // In memory first, so that what REPLICA says is never older than the file.
    hub.note_following(|following| following.refused = Some(next.clone()));
    let directory = hub.directory().to_owned();
    let stored = next.clone();
    let written = tokio::task::spawn_blocking(move || stored.write(&directory)).await;
    if let Err(error) = written
        .map_err(anyhow::Error::from)
        .and_then(|written| written)
    {
        // Kept in memory all the same: it counts until the next start.
        warn!(
            error = format!("{error:#}"),
            "can't store which change this replica refused"
        );
    }
    warn!(
        after = next.after,
        code = next.code,
        copies = next.copies,
        "this replica refused a change of the primary, so it gets a new copy, which has the change"
    );
}

/// Asks for a copy once one is due after a refusal. Returns how long that is still to wait, if it is.
async fn copy_after_refusal(hub: &Arc<Hub>) -> Option<Duration> {
    let mut refused = hub.lock_following().refused.clone()?;
    // Another primary may not have the change at all, so this replica joins it now. The count stays, for the case that
    // it sends the same change.
    if refused.primary != hub.primary_address() {
        return None;
    }
    let now = refused::now_ms();
    if refused.correct_clock(now) {
        warn!(
            copies = refused.copies,
            "the clock went back since this replica refused a change, so it asks for the next copy earlier"
        );
        hub.note_following(|following| following.refused = Some(refused.clone()));
        let directory = hub.directory().to_owned();
        let stored = refused.clone();
        let written = tokio::task::spawn_blocking(move || stored.write(&directory)).await;
        if let Err(error) = written
            .map_err(anyhow::Error::from)
            .and_then(|written| written)
        {
            // The next start corrects it again.
            warn!(
                error = format!("{error:#}"),
                "can't store which change this replica refused"
            );
        }
    }
    if let Some(wait) = refused.wait(now) {
        return (!wait.is_zero()).then_some(wait);
    }
    let asked = Refused {
        asked: true,
        ..refused
    };
    let storing = Arc::clone(hub);
    let stored = asked.clone();
    // The file that asks for the copy first: a crash in between then asks once more, and counts no copy too many.
    let marked = tokio::task::spawn_blocking(move || {
        storing.ask_for_copy(&[])?;
        stored.write(storing.directory())
    })
    .await;
    match marked
        .map_err(anyhow::Error::from)
        .and_then(|marked| marked)
    {
        Ok(()) => {
            info!(
                copies = asked.copies,
                "this replica asks for a new copy, since it refused a change of the primary"
            );
            hub.note_following(|following| following.refused = Some(asked));
            None
        }
        Err(error) => {
            let error = format!("{error:#}");
            warn!(%error, "can't ask for a new copy");
            hub.note_following(|following| following.failure = Some(error));
            Some(MAX_PAUSE)
        }
    }
}

/// How [`rejoin`] ended.
enum Rejoined {
    /// This server follows the primary that the voters chose.
    Follows,
    /// Only a person can go on: the refusal says why.
    GaveUp((u64, String)),
    /// A person, or the voters, made it something else than a replaced server.
    RoleChanged,
    Stopped,
}

/// Has a server that the voters replaced follow the primary that they chose, as `REPLICA OF` would, with automatic
/// failover on: if it has changes that the primary lacks, it sets them aside and gets a copy. Tries again after a
/// failure, and goes on with another primary that the voters choose meanwhile.
async fn rejoin(
    hub: &Arc<Hub>,
    to: &mut watch::Receiver<Option<(u64, String)>>,
    promotions: &mut mpsc::Receiver<Promotion>,
    retarget: &mut watch::Receiver<u64>,
    shutdown: &mut watch::Receiver<bool>,
) -> Rejoined {
    let mut pause = FIRST_PAUSE;
    let mut room_pause = FIRST_PAUSE;
    loop {
        let Some((term, address)) = to.borrow_and_update().clone() else {
            return Rejoined::RoleChanged;
        };
        if hub.role() != Role::Replaced {
            hub.note_rejoin_failing(None);
            return Rejoined::RoleChanged;
        }
        let result = tokio::select! {
            result = hub.follow_other(&address) => result,
            _ = shutdown.changed() => return Rejoined::Stopped,
        };
        let refusal = match result {
            Ok((text, set_aside)) => {
                hub.note_rejoin_failing(None);
                info!(
                    primary = address,
                    answer = text,
                    set_aside = set_aside.unwrap_or_default(),
                    "this server, which the voters replaced, follows the primary that they chose"
                );
                hub.follow_latest(to, &address).await;
                return Rejoined::Follows;
            }
            Err(refusal) => refusal,
        };
        // Only setting changes aside needs room here, which asks nothing of the primary, unlike a copy.
        let wait = if refusal.code == "DISK_FULL" {
            let wait = room_pause;
            room_pause = (room_pause * 2).min(MAX_ASIDE_ROOM_PAUSE);
            wait
        } else {
            let wait = pause;
            pause = (pause * 2).min(MAX_PAUSE);
            wait
        };
        let gives_up = refusal.code == "CHANGES_LOST";
        warn!(
            primary = address,
            code = refusal.code,
            error = refusal.message,
            "this server, which the voters replaced, can't follow the primary that they chose"
        );
        let next_try_ms = (!gives_up).then(|| {
            super::primary::now_ms()
                .saturating_add(i64::try_from(wait.as_millis()).unwrap_or(i64::MAX))
        });
        hub.note_rejoin_failing(Some(super::rejoin::Failing {
            code: refusal.code,
            text: refusal.message,
            next_try_ms,
        }));
        if gives_up {
            return Rejoined::GaveUp((term, address));
        }
        let paused = sleep(wait);
        tokio::pin!(paused);
        loop {
            tokio::select! {
                () = &mut paused => break,
                _ = to.changed() => {
                    pause = FIRST_PAUSE;
                    room_pause = FIRST_PAUSE;
                    break;
                }
                // A person can make it a replica of any server meanwhile, as REPLICA OF.
                changed = retarget.changed() => {
                    if changed.is_err() {
                        return Rejoined::Stopped;
                    }
                    if hub.role() != Role::Replaced {
                        hub.note_rejoin_failing(None);
                        return Rejoined::RoleChanged;
                    }
                }
                Some(promotion) = promotions.recv() => {
                    if promotion.force {
                        promote_now(hub, promotion).await;
                        if hub.role() != Role::Replaced {
                            hub.note_rejoin_failing(None);
                            return Rejoined::RoleChanged;
                        }
                    } else {
                        promotion.into_answer().send(Err(Refusal::new("NOT_REPLICA", "this server isn't a replica")));
                    }
                }
                _ = shutdown.changed() => return Rejoined::Stopped,
            }
        }
    }
}

/// Becomes the primary at once, and answers.
async fn promote_now(hub: &Arc<Hub>, promotion: Promotion) {
    let elected = promotion.elected;
    let promoted = {
        let hub = Arc::clone(hub);
        tokio::task::spawn_blocking(move || hub.become_primary(elected)).await
    };
    let result = match promoted {
        Ok(Ok(term)) => Ok(promoted_message(&term)),
        Ok(Err(error)) => Err(format!("{error:#}")),
        Err(error) => Err(error.to_string()),
    };
    if result.is_err() {
        // If the voters elected it, they needn't wait for a lease that it can't use.
        hub.release_lease();
    }
    promotion
        .into_answer()
        .send(result.map_err(|error| Refusal::new("PROMOTE_FAILED", error)));
}

type Reader = Box<dyn AsyncRead + Send + Unpin>;
type Writer = Box<dyn AsyncWrite + Send + Unpin>;

/// How the primary answered `JOIN`.
enum Joined {
    /// Its changes follow.
    Follow {
        writer: Writer,
        messages: Messages<Reader>,
        after: Position,
    },
    /// A copy of its whole database follows.
    Copy {
        messages: Messages<Reader>,
        copy: Message,
    },
}

/// Connects to the primary, says where this replica is, and returns the first answer that isn't `STATE`, and whether this
/// replica knows the checksum of its last change, or has none.
async fn ask_to_join(
    hub: &Arc<Hub>,
    options: &nova_client::Options,
) -> anyhow::Result<(Writer, Messages<Reader>, Option<Message>, bool)> {
    let (lowest, highest) = hub.versions();
    let switched = options
        .switch_protocol(&format!("REPLICATE {lowest} {highest}\n"))
        .await
        .context("can't connect to the primary")?;
    // It sends in the highest version that both speak, which has to be one of these.
    let version = switched
        .answer
        .strip_prefix("OK ")
        .and_then(|rest| rest.split(' ').next())
        .and_then(|version| version.parse::<u32>().ok())
        .filter(|version| (lowest..=highest).contains(version));
    let Some(version) = version else {
        bail!("the primary refused: {}", switched.answer);
    };
    tracing::debug!(version, "the primary sends in this version of replication");
    #[cfg(test)]
    hub.test.joined.store(version, Ordering::Relaxed);
    let mut writer = switched.writer;
    let join = {
        let hub = Arc::clone(hub);
        tokio::task::spawn_blocking(move || hub.join_request()).await??
    };
    let knows_checksum = join
        .last
        .is_none_or(|last| last.position == Position::ZERO || last.checksum != 0);
    send(&mut writer, &Message::Join(join)).await?;
    let mut messages = Messages::new(switched.reader, switched.input);
    let answer = answer(hub, &mut messages).await?;
    Ok((writer, messages, answer, knows_checksum))
}

/// What another server answers a server that would follow it, for `REPLICA OF`.
pub(super) enum Probe {
    /// It would send its changes, or a copy.
    Fits,
    /// The two histories split. These are its terms.
    Diverged(nova_replication::Terms),
    /// It refuses for another reason.
    Refused(String),
}

/// Asks another server whether this one can follow it, and ends the connection. Nothing is stored.
///
/// # Errors
///
/// Fails when the other server can't be reached or answers nonsense.
pub(super) async fn probe(hub: &Arc<Hub>, options: &nova_client::Options) -> anyhow::Result<Probe> {
    let (_writer, _messages, answer, _) = ask_to_join(hub, options).await?;
    Ok(match answer {
        Some(Message::Continue { .. } | Message::Copy { .. }) => Probe::Fits,
        Some(Message::Diverged { terms, .. }) => Probe::Diverged(terms),
        Some(Message::Refused { refusal, text }) => {
            Probe::Refused(format!("{}: {text}", refusal.code()))
        }
        Some(_) => bail!("it answered JOIN with an unexpected message"),
        None => bail!("it closed the connection"),
    })
}

/// Connects to the primary, and says where this replica is.
async fn join(hub: &Arc<Hub>, options: &nova_client::Options) -> anyhow::Result<Joined> {
    let (mut writer, messages, answer, knows_checksum) = ask_to_join(hub, options).await?;
    match answer {
        Some(Message::Continue {
            stream,
            terms,
            after,
        }) => {
            let following = Arc::clone(hub);
            tokio::task::spawn_blocking(move || following.begin_following(stream, terms, after))
                .await??;
            // If only the primary lacks it, the primary says so.
            if !knows_checksum {
                hub.note_uncompared(&hub.name, after, "this server");
            }
            Ok(Joined::Follow {
                writer,
                messages,
                after,
            })
        }
        Some(Message::Refused { refusal, text }) => {
            bail!("the primary refused with {}: {text}", refusal.code())
        }
        Some(Message::Diverged { terms, text }) => Err(DivergedFrom { terms, text }.into()),
        Some(copy @ Message::Copy { .. }) => {
            // The replica sends nothing more, which tells the primary when it may delete the copy.
            writer.shutdown().await?;
            Ok(Joined::Copy { messages, copy })
        }
        Some(_) => bail!("the primary answered JOIN with an unexpected message"),
        None => bail!("the primary closed the connection"),
    }
}

/// A planned promotion that is under way.
struct Handover {
    answer: Answer,
    /// When this replica gives up.
    until: Instant,
    /// The last change of the primary, once it said so.
    last: Option<Position>,
}

/// Follows the primary over one connection, until it ends. A planned promotion happens here, between two messages of
/// the primary. Returns a forced promotion, which has to happen once nothing is stored anymore.
async fn follow_once(
    hub: &Arc<Hub>,
    options: &nova_client::Options,
    promotions: &mut mpsc::Receiver<Promotion>,
    retarget: &mut watch::Receiver<u64>,
) -> anyhow::Result<Option<Promotion>> {
    let (writer, mut messages, mut expected) =
        match start(hub, options, promotions, retarget).await? {
            Started::Follow(writer, messages, after) => (writer, messages, after),
            Started::Ended(promotion) => return Ok(promotion),
        };
    info!(position = %expected, "following the primary");
    let confirmed = Arc::new(AtomicU64::new(expected.get()));
    let (outgoing, to_send) = mpsc::channel(WAITING_CHANGES);
    let control = outgoing.clone();
    let mut sender = Stopping(tokio::spawn(send_all(
        writer,
        to_send,
        Arc::clone(&confirmed),
    )));
    hub.note_following(|following| {
        following.connected = true;
        following.failure = None;
        following.stopped_at = None;
    });
    let (changes, to_store) = mpsc::channel(WAITING_CHANGES);
    let mut storer = Stopping(tokio::spawn(store_all(
        Arc::clone(hub),
        to_store,
        outgoing,
        Arc::clone(&confirmed),
    )));
    let mut handover: Option<Handover> = None;
    let mut check = interval(HANDOVER_CHECK);
    let next: anyhow::Result<Next> = async {
        loop {
            #[cfg(test)]
            if hub.cut_from_primary.load(Ordering::Relaxed) {
                bail!("tests cut the link to the primary");
            }
            if let Some(Handover {
                last: Some(last), ..
            }) = &handover
                && confirmed.load(Ordering::Relaxed) >= last.get()
            {
                return Ok(Next::TakeOver(handover.take().expect("a handover is under way")));
            }
            let until = handover
                .as_ref()
                .map_or_else(far_future, |handover| handover.until);
            let message = tokio::select! {
                message = timeout(PRIMARY_SILENCE, messages.next()) => message,
                ended = &mut storer.0 => {
                    let ended = ended.map_err(anyhow::Error::from).and_then(|ended| ended);
                    return Ok(Next::StorerEnded(ended));
                }
                Some(promotion) = promotions.recv() => {
                    if promotion.force {
                        return Ok(Next::Promote(promotion));
                    }
                    ask_to_take_over(promotion, &mut handover, &control).await?;
                    continue;
                }
                _ = retarget.changed(), if handover.is_none() => return Ok(Next::Ended),
                () = sleep_until(until), if handover.is_some() => {
                    give_up(handover.take().expect("a handover is under way"), &control).await?;
                    continue;
                }
                _ = check.tick(), if handover.as_ref().is_some_and(|handover| handover.last.is_some()) => continue,
            };
            let message = message.context("the primary sent nothing for 10 seconds")??;
            if !take_message(hub, message, &mut expected, &mut handover, &changes).await? {
                return Ok(Next::Ended);
            }
        }
    }
    .await;
    // However the connection ends, what arrived is stored, and nothing after it, before this replica takes over or
    // joins again. Changes that were still being stored when it joins again would arrive once more after the position
    // that JOIN reads, and be stored twice.
    let all_stored = match &next {
        Ok(Next::StorerEnded(_)) => Ok(()),
        _ => store_rest(changes, &mut storer).await?,
    };
    match next {
        Ok(Next::TakeOver(handover)) => {
            all_stored?;
            // This runs to its end before this replica can join a primary again: following is one loop, and the next
            // JOIN only comes once this function returned. So an old primary that restarted while this one stores its
            // term never sees it follow again in the old term while it can still become the primary, and a JOIN in the
            // old term proves that it didn't.
            take_over(hub, handover.answer, control, &mut sender).await
        }
        Ok(Next::Promote(promotion)) => {
            note_unstored(all_stored);
            Ok(Some(promotion))
        }
        Ok(Next::Ended) => all_stored.map(|()| None),
        Ok(Next::StorerEnded(ended)) => ended.map(|()| None),
        Err(error) => {
            note_unstored(all_stored);
            Err(error)
        }
    }
}

/// Takes what the primary sent. Returns `false` once the connection ended, or the storer did, which says why.
async fn take_message(
    hub: &Hub,
    message: Option<Message>,
    expected: &mut Position,
    handover: &mut Option<Handover>,
    changes: &mpsc::Sender<Vec<Vec<u8>>>,
) -> anyhow::Result<bool> {
    match message {
        Some(Message::Changes { before, payloads }) => {
            ensure!(
                before == *expected,
                "the primary sent changes after {before}, but this replica expected them after {expected}"
            );
            *expected = expected.after(payloads.len() as u64);
            return Ok(changes.send(payloads).await.is_ok());
        }
        Some(Message::State(state)) => hub.note_primary(state),
        Some(Message::Last(last)) => {
            if let Some(handover) = handover {
                ensure!(
                    last == *expected,
                    "the primary handed over at {last}, but sent changes up to {expected}"
                );
                hub.note_step(|| format!("replica: LAST {last}"));
                handover.last = Some(last);
            }
        }
        Some(Message::Refused { refusal, text }) => {
            bail!("the primary stopped with {}: {text}", refusal.code())
        }
        Some(_) => bail!("the primary sent an unexpected message"),
        None => return Ok(false),
    }
    Ok(true)
}

/// Logs that the last changes of the primary weren't stored, after something else went wrong.
fn note_unstored(stored: anyhow::Result<()>) {
    if let Err(error) = stored {
        warn!(
            error = format!("{error:#}"),
            "the last changes of the primary weren't stored"
        );
    }
}

/// How following the primary over one connection ends.
enum Next {
    /// The connection ended, or the voters chose another primary.
    Ended,
    /// The storer ended, with what went wrong if anything did.
    StorerEnded(anyhow::Result<()>),
    /// This replica has the primary's last change, and takes over.
    TakeOver(Handover),
    /// A forced promotion, which happens once what arrived is stored.
    Promote(Promotion),
}

/// Stores what arrived, and nothing after it.
async fn store_rest(
    changes: mpsc::Sender<Vec<Vec<u8>>>,
    storer: &mut Stopping<anyhow::Result<()>>,
) -> Result<anyhow::Result<()>, tokio::task::JoinError> {
    drop(changes);
    (&mut storer.0).await
}

/// How a connection to the primary begins.
enum Started {
    /// The changes of the primary follow the given position.
    Follow(Writer, Messages<Reader>, Position),
    /// The connection ended with a copy, or a forced promotion arrived first.
    Ended(Option<Promotion>),
}

/// Connects to the primary, and receives a copy if it sends one. Until the changes come, only a forced promotion can
/// happen.
async fn start(
    hub: &Arc<Hub>,
    options: &nova_client::Options,
    promotions: &mut mpsc::Receiver<Promotion>,
    retarget: &mut watch::Receiver<u64>,
) -> anyhow::Result<Started> {
    let joining = join(hub, options);
    tokio::pin!(joining);
    // Connecting can take long.
    let joined = loop {
        tokio::select! {
            joined = &mut joining => break joined?,
            Some(promotion) = promotions.recv() => {
                if promotion.force {
                    return Ok(Started::Ended(Some(promotion)));
                }
                promotion.into_answer().send(Err(hub.unreachable()));
            }
            _ = retarget.changed() => return Ok(Started::Ended(None)),
        }
    };
    let (mut messages, copy) = match joined {
        Joined::Follow {
            writer,
            messages,
            after,
        } => return Ok(Started::Follow(writer, messages, after)),
        Joined::Copy { messages, copy } => (messages, copy),
    };
    let receiving = copy::receive_copy(hub, &mut messages, copy);
    tokio::pin!(receiving);
    loop {
        tokio::select! {
            received = &mut receiving => return received.map(|()| Started::Ended(None)),
            Some(promotion) = promotions.recv() => {
                // A person may go on with the old data, which the copy doesn't replace meanwhile. The copy ends here. So
                // does a copy that this replica asked for only because a segment can't be read: it can take over with
                // its own data then, also when the voters elect it.
                if promotion.old_data || hub.asks_for_lost() {
                    return Ok(Started::Ended(Some(promotion)));
                }
                promotion.into_answer().send(Err(Refusal::new(
                    "COPY_INCOMPLETE",
                    "this replica is receiving a new copy of the data, and can't be promoted until it is complete",
                )));
            }
        }
    }
}

/// Asks the primary to hand over, unless that happens already.
async fn ask_to_take_over(
    promotion: Promotion,
    handover: &mut Option<Handover>,
    control: &mpsc::Sender<Message>,
) -> anyhow::Result<()> {
    if handover.is_some() {
        promotion.into_answer().send(Err(Refusal::new(
            "PROMOTE_FAILED",
            "a promotion is under way already",
        )));
        return Ok(());
    }
    info!("asking the primary to hand over");
    control.send(Message::TakeOver).await?;
    *handover = Some(Handover {
        answer: promotion.into_answer(),
        until: Instant::now() + TAKE_OVER_TIME,
        last: None,
    });
    Ok(())
}

/// Tells the primary that this replica doesn't take over, since its last changes didn't come in time.
async fn give_up(handover: Handover, control: &mpsc::Sender<Message>) -> anyhow::Result<()> {
    warn!("the primary didn't send its last changes in time, so this replica gives up taking over");
    let text = "the replica gave up taking over".to_owned();
    control
        .send(Message::Refused {
            refusal: nova_replication::Refusal::Failed,
            text,
        })
        .await?;
    handover.answer.send(Err(Refusal::new(
        "PROMOTE_FAILED",
        format!(
            "the primary didn't send its last changes within {} seconds, so this replica gave up. The primary accepts \
             writes again",
            TAKE_OVER_TIME.as_secs()
        ),
    )));
    Ok(())
}

/// How often a replica that takes over looks whether it has stored the last change.
const HANDOVER_CHECK: Duration = Duration::from_millis(10);

fn far_future() -> Instant {
    Instant::now() + Duration::from_secs(86_400)
}

/// Becomes the primary once every change of the old one is stored, tells it, and answers.
async fn take_over(
    hub: &Arc<Hub>,
    answer: Answer,
    control: mpsc::Sender<Message>,
    sender: &mut Stopping<anyhow::Result<()>>,
) -> anyhow::Result<Option<Promotion>> {
    hub.note_step(|| "replica: the last change is stored, so it stands".to_owned());
    // With failover on, the voters choose the term, now that the primary gave up its lease.
    let elected = if hub.failover_promotes() {
        match hub.stand(false).await {
            Ok(elected) => {
                hub.note_step(|| format!("replica: elected in term {}", elected.0));
                Some(elected)
            }
            Err(refusal) => {
                warn!(%refusal, "the voters didn't elect this replica, so it doesn't take over");
                let text = "the voters didn't elect the replica".to_owned();
                let refused = nova_replication::Refusal::Failed;
                let _ = control
                    .send(Message::Refused {
                        refusal: refused,
                        text,
                    })
                    .await;
                answer.send(Err(refusal));
                return Ok(None);
            }
        }
    } else {
        None
    };
    let promoted = {
        let hub = Arc::clone(hub);
        tokio::task::spawn_blocking(move || hub.become_primary(elected)).await?
    };
    let term = match promoted {
        Ok(term) => term,
        Err(error) => {
            // The voters needn't wait for a lease that this server can't use.
            hub.release_lease();
            answer.send(Err(Refusal::new("PROMOTE_FAILED", format!("{error:#}"))));
            return Err(error);
        }
    };
    hub.note_step(|| "replica: promoted".to_owned());
    let terms = hub.lock_state().terms.clone();
    // The old primary refuses writes from now on. If it doesn't hear it, it does so anyway, since it handed over.
    if control.send(Message::Replaced(terms)).await.is_ok() {
        drop(control);
        let _ = timeout(Duration::from_secs(5), &mut sender.0).await;
    }
    answer.send(Ok(promoted_message(&term)));
    Ok(None)
}

/// Reads how the primary answers JOIN. While it makes a copy, it says every second that it is still there.
async fn answer<R: AsyncRead + Unpin>(
    hub: &Hub,
    messages: &mut Messages<R>,
) -> anyhow::Result<Option<Message>> {
    loop {
        let next = timeout(PRIMARY_SILENCE, messages.next()).await;
        match next.context("the primary didn't answer JOIN")?? {
            Some(Message::State(state)) => {
                hub.note_primary(state);
            }
            answer => return Ok(answer),
        }
    }
}

/// Aborts a task once it is dropped, so that none outlives its connection.
struct Stopping<T>(JoinHandle<T>);

impl<T> Drop for Stopping<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Stores the changes that arrive, in order, and says how far they are on the disk. Takes all that wait at once, so
/// that they need one synchronization.
async fn store_all(
    hub: Arc<Hub>,
    mut changes: mpsc::Receiver<Vec<Vec<u8>>>,
    outgoing: mpsc::Sender<Message>,
    confirmed: Arc<AtomicU64>,
) -> anyhow::Result<()> {
    while let Some(mut payloads) = changes.recv().await {
        while let Ok(more) = changes.try_recv() {
            payloads.extend(more);
        }
        let storing = Arc::clone(&hub);
        let stored = tokio::task::spawn_blocking(move || {
            // Tests make the disk slow here, where an aborted task can't stop it.
            #[cfg(test)]
            while storing.store_paused.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(10));
            }
            #[cfg(test)]
            std::thread::sleep(Duration::from_millis(
                storing.store_delay_ms.load(Ordering::Relaxed),
            ));
            #[cfg(test)]
            let failed = match storing.store_fails.load(Ordering::Relaxed) {
                1 => Some(nova_engine::EngineError::RuleLimit),
                2 => Some(nova_engine::EngineError::DiskFull(0)),
                _ => None,
            };
            #[cfg(not(test))]
            let failed = None;
            let stored = failed.map_or_else(|| storing.engine.apply_changes(&payloads), Err);
            stored.map_err(|error| {
                if error.needs_copy() {
                    let after = storing.engine.replication_position().unwrap_or(0);
                    anyhow::Error::new(RefusedChange {
                        after,
                        code: error.code(),
                        text: error.to_string(),
                    })
                } else {
                    anyhow::Error::new(error)
                }
            })
        })
        .await?;
        let position = stored.context("can't store what the primary sent")?;
        confirmed.store(position, Ordering::Relaxed);
        forget_refusal_before(&hub, position).await;
        if outgoing
            .send(Message::Confirm(Position::new(position)))
            .await
            .is_err()
        {
            break;
        }
    }
    Ok(())
}

/// Forgets a refused change once the replica stored one after it: the next refusal asks for a copy at once again.
async fn forget_refusal_before(hub: &Arc<Hub>, position: u64) {
    let is_past = hub
        .lock_following()
        .refused
        .as_ref()
        .is_some_and(|refused| position > refused.after);
    if is_past {
        forget_refusal(hub, "this replica follows past the change that it refused").await;
    }
}

/// Deletes the note of a refused change, if there is one.
async fn forget_refusal(hub: &Arc<Hub>, why: &'static str) {
    if hub.lock_following().refused.is_none() {
        return;
    }
    let directory = hub.directory().to_owned();
    let removed = tokio::task::spawn_blocking(move || Refused::remove(&directory)).await;
    match removed
        .map_err(anyhow::Error::from)
        .and_then(|removed| removed)
    {
        Ok(()) => {
            info!("{why}, so it forgets the change that it refused");
            hub.note_following(|following| following.refused = None);
        }
        // It is tried again with the next change, or at the next start.
        Err(error) => warn!(
            error = format!("{error:#}"),
            "can't delete the note of a refused change"
        ),
    }
}

/// Sends messages to the primary, and says every second how far this replica has stored the changes.
async fn send_all(
    mut writer: impl AsyncWrite + Unpin,
    mut messages: mpsc::Receiver<Message>,
    confirmed: Arc<AtomicU64>,
) -> anyhow::Result<()> {
    let mut beat = interval(BEAT);
    loop {
        let message = tokio::select! {
            message = messages.recv() => match message {
                Some(message) => message,
                None => return Ok(()),
            },
            _ = beat.tick() => Message::Confirm(Position::new(confirmed.load(Ordering::Relaxed))),
        };
        send(&mut writer, &message).await?;
    }
}
