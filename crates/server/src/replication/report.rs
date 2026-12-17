//! What replication tells people and monitoring: the role, the positions, and how far each side is behind.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};

use nova_metrics::{Exposition, Labels};
use nova_replication::{Position, Role};
use tokio::{sync::watch, task, time::interval};

use super::{FailoverReport, Hub};

/// How often the logs that are kept for replicas are measured.
const MEASURE_EVERY: Duration = Duration::from_secs(10);
/// The roles that the metric `nova_replication_role` shows.
const ROLES: [Role; 4] = [
    Role::Primary,
    Role::Replica,
    Role::HandingOver,
    Role::Replaced,
];

/// Full copies that this process received. A replica starts again within the process after each, so the hub can't
/// count them.
static COPIES: AtomicU64 = AtomicU64::new(0);

pub(super) fn count_copy() {
    COPIES.fetch_add(1, Relaxed);
}

/// Where replication stands on this server.
#[derive(Clone, Debug)]
pub struct Report {
    pub role: Role,
    /// The last change that is on the disk, if the stream has begun.
    pub position: Option<u64>,
    /// Bytes of logs that are only kept for replicas, as last measured.
    pub kept_log_bytes: u64,
    /// Full copies that this process received from a primary.
    pub copies: u64,
    /// The replicas that follow this server.
    pub replicas: Vec<ReplicaReport>,
    /// The primary that this server follows, if it is a replica.
    pub primary: Option<PrimaryReport>,
    /// Automatic failover, if it is on.
    pub failover: Option<FailoverReport>,
}

/// A replica, as its primary sees it.
#[derive(Clone, Debug)]
pub struct ReplicaReport {
    pub name: String,
    /// Everything up to here is on its disk.
    pub confirmed: Position,
    pub behind_changes: u64,
    pub behind_ms: u64,
}

/// The primary, as a replica sees it.
#[derive(Clone, Debug)]
pub struct PrimaryReport {
    pub address: String,
    pub connected: bool,
    /// Why the replica isn't following, if it isn't.
    pub failure: Option<String>,
    /// Where the primary was when it last said so. Not known until it did.
    pub position: Option<Position>,
    pub behind_changes: Option<u64>,
    pub behind_ms: Option<u64>,
    /// How far this server's clock is ahead of the primary's, in milliseconds. Not known until the primary said.
    pub clock_off_ms: Option<i64>,
    /// How this server's clock or default limit differs from the primary's, if it does by too much.
    pub unfit: Option<String>,
}

/// Measures the logs that are kept for replicas now and then, until the server stops. Measuring reads a directory, so
/// it happens away from the tasks that answer clients.
pub async fn measure(hub: Arc<Hub>, mut shutdown: watch::Receiver<bool>) {
    let mut every = interval(MEASURE_EVERY);
    loop {
        tokio::select! {
            _ = every.tick() => {}
            _ = shutdown.changed() => return,
        }
        let engine = Arc::clone(&hub.engine);
        if let Ok(bytes) = task::spawn_blocking(move || engine.kept_log_bytes()).await {
            hub.kept_bytes.store(bytes, Relaxed);
        }
    }
}

impl Hub {
    /// Says where replication stands.
    #[must_use]
    pub fn report(&self) -> Report {
        let role = self.role();
        let position = self.engine.replication_position();
        let own = Position::new(position.unwrap_or(0));
        let replicas = self.replicas().into_iter().map(|replica| ReplicaReport {
            behind_changes: own.get().saturating_sub(replica.confirmed.get()),
            name: replica.name,
            confirmed: replica.confirmed,
            behind_ms: replica.behind_ms,
        });
        let primary = (role == Role::Replica).then(|| {
            let comparison = self.comparison();
            let unfit = match comparison.map(|comparison| comparison.fit()) {
                Some(super::fit::Fit::Unfit(reasons)) => Some(reasons),
                _ => None,
            };
            let address = self.primary_address();
            let mut following = self.lock_following();
            let heard = following.primary.as_ref().map(|state| state.position);
            let since = following.heard_at.map_or(0, |at| millis(at.elapsed()));
            let behind_ms = heard.map(|_| following.lag.behind_ms(own, since));
            PrimaryReport {
                address,
                connected: following.connected,
                failure: following.failure.clone(),
                position: heard,
                behind_changes: heard.map(|heard| heard.get().saturating_sub(own.get())),
                behind_ms,
                clock_off_ms: comparison.map(|comparison| comparison.clock_off_ms),
                unfit,
            }
        });
        Report {
            role,
            position,
            kept_log_bytes: self.kept_bytes.load(Relaxed),
            copies: COPIES.load(Relaxed),
            replicas: replicas.collect(),
            primary,
            failover: self.voting.as_ref().map(super::failover::Voting::report),
        }
    }

    /// Fails while a replica shouldn't get reads from a load balancer: until it has the data of its primary, and, with
    /// `max_replica_lag_ms`, while it is further behind. It still answers queries then.
    ///
    /// # Errors
    ///
    /// Says why it isn't ready.
    pub fn readiness(&self) -> Result<(), &'static str> {
        if self.role() != Role::Replica {
            return Ok(());
        }
        if self.lacks_data() {
            return Err("waiting for the data of the primary");
        }
        let Some(max) = self.max_lag_ms else {
            return Ok(());
        };
        match self.report().primary.and_then(|primary| primary.behind_ms) {
            Some(behind) if behind <= max => Ok(()),
            Some(_) => Err("further behind the primary than max_replica_lag_ms"),
            None => Err("waiting to hear from the primary"),
        }
    }
}

impl Hub {
    /// Fails unless this server accepts writes: the primary, with a lease if failover is on.
    ///
    /// # Errors
    ///
    /// Says why it isn't the primary.
    pub fn primary_readiness(&self) -> Result<(), &'static str> {
        if !self.role().accepts_writes() {
            return Err("not the primary");
        }
        match self.voting.as_ref().map(super::failover::Voting::report) {
            Some(failover)
                if failover.mode == super::FailoverMode::On && failover.lease_left().is_zero() =>
            {
                Err("the primary holds no lease from the voters")
            }
            _ => Ok(()),
        }
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

impl Report {
    /// Whether a replica is cut off from its primary, or can't go on.
    #[must_use]
    pub fn is_failing(&self) -> bool {
        self.primary
            .as_ref()
            .is_some_and(|primary| !primary.connected || primary.failure.is_some())
    }

    /// Whether automatic failover can't do its work: too few voters can be reached, or `VOTES` can't be stored.
    #[must_use]
    pub fn is_failover_failing(&self) -> Option<bool> {
        self.failover
            .as_ref()
            .map(|failover| failover.failing.is_some())
    }

    /// Describes it for people, a line for each fact.
    #[must_use]
    pub fn describe(&self) -> Vec<(String, String)> {
        let mut lines = vec![("replication_role".to_owned(), self.role.name().to_owned())];
        let mut line = |name: &str, value: String| lines.push((name.to_owned(), value));
        if let Some(position) = self.position {
            line("replication_position", position.to_string());
        }
        line("replication_log_bytes", self.kept_log_bytes.to_string());
        if let Some(primary) = &self.primary {
            line("primary", primary.address.clone());
            line("primary_connected", primary.connected.to_string());
            if let Some(position) = primary.position {
                line("primary_position", position.to_string());
            }
            if let (Some(changes), Some(ms)) = (primary.behind_changes, primary.behind_ms) {
                line("behind_changes", changes.to_string());
                line("behind_ms", ms.to_string());
            }
            if let Some(off) = primary.clock_off_ms {
                line("clock_off_ms", off.to_string());
            }
            if let Some(unfit) = &primary.unfit {
                line("unfit_to_promote", unfit.clone());
            }
            if let Some(failure) = &primary.failure {
                line("primary_failure", failure.clone());
            }
            line("copies", self.copies.to_string());
        }
        for replica in &self.replicas {
            line(
                &format!("replica {}", replica.name),
                format!(
                    "confirmed {}, {} changes and {} ms behind",
                    replica.confirmed, replica.behind_changes, replica.behind_ms
                ),
            );
        }
        if let Some(failover) = &self.failover {
            line("failover", failover.mode.to_string());
            line("failover_term", failover.term.to_string());
            if let Some(primary) = &failover.primary {
                line("failover_primary", primary.clone());
            }
            if failover.is_primary {
                line(
                    "failover_lease_ms",
                    failover.lease_left().as_millis().to_string(),
                );
            }
            line(
                "failover_voters_reachable",
                format!("{} of {}", failover.reachable, failover.voters),
            );
            if let Some(failing) = &failover.failing {
                line("failover_failing", failing.clone());
            }
        }
        lines
    }

    /// Writes the metrics of replication.
    pub fn write_metrics(&self, text: &mut Exposition) {
        let roles = ROLES.map(|role| {
            let name = if role == Role::HandingOver {
                "handing_over"
            } else {
                role.name()
            };
            ([("role", name)], u8::from(role == self.role))
        });
        text.gauges(
            "nova_replication_role",
            "1 for the role that this server has in replication.",
            roles
                .iter()
                .map(|(labels, value)| (labels as Labels, value)),
        );
        if let Some(position) = self.position {
            text.gauge(
                "nova_replication_position",
                "The last change that is on the disk.",
                position,
            );
        }
        text.gauge(
            "nova_replication_log_bytes",
            "Bytes of logs that are only kept for replicas.",
            self.kept_log_bytes,
        );
        let (changes, millis): (Vec<_>, Vec<_>) = if let Some(primary) = &self.primary {
            text.counter(
                "nova_replication_copies",
                "Full copies that this replica received. If it rises often, replication_log_bytes is too small on \
                 the primary.",
                self.copies,
            );
            let both = primary.behind_changes.zip(primary.behind_ms);
            both.map(|(changes, ms)| (vec![(Vec::new(), changes)], vec![(Vec::new(), ms)]))
                .unwrap_or_default()
        } else {
            text.gauge(
                "nova_replicas",
                "Replicas that are connected.",
                self.replicas.len(),
            );
            self.replicas
                .iter()
                .map(|replica| {
                    let labels = vec![("replica", replica.name.as_str())];
                    (
                        (labels.clone(), replica.behind_changes),
                        (labels, replica.behind_ms),
                    )
                })
                .unzip()
        };
        text.gauges(
            "nova_replica_lag_changes",
            "How many changes a replica is behind its primary.",
            changes
                .iter()
                .map(|(labels, value)| (labels.as_slice() as Labels, value)),
        );
        text.gauges(
            "nova_replica_lag_seconds",
            "How far a replica is behind its primary, in seconds.",
            millis.iter().map(|(labels, value)| {
                #[expect(clippy::cast_precision_loss, reason = "seconds needn't be exact")]
                let seconds = *value as f64 / 1000.0;
                (labels.as_slice() as Labels, seconds)
            }),
        );
        if let Some(failover) = &self.failover {
            failover.write_metrics(text);
        }
    }
}

impl FailoverReport {
    /// Writes the metrics of automatic failover.
    pub fn write_metrics(&self, text: &mut Exposition) {
        text.gauge(
            "nova_failover_term",
            "The highest term of automatic failover that this voter knows.",
            self.term,
        );
        text.gauge(
            "nova_failover_lease_seconds",
            "On the primary, how long its lease lasts still. 0 means that it can't confirm writes.",
            self.lease_left().as_secs_f64(),
        );
        text.gauge(
            "nova_failover_voters_reachable",
            "How many voters answered within a lease, this one included.",
            self.reachable,
        );
        text.counter(
            "nova_failovers_total",
            "Elections that this server won.",
            self.wins,
        );
    }
}
