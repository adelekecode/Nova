//! What a primary does for one replica: it decides how the replica goes on, and then sends its durable changes as they
//! come.

use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use anyhow::{Context, bail, ensure};
use nova_engine::ChangeCursor;
use nova_replication::{
    MAX_CHANGES_BYTES, Message, Position, Refusal, Role, ServerId, StreamState, Taker, Terms,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{OwnedSemaphorePermit, watch},
    time::{Instant, interval, sleep_until, timeout},
};
use tracing::{info, warn};

use super::{
    Answer, BEAT, Hub, Lacks, PRIMARY_SILENCE, REPLICA_SILENCE, copy,
    frames::{Messages, send},
    lag::Lag,
};

/// How many bytes of payloads one message of changes has at most. Each payload is at most 32 KiB, and has a length in
/// front, so half of the limit leaves room for both.
const PAYLOAD_BYTES: usize = MAX_CHANGES_BYTES / 2;

/// Serves one replica on a connection that `REPLICATE` switched over, until it ends.
///
/// # Errors
///
/// Returns an error if the connection fails, the replica breaks the protocol, or the logs can't be read.
pub async fn serve_replica(
    reader: impl AsyncRead + Unpin,
    mut writer: impl AsyncWrite + Unpin,
    input: Vec<u8>,
    hub: Arc<Hub>,
    _place: OwnedSemaphorePermit,
    mut shutdown: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let mut messages = Messages::new(reader, input);
    let Some(Welcomed {
        server,
        name,
        after,
        answer,
    }) = welcome(&hub, &mut messages, &mut writer).await?
    else {
        return Ok(());
    };
    info!(replica = name, %after, "a replica follows");
    let _listed = hub.connect(server, name.clone(), after);
    send(&mut writer, &answer).await?;
    let engine = Arc::clone(&hub.engine);
    let found = tokio::task::spawn_blocking(move || engine.find_change(after.get())).await??;
    let mut cursor = found.context("the logs that the replica needs are gone")?;
    let mut durable = hub.durable.subscribe();
    let mut beat = interval(BEAT);
    let mut silent_until = Instant::now() + REPLICA_SILENCE;
    // When this primary had which change, to say how far the replica is behind.
    let (mut lag, mut noted_at, mut confirmed) = (Lag::default(), Instant::now(), after);
    // The last change, once this server hands over to the replica. If the connection ends then, it keeps refusing
    // writes, since it can't know whether the replica took over, unless it still holds its lease from the voters.
    let mut handed_over: Option<Position> = None;
    // Whether it gave up its lease, which it does once the replica has the last change: the voters may then elect the
    // replica at once. Given up earlier, they could elect it before the last changes arrive, which it would then lack.
    let mut released = false;
    let served: anyhow::Result<()> = async {
        loop {
            durable.mark_unchanged();
            cursor = send_changes(&hub, cursor, &mut writer).await?;
            tokio::select! {
                changed = durable.changed() => {
                    if changed.is_err() {
                        return Ok(());
                    }
                }
                _ = beat.tick() => {
                    let position = Position::new(cursor.position);
                    noted_at = beat_once(&hub, server, &mut lag, confirmed, position, &mut writer).await?;
                }
                message = messages.next() => match message? {
                    Some(Message::Confirm(position)) => {
                        confirmed = confirmed.max(position);
                        hub.confirm(server, confirmed, behind(&mut lag, confirmed, noted_at));
                        silent_until = Instant::now() + REPLICA_SILENCE;
                        if let Some(last) = handed_over && !released && confirmed >= last {
                            info!(replica = name, "the replica has the last change, so this server gives up its lease");
                            hub.release_lease();
                            released = true;
                        }
                    }
                    Some(Message::TakeOver) if handed_over.is_none() => {
                        hub.note_step(|| format!("primary: TAKEOVER from {name}"));
                        let Some(last) = begin_handover(&hub, server, &name).await? else {
                            let text = "this server isn't the primary anymore, or hands over to another replica";
                            return refuse(&mut writer, Refusal::NotPrimary, text).await;
                        };
                        info!(replica = name, %last, "a replica takes over");
                        cursor = send_changes(&hub, cursor, &mut writer).await?;
                        ensure!(
                            cursor.position == last.get(),
                            "the changes up to the handover end at {}, not at {last}",
                            cursor.position
                        );
                        send(&mut writer, &Message::Last(last)).await?;
                        hub.note_step(|| format!("primary: LAST {last} sent, {confirmed} confirmed"));
                        handed_over = Some(last);
                        #[cfg(test)]
                        crash_at(&hub, 3)?;
                        // It confirms no more writes, so the voters needn't wait for its lease to end, once the replica
                        // has everything.
                        if confirmed >= last {
                            hub.release_lease();
                            released = true;
                        }
                    }
                    Some(Message::Replaced(terms)) => {
                        let last = handed_over.context("a replica took over without asking")?;
                        note_replaced(&hub, terms, last, &name).await?;
                        // The handover is over. If this server couldn't note it, the cleanup below still runs.
                        handed_over = None;
                        return Ok(());
                    }
                    Some(Message::Refused { .. }) if handed_over.is_some() => {
                        handed_over = None;
                        handover_failed(&hub, released).await?;
                        released = false;
                    }
                    None => return Ok(()),
                    Some(_) => bail!("a replica sent a message that it can't send while it follows"),
                },
                () = sleep_until(silent_until) => bail!("the replica confirmed nothing for {REPLICA_SILENCE:?}"),
                _ = shutdown.changed() => return Ok(()),
            }
        }
    }
    .await;
    if handed_over.is_some() {
        left_during_handover(&hub, released, &name).await?;
    }
    served
}

/// Notes that the replica `name` left during its handover. Without failover, the handover runs until the replica's time
/// to take over is up, and then waits for it, or for a person. With failover on, a replica that left can't have been
/// elected while this server holds its lease.
async fn left_during_handover(hub: &Arc<Hub>, released: bool, name: &str) -> anyhow::Result<()> {
    hub.note_handover_disconnected();
    if hub.failover_promotes() {
        warn!(
            replica = name,
            released,
            "the replica left during the handover, so this server goes on: at once while it holds its lease, and \
             otherwise once the voters can't elect the replica anymore"
        );
        handover_failed(hub, released).await?;
    }
    Ok(())
}

/// Ends the connection as if the server crashed at `point` of a handover, if tests ask for it.
#[cfg(test)]
fn crash_at(hub: &Hub, point: u8) -> anyhow::Result<()> {
    if hub
        .test
        .handover_crashes_at
        .load(std::sync::atomic::Ordering::Relaxed)
        == point
    {
        bail!(super::promote::CRASH);
    }
    Ok(())
}

/// Notes that the replica `name` took over, after `last` and with `terms`, as it says.
async fn note_replaced(
    hub: &Arc<Hub>,
    terms: Terms,
    last: Position,
    name: &str,
) -> anyhow::Result<()> {
    #[cfg(test)]
    while hub
        .test
        .holds_replicas_word
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    #[cfg(test)]
    crash_at(hub, 4)?;
    let replaced = Arc::clone(hub);
    let name = name.to_owned();
    tokio::task::spawn_blocking(move || replaced.become_replaced(terms, last, &name)).await??;
    #[cfg(test)]
    hub.test
        .replicas_words
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Ok(())
}

/// Ends a handover that the replica didn't finish. Before this server gave up its lease, nobody can have taken over,
/// and it accepts writes again at once. Once it gave it up, the voters may still elect the replica, and it is the
/// primary again once they can't anymore, if they didn't.
async fn handover_failed(hub: &Arc<Hub>, released: bool) -> anyhow::Result<()> {
    #[cfg(test)]
    hub.handovers_failed
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if released {
        hub.resume_lease();
        return Ok(());
    }
    let hub = Arc::clone(hub);
    tokio::task::spawn_blocking(move || hub.end_handover()).await?
}

/// Notes when this primary had which change, and tells the replica where the stream is and what this primary's clock
/// says. Returns when it noted it.
async fn beat_once(
    hub: &Hub,
    server: ServerId,
    lag: &mut Lag,
    confirmed: Position,
    position: Position,
    writer: &mut (impl AsyncWrite + Unpin),
) -> anyhow::Result<Instant> {
    #[cfg(test)]
    crash_at(hub, 5)?;
    let clock_ms = now_ms();
    lag.note(clock_ms, position);
    let noted_at = Instant::now();
    hub.confirm(server, confirmed, behind(lag, confirmed, noted_at));
    let state = Message::State(StreamState {
        clock_ms,
        position,
        last_limit_change: Position::new(hub.engine.last_limit_change()),
        default_limit_ms: super::fit::limit_ms(hub.engine.default_retention()),
    });
    send(writer, &state).await?;
    Ok(noted_at)
}

/// A replica that may follow, once it gets the answer to its JOIN.
struct Welcomed {
    server: ServerId,
    name: String,
    after: Position,
    answer: Message,
}

/// Reads the JOIN of a replica and decides how it continues. Returns `None` when the replica got a copy or a refusal
/// instead, or left.
async fn welcome<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    hub: &Arc<Hub>,
    messages: &mut Messages<R>,
    writer: &mut W,
) -> anyhow::Result<Option<Welcomed>> {
    let join = match timeout(PRIMARY_SILENCE, messages.next()).await {
        Ok(Ok(Some(Message::Join(join)))) => join,
        Ok(Ok(Some(Message::Successor {
            stream,
            terms,
            name,
        }))) => {
            let replacing = Arc::clone(hub);
            let successor = name.clone();
            let answer = tokio::task::spawn_blocking(move || {
                replacing.become_replaced_by_successor(stream, terms, &successor)
            })
            .await??;
            match answer {
                Ok(last) => send(writer, &Message::Confirm(last)).await?,
                Err((refusal, text)) => {
                    warn!(
                        primary = name,
                        text, "refused a server that says it took over"
                    );
                    refuse(writer, refusal, &text).await?;
                }
            }
            return Ok(None);
        }
        Ok(Ok(None)) => return Ok(None),
        Ok(Err(error)) => return Err(error),
        Ok(Ok(Some(_))) => bail!("a replica began with another message than JOIN"),
        Err(_) => bail!("a replica sent no JOIN"),
    };
    let (server, name) = (join.server, join.name.clone());
    if hub.role() == Role::HandingOver {
        let (resuming, asked) = (Arc::clone(hub), join.clone());
        let resumed = tokio::task::spawn_blocking(move || resuming.resume_for(&asked)).await??;
        if let Err(text) = resumed {
            warn!(replica = name, text, "refused a replica");
            return refuse(writer, Refusal::NotPrimary, &text)
                .await
                .map(|()| None);
        }
    }
    match hub.decide(join).await? {
        Answer::Continue {
            stream,
            terms,
            after,
            lacks_checksum,
        } => {
            if let Some(lacks) = lacks_checksum {
                let lacks = match lacks {
                    Lacks::Primary => "this server",
                    Lacks::Replica => "the replica",
                };
                hub.note_uncompared(&name, after, lacks);
            }
            Ok(Some(Welcomed {
                server,
                name,
                after,
                answer: Message::Continue {
                    stream,
                    terms,
                    after,
                },
            }))
        }
        Answer::Copy => {
            info!(
                replica = name,
                "a replica needs a copy of the whole database"
            );
            copy::send_copy(hub, messages, writer).await.map(|()| None)
        }
        Answer::Refuse(Refusal::Diverged) => {
            let text = "the replica has changes that this primary doesn't";
            warn!(replica = name, text, "refused a replica");
            // The replica learns where the histories split from the terms.
            let terms = hub.lock_state().terms.clone();
            let text = text.to_owned();
            send(writer, &Message::Diverged { terms, text })
                .await
                .map(|()| None)
        }
        Answer::Refuse(refusal) => {
            let text = match refusal {
                Refusal::Diverged => "the replica has changes that this primary doesn't".to_owned(),
                Refusal::OtherStream => "the replica belongs to another stream".to_owned(),
                Refusal::TooOld => format!(
                    "this primary runs Nova {}, whose logs this replica can't read. Upgrade the replica: replicas are \
                     upgraded before their primary. It keeps its data, and follows by itself once it runs this version \
                     or a later one",
                    crate::VERSION
                ),
                _ => "the replica can't follow this primary".to_owned(),
            };
            refuse(writer, refusal, &text).await.map(|()| None)
        }
    }
}

/// Stops accepting writes to hand over to the replica `server`, named `name`, and returns the last change. Returns `None`
/// if this server isn't the primary.
async fn begin_handover(
    hub: &Arc<Hub>,
    server: ServerId,
    name: &str,
) -> anyhow::Result<Option<Position>> {
    let to = Taker {
        server,
        name: name.to_owned(),
    };
    let handing_over = Arc::clone(hub);
    let last =
        tokio::task::spawn_blocking(move || handing_over.begin_handover_to(Some(to))).await??;
    #[cfg(test)]
    if last.is_some() {
        crash_at(hub, 2)?;
    }
    Ok(last)
}

/// Returns how many milliseconds a replica that confirmed a position is behind. Up to date, it is behind by nothing.
fn behind(lag: &mut Lag, confirmed: Position, noted_at: Instant) -> u64 {
    let is_behind = lag.last_position().is_some_and(|last| confirmed < last);
    let since = if is_behind {
        noted_at.elapsed()
    } else {
        Duration::ZERO
    };
    lag.behind_ms(
        confirmed,
        u64::try_from(since.as_millis()).unwrap_or(u64::MAX),
    )
}

/// Sends every durable change after the cursor, and returns where the next one begins.
async fn send_changes(
    hub: &Arc<Hub>,
    mut cursor: ChangeCursor,
    writer: &mut (impl AsyncWrite + Unpin),
) -> anyhow::Result<ChangeCursor> {
    loop {
        let engine = Arc::clone(&hub.engine);
        let read = tokio::task::spawn_blocking(move || {
            let mut payloads = Vec::new();
            engine
                .read_changes(&mut cursor, PAYLOAD_BYTES, &mut payloads)
                .map(|()| (cursor, payloads))
        });
        let before = Position::new(cursor.position);
        let (next, payloads) = read.await??;
        if payloads.is_empty() {
            return Ok(next);
        }
        send(writer, &Message::Changes { before, payloads }).await?;
        cursor = next;
    }
}

pub(super) async fn refuse(
    writer: &mut (impl AsyncWrite + Unpin),
    refusal: Refusal,
    text: &str,
) -> anyhow::Result<()> {
    warn!(code = refusal.code(), text, "refused a replica");
    let text = text.to_owned();
    send(writer, &Message::Refused { refusal, text }).await
}

pub(super) fn now_ms() -> i64 {
    let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    since.map_or(0, |since| {
        i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
    })
}
