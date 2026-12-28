//! How a server that became the primary tells the one that it followed before, which may not know.
//!
//! A replica that takes over tells its primary with `REPLACED`, on the connection over which it asked. If that
//! connection breaks first, the old primary can't know whether the replica took over: it waits, closed for writes, also
//! after a restart. So the new primary calls it with `SUCCESSOR` until it answers, and only then forgets its address.
//! The call only ends a wait: a primary that never began to hand over refuses it and goes on writing, since a copy of a
//! replica's disk promoted elsewhere has the same stream and fitting terms. The new primary then says that two servers
//! accept writes, and calls on, at most once a minute, until a person sent `REPLICA OF` to one of them. If it can't ask
//! the old one, or the old one is an older build, it says that it doesn't know whether that one accepts writes. With
//! automatic failover on, the voters decide.

use std::{sync::Arc, time::Duration};

use nova_replication::{Message, Refusal, Role, StreamId, Terms};
use tokio::{
    sync::watch,
    time::{sleep, timeout},
};
use tracing::{debug, info, warn};

use super::{
    Hub, OldPrimary, PRIMARY_SILENCE,
    frames::{Messages, send},
};

/// How long a new primary waits after its first call to the old one. The pause doubles up to [`MAX_PAUSE`], and starts
/// again at a start of the server or a new takeover.
const FIRST_PAUSE: Duration = Duration::from_secs(1);
const MAX_PAUSE: Duration = Duration::from_secs(60);
/// The first version of the protocol that has `SUCCESSOR`.
pub(super) const SUCCESSOR_VERSION: u32 = 2;

/// The primary that a new one followed before it took over.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Predecessor {
    /// The term in which this server took over.
    pub term: u64,
    pub address: String,
    pub stream: StreamId,
    pub terms: Terms,
}

/// What a call to the old primary found.
#[derive(Debug, Eq, PartialEq)]
pub(super) enum Called {
    /// It knows now, or knew already, that another server took over.
    Knows(String),
    /// It can't answer now. The next call may get through.
    Again(String),
    /// It is the primary and accepts writes, since it never began to hand over. A person decides.
    StillPrimary(String),
    /// Nobody could ask it, or it is an older build that can't be told, so whether it accepts writes isn't known. That
    /// may change, as when a certificate is replaced or the old one upgraded, so the calls go on.
    Unknown(String),
    /// It waits, so it accepts no writes, but its history doesn't fit this server's. A person decides.
    Refuses(String),
}

/// Calls the server that this primary followed before it took over, until that one answers for good, or until the
/// server shuts down.
pub async fn announce(hub: Arc<Hub>, mut shutdown: watch::Receiver<bool>) {
    // The takeover that the calls are for, and whether they ended for it in this process. The next start calls again.
    let mut current: Option<(u64, String)> = None;
    let mut ended = false;
    let mut pause = FIRST_PAUSE;
    loop {
        // The state's lock is held while the state is written, so it isn't waited for on this thread.
        let predecessor = if hub.role() == Role::Primary && !hub.failover_promotes() {
            let asking = Arc::clone(&hub);
            tokio::task::spawn_blocking(move || asking.predecessor())
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        let takeover = predecessor
            .as_ref()
            .map(|predecessor| (predecessor.term, predecessor.address.clone()));
        if takeover != current {
            // A new takeover, or none: the calls begin afresh.
            current = takeover;
            ended = false;
            pause = FIRST_PAUSE;
            hub.note_old_primary(None);
        }
        // Calls that the old primary can't answer yet come with pauses that grow.
        let mut wait = FIRST_PAUSE;
        if let Some(predecessor) = predecessor.filter(|_| !ended) {
            let called = call(&hub, &predecessor).await;
            let again = heed(&hub, &predecessor, called, pause == FIRST_PAUSE).await;
            ended = !again;
            if again {
                wait = pause;
                pause = next_pause(&hub, pause);
            }
        }
        tokio::select! {
            () = sleep(wait) => {}
            _ = shutdown.changed() => return,
        }
    }
}

/// Logs and notes what a call to the old primary found, the first for this takeover if `first`. Returns whether to
/// call again.
async fn heed(hub: &Arc<Hub>, predecessor: &Predecessor, called: Called, first: bool) -> bool {
    let address = predecessor.address.as_str();
    match called {
        Called::Knows(answer) => {
            info!(
                old_primary = address,
                answer, "the old primary knows that this server took over"
            );
            forget(hub, predecessor.term).await;
            false
        }
        Called::Again(why) => {
            // Whether it accepts writes is still unknown, but the reason noted before may be out of date.
            if let Some((address, _)) = hub.old_primary_unknown() {
                hub.note_old_primary(Some(OldPrimary::Unknown {
                    address,
                    why: why.clone(),
                }));
            }
            // One line for a takeover, not one for each call.
            if first {
                warn!(
                    old_primary = address,
                    why,
                    "can't tell the old primary that this server took over yet. It calls again, with pauses \
                     that grow to a minute"
                );
            } else {
                debug!(
                    old_primary = address,
                    why, "the old primary doesn't know yet"
                );
            }
            true
        }
        Called::StillPrimary(why) => {
            // Said once. It calls on only to notice when a person ended it.
            if hub.old_primary_writes().is_none() {
                warn!(
                    old_primary = address,
                    why,
                    "the old primary still accepts writes, since it never began to hand over: two servers \
                     accept writes. REPLICA OF there, naming this server, ends that"
                );
                hub.note_old_primary(Some(OldPrimary::Writes(predecessor.address.clone())));
            }
            true
        }
        Called::Unknown(why) => {
            if hub
                .old_primary_unknown()
                .is_none_or(|(_, said)| said != why)
            {
                warn!(
                    old_primary = address,
                    why,
                    "can't tell the old primary that this server took over, so it isn't known whether it \
                     still accepts writes. It calls again; REPLICA OF there, naming this server, makes sure"
                );
            }
            hub.note_old_primary(Some(OldPrimary::Unknown {
                address: predecessor.address.clone(),
                why,
            }));
            true
        }
        Called::Refuses(why) => {
            warn!(
                old_primary = address,
                why,
                "the old primary waits, so it refuses writes, but it can't follow this server. A person \
                 decides, with REPLICA OF there"
            );
            hub.note_old_primary(None);
            false
        }
    }
}

/// Stores that the old primary knows that this server took over in `term`, so that it isn't called again.
async fn forget(hub: &Arc<Hub>, term: u64) {
    let forgetting = Arc::clone(hub);
    match tokio::task::spawn_blocking(move || forgetting.forget_predecessor(term)).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => warn!(
            error = format!("{error:#}"),
            "can't store that the old primary knows"
        ),
        Err(error) => warn!(%error, "can't store that the old primary knows"),
    }
    hub.note_old_primary(None);
}

/// The pause after `pause`: twice as long, up to [`MAX_PAUSE`].
fn next_pause(hub: &Hub, pause: Duration) -> Duration {
    #[cfg(test)]
    let most = match hub
        .test
        .call_pause_ms
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        0 => MAX_PAUSE,
        ms => Duration::from_millis(ms),
    };
    #[cfg(not(test))]
    let (most, _) = (MAX_PAUSE, hub);
    (pause * 2).min(most)
}

/// Tells the old primary once that this server took over.
pub(super) async fn call(hub: &Arc<Hub>, predecessor: &Predecessor) -> Called {
    #[cfg(test)]
    if hub
        .test
        .successor_cant_connect
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        return Called::Unknown("a test makes the address unusable".to_owned());
    }
    // A password or certificate file that can't be read now may be replaced, so this isn't final.
    let options = match (hub.connect)(&predecessor.address) {
        Ok(options) => options,
        Err(error) => return Called::Unknown(format!("its address can't be used: {error:#}")),
    };
    let (_, highest) = hub.versions();
    // Terms that rise far reach only a build that can read them. An older one refuses, as one without SUCCESSOR does.
    let lowest = if predecessor.terms.rise_far() {
        super::FAR_TERMS_VERSION
    } else {
        SUCCESSOR_VERSION
    };
    if highest < lowest {
        return Called::Unknown(format!(
            "this server speaks no version of replication from {lowest} on, which SUCCESSOR needs here"
        ));
    }
    let request = format!("REPLICATE {lowest} {highest}\n");
    let switched = match options.switch_protocol(&request).await {
        Ok(switched) => switched,
        Err(error) => return Called::Again(format!("{error}")),
    };
    let answer = switched.answer;
    if !answer.starts_with("OK ") {
        return refused_at_start(answer);
    }
    let mut writer = switched.writer;
    let successor = Message::Successor {
        stream: predecessor.stream,
        terms: predecessor.terms.clone(),
        name: hub.name.clone(),
    };
    if let Err(error) = send(&mut writer, &successor).await {
        return Called::Again(format!("{error:#}"));
    }
    let mut messages = Messages::new(switched.reader, switched.input);
    match timeout(PRIMARY_SILENCE, messages.next()).await {
        Ok(Ok(Some(Message::Confirm(last)))) => {
            Called::Knows(format!("it refuses writes now; its last change is {last}"))
        }
        Ok(Ok(Some(Message::Refused { refusal, text }))) => match refusal {
            // Only a server that waits answers so, after it refused if it is the primary.
            Refusal::Diverged | Refusal::OtherStream => {
                Called::Refuses(format!("{}: {text}", refusal.code()))
            }
            Refusal::StillPrimary => Called::StillPrimary(text),
            _ => Called::Again(format!("{}: {text}", refusal.code())),
        },
        Ok(Ok(Some(_))) => Called::Again("it answered with an unexpected message".to_owned()),
        Ok(Ok(None)) => Called::Again("it closed the connection".to_owned()),
        Ok(Err(error)) => Called::Again(format!("{error:#}")),
        Err(_) => Called::Again("it didn't answer".to_owned()),
    }
}

/// What it means that the old primary refused `REPLICATE`.
fn refused_at_start(answer: String) -> Called {
    if answer.contains("REPLICATION_VERSION") {
        // An older build lets no new primary in, and stores no handover, so it may accept writes. It learns it once it
        // is upgraded, or from a person.
        return Called::Unknown(format!("it is an older build: {answer}"));
    }
    if answer.contains("NOT_PRIMARY") && !answer.contains("handing over") {
        // It is a replica or was replaced already: it accepts no writes, and knows of a primary.
        return Called::Knows(answer);
    }
    Called::Again(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_at_the_start_says_whether_to_call_again() {
        let refused = |answer: &str| refused_at_start(answer.to_owned());
        assert!(matches!(
            refused("ERR REPLICATION_VERSION the replica speaks version 2"),
            Called::Unknown(_)
        ));
        assert!(matches!(
            refused("ERR NOT_PRIMARY this server is replaced; connect to b"),
            Called::Knows(_)
        ));
        assert!(matches!(
            refused("ERR NOT_PRIMARY this server is handing over"),
            Called::Again(_)
        ));
        assert!(matches!(
            refused("ERR TOO_MANY_REPLICAS 32 replicas are connected already"),
            Called::Again(_)
        ));
    }
}
