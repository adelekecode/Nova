//! What a primary does for one replica: it decides how the replica goes on, and then sends its durable changes as they
//! come.

use std::{sync::Arc, time::SystemTime};

use anyhow::{Context, bail};
use nova_engine::ChangeCursor;
use nova_replication::{MAX_CHANGES_BYTES, Message, Position, Refusal, StreamState};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{OwnedSemaphorePermit, watch},
    time::{Instant, interval, sleep_until, timeout},
};
use tracing::{info, warn};

use super::{
    Answer, BEAT, Hub, PRIMARY_SILENCE, REPLICA_SILENCE, copy,
    frames::{Messages, send},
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
    let join = match timeout(PRIMARY_SILENCE, messages.next()).await {
        Ok(Ok(Some(Message::Join(join)))) => join,
        Ok(Ok(None)) => return Ok(()),
        Ok(Err(error)) => return Err(error),
        Ok(Ok(Some(_))) => bail!("a replica began with another message than JOIN"),
        Err(_) => bail!("a replica sent no JOIN"),
    };
    let (server, name) = (join.server, join.name.clone());
    let (stream, terms, after) = match hub.decide(join).await? {
        Answer::Continue {
            stream,
            terms,
            after,
        } => (stream, terms, after),
        Answer::Copy => {
            info!(
                replica = name,
                "a replica needs a copy of the whole database"
            );
            return copy::send_copy(&hub, &mut messages, &mut writer).await;
        }
        Answer::Refuse(refusal) => {
            let text = match refusal {
                Refusal::Diverged => "the replica has changes that this primary doesn't",
                Refusal::OtherStream => "the replica belongs to another stream",
                _ => "the replica can't follow this primary",
            };
            return refuse(&mut writer, refusal, text).await;
        }
    };
    info!(replica = name, %after, "a replica follows");
    let _listed = hub.connect(server, name, after);
    send(
        &mut writer,
        &Message::Continue {
            stream,
            terms,
            after,
        },
    )
    .await?;
    let engine = Arc::clone(&hub.engine);
    let found = tokio::task::spawn_blocking(move || engine.find_change(after.get())).await??;
    let mut cursor = found.context("the logs that the replica needs are gone")?;
    let mut durable = hub.durable.subscribe();
    let mut beat = interval(BEAT);
    let mut silent_until = Instant::now() + REPLICA_SILENCE;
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
                let state = Message::State(StreamState {
                    clock_ms: now_ms(),
                    position: Position::new(cursor.position),
                    last_limit_change: Position::new(hub.engine.last_limit_change()),
                    default_limit_ms: 0,
                });
                send(&mut writer, &state).await?;
            }
            message = messages.next() => match message? {
                Some(Message::Confirm(position)) => {
                    hub.confirm(server, position);
                    silent_until = Instant::now() + REPLICA_SILENCE;
                }
                None => return Ok(()),
                Some(_) => bail!("a replica sent a message that it can't send while it follows"),
            },
            () = sleep_until(silent_until) => bail!("the replica confirmed nothing for {REPLICA_SILENCE:?}"),
            _ = shutdown.changed() => return Ok(()),
        }
    }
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
