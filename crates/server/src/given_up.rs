//! Records in the audit the segments that the engine gave up, because their files stayed missing or damaged, keeps a
//! replica from giving any up, and has a replica ask its primary for a new copy once a segment has failed for an hour.

use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use nova_engine::GivenUpSegment;
use tokio::time::{MissedTickBehavior, interval};

use crate::{
    Hub, Monitor, SharedEngine,
    admin::{Client, Text},
};

/// How soon one is recorded. The engine gives up at most one segment per hour of tries.
const PERIOD: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });

/// Records them until the server stops. A server that follows a primary gives none up, since a new copy from there
/// brings the points back. The first tick comes at once.
pub async fn record(engine: SharedEngine, monitor: Arc<Monitor>, replication: Option<Arc<Hub>>) {
    let mut ticks = interval(PERIOD);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        let is_replica = replication
            .as_ref()
            .is_some_and(|hub| hub.role() == nova_replication::Role::Replica);
        engine.hold_give_up(is_replica);
        if is_replica && let (Some(hub), Some(since)) = (&replication, engine.lost_since_ms()) {
            let hub = Arc::clone(hub);
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| {
                    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
                });
            let looked = tokio::task::spawn_blocking(move || hub.look_at_lost(Some(since), now));
            if let Err(error) = looked.await {
                tracing::warn!(%error, "can't look at whether this replica asks for a new copy");
            }
        }
        for segment in engine.take_given_up() {
            monitor
                .audit
                .record(Client::default(), Text::new(describe(&segment)), "OK");
        }
    }
}

/// Says what happened as the audit shows it, in the place of a command.
fn describe(segment: &GivenUpSegment) -> String {
    let kept: Vec<_> = segment
        .kept
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    format!(
        "GIVE UP SEGMENT {} after {} hours of failed tries, up to {} points, files kept as [{}]",
        segment.number,
        segment.hours,
        segment.points,
        kept.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::describe;

    #[test]
    fn the_audit_names_the_kept_files() {
        let segment = nova_engine::GivenUpSegment {
            number: 12,
            kept: vec!["segments/00000012.seg.lost-1".into()],
            hours: 168,
            points: 4096,
            at_ms: 0,
        };
        assert_eq!(
            describe(&segment),
            "GIVE UP SEGMENT 12 after 168 hours of failed tries, up to 4096 points, files kept as \
             [segments/00000012.seg.lost-1]"
        );
    }
}
