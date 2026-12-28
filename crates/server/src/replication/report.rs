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
/// How often the state of replication is written again while its file holds another one than the server keeps.
const STORE_AGAIN_EVERY: Duration = Duration::from_secs(1);
/// After how many of those the logs that are kept for replicas are measured again: every 10 s.
const MEASURES_APART: u32 = 10;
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
    /// How many of them are kept at most.
    pub keep_log_bytes: u64,
    /// How far behind a replica may be and still be ready, if that is limited.
    pub max_lag_ms: Option<u64>,
    /// Full copies that this process received from a primary.
    pub copies: u64,
    /// The replicas that follow this server.
    pub replicas: Vec<ReplicaReport>,
    /// The primary that this server follows, if it is a replica.
    pub primary: Option<PrimaryReport>,
    /// Automatic failover, if it is on.
    pub failover: Option<FailoverReport>,
    /// Why this server, which the voters replaced, doesn't follow the primary that they chose yet.
    pub rejoin_failing: Option<super::rejoin::Failing>,
    /// The files in `replaced` with changes that only this server had, and the files whose changes are part of its
    /// data again: how many, and their bytes.
    pub set_aside: (u64, u64),
    pub restored: (u64, u64),
    /// How the primary that the settings name differs from what this server does, which is no problem.
    pub replica_of: Option<String>,
    /// What a server that hands over waits for.
    pub handover: Option<HandoverReport>,
    /// The address of the old primary that still accepts writes beside this new one, as it answered.
    pub old_primary_writes: Option<String>,
    /// The address of the old primary of which this new one can't know whether it accepts writes, and why.
    pub old_primary_unknown: Option<(String, String)>,
    /// The newest file in `replaced` with points that a copy from the primary lacked, and what it holds.
    pub lacked: Option<(String, String)>,
    /// Why `REPLICATION` holds another state than this server keeps, which it writes again every second.
    pub unstored: Option<String>,
}

/// A server that hands over, and what it waits for.
#[derive(Clone, Debug)]
pub struct HandoverReport {
    /// The name of the replica that asked to take over, if one did.
    pub to: Option<String>,
    /// The term in which that replica follows again if it didn't take over.
    pub term: u64,
    /// The seconds that the handover which runs in this process can still take, or `None` once it waits: it started as
    /// handing over, or its replica's time is up.
    pub running_s: Option<u64>,
    /// Whether the voters of automatic failover decide, rather than the replica or a successor.
    pub voters_decide: bool,
}

/// Says that the old primary at `old` accepts writes beside this new one, and what a person can do.
#[must_use]
pub fn two_primaries_text(old: &str) -> String {
    format!(
        "the old primary {old} still accepts writes, since it never began to hand over before this server took over: two \
         servers accept writes. REPLICA OF on it, naming this server, makes it follow and sets aside what only it has"
    )
}

impl HandoverReport {
    /// What it waits for, and what a person can do, for `/status`.
    #[must_use]
    pub fn describe(&self) -> String {
        let to = self.to.as_deref().unwrap_or("a replica");
        if let Some(seconds) = self.running_s {
            return format!("runs: {to} takes over, for at most {seconds} more seconds");
        }
        let goes_on = if self.voters_decide {
            "The voters decide whether it goes on as the primary".to_owned()
        } else if self.to.is_some() {
            format!(
                "It goes on as the primary once {to} follows it again in term {}, and refuses writes with REPLACED \
                 once a new primary calls",
                self.term
            )
        } else {
            "It refuses writes with REPLACED once a new primary calls".to_owned()
        };
        format!(
            "waits: it handed over to {to} and can't know whether that one took over. {goes_on}. A person can make it \
             follow the new primary with REPLICA OF, or, if no other server took over, make it the primary again with \
             REPLICA PROMOTE FORCE"
        )
    }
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
    /// How long ago this replica last heard from its primary, in milliseconds. Not known until it did.
    pub heard_ms_ago: Option<u64>,
    /// How far this server's clock is ahead of the primary's, in milliseconds. Not known until the primary said.
    pub clock_off_ms: Option<i64>,
    /// How this server's clock or default limit differs from the primary's, if it does by too much.
    pub unfit: Option<String>,
    /// Set while a copy from the primary waits for room on the disk.
    pub room: Option<super::copy::NoRoom>,
    /// For how many milliseconds the replica hasn't followed its primary, if it doesn't now.
    pub not_following_ms: Option<u64>,
    /// While a copy from the primary comes: how many of its bytes are written, and how many it has in all.
    pub copy: Option<(u64, u64)>,
    /// The copies in a row that failed their check, and when the replica joins the primary for a new one, as a Unix
    /// time in milliseconds. Only while it waits for that.
    pub bad_copies: Option<(super::bad_copy::BadCopies, u64)>,
}

/// Returns for how many milliseconds a replica hasn't followed its primary, if it doesn't now: with a failure, or
/// without a connection and with nothing from the primary for longer than a connection would wait. A copy that moves on
/// is as far as a replica can follow then. While the primary makes one, which can take long, it says every second that
/// it is there.
fn not_following_ms(following: &super::Following, heard_ms_ago: Option<u64>) -> Option<u64> {
    let stopped_ms_ago = super::clock::since_ms(following.stopped_at?);
    if following.failure.is_some() {
        return Some(stopped_ms_ago);
    }
    if following.connected {
        return None;
    }
    match heard_ms_ago {
        Some(heard) if heard <= duration_ms(super::PRIMARY_SILENCE) => None,
        Some(heard) => Some(stopped_ms_ago.min(heard)),
        None => Some(stopped_ms_ago),
    }
}

fn duration_ms(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Returns the section `# Replication` of `INFO`, with the fields of Redis that clients such as Lettuce read to find
/// the primary: `role:slave`, `master_host`, and `master_port`. Fields that Nova has no equivalent for are left out, and
/// so are the lines `slaveN`, since a primary doesn't know at which address its replicas take clients. A witness has
/// no such section, as it has no data.
pub fn redis_info(hub: Option<&Hub>) -> Option<String> {
    let Some(hub) = hub else {
        return replication_section(Role::Off, None, 0, 0, false);
    };
    let report = hub.report();
    replication_section(
        report.role,
        report.primary.as_ref(),
        report.replicas.len(),
        report.position.unwrap_or(0),
        hub.lacks_data(),
    )
}

/// Writes the section `# Replication` for a server in `role`. `primary` is there only on a replica that follows its
/// primary, and its address is the one that the replica connects to. A server that was replaced isn't given one: after
/// a promotion by hand it only knows the name of the replica that took over, so it shows no `master_host`.
fn replication_section(
    role: Role,
    primary: Option<&PrimaryReport>,
    replicas: usize,
    position: u64,
    lacks_data: bool,
) -> Option<String> {
    let follows = match role {
        Role::Witness => return None,
        // A server that was replaced refuses writes, so clients must not take it for the primary.
        Role::Replica | Role::Installing | Role::Replaced => true,
        Role::Off | Role::Primary | Role::HandingOver => false,
    };
    let mut lines = vec![
        "# Replication".to_owned(),
        format!("role:{}", if follows { "slave" } else { "master" }),
    ];
    if follows {
        if let Some((host, port)) = primary.and_then(|primary| host_and_port(&primary.address)) {
            lines.push(format!("master_host:{host}"));
            lines.push(format!("master_port:{port}"));
        }
        let connected = primary.is_some_and(|primary| primary.connected);
        lines.push(format!(
            "master_link_status:{}",
            if connected { "up" } else { "down" }
        ));
        let heard = primary.and_then(|primary| primary.heard_ms_ago);
        let seconds = heard.map_or(-1, |ms| i64::try_from(ms / 1000).unwrap_or(i64::MAX));
        lines.push(format!("master_last_io_seconds_ago:{seconds}"));
        lines.push(format!("master_sync_in_progress:{}", u8::from(lacks_data)));
        lines.push(format!("slave_repl_offset:{position}"));
        lines.push("slave_read_only:1".to_owned());
    }
    lines.push(format!("connected_slaves:{replicas}"));
    lines.push(format!("master_repl_offset:{position}"));
    Some(lines.join("\r\n") + "\r\n")
}

/// Splits an address such as `10.0.0.5:7422` or `[::1]:7422` into the host, without brackets, and the port.
fn host_and_port(address: &str) -> Option<(&str, u16)> {
    let (host, port) = address.rsplit_once(':')?;
    let port = port.parse().ok()?;
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    (!host.is_empty()).then_some((host, port))
}

/// Returns the role that `HELLO` shows to clients of Redis: `master` or `replica`, as Redis says, or none on a witness,
/// as Redis shows none in Sentinel mode.
pub fn redis_role(hub: Option<&Hub>) -> Option<&'static str> {
    match hub.map_or(Role::Off, Hub::role) {
        Role::Witness => None,
        Role::Replica | Role::Installing | Role::Replaced => Some("replica"),
        Role::Off | Role::Primary | Role::HandingOver => Some("master"),
    }
}

/// Measures the logs that are kept for replicas now and then, and writes the state of replication again every second
/// while its file holds another one than the server keeps, until the server stops. Both read or write files, so they
/// happen away from the tasks that answer clients.
pub async fn measure(hub: Arc<Hub>, mut shutdown: watch::Receiver<bool>) {
    let mut every = interval(STORE_AGAIN_EVERY);
    let mut ticks: u32 = 0;
    loop {
        tokio::select! {
            _ = every.tick() => {}
            _ = shutdown.changed() => return,
        }
        if hub.unstored().is_some() {
            let storing = Arc::clone(&hub);
            _ = task::spawn_blocking(move || storing.store_again()).await;
        }
        if ticks.is_multiple_of(MEASURES_APART) {
            let engine = Arc::clone(&hub.engine);
            if let Ok(bytes) = task::spawn_blocking(move || engine.kept_log_bytes()).await {
                hub.kept_bytes.store(bytes, Relaxed);
            }
        }
        ticks = ticks.wrapping_add(1);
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
            let wants_copy = self.wants_copy.load(Relaxed);
            let mut following = self.lock_following();
            // Where its changes went, while the copy that it asked for after it set them aside isn't in place, or the
            // primary refuses it again.
            let is_refused = following
                .failure
                .as_ref()
                .is_some_and(|failure| failure.contains("DIVERGED"));
            let diverged = following
                .diverged
                .as_ref()
                .filter(|_| wants_copy || is_refused)
                .map(|diverged| diverged.describe(super::refused::now_ms()));
            let heard = following.primary.as_ref().map(|state| state.position);
            let heard_ms_ago = following.heard_at.map(super::clock::since_ms);
            let since = heard_ms_ago.unwrap_or(0);
            let behind_ms = heard.map(|_| following.lag.behind_ms(own, since));
            let copy = self.copy_progress.get();
            PrimaryReport {
                address,
                connected: following.connected,
                // Until the replica follows again, the refusal says best what goes on.
                failure: match (
                    following
                        .refused
                        .as_ref()
                        .filter(|_| !following.connected || following.failure.is_some())
                        .map(|refused| refused.describe(super::refused::now_ms()))
                        .or_else(|| {
                            // Says how long it waits still.
                            let waits = !following.connected && following.failure.is_some();
                            waits
                                .then(|| self.bad_copies.describe(super::refused::now_ms()))
                                .flatten()
                        })
                        .or_else(|| following.failure.clone()),
                    diverged,
                ) {
                    (Some(failure), Some(diverged)) => Some(format!("{failure}; {diverged}")),
                    (failure, diverged) => failure.or(diverged),
                },
                position: heard,
                // A copy that comes takes the place of the data, so the changes before it say nothing.
                behind_changes: heard
                    .filter(|_| copy.is_none())
                    .map(|heard| heard.get().saturating_sub(own.get())),
                behind_ms,
                heard_ms_ago,
                clock_off_ms: comparison.map(|comparison| comparison.clock_off_ms),
                unfit,
                room: following.room.clone(),
                not_following_ms: not_following_ms(&following, heard_ms_ago),
                copy,
                bad_copies: self.bad_copies_waiting(),
            }
        });
        let (set_aside, restored) = self.replaced_files();
        Report {
            role,
            position,
            kept_log_bytes: self.kept_bytes.load(Relaxed),
            keep_log_bytes: self.keep_log_bytes,
            max_lag_ms: self.max_lag_ms,
            copies: COPIES.load(Relaxed),
            replicas: replicas.collect(),
            primary,
            failover: self.voting.as_ref().map(super::failover::Voting::report),
            rejoin_failing: self.rejoin_failing(),
            set_aside,
            restored,
            replica_of: self.replica_of_differs(role),
            handover: (role == Role::HandingOver).then(|| self.handover_report()),
            old_primary_writes: self.old_primary_writes(),
            old_primary_unknown: self.old_primary_unknown(),
            lacked: self.lacked(),
            unstored: self.unstored(),
        }
    }

    fn handover_report(&self) -> HandoverReport {
        let state = self.lock_state();
        HandoverReport {
            to: state
                .handing_over_to
                .as_ref()
                .map(|taker| taker.name.clone()),
            term: state.terms.last().number,
            running_s: self.handover_running().map(|left| left.as_secs()),
            voters_decide: self.failover_promotes(),
        }
    }

    /// Says how `replica_of` in the settings differs from what this server does, as it does after every takeover. It
    /// counts only for an empty data directory, so the stored role counts, and this is no problem. Only a replica that
    /// follows another server is told how to follow the named one: after a takeover the named server is usually this
    /// primary's replica, and making the primary follow it would turn the pair around.
    fn replica_of_differs(&self, role: Role) -> Option<String> {
        let named = self.replica_of.as_deref()?;
        match role {
            Role::Primary => Some(format!(
                "replica_of names {named}, but this server is a primary, as REPLICATION says. That is normal after a \
                 takeover, and nothing has to be done then: replica_of counts only for an empty data directory. If \
                 this server should be a replica, see docs/guides/pairs.md"
            )),
            Role::Replica => {
                let following = self.primary_address();
                if following.is_empty() {
                    return Some(format!(
                        "replica_of names {named}, but this replica follows no primary, since the address in \
                         REPLICATION can't be one. REPLICA OF {named} makes it follow that server"
                    ));
                }
                (following != named).then(|| {
                    format!(
                        "replica_of names {named}, but this replica follows {following}, as REPLICATION says: that \
                         counts after the first start. REPLICA OF {named} makes it follow that server"
                    )
                })
            }
            _ => None,
        }
    }

    /// Notes the file with points that a copy from the primary lacked, which was just written.
    pub(super) fn note_lacked(&self, name: &str, summary: &super::aside::Summary) {
        self.lock_following().lacked = Some((name.to_owned(), summary.describe()));
    }

    /// Returns the newest file in `replaced` with points that a copy from the primary lacked, and what it holds. Reads a
    /// file only the first time that it is the newest.
    fn lacked(&self) -> Option<(String, String)> {
        let replaced = self.directory().join(super::aside::REPLACED_DIRECTORY);
        let newest = super::aside::newest_lacked(&replaced)?;
        let name = newest.file_name()?.to_string_lossy().into_owned();
        let known = self.lock_following().lacked.clone();
        if let Some(known) = known.filter(|(known, _)| *known == name) {
            return Some(known);
        }
        let summary = super::aside::print_changes(&newest, &mut std::io::sink()).ok()?;
        let known = (name, summary.describe());
        self.lock_following().lacked = Some(known.clone());
        Some(known)
    }

    /// Returns how many milliseconds this replica is behind its primary, if it heard from one, as the report says.
    fn behind_ms(&self) -> Option<u64> {
        let own = Position::new(self.engine.replication_position().unwrap_or(0));
        let mut following = self.lock_following();
        following.primary.as_ref()?;
        let since = following.heard_at.map_or(0, super::clock::since_ms);
        Some(following.lag.behind_ms(own, since))
    }

    /// Counts the files in `replaced`, and their bytes: those with changes that only this server had, and those whose
    /// changes are part of its data again.
    fn replaced_files(&self) -> ((u64, u64), (u64, u64)) {
        let mut set_aside = (0, 0);
        let mut restored = (0, 0);
        let Ok(entries) =
            std::fs::read_dir(self.directory().join(super::aside::REPLACED_DIRECTORY))
        else {
            return (set_aside, restored);
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let counted = match path.extension().and_then(|extension| extension.to_str()) {
                Some("changes") => &mut set_aside,
                Some(super::rejoin::RESTORED_EXTENSION) => &mut restored,
                _ => continue,
            };
            counted.0 += 1;
            counted.1 += entry.metadata().map_or(0, |metadata| metadata.len());
        }
        (set_aside, restored)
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
        // Not from the whole report, which reads a directory.
        match self.behind_ms() {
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
        // scripts/install.sh restarts a server that votes for automatic failover only if /ready?role=primary gives
        // exactly this reason, and takes the reason below for a primary. Change them together with the script.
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

impl Report {
    /// Whether a replica is cut off from its primary, or can't go on.
    #[must_use]
    pub fn is_failing(&self) -> bool {
        self.primary
            .as_ref()
            .is_some_and(|primary| primary.not_following_ms.is_some())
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
        if let Some(differs) = &self.replica_of {
            line("replica_of_setting", differs.clone());
        }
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
            if let Some(ms) = primary.behind_ms {
                if let Some(changes) = primary.behind_changes {
                    line("behind_changes", changes.to_string());
                }
                line("behind_ms", ms.to_string());
            }
            if let Some((written, all)) = primary.copy {
                line(
                    "copy_receiving",
                    format!("{written} of {all} bytes of a copy from the primary"),
                );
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
            if let Some(room) = &primary.room {
                let next = room
                    .next_try_ms
                    .map(|next| format!(", or at {}", nova_engine::UtcTime::from_millis(next)))
                    .unwrap_or_default();
                line(
                    "copy_waits_for_room",
                    format!(
                        "{} bytes needed, {} free. It asks for the copy again once the disk has room{next}",
                        room.needed, room.free
                    ),
                );
            }
            if let Some((bad, next)) = &primary.bad_copies {
                let next = i64::try_from(*next).unwrap_or(i64::MAX);
                line(
                    "copy_failed_check",
                    format!(
                        "{}. It was copy number {} in a row that failed; this replica joins the primary for a new copy at \
                         {}",
                        bad.reason,
                        bad.copies,
                        nova_engine::UtcTime::from_millis(next)
                    ),
                );
            }
            line("copies", self.copies.to_string());
        }
        self.describe_takeover(&mut line);
        self.describe_rejoin(&mut line);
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
            if !failover.refused.is_empty() {
                let refused: Vec<_> = failover
                    .refused
                    .iter()
                    .map(|(voter, code)| format!("{voter} {code}"))
                    .collect();
                line("failover_refused", refused.join(", "));
            }
        }
        lines
    }

    /// Describes what a server that hands over waits for, and what a new primary knows of the old one.
    fn describe_takeover(&self, line: &mut impl FnMut(&str, String)) {
        if let Some(handover) = &self.handover {
            line("handover", handover.describe());
        }
        if let Some(old) = &self.old_primary_writes {
            line("old_primary_writes", two_primaries_text(old));
        }
        if let Some((old, why)) = &self.old_primary_unknown {
            line(
                "old_primary_unknown",
                format!(
                    "this server can't tell the old primary {old} that it took over, so it isn't known whether that one \
                     still accepts writes: {why}. It calls again. REPLICA OF on the old one, naming this server, makes \
                     sure"
                ),
            );
        }
    }

    /// Describes why a replaced server doesn't follow the new primary yet, and the files in `replaced`.
    fn describe_rejoin(&self, line: &mut impl FnMut(&str, String)) {
        if let Some(failing) = &self.rejoin_failing {
            let next = failing.next_try_ms.map_or_else(
                || ". Only a person can go on".to_owned(),
                |next| {
                    format!(
                        ". It tries again at {}",
                        nova_engine::UtcTime::from_millis(next)
                    )
                },
            );
            line(
                "rejoin_failing",
                format!("{} {}{next}", failing.code, failing.text),
            );
        }
        if self.set_aside.0 > 0 {
            line(
                "replaced_changes",
                format!(
                    "{} files, {} bytes: changes that only this server had. nova-server changes lists them, and only a \
                     person deletes them",
                    self.set_aside.0, self.set_aside.1
                ),
            );
        }
        if let Some((name, holds)) = &self.lacked {
            line(
                "copy_lacked",
                format!(
                    "replaced/{name}: {holds} that this server had and a copy from the primary may have lacked, by the \
                     series and times that its notes name. nova-server changes lists them"
                ),
            );
        }
        if self.restored.0 > 0 {
            line(
                "replaced_restored",
                format!(
                    "{} files, {} bytes: changes that are part of this server's data again, so nobody needs to send them",
                    self.restored.0, self.restored.1
                ),
            );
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
    }

    /// Writes the metrics of the changes that this server has, and of the logs that it keeps for replicas.
    fn write_log_metrics(&self, text: &mut Exposition) {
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
        text.gauge(
            "nova_replication_log_limit_bytes",
            "How many bytes of logs are kept for replicas at most. One that needs older ones gets a full copy.",
            self.keep_log_bytes,
        );
        if let Some(max) = self.max_lag_ms {
            text.gauge(
                "nova_max_replica_lag_seconds",
                "How far a replica may be behind its primary and still be ready.",
                Duration::from_millis(max).as_secs_f64(),
            );
        }
    }

    /// Writes the metrics of replication.
    pub fn write_metrics(&self, text: &mut Exposition) {
        self.write_role_metrics(text);
        self.write_log_metrics(text);
        let (changes, millis): (Vec<_>, Vec<_>) = if let Some(primary) = &self.primary {
            text.counter(
                "nova_replication_copies",
                "Full copies that this replica received. If it rises often, replication_log_bytes is too small on \
                 the primary.",
                self.copies,
            );
            text.gauge(
                "nova_replication_failed_copies",
                "Copies from the primary in a row that failed their check, while this replica waits to ask for the next. \
                 0 otherwise.",
                primary.bad_copies.as_ref().map_or(0, |(bad, _)| bad.copies),
            );
            if let Some((written, all)) = primary.copy {
                text.gauge(
                    "nova_replication_copy_received_bytes",
                    "Bytes of the copy from the primary that this replica has received, while one comes.",
                    written,
                );
                text.gauge(
                    "nova_replication_copy_bytes",
                    "Bytes of the copy from the primary that comes now, in all.",
                    all,
                );
            }
            let changes = primary
                .behind_changes
                .filter(|_| primary.behind_ms.is_some());
            (
                changes
                    .map(|changes| (Vec::new(), changes))
                    .into_iter()
                    .collect(),
                primary
                    .behind_ms
                    .map(|ms| (Vec::new(), ms))
                    .into_iter()
                    .collect(),
            )
        } else {
            // A witness has no replicas, and neither has a server that was replaced. A 0 would look like a problem.
            if matches!(self.role, Role::Primary | Role::HandingOver) {
                text.gauge(
                    "nova_replicas",
                    "Replicas that are connected.",
                    self.replicas.len(),
                );
            }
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
            if self.role != Role::Witness {
                text.gauge(
                    "nova_max_failover_lag_seconds",
                    "How old the data of a replica may be that takes over by itself.",
                    failover.max_lag.as_secs_f64(),
                );
            }
        }
    }

    /// Writes the role of this server, and whether its file holds it.
    fn write_role_metrics(&self, text: &mut Exposition) {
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
        text.gauge(
            "nova_replication_state_unstored",
            "1 while the file REPLICATION doesn't hold the state that this server keeps durably, which it writes \
             again every second. A restart reads the file.",
            u8::from(self.unstored.is_some()),
        );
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
            "nova_failover_lease_limit_seconds",
            "How long a lease of the primary lasts from when it gets one.",
            self.lease.as_secs_f64(),
        );
        text.gauge(
            "nova_failover_voters_reachable",
            "How many voters answered within a lease, this one included.",
            self.reachable,
        );
        text.counter(
            "nova_failovers",
            "Elections that this server won.",
            self.wins,
        );
        text.counter(
            "nova_failover_messages_dropped",
            "Messages for other voters that were dropped, since their connection was too slow.",
            self.dropped,
        );
    }
}

#[cfg(test)]
mod tests {
    use nova_replication::Role;

    use super::{PrimaryReport, host_and_port, replication_section};

    fn primary(address: &str, connected: bool, heard_ms_ago: Option<u64>) -> PrimaryReport {
        PrimaryReport {
            address: address.to_owned(),
            connected,
            failure: None,
            position: None,
            behind_changes: None,
            behind_ms: None,
            heard_ms_ago,
            clock_off_ms: None,
            unfit: None,
            room: None,
            not_following_ms: None,
            copy: None,
            bad_copies: None,
        }
    }

    fn not_following(
        failure: Option<&str>,
        connected: bool,
        stopped_ms_ago: u64,
        heard_ms_ago: Option<u64>,
    ) -> Option<u64> {
        let mut following = crate::replication::Following {
            failure: failure.map(str::to_owned),
            connected,
            ..Default::default()
        };
        following.stopped_at =
            Some(crate::replication::clock::steady_ms().saturating_sub(stopped_ms_ago));
        super::not_following_ms(&following, heard_ms_ago).map(|ms| ms / 1000 * 1000)
    }

    #[test]
    fn a_replica_follows_while_it_is_connected_or_hears_from_the_primary() {
        // Connected, with nothing wrong.
        assert_eq!(not_following(None, true, 0, Some(500)), None);
        // Waiting for a copy that the primary makes, which says every second that it is there.
        assert_eq!(not_following(None, false, 600_000, Some(900)), None);
        // Without a connection, and nothing from the primary since 20 seconds after it stopped.
        assert_eq!(
            not_following(None, false, 120_000, Some(100_000)),
            Some(100_000)
        );
        // Never heard from it.
        assert_eq!(not_following(None, false, 70_000, None), Some(70_000));
        // A failure counts from when it stopped, even while the primary says it is there.
        assert_eq!(
            not_following(Some("DISK_FULL"), false, 90_000, Some(500)),
            Some(90_000)
        );
        // A copy that moves on, after it had stopped, with nothing from the primary while the files come.
        assert_eq!(not_following(None, true, 90_000, Some(60_000)), None);
    }

    fn lines(section: Option<String>) -> Vec<String> {
        let section = section.expect("a section");
        assert!(section.ends_with("\r\n"), "{section:?}");
        section
            .trim_end()
            .split("\r\n")
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn a_primary_and_a_single_server_show_the_role_master() {
        for role in [Role::Off, Role::Primary, Role::HandingOver] {
            assert_eq!(
                lines(replication_section(role, None, 2, 7, false)),
                [
                    "# Replication",
                    "role:master",
                    "connected_slaves:2",
                    "master_repl_offset:7"
                ],
                "{role:?}"
            );
        }
    }

    #[test]
    fn a_replica_names_its_primary() {
        let following = primary("10.0.0.5:7422", true, Some(2_500));
        assert_eq!(
            lines(replication_section(
                Role::Replica,
                Some(&following),
                0,
                7,
                false
            )),
            [
                "# Replication",
                "role:slave",
                "master_host:10.0.0.5",
                "master_port:7422",
                "master_link_status:up",
                "master_last_io_seconds_ago:2",
                "master_sync_in_progress:0",
                "slave_repl_offset:7",
                "slave_read_only:1",
                "connected_slaves:0",
                "master_repl_offset:7",
            ]
        );
        let ipv6 = primary("[::1]:7422", false, None);
        let shown = lines(replication_section(Role::Replica, Some(&ipv6), 0, 0, true));
        for line in [
            "master_host:::1",
            "master_port:7422",
            "master_link_status:down",
            "master_last_io_seconds_ago:-1",
            "master_sync_in_progress:1",
        ] {
            assert!(
                shown.iter().any(|shown| shown == line),
                "{line} in {shown:?}"
            );
        }
    }

    /// A server that was replaced refuses writes, and may only know the name of the server that took over.
    #[test]
    fn a_replaced_server_and_one_without_a_primary_name_none() {
        for role in [Role::Replaced, Role::Installing, Role::Replica] {
            let shown = lines(replication_section(role, None, 0, 5, false));
            assert_eq!(shown[1], "role:slave", "{role:?}");
            assert!(
                shown.iter().any(|line| line == "master_link_status:down"),
                "{shown:?}"
            );
            assert!(
                !shown.iter().any(|line| line.starts_with("master_host")),
                "{shown:?}"
            );
            assert!(
                !shown.iter().any(|line| line.starts_with("master_port")),
                "{shown:?}"
            );
        }
    }

    #[test]
    fn a_witness_has_no_section() {
        assert_eq!(replication_section(Role::Witness, None, 0, 0, false), None);
    }

    #[test]
    fn addresses_are_split_into_host_and_port() {
        assert_eq!(host_and_port("10.0.0.5:7422"), Some(("10.0.0.5", 7422)));
        assert_eq!(host_and_port("[::1]:7422"), Some(("::1", 7422)));
        assert_eq!(host_and_port("[fe80::1]:1"), Some(("fe80::1", 1)));
        assert_eq!(
            host_and_port("db.example.com:7422"),
            Some(("db.example.com", 7422))
        );
        for address in ["", "test", "a:b", ":7422", "[]:7422", "host:99999"] {
            assert_eq!(host_and_port(address), None, "{address}");
        }
    }
}
