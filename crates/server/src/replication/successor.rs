//! How a server that became the primary tells the one that it followed before, which may not know.
//!
//! A replica that takes over tells its primary with `REPLACED`, on the connection over which it asked. If that
//! connection breaks first, or the replica was promoted with `FORCE` while the primary was away, the old primary doesn't
//! know. It may then accept writes, if it never began to hand over, or wait without end, if it did. So the new primary
//! calls it once a second with `SUCCESSOR` until it knows, and only then forgets its address. With automatic failover
//! on, the voters tell it instead.

use std::{sync::Arc, time::Duration};

use nova_replication::{Message, Refusal, Role, StreamId, Terms};
use tokio::{
    sync::watch,
    time::{Instant, sleep, timeout},
};
use tracing::{debug, info, warn};

use super::{
    Hub, PRIMARY_SILENCE,
    frames::{Messages, send},
};

/// How long a new primary waits between two calls to the old one.
const CALL_PAUSE: Duration = Duration::from_secs(1);
/// How often a call that fails is logged as a warning at most, after the first. An old server that is gone for good
/// is called on, as it may be started again any time, but says so only once an hour.
const WARN_PAUSE: Duration = Duration::from_secs(60 * 60);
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
    /// It can't learn it this way: it is an older build, or its history doesn't fit. A person decides.
    Stop(String),
}

/// Calls the server that this primary followed before it took over, until that one knows, or until the server shuts
/// down.
pub async fn announce(hub: Arc<Hub>, mut shutdown: watch::Receiver<bool>) {
    // The takeover for which calls stopped in this process, since only a person can go on. The next start tries again.
    let mut stopped = None;
    let mut warned: Option<Instant> = None;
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
        if let Some(predecessor) = predecessor
            && stopped.as_ref() != Some(&(predecessor.term, predecessor.address.clone()))
        {
            let (term, address) = (&predecessor.term, &predecessor.address);
            match call(&hub, &predecessor).await {
                Called::Knows(answer) => {
                    info!(
                        old_primary = address,
                        answer, "the old primary knows that this server took over"
                    );
                    let forgetting = Arc::clone(&hub);
                    let term = *term;
                    match tokio::task::spawn_blocking(move || forgetting.forget_predecessor(term))
                        .await
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => warn!(
                            error = format!("{error:#}"),
                            "can't store that the old primary knows"
                        ),
                        Err(error) => warn!(%error, "can't store that the old primary knows"),
                    }
                    warned = None;
                }
                Called::Again(why) => {
                    if warned.is_none_or(|at| at.elapsed() >= WARN_PAUSE) {
                        warn!(
                            old_primary = address,
                            why, "can't tell the old primary that this server took over yet"
                        );
                        warned = Some(Instant::now());
                    } else {
                        debug!(
                            old_primary = address,
                            why, "the old primary doesn't know yet"
                        );
                    }
                }
                Called::Stop(why) => {
                    warn!(
                        old_primary = address,
                        why,
                        "can't tell the old primary that this server took over. Until a person makes it follow this \
                         one with REPLICA OF, it may refuse writes, or accept writes that this server lacks"
                    );
                    stopped = Some((predecessor.term, predecessor.address.clone()));
                }
            }
        }
        tokio::select! {
            () = sleep(CALL_PAUSE) => {}
            _ = shutdown.changed() => return,
        }
    }
}

/// Tells the old primary once that this server took over.
pub(super) async fn call(hub: &Arc<Hub>, predecessor: &Predecessor) -> Called {
    let options = match (hub.connect)(&predecessor.address) {
        Ok(options) => options,
        Err(error) => return Called::Stop(format!("{error:#}")),
    };
    let (_, highest) = hub.versions();
    if highest < SUCCESSOR_VERSION {
        return Called::Stop(
            "this server speaks no version of replication that has SUCCESSOR".to_owned(),
        );
    }
    let request = format!("REPLICATE {SUCCESSOR_VERSION} {highest}\n");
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
            Refusal::Diverged | Refusal::OtherStream => {
                Called::Stop(format!("{}: {text}", refusal.code()))
            }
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
        // An older build lets no new primary in. It learns it once it is upgraded, or from a person.
        return Called::Stop(answer);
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
            Called::Stop(_)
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
