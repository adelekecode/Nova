//! What a replica does: it connects to its primary, and stores the changes that arrive, in order.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, bail, ensure};
use nova_replication::{Message, Position};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, watch},
    task::JoinHandle,
    time::{interval, sleep, timeout},
};
use tracing::{info, warn};

use super::{
    BEAT, Hub, PRIMARY_SILENCE, copy,
    frames::{Messages, send},
};

/// The first pause before connecting again, which doubles after each failure up to [`MAX_PAUSE`].
const FIRST_PAUSE: Duration = Duration::from_secs(1);
const MAX_PAUSE: Duration = Duration::from_secs(10);
/// How many messages of changes wait to be stored at most. The primary waits beyond that.
const WAITING_CHANGES: usize = 4;

/// Follows the primary until the server shuts down. Connects again after a failure.
pub async fn follow(hub: Arc<Hub>, mut shutdown: watch::Receiver<bool>) {
    let Some(options) = hub.follow.clone() else {
        return;
    };
    let mut pause = FIRST_PAUSE;
    loop {
        let result = tokio::select! {
            result = follow_once(&hub, &options) => result,
            _ = shutdown.changed() => return,
        };
        hub.note_following(|following| following.connected = false);
        if hub.has_copy() {
            return;
        }
        match result {
            Ok(()) => pause = FIRST_PAUSE,
            Err(error) => {
                let error = format!("{error:#}");
                warn!(%error, "can't follow the primary");
                hub.note_following(|following| following.failure = Some(error));
            }
        }
        tokio::select! {
            () = sleep(pause) => {}
            _ = shutdown.changed() => return,
        }
        pause = (pause * 2).min(MAX_PAUSE);
    }
}

/// Follows the primary over one connection, until it ends.
async fn follow_once(hub: &Arc<Hub>, options: &nova_client::Options) -> anyhow::Result<()> {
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
    let mut expected = match answer(hub, &mut messages).await? {
        Some(Message::Continue {
            stream,
            terms,
            after,
        }) => {
            let hub = Arc::clone(hub);
            tokio::task::spawn_blocking(move || hub.begin_following(stream, terms, after))
                .await??;
            after
        }
        Some(Message::Refused { refusal, text }) => {
            bail!("the primary refused with {}: {text}", refusal.code())
        }
        Some(copy @ Message::Copy { .. }) => {
            // The replica sends nothing more, which tells the primary when it may delete the copy.
            writer.shutdown().await?;
            return copy::receive_copy(hub, &mut messages, copy).await;
        }
        Some(_) => bail!("the primary answered JOIN with an unexpected message"),
        None => bail!("the primary closed the connection"),
    };
    info!(position = %expected, "following the primary");
    let confirmed = Arc::new(AtomicU64::new(expected.get()));
    let (outgoing, to_send) = mpsc::channel(WAITING_CHANGES);
    let sender = Stopping(tokio::spawn(send_all(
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
        confirmed,
    )));
    loop {
        let message = tokio::select! {
            message = timeout(PRIMARY_SILENCE, messages.next()) => message,
            ended = &mut storer.0 => return ended?,
        };
        match message.context("the primary sent nothing for 10 seconds")?? {
            Some(Message::Changes { before, payloads }) => {
                ensure!(
                    before == expected,
                    "the primary sent changes after {before}, but this replica expected them after {expected}"
                );
                expected = expected.after(payloads.len() as u64);
                if changes.send(payloads).await.is_err() {
                    return (&mut storer.0).await?;
                }
            }
            Some(Message::State(state)) => {
                hub.note_following(|following| following.primary = Some(state));
            }
            Some(Message::Last(_)) => {}
            Some(Message::Refused { refusal, text }) => {
                bail!("the primary stopped with {}: {text}", refusal.code())
            }
            Some(_) => bail!("the primary sent an unexpected message"),
            None => {
                drop(sender);
                return Ok(());
            }
        }
    }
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
                hub.note_following(|following| following.primary = Some(state));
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
        let engine = Arc::clone(&hub.engine);
        let stored = tokio::task::spawn_blocking(move || engine.apply_changes(&payloads)).await?;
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
