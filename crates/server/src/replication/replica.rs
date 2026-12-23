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
    frames::{Messages, send},
    promote::{Answer, Promotion, TAKE_OVER_TIME, promoted_message},
};
use crate::commands::Refusal;

/// The first pause before connecting again, which doubles after each failure up to [`MAX_PAUSE`].
const FIRST_PAUSE: Duration = Duration::from_secs(1);
const MAX_PAUSE: Duration = Duration::from_secs(10);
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
    loop {
        while hub.follow_options().is_none() || hub.role() != Role::Replica {
            tokio::select! {
                changed = retarget.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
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
        let result = tokio::select! {
            result = follow_once(hub, &options, promotions, retarget) => result,
            _ = shutdown.changed() => return,
        };
        hub.note_following(|following| following.connected = false);
        if hub.has_copy() {
            return;
        }
        match result {
            Ok(None) => pause = FIRST_PAUSE,
            Ok(Some(promotion)) => {
                promote_now(hub, promotion).await;
            }
            Err(error) => {
                let error = format!("{error:#}");
                warn!(%error, "can't follow the primary");
                hub.note_following(|following| following.failure = Some(error));
            }
        }
        if hub.role() != Role::Replica {
            return;
        }
        // The voters chose another primary: it is likely there already.
        if retarget.has_changed().unwrap_or(false) {
            pause = FIRST_PAUSE;
            continue;
        }
        let paused = sleep(pause);
        tokio::pin!(paused);
        loop {
            tokio::select! {
                () = &mut paused => break,
                Some(promotion) = promotions.recv() => {
                    // Not connected: only a forced promotion can happen.
                    if promotion.force {
                        promote_now(hub, promotion).await;
                        if hub.role() != Role::Replica {
                            return;
                        }
                    } else {
                        promotion.into_answer().send(Err(hub.unreachable()));
                    }
                }
                _ = retarget.changed() => break,
                _ = shutdown.changed() => return,
            }
        }
        pause = (pause * 2).min(MAX_PAUSE);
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

/// Connects to the primary, says where this replica is, and returns the first answer that isn't `STATE`.
async fn ask_to_join(
    hub: &Arc<Hub>,
    options: &nova_client::Options,
) -> anyhow::Result<(Writer, Messages<Reader>, Option<Message>)> {
    let switched = options
        .switch_protocol("REPLICATE 1 1\n")
        .await
        .context("can't connect to the primary")?;
    if !switched.answer.starts_with("OK 1 ") {
        bail!("the primary refused: {}", switched.answer);
    }
    let mut writer = switched.writer;
    let join = {
        let hub = Arc::clone(hub);
        tokio::task::spawn_blocking(move || hub.join_request()).await??
    };
    send(&mut writer, &Message::Join(join)).await?;
    let mut messages = Messages::new(switched.reader, switched.input);
    let answer = answer(hub, &mut messages).await?;
    Ok((writer, messages, answer))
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
    let (_writer, _messages, answer) = ask_to_join(hub, options).await?;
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
    let (mut writer, messages, answer) = ask_to_join(hub, options).await?;
    match answer {
        Some(Message::Continue {
            stream,
            terms,
            after,
        }) => {
            let hub = Arc::clone(hub);
            tokio::task::spawn_blocking(move || hub.begin_following(stream, terms, after))
                .await??;
            Ok(Joined::Follow {
                writer,
                messages,
                after,
            })
        }
        Some(Message::Refused { refusal, text }) => {
            bail!("the primary refused with {}: {text}", refusal.code())
        }
        Some(Message::Diverged { text, .. }) => {
            bail!("the primary refused with DIVERGED: {text}")
        }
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
                // A person may go on with the old data, which the copy doesn't replace meanwhile. The copy ends here.
                if promotion.old_data {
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
    // With failover on, the voters choose the term, now that the primary gave up its lease.
    let elected = if hub.failover_promotes() {
        match hub.stand(false).await {
            Ok(elected) => Some(elected),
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
            storing.engine.apply_changes(&payloads)
        })
        .await?;
        let position = stored.context("can't store what the primary sent")?;
        confirmed.store(position, Ordering::Relaxed);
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
