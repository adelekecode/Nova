//! Automatic failover on the server ([RFC 0026](../../../../docs/rfcs/0026-automatic-failover.md)): voters confirm
//! the primary's lease, and choose a replica when it ends.
//!
//! One task owns the voter ([`Node`]) and nothing else touches it: messages from the other voters, and the ticks of a
//! clock that can't be set, reach it through a channel. What it returns is carried out in order. `VOTES` is stored on
//! a thread for blocking work, and nothing after it leaves before it is on the disk. Each other voter has a task that
//! keeps a connection to it and sends what the voter task hands it, and each connection from another voter has a task
//! that reads its messages. Nothing that a client writes waits for any of them, and none waits for a client.
//!
//! With `failover = "observe"`, it votes and logs what it would do, but changes no role. With `"on"`, a replica that
//! wins becomes the primary, the old primary refuses writes once it learns of the new term, and other replicas follow
//! the new primary. A primary confirms a write only while it holds a lease, which the voter task publishes in an atomic
//! number, so the write path takes no lock for it.

use std::{
    fmt::{self, Write as _},
    fs,
    io::{self, Write},
    net::{IpAddr, ToSocketAddrs, UdpSocket},
    path::{Path, PathBuf},
    str::FromStr,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, bail};
use nova_replication::{
    MAX_TERM, NO_TERM_LEFT, Position, Role, StreamId, TermId,
    failover::{
        Envelope, History, Millis, Node, Output, Reason, Setup, Timing, VOTES_FILE_NAME,
        VoterMessage, VotersChecksum, Votes, decode_voter, encode_voter,
    },
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    sync::{Notify, mpsc, oneshot, watch},
    task::JoinSet,
    time::{MissedTickBehavior, interval, sleep, timeout},
};
use tracing::{info, warn};

use super::{Hub, ReplicationState, clock, encrypt, frames::heard, is_local};
use crate::commands::Refusal;

/// The versions of the messages between voters that this server speaks. Version 2 added the round to `RELEASE`, which
/// a voter of version 1 would follow even when it came late, so the two don't vote together, and the age of the
/// candidate's data to `ASK`.
const VERSION: u32 = 2;
/// How often the voter looks at its clock.
const TICK: Duration = Duration::from_millis(50);
/// How far the voter's clock may move on between two runs before the voter holds back its votes, like the trigger of
/// Redis Sentinel's TILT mode.
const GAP_MS: Millis = 2_000;
/// Messages that wait for a connection to another voter. Older ones are worth little.
const OUTBOX: usize = 64;
/// Messages from other voters that wait for the voter task.
const INBOX: usize = 256;
/// A connection from another voter ends if it sends nothing for this long. Servers with data send `BEAT` often.
const SILENCE: Duration = Duration::from_secs(10);
/// How long sending one message to another voter may take before the connection counts as lost.
const SEND_TIMEOUT: Duration = Duration::from_secs(2);
/// The first pause before connecting to a voter again, which doubles up to [`MAX_PAUSE`].
const FIRST_PAUSE: Duration = Duration::from_millis(100);
const MAX_PAUSE: Duration = Duration::from_secs(2);
/// How much is read at once.
const READ_BYTES: usize = 16 * 1024;
/// How long a replica hears no primary before it tries what a takeover needs of the disk. Well before it may stand,
/// which is after the lease and [`Timing::extra_ms`].
const TRY_AFTER_SILENCE_MS: Millis = 1_000;
/// How long after the end of a trial it tries again meanwhile, at least. After a trial that took longer than half of
/// that, it waits twice as long as the trial took: on a slow disk that works, the replica may stand from the end of a
/// trial until the next has run for [`TRIAL_SLOW_MS`], long enough for an election that splits the votes and the next
/// one, and the trials keep the disk busy a third of the time at most.
const TRY_EVERY_MS: Millis = 1_000;
/// How long after the end of a trial it tries again while the last trial or takeover failed: sooner than it may
/// stand, so that it takes over soon once there is room.
const TRY_AGAIN_MS: Millis = 250;
/// How long a replica doesn't stand after the voters elected it and it couldn't become the primary, the first time, and
/// at most. The pause doubles with each takeover that fails in a row, so that another replica can win meanwhile.
const FIRST_TAKEOVER_PAUSE_MS: Millis = 500;
const MAX_TAKEOVER_PAUSE_MS: Millis = 4_000;
/// How long a trial may run before this server doesn't stand until it ends: a healthy disk takes milliseconds, and one
/// that hangs couldn't store the new role either.
pub(super) const TRIAL_SLOW_MS: Millis = 1_000;
/// The name of the file that a trial writes next to `REPLICATION`, and its size: one block, as `REPLICATION.new`.
pub(super) const TRIAL_FILE_NAME: &str = "REPLICATION.try";
const TRIAL_BYTES: usize = 4096;

/// What automatic failover does.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FailoverMode {
    /// Nothing: replicas are promoted by people.
    #[default]
    Off,
    /// It votes, and logs what it would do.
    Observe,
    /// It promotes a replica when the primary is gone.
    On,
}

impl FromStr for FailoverMode {
    type Err = ();

    fn from_str(text: &str) -> Result<Self, ()> {
        match text.to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "observe" => Ok(Self::Observe),
            "on" => Ok(Self::On),
            _ => Err(()),
        }
    }
}

impl fmt::Display for FailoverMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Off => "off",
            Self::Observe => "observe",
            Self::On => "on",
        })
    }
}

/// The addresses of all voters, in the same order on every one.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Voters(pub Vec<String>);

impl FromStr for Voters {
    type Err = ();

    fn from_str(text: &str) -> Result<Self, ()> {
        let addresses: Vec<String> = text.split(',').map(|part| part.trim().to_owned()).collect();
        if addresses.iter().any(String::is_empty) {
            return Err(());
        }
        Ok(Self(addresses))
    }
}

impl fmt::Display for Voters {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0.join(","))
    }
}

/// The settings for automatic failover.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FailoverSettings {
    pub mode: FailoverMode,
    pub voters: Option<Voters>,
    /// How long a primary's lease lasts, in milliseconds.
    pub lease_ms: u64,
    /// How far behind a replica may have been at its last contact, and still take over by itself.
    pub max_lag_ms: u64,
    /// How long writes may wait for a hung disk before the primary gives up its lease.
    pub stall_ms: u64,
    /// Whether this server only votes.
    pub witness: bool,
    pub user: Option<String>,
    pub password_file: Option<PathBuf>,
    pub tls: bool,
    pub tls_ca: Option<PathBuf>,
    pub allow_unencrypted: bool,
    /// The addresses at which this server listens, which tell which of the voters it is. Not a setting.
    pub listen: Vec<String>,
}

impl Default for FailoverSettings {
    fn default() -> Self {
        let timing = Timing::default();
        Self {
            mode: FailoverMode::Off,
            voters: None,
            lease_ms: timing.lease_ms,
            max_lag_ms: 10_000,
            stall_ms: 30_000,
            witness: false,
            user: None,
            password_file: None,
            tls: false,
            tls_ca: None,
            allow_unencrypted: false,
            listen: Vec::new(),
        }
    }
}

/// Failover, as [`super::prepare`] found it.
pub struct Plan {
    mode: FailoverMode,
    voters: Vec<String>,
    me: usize,
    checksum: VotersChecksum,
    /// How this server connects to each other voter. `None` for itself.
    links: Vec<Option<nova_client::Options>>,
    timing: Timing,
    max_lag_ms: u64,
    stall_ms: u64,
    path: PathBuf,
    /// What `VOTES` held, if it exists.
    stored: Option<Votes>,
    /// How this server follows each other voter once it is the primary, with `failover = "on"`. Empty otherwise.
    follows: Vec<Option<nova_client::Options>>,
}

impl Plan {
    /// Prepares to follow any other voter, with the settings with which a replica connects to its primary, since the
    /// voters may choose any of them.
    ///
    /// # Errors
    ///
    /// Says which voter the settings don't fit.
    pub(super) fn add_follows(
        &mut self,
        make: impl Fn(&str) -> anyhow::Result<nova_client::Options>,
    ) -> anyhow::Result<()> {
        if self.mode != FailoverMode::On {
            return Ok(());
        }
        self.follows = self
            .voters
            .iter()
            .enumerate()
            .map(|(index, address)| {
                (index != self.me)
                    .then(|| {
                        make(address).with_context(|| {
                            format!(
                                "with failover on, this server may have to follow the voter {} of voters, with the \
                                 settings for a primary",
                                index + 1
                            )
                        })
                    })
                    .transpose()
            })
            .collect::<anyhow::Result<_>>()?;
        Ok(())
    }
}

/// Says why the voters didn't elect this replica within `wait`, for `REPLICA PROMOTE`: the voters that refused it,
/// with their reasons, and what a person can do.
fn not_elected(refused: &[(String, &'static str)], wait: Duration) -> String {
    let mut text = format!(
        "a majority of the voters didn't elect this replica within {} seconds",
        wait.as_secs()
    );
    if !refused.is_empty() {
        let reasons: Vec<_> = refused
            .iter()
            .map(|(voter, code)| format!("{voter} {code}"))
            .collect();
        let _ = write!(text, ". They refused it: {}", reasons.join(", "));
    }
    if refused
        .iter()
        .any(|&(_, code)| code == Reason::OldData.code())
    {
        text.push_str(
            ". OLD_DATA: by what a voter heard from the primary, this replica lacks more of the primary's changes than \
             max_failover_lag_ms. REPLICA PROMOTE FORCE takes over without them. They stay in the old primary's log, \
             which helps only if its disk survived",
        );
    } else {
        text.push_str(
            ". They may still choose a primary by themselves. If a majority is lost for good, REPLICA PROMOTE ALONE \
             makes this server the primary without them",
        );
    }
    text
}

/// The file that says that `REPLICA PROMOTE ALONE` turned failover off on this server, next to `VOTES`. Failover stays
/// off until a person deletes it.
pub const OFF_FILE_NAME: &str = "FAILOVER_OFF";

/// Checks the settings for failover, and reads `VOTES`. Returns `None` if failover is off, by its setting or because
/// `REPLICA PROMOTE ALONE` turned it off.
///
/// # Errors
///
/// Returns an error if the settings don't fit together, if this server isn't in the list of voters, or if `VOTES` is
/// damaged.
pub fn plan(directory: &Path, settings: &FailoverSettings) -> anyhow::Result<Option<Plan>> {
    if settings.mode == FailoverMode::Off {
        if settings.witness {
            bail!("witness needs the setting failover");
        }
        return Ok(None);
    }
    let off = directory.join(OFF_FILE_NAME);
    match fs::metadata(&off) {
        Ok(_) => {
            warn!(
                file = %off.display(),
                "failover stays off: REPLICA PROMOTE ALONE turned it off on this server. Once the other servers follow \
                 this one again, delete the file and restart this server to vote again"
            );
            return Ok(None);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context(format!("failed to read {}", off.display())),
    }
    let Some(Voters(voters)) = &settings.voters else {
        bail!("failover needs the setting voters: the address of every voter, this one included");
    };
    if voters.len() < 3 {
        bail!(
            "failover needs at least three voters, such as two servers with data and a witness, and voters has {}",
            voters.len()
        );
    }
    if let Some((index, address)) = voters
        .iter()
        .enumerate()
        .find(|&(index, address)| voters[..index].contains(address))
    {
        bail!(
            "{address} is in voters twice, the second time at place {}",
            index + 1
        );
    }
    let me = find_me(voters, &settings.listen)?;
    let links = voters
        .iter()
        .enumerate()
        .map(|(index, address)| {
            (index != me)
                .then(|| client_options(address, settings))
                .transpose()
        })
        .collect::<anyhow::Result<_>>()?;
    let path = directory.join(VOTES_FILE_NAME);
    // Far more than the votes of any number of terms take.
    let stored = match nova_engine::read_whole(&path, 16 << 20) {
        Ok(bytes) => {
            let decoded =
                Votes::decode(&bytes).with_context(|| format!("{} is damaged", path.display()))?;
            // A vote that was forgotten after a loss of power could be given twice in one term.
            super::make_durable(&path)?;
            Some(decoded)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context(format!("failed to read {}", path.display())),
    };
    let timing = Timing {
        lease_ms: settings.lease_ms,
        ..Timing::default()
    };
    Ok(Some(Plan {
        mode: settings.mode,
        checksum: VotersChecksum::of(voters),
        voters: voters.clone(),
        me,
        links,
        timing,
        max_lag_ms: settings.max_lag_ms,
        stall_ms: settings.stall_ms,
        path,
        stored,
        follows: Vec::new(),
    }))
}

/// Finds this server in the list: the address whose port it listens on, at an address of this machine.
fn find_me(voters: &[String], listen: &[String]) -> anyhow::Result<usize> {
    let listening: Vec<(&str, &str)> = listen.iter().filter_map(|address| split(address)).collect();
    let mut found = Vec::new();
    for (index, voter) in voters.iter().enumerate() {
        let Some((host, port)) = split(voter) else {
            bail!("{voter} in voters has no port, such as 10.0.0.5:7422");
        };
        let matches = listening.iter().any(|&(own_host, own_port)| {
            own_port == port
                && (own_host.eq_ignore_ascii_case(host)
                    || is_unspecified(own_host) && is_this_machine(voter))
        });
        if matches {
            found.push(index);
        }
    }
    match found.as_slice() {
        [index] => Ok(*index),
        [] => bail!(
            "none of the voters is this server, which listens on {}. Each server needs its own address in voters",
            listen.join(" and ")
        ),
        _ => bail!("more than one of the voters could be this server: {voters:?}"),
    }
}

fn split(address: &str) -> Option<(&str, &str)> {
    let (host, port) = address.rsplit_once(':')?;
    Some((host.trim_start_matches('[').trim_end_matches(']'), port))
}

fn is_unspecified(host: &str) -> bool {
    host.is_empty() || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_unspecified())
}

/// Whether an address belongs to this machine: one of its addresses can be bound.
fn is_this_machine(address: &str) -> bool {
    if is_local(address) {
        return true;
    }
    let Ok(resolved) = address.to_socket_addrs() else {
        return false;
    };
    resolved
        .into_iter()
        .any(|socket| UdpSocket::bind((socket.ip(), 0)).is_ok())
}

/// How a voter connects to another.
fn client_options(
    address: &str,
    settings: &FailoverSettings,
) -> anyhow::Result<nova_client::Options> {
    let mut options = nova_client::Options::new(address);
    if let Some(file) = &settings.password_file {
        let password = crate::read_password(Some(file), Err(std::env::VarError::NotPresent))?;
        if let Some(password) = password {
            options = options.password(password.reveal());
        }
    }
    if let Some(user) = &settings.user {
        options = options.user(user);
    }
    if settings.tls {
        options = encrypt(options, settings.tls_ca.as_deref())?;
    } else if !settings.allow_unencrypted && !is_local(address) {
        bail!(
            "a voter logs in to {address}, which is another machine. Set voters_tls, or voters_allow_unencrypted \
             for a network that you trust"
        );
    }
    Ok(options.answer_timeout(SEND_TIMEOUT))
}

/// A message from another voter.
struct Received {
    from: usize,
    envelope: Envelope,
    message: VoterMessage,
}

/// Where failover stands, for `REPLICA`, `/status`, and metrics.
#[derive(Clone, Debug, Default)]
pub struct FailoverReport {
    pub mode: FailoverMode,
    pub voters: usize,
    /// The highest term that this voter knows.
    pub term: u64,
    /// The voter that it takes for the primary.
    pub primary: Option<String>,
    /// Whether the voters take this server for the primary.
    pub is_primary: bool,
    /// Until when the primary's lease lasts, by [`clock::steady_ms`].
    lease_until: Option<Millis>,
    /// Voters that this one heard from within a lease, itself included.
    pub reachable: usize,
    /// How long a lease of the primary lasts from when it gets one.
    pub lease: Duration,
    /// How old the data of a replica may be that takes over.
    pub max_lag: Duration,
    /// Elections that this server won.
    pub wins: u64,
    /// Messages for other voters that were dropped because their connection was too slow or remade.
    pub dropped: u64,
    /// Whether another primary reached this voter within a lease, so that its lease may rest on this voter.
    pub hears_primary: bool,
    /// Why failover can't do its work, if it can't.
    pub failing: Option<String>,
    /// After a handover: the address of the voter that stood in the only term in which this server may take over.
    pub waits_for: Option<String>,
    /// The voters that refused this server in its last election, with the code of the reason, until it wins or follows
    /// a primary.
    pub refused: Vec<(String, &'static str)>,
}

impl FailoverReport {
    /// How long the lease lasts still.
    #[must_use]
    pub fn lease_left(&self) -> Duration {
        self.lease_until.map_or(Duration::ZERO, |until| {
            Duration::from_millis(until.saturating_sub(clock::steady_ms()))
        })
    }
}

/// Whether this server can store what taking over needs, and when it may stand again after a takeover that failed.
#[derive(Debug, Default)]
struct Readiness {
    /// When the last trial began, by the voter's clock, if one did.
    tried_at: Option<Millis>,
    /// When the last trial ended, by the voter's clock, if one did.
    ended_at: Option<Millis>,
    /// Whether a trial runs now.
    trying: bool,
    /// Whether a trial ended, and why the last one failed if it did.
    tried: bool,
    trial_failed: Option<String>,
    /// How many takeovers failed in a row, in which term and why the last one did, and until when this server doesn't
    /// stand.
    takeovers_failed: u32,
    takeover_failed: Option<(u64, String)>,
    stand_after: Millis,
}

impl Readiness {
    /// For how long the trial that runs now has run, once that is [`TRIAL_SLOW_MS`] or more: the disk may hang, so the
    /// last trial that passed says nothing anymore.
    fn slow_for(&self, now: Millis) -> Option<Millis> {
        let ran = now.saturating_sub(self.tried_at?);
        (self.trying && ran >= TRIAL_SLOW_MS).then_some(ran)
    }
}

/// A request to stand at once, and where the voter task answers with the term that this replica won.
struct Stand {
    force: bool,
    /// The voter's term when it was asked. Only a primary of a later term was chosen instead.
    since: u64,
    answer: oneshot::Sender<Result<(u64, TermId), String>>,
}

/// What the voter task and the connections share.
pub struct Voting {
    plan: Plan,
    inbox: mpsc::Sender<Received>,
    taken: Mutex<Option<mpsc::Receiver<Received>>>,
    report: Mutex<FailoverReport>,
    /// When the voter started, by [`clock::steady_ms`], which can't be set and goes on while the system is suspended.
    clock: Millis,
    /// Until when, by that clock in milliseconds, this primary holds a lease. 0 if it holds none.
    lease_until: AtomicU64,
    /// Asks the voter task to stand at once, for `REPLICA PROMOTE`.
    stands: mpsc::Sender<Stand>,
    stands_taken: Mutex<Option<mpsc::Receiver<Stand>>>,
    /// Asks the voter task to give up the lease, when this primary hands over to a replica.
    release: Notify,
    /// Asks the voter task to be the primary again after a handover that nobody finished.
    resume: Notify,
    /// For each voter of another version of `VOTE`, what it answered, or what this one answered it, until they talk.
    other_version: Mutex<Vec<Option<String>>>,
    /// Whether `REPLICA PROMOTE ALONE` turned failover off, and the signal for the voter task to stop.
    off: AtomicBool,
    stop: Notify,
    readiness: Mutex<Readiness>,
    /// Since when tests pretend that the disk hangs.
    #[cfg(test)]
    pub(super) hung_since: Mutex<Option<std::time::Instant>>,
    /// How far tests moved the voter's clock ahead, as a suspend does.
    #[cfg(test)]
    pub(super) clock_ahead_ms: AtomicU64,
    /// How many more checks of the lease tests let pass, before the lease seems over.
    #[cfg(test)]
    pub(super) lease_checks_left: Mutex<Option<u32>>,
    /// Whether tests keep the voter's history as it is on each tick, so that only a refresh for a message or a
    /// request to stand can bring it up to date. A tick holds it while it refreshes.
    #[cfg(test)]
    pub(super) ticks_keep_history: Mutex<bool>,
    /// How often the voter's history was brought up to date.
    #[cfg(test)]
    pub(super) history_refreshes: AtomicU64,
    /// The places of the voters whose messages tests make this voter ignore, as a cut network.
    #[cfg(test)]
    pub(super) deaf_to: Mutex<Vec<usize>>,
}

/// The answer to a write or another change that this primary can't confirm.
fn no_majority() -> Refusal {
    Refusal::new(
        "NO_MAJORITY",
        "this server can't confirm with a majority of the voters that it is still the primary, so it accepts no \
         changes until it can. A write or other change that got this answer may have been carried out",
    )
}

impl Voting {
    pub(super) fn new(plan: Plan) -> Self {
        let other_version = Mutex::new(vec![None; plan.voters.len()]);
        let (inbox, taken) = mpsc::channel(INBOX);
        let (stands, stands_taken) = mpsc::channel(1);
        let report = FailoverReport {
            mode: plan.mode,
            voters: plan.voters.len(),
            reachable: 1,
            lease: Duration::from_millis(plan.timing.lease_ms),
            max_lag: Duration::from_millis(plan.max_lag_ms),
            ..FailoverReport::default()
        };
        Self {
            plan,
            inbox,
            taken: Mutex::new(Some(taken)),
            report: Mutex::new(report),
            clock: clock::steady_ms(),
            lease_until: AtomicU64::new(0),
            stands,
            stands_taken: Mutex::new(Some(stands_taken)),
            release: Notify::new(),
            resume: Notify::new(),
            other_version,
            off: AtomicBool::new(false),
            stop: Notify::new(),
            readiness: Mutex::new(Readiness::default()),
            #[cfg(test)]
            hung_since: Mutex::new(None),
            #[cfg(test)]
            clock_ahead_ms: AtomicU64::new(0),
            #[cfg(test)]
            lease_checks_left: Mutex::new(None),
            #[cfg(test)]
            ticks_keep_history: Mutex::new(false),
            #[cfg(test)]
            history_refreshes: AtomicU64::new(0),
            #[cfg(test)]
            deaf_to: Mutex::new(Vec::new()),
        }
    }

    /// Returns for how long the disk has kept writes waiting.
    #[cfg_attr(
        not(test),
        expect(clippy::unused_self, reason = "tests pretend that the disk hangs")
    )]
    fn disk_waited(&self, hub: &Hub) -> Duration {
        let waited = hub.engine.disk_waited();
        #[cfg(test)]
        let waited = {
            let hung = self
                .hung_since
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            hung.map_or(waited, |since| waited.max(since.elapsed()))
        };
        waited
    }

    /// Returns the time by the voter's clock.
    fn now(&self) -> Millis {
        let now = clock::since_ms(self.clock);
        #[cfg(test)]
        let now = now + self.clock_ahead_ms.load(Ordering::Relaxed);
        now
    }

    /// Returns whether the voters choose the primary.
    pub(super) fn promotes(&self) -> bool {
        self.plan.mode == FailoverMode::On && !self.is_off()
    }

    /// Returns whether `REPLICA PROMOTE ALONE` turned failover off.
    fn is_off(&self) -> bool {
        self.off.load(Ordering::Acquire)
    }

    fn lock_readiness(&self) -> MutexGuard<'_, Readiness> {
        self.readiness
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether this server may stand as far as the disk goes: the last trial of what taking over needs passed, and no
    /// pause after a takeover that failed holds it.
    fn ready_to_stand(&self, now: Millis) -> bool {
        let readiness = self.lock_readiness();
        readiness.tried
            && readiness.trial_failed.is_none()
            && readiness.slow_for(now).is_none()
            && now >= readiness.stand_after
    }

    /// Starts a trial of what taking over needs on a thread for blocking work, if this server may stand and one is due:
    /// once when the voter starts, while it has heard no primary for a while, and more often while the last trial or
    /// takeover failed. Its result counts from when it ends.
    fn try_if_due(&self, hub: &Arc<Hub>, node: &Node, now: Millis) {
        let mut readiness = self.lock_readiness();
        if !matches!(hub.role(), Role::Replica | Role::HandingOver) {
            // A replica tries again before it stands, whatever was found before it was something else.
            if !readiness.trying {
                *readiness = Readiness::default();
            }
            return;
        }
        if readiness.takeovers_failed > 0 && now >= readiness.stand_after && node.hears_primary(now)
        {
            // Another server is the primary, the old one or a new one, and this one doesn't stand while it hears it.
            readiness.takeovers_failed = 0;
            readiness.takeover_failed = None;
        }
        if readiness.trying {
            return;
        }
        let since = readiness
            .ended_at
            .map_or(Millis::MAX, |at| now.saturating_sub(at));
        let took = match (readiness.tried_at, readiness.ended_at) {
            (Some(began), Some(ended)) => ended.saturating_sub(began),
            _ => 0,
        };
        let every = TRY_EVERY_MS.max(took.saturating_mul(2));
        let failing = readiness.trial_failed.is_some() || readiness.takeovers_failed > 0;
        let due = !readiness.tried
            || failing && since >= TRY_AGAIN_MS
            || node.primary_silent_ms(now) >= TRY_AFTER_SILENCE_MS && since >= every;
        if !due {
            return;
        }
        readiness.trying = true;
        readiness.tried_at = Some(now);
        drop(readiness);
        let hub = Arc::clone(hub);
        tokio::task::spawn_blocking(move || {
            // A trial that panics fails like one that finds no room, and the next one begins in time.
            let tried =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hub.try_storage()))
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("the trial panicked")));
            if let Some(voting) = hub.voting.as_ref() {
                voting.lock_readiness().trying = false;
                voting.note_trial(tried.as_ref().map_err(|error| format!("{error:#}")).err());
            }
        });
    }

    /// Notes what a trial of what taking over needs found. Once there is room again, a pause after a takeover that
    /// failed for lack of it ends: the disk was the reason.
    pub(super) fn note_trial(&self, failed: Option<String>) {
        let mut readiness = self.lock_readiness();
        if failed.is_none() && readiness.trial_failed.is_some() {
            readiness.stand_after = 0;
        }
        if let Some(error) = &failed
            && readiness.trial_failed.is_none()
        {
            warn!(
                error,
                "this server can't store what taking over needs, so it doesn't stand for primary"
            );
        } else if failed.is_none() && readiness.trial_failed.is_some() {
            info!(
                "this server can store what taking over needs again, so it may stand for primary"
            );
        }
        readiness.tried = true;
        readiness.trial_failed = failed;
        readiness.ended_at = Some(self.now());
    }

    /// Notes that the voters elected this server in `term` and it couldn't become the primary: it doesn't stand for a
    /// while, which grows with each takeover that fails in a row.
    fn note_takeover_failed(&self, term: u64, error: String, now: Millis) {
        let mut readiness = self.lock_readiness();
        readiness.takeovers_failed = readiness.takeovers_failed.saturating_add(1);
        let doublings = readiness.takeovers_failed.saturating_sub(1).min(16);
        let pause = FIRST_TAKEOVER_PAUSE_MS
            .saturating_mul(1 << doublings)
            .min(MAX_TAKEOVER_PAUSE_MS);
        readiness.stand_after = now.saturating_add(pause);
        readiness.takeover_failed = Some((term, error));
    }

    /// Notes that this server took over, or follows a primary that the voters chose: nothing holds it back any more.
    fn note_takeover_over(&self) {
        let mut readiness = self.lock_readiness();
        readiness.takeovers_failed = 0;
        readiness.takeover_failed = None;
        readiness.stand_after = 0;
    }

    /// Says why this server doesn't stand as far as the disk goes, if it doesn't.
    fn not_ready(&self, now: Millis) -> Option<String> {
        let readiness = self.lock_readiness();
        if let Some(ms) = readiness.slow_for(now) {
            return Some(format!(
                "a trial of what taking over needs has run for {ms} ms, so this server doesn't stand for primary until \
                 it ends"
            ));
        }
        if let Some(error) = &readiness.trial_failed {
            return Some(format!(
                "this server can't store what taking over needs, so it doesn't stand for primary: {error}"
            ));
        }
        let (term, error) = readiness.takeover_failed.as_ref()?;
        let left = readiness.stand_after.saturating_sub(now);
        Some(if left > 0 {
            format!(
                "the voters elected this server in term {term}, but it couldn't become the primary: {error}. It \
                 doesn't stand for {left} ms, so that another replica can take over"
            )
        } else {
            format!(
                "the voters elected this server in term {term}, but it couldn't become the primary: {error}. It may \
                 stand again"
            )
        })
    }

    /// Turns failover off for good, for `REPLICA PROMOTE ALONE`: writes the file that keeps it off after a restart, then
    /// stops the voter task. Returns `false` if it was off already. Writes a file, so it runs on a thread for blocking
    /// work.
    ///
    /// # Errors
    ///
    /// Fails when the file can't be written. Failover is still on then.
    pub(super) fn turn_off(&self) -> anyhow::Result<bool> {
        if self.is_off() {
            return Ok(false);
        }
        let path = self.plan.path.with_file_name(OFF_FILE_NAME);
        let write = || -> io::Result<()> {
            let mut file = nova_engine::create_replacing(&path)?;
            writeln!(
                file,
                "REPLICA PROMOTE ALONE turned failover off on this server. Delete this file and restart it to vote again"
            )?;
            nova_engine::durable::file(&file)?;
            nova_engine::durable::parent(&path)
        };
        if let Err(error) = write() {
            // A start that finds the file keeps failover off, although the client was told that it is still on.
            let removed = match fs::remove_file(&path) {
                Ok(()) => {
                    nova_engine::durable::step(&path);
                    // The file may come back after a loss of power if this fails too, as on a full disk.
                    nova_engine::durable::parent(&path)
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            };
            let failed = Err(error).with_context(|| format!("failed to write {}", path.display()));
            if let Err(error) = removed {
                warn!(%error, file = %path.display(), "can't remove the file for good");
                return failed.with_context(|| {
                    format!(
                        "failover stays on, but {} couldn't be removed for good ({error}), so it may be off after a \
                         restart that follows a loss of power",
                        path.display()
                    )
                });
            }
            return failed;
        }
        self.off.store(true, Ordering::Release);
        self.lease_until.store(0, Ordering::Release);
        self.lock_report().mode = FailoverMode::Off;
        self.stop.notify_one();
        Ok(true)
    }

    /// Asks the voters to elect this replica, for `REPLICA PROMOTE`, and returns the term that they chose. With
    /// `force`, it stands even if it was too far behind at its last contact with the primary.
    ///
    /// # Errors
    ///
    /// Says why the voters didn't elect it in time.
    pub(super) async fn stand(&self, force: bool) -> Result<(u64, TermId), Refusal> {
        let (answer, elected) = oneshot::channel();
        if self
            .stands
            .try_send(Stand {
                force,
                since: u64::MAX,
                answer,
            })
            .is_err()
        {
            return Err(Refusal::new(
                "PROMOTE_FAILED",
                "the voters don't run, or a promotion is under way already",
            ));
        }
        let timing = self.plan.timing;
        // With FORCE, the replica first waits until a lease that rests on it is over, then stands as without.
        let rounds = if force { 3 } else { 2 };
        let wait = Duration::from_millis(rounds * (timing.lease_ms + timing.extra_ms));
        match timeout(wait, elected).await {
            Ok(Ok(Ok(term))) => Ok(term),
            Ok(Ok(Err(text))) => Err(Refusal::new("PROMOTE_FAILED", text)),
            Ok(Err(_)) => Err(Refusal::new("PROMOTE_FAILED", "the voters stopped")),
            Err(_) if force && self.lock_report().hears_primary => Err(Refusal::new(
                "PROMOTE_FAILED",
                format!(
                    "the primary still reaches this replica, so its lease may rest on it, and the voters didn't elect \
                     it within {} seconds: FORCE doesn't override a lease. If the primary is gone for the others, stop \
                     it, and this replica stands once its lease is over. REPLICA PROMOTE ALONE makes this server the \
                     primary without asking anybody, and turns failover off on it: if the old primary still reaches \
                     a majority, both accept writes then",
                    wait.as_secs()
                ),
            )),
            Err(_) => Err(Refusal::new(
                "PROMOTE_FAILED",
                not_elected(&self.lock_report().refused, wait),
            )),
        }
    }

    /// Gives up the primary's lease, so that the voters needn't wait for it to end.
    pub(super) fn release(&self) {
        self.release.notify_one();
    }

    /// Asks to be the primary again after giving up the lease for a handover that nobody finished. The voters answer
    /// once the replica could have been elected, unless they elected it or another.
    pub(super) fn resume(&self) {
        self.resume.notify_one();
    }

    /// Notes what the voter at `index` of another version of `VOTE` answered, or `None` once they talk.
    fn note_other_version(&self, index: usize, text: Option<String>) {
        if let Some(slot) = self
            .other_version
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(index)
        {
            *slot = text;
        }
    }

    /// Publishes how long this primary holds its lease, for writes.
    fn publish_lease(&self, node: &Node, now: Millis) {
        let left = if node.is_primary() {
            node.lease_left(now)
        } else {
            0
        };
        let until = if left > 0 { now + left } else { 0 };
        self.lease_until.store(until, Ordering::Release);
    }

    /// Refuses a write unless this primary holds a lease, with `failover = "on"`.
    pub(super) fn lease_refusal(&self) -> Option<Refusal> {
        #[cfg(test)]
        if let Some(left) = self
            .lease_checks_left
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            if *left == 0 {
                return Some(no_majority());
            }
            *left -= 1;
        }
        if !self.promotes() || self.now() < self.lease_until.load(Ordering::Acquire) {
            return None;
        }
        Some(no_majority())
    }

    fn lock_report(&self) -> MutexGuard<'_, FailoverReport> {
        self.report.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Says where failover stands.
    #[must_use]
    pub fn report(&self) -> FailoverReport {
        self.lock_report().clone()
    }

    /// Lets another voter in with `VOTE`, if the versions and its place fit. `place` counts from 1.
    ///
    /// # Errors
    ///
    /// Returns the refusal for the other voter.
    pub fn admit(&self, lowest: u32, highest: u32, place: usize) -> Result<usize, Refusal> {
        if !(lowest..=highest).contains(&VERSION) {
            let text = format!(
                "the other voter speaks versions {lowest} to {highest} of VOTE, and this one only {VERSION}, so they \
                 don't vote together. Upgrade the older one"
            );
            warn!(place, text, "a voter of another version wants to vote");
            let noted = format!(
                "the voter at place {place} speaks versions {lowest} to {highest} of VOTE, and this one only \
                 {VERSION}, so they don't vote together"
            );
            self.note_other_version(place.wrapping_sub(1), Some(noted));
            return Err(Refusal::new("REPLICATION_VERSION", text));
        }
        if self.is_off() {
            return Err(Refusal::new(
                "FAILOVER_OFF",
                "REPLICA PROMOTE ALONE turned failover off on this server",
            ));
        }
        let index = place.wrapping_sub(1);
        if index >= self.plan.voters.len() || index == self.plan.me {
            return Err(Refusal::new(
                "INVALID_ARGUMENT",
                format!(
                    "this voter is at place {} of {} voters, so another one is between 1 and {} and not {place}",
                    self.plan.me + 1,
                    self.plan.voters.len(),
                    self.plan.voters.len()
                ),
            ));
        }
        self.note_other_version(index, None);
        Ok(index)
    }
}

/// Parses `VOTE <lowest> <highest> <place>`, if the line is that command.
pub fn parse_vote(line: &str) -> Option<Result<(u32, u32, usize), Refusal>> {
    let mut words = line.split_ascii_whitespace();
    if !words.next()?.eq_ignore_ascii_case("VOTE") {
        return None;
    }
    let mut number = || words.next().and_then(|word| word.parse::<u32>().ok());
    let parsed = (number(), number(), number(), words.next());
    Some(match parsed {
        (Some(lowest), Some(highest), Some(place), None) if lowest <= highest => {
            Ok((lowest, highest, place as usize))
        }
        _ => Err(Refusal::new(
            "WRONG_ARITY",
            "wrong number of arguments, expected VOTE <lowest version> <highest version> <place of the sender>",
        )),
    })
}

/// The answer that switches a connection to votes.
pub fn accepted() -> String {
    format!("OK {VERSION} {}", env!("CARGO_PKG_VERSION"))
}

/// Reads the messages of another voter on a connection that `VOTE` switched over, and hands them to the voter task,
/// until the connection ends, goes silent, or the server stops.
///
/// # Errors
///
/// Returns an error if the connection fails or sends something that isn't a message.
pub async fn serve_voter(
    reader: impl AsyncRead + Unpin,
    input: Vec<u8>,
    hub: Arc<Hub>,
    from: usize,
    mut shutdown: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let Some(voting) = hub.voting.as_ref() else {
        return Ok(());
    };
    let mut messages = Messages { reader, input };
    loop {
        let next = tokio::select! {
            next = timeout(SILENCE, messages.next()) => next,
            _ = shutdown.changed() => return Ok(()),
        };
        let Some((envelope, message)) = next.context("the voter sent nothing for too long")??
        else {
            return Ok(());
        };
        #[cfg(test)]
        if voting
            .deaf_to
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&from)
        {
            continue;
        }
        if matches!(message, VoterMessage::Release { .. }) {
            hub.note_step(|| format!("voter {}: reads {message:?} from {from}", voting.plan.me));
        }
        let received = Received {
            from,
            envelope,
            message,
        };
        if voting.inbox.send(received).await.is_err() {
            // The voter task ended, so the server stops.
            return Ok(());
        }
    }
}

/// Reads messages between voters.
struct Messages<R> {
    reader: R,
    input: Vec<u8>,
}

impl<R: AsyncRead + Unpin> Messages<R> {
    /// Returns the next message, or `None` if the other side closed the connection between two. Waiting can be
    /// cancelled without losing anything.
    async fn next(&mut self) -> anyhow::Result<Option<(Envelope, VoterMessage)>> {
        loop {
            if let Some((envelope, message, used)) = decode_voter(&self.input)? {
                self.input.drain(..used);
                return Ok(Some((envelope, tidy(message))));
            }
            self.input.reserve(READ_BYTES);
            if self.reader.read_buf(&mut self.input).await? == 0 {
                if self.input.is_empty() {
                    return Ok(None);
                }
                bail!("the connection ended in the middle of a message");
            }
        }
    }
}

/// Shortens the texts in a message of another voter, which can have any characters.
fn tidy(message: VoterMessage) -> VoterMessage {
    match message {
        VoterMessage::NewPrimary {
            term,
            term_id,
            address,
        } => VoterMessage::NewPrimary {
            term,
            term_id,
            address: heard(address),
        },
        VoterMessage::Refused { refusal, text } => VoterMessage::Refused {
            refusal,
            text: heard(text),
        },
        message => message,
    }
}

/// Votes until the server stops. Starts once the server knows its stream, which a new replica learns from its first
/// copy or from the first changes of its primary.
pub async fn vote(hub: Arc<Hub>, mut shutdown: watch::Receiver<bool>) {
    let Some(voting) = hub.voting.as_ref() else {
        return;
    };
    let (Some(mut inbox), Some(mut stands)) = (take(&voting.taken), take(&voting.stands_taken))
    else {
        return;
    };
    // The request to stand that waits for the voters' answer.
    let mut standing: Option<Stand> = None;
    let plan = &voting.plan;
    let Some((state, witness)) = wait_for_stream(&hub, &mut shutdown).await else {
        return;
    };
    if voting.is_off() {
        return;
    }
    let (outboxes, mut links) = start_links(&hub, plan);
    let now = || voting.now();
    let mut node = start_node(&hub, plan, &state, now());
    info!(
        mode = %plan.mode,
        place = plan.me + 1,
        voters = plan.voters.len(),
        term = node.votes().term,
        witness,
        "failover votes"
    );
    let mut heard = vec![None; plan.voters.len()];
    // The voter that this replica follows, if it is one of them.
    let mut following = (state.role == Role::Replica)
        .then(|| {
            plan.voters
                .iter()
                .position(|address| *address == state.address)
        })
        .flatten();
    let mut ticks = interval(TICK);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // For how long the disk has kept writes waiting, once that is too long.
    let mut stalled = None;
    // When the voter last ran, to notice a clock that jumped ahead.
    let mut ran_at = now();
    loop {
        let outputs = tokio::select! {
            _ = ticks.tick() => {
                note_gap(&mut node, &mut ran_at, now());
                on_tick(&hub, voting, &mut node, witness, &mut stalled, now())
            }
            Some(mut stand) = stands.recv() => {
                note_gap(&mut node, &mut ran_at, now());
                let force = stand.force;
                stand.since = node.votes().term;
                standing = Some(stand);
                refresh_history(&hub, voting, &mut node, witness, stalled.is_some());
                let out = node.stand_now(now(), force);
                note_stand(&hub, voting, &out);
                out
            }
            () = voting.stop.notified() => {
                warn!("failover is off on this server, so it stops voting");
                break;
            }
            () = voting.release.notified() => {
                note_gap(&mut node, &mut ran_at, now());
                info!("this primary hands over, so it gives up its lease");
                hub.note_step(|| format!("voter {}: releases", voting.plan.me));
                node.release(now())
            }
            () = voting.resume.notified() => {
                info!("nobody finished the handover, so this server is the primary again once the replica can't win");
                node.resume();
                Vec::new()
            }
            Some(received) = inbox.recv() => {
                note_gap(&mut node, &mut ran_at, now());
                heard[received.from] = Some(now());
                // It speaks this version, whatever it answered before.
                voting.note_other_version(received.from, None);
                refresh_history(&hub, voting, &mut node, witness, stalled.is_some());
                note_received(&hub, voting, &received);
                node.receive(received.from, &received.envelope, received.message, now())
            }
            _ = shutdown.changed() => break,
        };
        // A primary that learned of a newer term stops confirming writes before anything else happens.
        voting.publish_lease(&node, now());
        let mut task = Voter {
            node: &mut node,
            following: &mut following,
            standing: &mut standing,
        };
        let carried = carry_out(&hub, &mut task, &outboxes, outputs).await;
        voting.publish_lease(&node, now());
        if let Err(error) = carried {
            warn!(%error, "failover stops: this voter can't store its votes, so it can't vote safely");
            voting.lock_report().failing =
                Some(format!("can't store {VOTES_FILE_NAME}: {error:#}"));
            break;
        }
        note(voting, &node, &heard, stalled, now());
    }
    voting.lease_until.store(0, Ordering::Release);
    // Ends the connections to the others.
    drop(outboxes);
    links.shutdown().await;
}

/// Notes for tests that the voter was asked to stand, and how many voters it asked at once.
fn note_stand(hub: &Hub, voting: &Voting, out: &[Output]) {
    hub.note_step(|| {
        let is_ask = |output: &&Output| {
            matches!(
                output,
                Output::Send {
                    message: VoterMessage::Ask(_),
                    ..
                }
            )
        };
        let asks = out.iter().filter(is_ask).count();
        format!("voter {}: stands now, and asks {asks}", voting.plan.me)
    });
}

/// Notes for tests a message that the voter takes, other than beats and rounds.
fn note_received(hub: &Hub, voting: &Voting, received: &Received) {
    if !matches!(
        received.message,
        VoterMessage::Beat(_) | VoterMessage::Lease { .. }
    ) {
        hub.note_step(|| {
            format!(
                "voter {}: receives {:?} from {} in term {}",
                voting.plan.me, received.message, received.from, received.envelope.term
            )
        });
    }
}

/// Holds back the votes of a voter whose clock moved on by more than [`GAP_MS`] since it last ran, as at a start. The
/// voter runs every [`TICK`], so the clock jumped, or the process didn't run, and a promise that it gave before may have
/// been measured across the gap. A clock that goes on while the system is suspended measures a suspend rightly, so this
/// only matters for a clock that misbehaves. Redis Sentinel stops acting for a while after such a gap, too.
fn note_gap(node: &mut Node, ran_at: &mut Millis, now: Millis) {
    let gap = now.saturating_sub(*ran_at);
    if gap > GAP_MS {
        warn!(
            gap_ms = gap,
            "the voter's clock moved on further than expected since it last ran, so it votes for nobody for a lease"
        );
        node.hold_votes(now);
    }
    *ran_at = now;
}

/// Waits until the server knows its stream, and returns its state and whether it is a witness, or nothing if it stops
/// first.
pub(super) async fn wait_for_stream(
    hub: &Hub,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<(ReplicationState, bool)> {
    // Every lease that a voter counts begins once it votes, so it starts as soon as the stream is known. The check once
    // a second is there in case a wake-up is missed.
    let mut wait = interval(Duration::from_secs(1));
    loop {
        let known = hub.stream_known();
        tokio::pin!(known);
        known.as_mut().enable();
        let state = hub.lock_state().clone();
        let witness = state.role == Role::Witness;
        if witness || !state.stream.is_none() && !hub.has_copy() {
            return Some((state, witness));
        }
        tokio::select! {
            _ = wait.tick() => {}
            () = known => {}
            _ = shutdown.changed() => return None,
        }
    }
}

/// Where to put the messages for each voter, but this one.
type Outboxes = Vec<Option<mpsc::Sender<Vec<u8>>>>;

/// Opens a connection to each of the other voters, and returns where to put what is for each.
fn start_links(hub: &Arc<Hub>, plan: &Plan) -> (Outboxes, JoinSet<()>) {
    let mut outboxes = Vec::with_capacity(plan.voters.len());
    let mut links = JoinSet::new();
    for (index, options) in plan.links.iter().enumerate() {
        let Some(options) = options.clone() else {
            outboxes.push(None);
            continue;
        };
        let (sender, receiver) = mpsc::channel(OUTBOX);
        outboxes.push(Some(sender));
        links.spawn(link(options, plan.me, receiver, Arc::clone(hub), index));
    }
    (outboxes, links)
}

/// Lets time pass for the voter. A server whose disk has kept writes waiting for `failover_stall_ms` doesn't stand, and
/// a primary keeps quiet, since it would still get leases and nobody would take over otherwise. Its lease runs out, and
/// once the disk answers again it asks for one again, which it gets unless the voters chose another primary meanwhile.
/// It also starts a trial of what taking over needs when one is due.
fn on_tick(
    hub: &Arc<Hub>,
    voting: &Voting,
    node: &mut Node,
    witness: bool,
    stalled: &mut Option<Duration>,
    now: Millis,
) -> Vec<Output> {
    if witness {
        return node.tick(now);
    }
    voting.try_if_due(hub, node, now);
    let plan = &voting.plan;
    let waited = voting.disk_waited(hub);
    let was_stalled = stalled.is_some();
    *stalled = (waited >= Duration::from_millis(plan.stall_ms)).then_some(waited);
    #[cfg(test)]
    let keeps = voting
        .ticks_keep_history
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    #[cfg(test)]
    let keep = *keeps;
    #[cfg(not(test))]
    let keep = false;
    if !keep {
        refresh_history(hub, voting, node, false, stalled.is_some());
    }
    if stalled.is_some() {
        if !was_stalled {
            warn!(
                waited_ms = waited.as_millis(),
                "the disk keeps writes waiting, so this server doesn't stand for primary, and asks for no lease"
            );
        }
    } else if was_stalled {
        info!("the disk answers again");
    }
    node.set_quiet(stalled.is_some());
    node.tick(now)
}

/// Tells the voter what this server has now, whether it may stand, and whether it hands over: on each tick, and before
/// it judges a message or stands, so that it never asks or answers with a history that lacks a stored change. A
/// witness has no history.
fn refresh_history(hub: &Hub, voting: &Voting, node: &mut Node, witness: bool, stalled: bool) {
    if witness {
        return;
    }
    let (history, may_stand) = history_of(hub, &voting.plan, false);
    let ready = voting.ready_to_stand(voting.now());
    node.set_history(history, may_stand && !stalled && ready);
    node.set_age(hub.age(voting.plan.max_lag_ms), voting.now());
    node.set_handed_over(hub.role() == Role::HandingOver);
    #[cfg(test)]
    voting.history_refreshes.fetch_add(1, Ordering::Relaxed);
}

/// Starts the voter with what this server has and what it stored.
fn start_node(hub: &Hub, plan: &Plan, state: &ReplicationState, now: Millis) -> Node {
    let witness = state.role == Role::Witness;
    let (history, _) = history_of(hub, plan, witness);
    let stream = if witness {
        plan.stored.map_or(StreamId::NONE, |votes| votes.stream)
    } else {
        state.stream
    };
    let votes = starting_votes(plan, stream, history.term);
    let setup = Setup {
        me: plan.me,
        voters: plan.voters.len(),
        server: state.server,
        stream,
        checksum: plan.checksum,
        address: plan.voters[plan.me].clone(),
        witness,
        timing: plan.timing,
    };
    let primary = state.role == Role::Primary;
    let mut node = Node::new(setup, votes, primary, history, seed(state), now);
    // It stands only once a trial showed that it can store what taking over needs.
    node.set_history(history, false);
    node.set_handed_over(state.role == Role::HandingOver);
    node
}

/// The votes with which a voter starts: what it stored, if that is for the same stream.
fn starting_votes(plan: &Plan, stream: StreamId, term: u64) -> Votes {
    match plan.stored {
        Some(mut votes) if votes.stream == stream => {
            if votes.voters != plan.checksum {
                info!("the list of voters changed, and the votes stay for the new one");
                votes.voters = plan.checksum;
            }
            votes
        }
        Some(_) => {
            info!("the votes that were stored are for another stream, and start again");
            Votes::new(stream, plan.checksum, term)
        }
        None => Votes::new(stream, plan.checksum, 0),
    }
}

fn seed(state: &ReplicationState) -> u64 {
    let id = state.server.to_bytes();
    let time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.subsec_nanos());
    u64::from_le_bytes(id[..8].try_into().unwrap_or_default()) ^ u64::from(time)
}

/// How much of the stream this server has, and whether it may stand in an election.
fn history_of(hub: &Hub, plan: &Plan, witness: bool) -> (History, bool) {
    if witness {
        return (History::default(), false);
    }
    // The voter never waits for the lock of the state, which is held while it is written to the disk: a slow disk would
    // stop its beats and answers, and hold up a handover.
    // The role first, since the term is stored before it. A term older than the one being stored is still true of the
    // data: a replica stores a new term before it takes changes of that term, and a new primary confirms nothing before
    // its term is stored, so the older term hides no confirmed change from the voters. The position is what the engine
    // has, which is never less than what this server confirmed as stored, so it hides nothing either.
    let role = hub.role();
    let term = hub.last_term();
    let position = Position::new(hub.engine.replication_position().unwrap_or(0));
    let may_stand = match role {
        Role::Replica => {
            !hub.lacks_data()
                && hub.fit() == super::fit::Fit::Fits
                && hub
                    .lag_at_last_contact_ms()
                    .is_some_and(|behind| behind <= plan.max_lag_ms)
        }
        // It has every change that it confirmed. The voter stands for it only in the term right after its history's,
        // in which it can lack nothing that another primary confirmed.
        Role::HandingOver => !hub.lacks_data(),
        _ => false,
    };
    (History { term, position }, may_stand)
}

/// Takes what only the voter task uses, once.
fn take<T>(slot: &Mutex<Option<T>>) -> Option<T> {
    slot.lock().unwrap_or_else(PoisonError::into_inner).take()
}

/// What the voter task changes as it carries out the voter's outputs.
struct Voter<'a> {
    node: &'a mut Node,
    /// The voter that this replica follows, if it is one of them.
    following: &'a mut Option<usize>,
    standing: &'a mut Option<Stand>,
}

/// Does what the voter returned, in order. Stops at the first `VOTES` that can't be stored, so that nothing after it
/// leaves.
async fn carry_out(
    hub: &Arc<Hub>,
    task: &mut Voter<'_>,
    outboxes: &[Option<mpsc::Sender<Vec<u8>>>],
    outputs: Vec<Output>,
) -> anyhow::Result<()> {
    let Some(voting) = hub.voting.as_ref() else {
        return Ok(());
    };
    let plan = &voting.plan;
    // Nobody waits for a request to stand that timed out.
    if task
        .standing
        .as_ref()
        .is_some_and(|stand| stand.answer.is_closed())
    {
        *task.standing = None;
    }
    let mut outputs = std::collections::VecDeque::from(outputs);
    while let Some(output) = outputs.pop_front() {
        match output {
            Output::Store(votes) => {
                let path = plan.path.clone();
                tokio::task::spawn_blocking(move || store(&path, &votes)).await??;
            }
            Output::Send {
                to,
                envelope,
                message,
            } => {
                match &message {
                    VoterMessage::Beat(beat) if beat.primary => hub.note_step(|| {
                        format!(
                            "voter {}: sends round {} to {to}",
                            voting.plan.me, beat.round
                        )
                    }),
                    VoterMessage::Beat(_) | VoterMessage::Lease { .. } => {}
                    _ => hub.note_step(|| {
                        format!("voter {}: sends {message:?} to {to}", voting.plan.me)
                    }),
                }
                send(voting, outboxes, to, &envelope, &message);
            }
            Output::Promote { term, term_id } => {
                hub.note_step(|| format!("voter {}: won term {term}", voting.plan.me));
                voting.lock_report().wins += 1;
                if !voting.promotes() {
                    info!(
                        term,
                        "failover would make this server the primary now, but only observes"
                    );
                } else if let Some(Err(Ok(_))) | None = task
                    .standing
                    .take()
                    .map(|stand| stand.answer.send(Ok((term, term_id))))
                {
                    outputs.extend(take_over(hub, voting, task.node, term, term_id).await);
                }
            }
            Output::StepDown { term } => {
                if voting.promotes() {
                    warn!(
                        term,
                        "another voter knows a newer term, so this server confirms no writes until it holds a lease"
                    );
                } else {
                    info!(
                        term,
                        "failover would stop writes on this server now, since another voter knows a newer term"
                    );
                }
            }
            Output::Follow {
                voter,
                term,
                address,
            } => new_primary(hub, voting, task, voter, term, &address).await,
            Output::Resume { term } => {
                info!(
                    term,
                    "nobody took over, so this server asks for a lease again, and accepts writes with one"
                );
                if voting.promotes() {
                    let hub = Arc::clone(hub);
                    let ended = tokio::task::spawn_blocking(move || hub.end_handover()).await;
                    if let Err(error) = ended.map_err(anyhow::Error::from).and_then(|ended| ended) {
                        warn!(error = format!("{error:#}"), "can't accept writes again");
                    }
                }
            }
            Output::Decided {
                candidate,
                pre,
                term,
                reason,
            } => {
                let candidate = &plan.voters[candidate];
                info!(%candidate, term, trial = pre, vote = ?reason, "voted");
            }
        }
    }
    Ok(())
}

/// Hands a message to the connection to voter `to`. A full outbox means that the connection is gone or slow, and the
/// message is dropped: the voter copes with lost messages, and what matters is sent again, as `RELEASE` is with every
/// beat. Drops are counted, and logged when their number doubles.
fn send(
    voting: &Voting,
    outboxes: &[Option<mpsc::Sender<Vec<u8>>>],
    to: usize,
    envelope: &Envelope,
    message: &VoterMessage,
) {
    let Some(Some(outbox)) = outboxes.get(to) else {
        return;
    };
    let mut bytes = Vec::new();
    encode_voter(envelope, message, &mut bytes);
    if outbox.try_send(bytes).is_ok() {
        return;
    }
    let dropped = {
        let mut report = voting.lock_report();
        report.dropped += 1;
        report.dropped
    };
    if dropped.is_power_of_two() {
        warn!(
            voter = voting.plan.voters[to],
            dropped, "a message for a voter was dropped, since its connection was too slow"
        );
    }
}

/// Makes this replica the primary of the term that the voters elected it in. If it can't, it gives up the lease, and
/// doesn't stand for a while.
async fn take_over(
    hub: &Arc<Hub>,
    voting: &Voting,
    node: &mut Node,
    term: u64,
    id: TermId,
) -> Vec<Output> {
    match hub.elect(term, id).await {
        Ok(message) => {
            info!(
                message,
                "the voters chose this server, so it is the primary now"
            );
            voting.note_takeover_over();
            Vec::new()
        }
        Err(refusal) => {
            warn!(term, %refusal, "the voters chose this server, but it can't become the primary");
            voting.note_takeover_failed(term, refusal.message, voting.now());
            // The others needn't wait for a lease that this server never uses.
            node.release(voting.now())
        }
    }
}

/// Follows the primary that the voters chose, and answers a request to stand that this ends.
async fn new_primary(
    hub: &Arc<Hub>,
    voting: &Voting,
    task: &mut Voter<'_>,
    chosen: usize,
    term: u64,
    address: &str,
) {
    let plan = &voting.plan;
    let address = primary_address(&plan.voters, chosen, address);
    info!(
        term,
        primary = address,
        place = chosen + 1,
        "the voters have a new primary"
    );
    if voting.promotes() && chosen != plan.me {
        voting.note_takeover_over();
        if let Some(stand) = task.standing.take_if(|stand| term > stand.since) {
            let text = format!("the voters chose {address} instead");
            let _ = stand.answer.send(Err(text));
        }
        follow_elected(hub, plan, chosen, term, task.following).await;
    }
}

/// Acts on the primary that the voters chose: an old primary refuses writes, or learns the new one's address if the
/// replica told it first, and a replica follows the new one.
async fn follow_elected(
    hub: &Arc<Hub>,
    plan: &Plan,
    voter: usize,
    term: u64,
    following: &mut Option<usize>,
) {
    #[cfg(test)]
    while hub
        .test
        .holds_voters_word
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let address = plan.voters[voter].clone();
    let result = match hub.role() {
        Role::Primary | Role::HandingOver | Role::Replaced => {
            let replacing = Arc::clone(hub);
            let to = address.clone();
            let replaced = tokio::task::spawn_blocking(move || {
                replacing.become_replaced_by_voters(&to, term).map(drop)
            })
            .await;
            // It follows the new primary by itself, also after a restart, as `REPLICA OF` would.
            if matches!(replaced, Ok(Ok(())))
                && hub.role() == Role::Replaced
                && matches!(plan.follows.get(voter), Some(Some(_)))
            {
                *following = Some(voter);
                hub.rejoin(&address, term);
            }
            replaced
        }
        Role::Replica if *following != Some(voter) => {
            let Some(Some(options)) = plan.follows.get(voter).cloned() else {
                return;
            };
            *following = Some(voter);
            let hub = Arc::clone(hub);
            tokio::task::spawn_blocking(move || hub.retarget(&address, options)).await
        }
        _ => return,
    };
    let failed = match result {
        Ok(Ok(())) => return,
        Ok(Err(error)) => format!("{error:#}"),
        Err(error) => error.to_string(),
    };
    warn!(
        error = failed,
        "can't act on the primary that the voters chose"
    );
}

/// Notes where failover stands.
fn note(
    voting: &Voting,
    node: &Node,
    heard: &[Option<Millis>],
    stalled: Option<Duration>,
    now: Millis,
) {
    let plan = &voting.plan;
    let lease = plan.timing.lease_ms;
    let reachable = heard
        .iter()
        .enumerate()
        .filter(|&(index, at)| {
            index == plan.me || at.is_some_and(|at| now.saturating_sub(at) < lease)
        })
        .count();
    let mut report = voting.lock_report();
    report.term = node.votes().term;
    report.is_primary = node.is_primary();
    report.primary = node.primary().map(|index| plan.voters[index].clone());
    let left = node.lease_left(now);
    report.lease_until = (left > 0).then(|| clock::steady_ms() + left);
    report.reachable = reachable;
    report.hears_primary = node.hears_primary(now);
    report.waits_for = node
        .next_term_taken()
        .and_then(|taken| taken.by)
        .map(|voter| plan.voters[voter].clone());
    report.refused = node
        .refusals()
        .map(|(voter, reason)| (plan.voters[voter].clone(), reason.code()))
        .collect();
    let majority = plan.voters.len() / 2 + 1;
    if report
        .failing
        .as_deref()
        .is_some_and(|failing| failing.starts_with("can't store"))
    {
        return;
    }
    let other_version = voting
        .other_version
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .flatten()
        .next()
        .cloned();
    if let Some(text) = other_version {
        report.failing = Some(text);
        return;
    }
    if report.term >= MAX_TERM {
        let text = format!(
            "{NO_TERM_LEFT}, and this voter's term is {}, so it takes part in no election",
            report.term
        );
        if report.failing.as_deref() != Some(text.as_str()) {
            warn!(term = report.term, "{text}");
        }
        report.failing = Some(text);
        return;
    }
    if let Some(waited) = stalled {
        report.failing = Some(format!(
            "the disk has kept writes waiting for {} ms, so this server doesn't take writes or stand for primary",
            waited.as_millis()
        ));
        return;
    }
    if let Some(text) = voting.not_ready(now) {
        report.failing = Some(text);
        return;
    }
    if let Some(taken) = node.next_term_taken() {
        let by = match taken.by {
            Some(voter) if voter == plan.me => "this server, which didn't win it,".to_owned(),
            Some(voter) => format!("the voter {}", plan.voters[voter]),
            None => "another voter".to_owned(),
        };
        report.failing = Some(format!(
            "this server handed over, and {by} stood in term {}, the only one in which this server may take over \
             without losing writes that another primary confirmed. It waits for that voter to take over or come back, \
             or for a primary to follow",
            taken.term
        ));
        return;
    }
    report.failing = (reachable < majority).then(|| {
        format!(
            "{reachable} of {} voters can be reached, and {majority} are needed",
            plan.voters.len()
        )
    });
}

impl Hub {
    /// Tries what becoming the primary needs of the disk, before this server stands for primary or asks its primary to
    /// hand over: writes a small file next to `REPLICATION`, makes it and the directory durable, and removes it. Writes a
    /// file, so it runs on a thread for blocking work.
    ///
    /// # Errors
    ///
    /// Fails when the file can't be written or made durable, as on a full disk, and while an earlier trial still runs,
    /// which a promotion stops waiting for after [`TRIAL_SLOW_MS`].
    pub(super) fn try_storage(&self) -> anyhow::Result<()> {
        /// Notes that the trial ended, also if it panics.
        struct Running<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for Running<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        if self.trial_running.swap(true, Ordering::AcqRel) {
            anyhow::bail!("an earlier trial still runs, as on a disk that hangs");
        }
        let _running = Running(&self.trial_running);
        #[cfg(test)]
        {
            while self.test.trial_held.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                !self.test.trial_panics.load(Ordering::Relaxed),
                "a test makes the trial panic"
            );
            std::thread::sleep(Duration::from_millis(
                self.test.trial_ms.load(Ordering::Relaxed),
            ));
        }
        let path = self.directory().join(TRIAL_FILE_NAME);
        let tried = (|| -> io::Result<()> {
            let mut file = nova_engine::create_replacing(&path)?;
            file.write_all(&[0; TRIAL_BYTES])?;
            nova_engine::durable::file(&file)?;
            nova_engine::durable::parent(&path)
        })();
        // A file that is left behind does no harm, and the next trial replaces it.
        fs::remove_file(&path).ok();
        tried.with_context(|| format!("failed to write {}", path.display()))
    }
}

/// Keeps a connection to another voter, and sends what the voter task hands it, until the voter task ends.
async fn link(
    options: nova_client::Options,
    me: usize,
    mut outbox: mpsc::Receiver<Vec<u8>>,
    hub: Arc<Hub>,
    to: usize,
) {
    let request = format!("VOTE {VERSION} {VERSION} {}\n", me + 1);
    let mut pause = FIRST_PAUSE;
    let mut last_failure = String::new();
    loop {
        let connected = {
            let switch = options.switch_protocol(&request);
            tokio::pin!(switch);
            loop {
                // What waits while there is no connection is stale.
                tokio::select! {
                    switched = &mut switch => break switched,
                    message = outbox.recv() => if message.is_none() { return },
                }
            }
        };
        let ended = match connected {
            Ok(switched) if switched.answer.starts_with(&format!("OK {VERSION} ")) => {
                pause = FIRST_PAUSE;
                last_failure.clear();
                if let Some(voting) = hub.voting.as_ref() {
                    voting.note_other_version(to, None);
                }
                send_all(switched, &mut outbox).await
            }
            Ok(switched) => {
                // A voter of another version doesn't vote with this one, which says so in `REPLICA` too.
                if switched.answer.contains("REPLICATION_VERSION")
                    && let Some(voting) = hub.voting.as_ref()
                {
                    let address = &voting.plan.voters[to];
                    voting.note_other_version(to, Some(format!(
                        "the voter {address} speaks another version of VOTE, so they don't vote together: {}",
                        switched.answer
                    )));
                }
                Err(anyhow::anyhow!("it refused: {}", switched.answer))
            }
            Err(error) => Err(anyhow::Error::new(error)),
        };
        match ended {
            Ok(()) => return,
            Err(error) => {
                let failure = format!("{error:#}");
                if failure != last_failure {
                    let voter = hub
                        .voting
                        .as_ref()
                        .map(|voting| voting.plan.voters[to].clone());
                    warn!(
                        voter = voter.unwrap_or_default(),
                        error = failure,
                        "can't reach a voter"
                    );
                    last_failure = failure;
                }
            }
        }
        let pause_over = sleep(pause);
        tokio::pin!(pause_over);
        loop {
            tokio::select! {
                () = &mut pause_over => break,
                message = outbox.recv() => if message.is_none() { return },
            }
        }
        pause = (pause * 2).min(MAX_PAUSE);
    }
}

/// Sends messages over one connection until it fails, or the voter task ends, which returns `Ok`.
async fn send_all(
    switched: nova_client::Switched,
    outbox: &mut mpsc::Receiver<Vec<u8>>,
) -> anyhow::Result<()> {
    let nova_client::Switched {
        mut reader,
        mut writer,
        ..
    } = switched;
    let mut ignored = [0; 64];
    loop {
        tokio::select! {
            message = outbox.recv() => {
                let Some(mut bytes) = message else {
                    return Ok(());
                };
                while let Ok(more) = outbox.try_recv() {
                    bytes.extend_from_slice(&more);
                }
                let send = async {
                    writer.write_all(&bytes).await?;
                    writer.flush().await
                };
                timeout(SEND_TIMEOUT, send).await.context("sending took too long")??;
            }
            // The other side sends nothing on this connection, so this only notices that it ended.
            read = reader.read(&mut ignored) => {
                if read? == 0 {
                    bail!("the voter closed the connection");
                }
            }
        }
    }
}

/// Stores `VOTES` like the manifest: a new file, synchronized, put in place, and the directory synchronized.
fn store(path: &Path, votes: &Votes) -> anyhow::Result<()> {
    let temporary = path.with_extension("new");
    let write = || -> io::Result<()> {
        let mut file = nova_engine::create_replacing(&temporary)?;
        file.write_all(&votes.encode())?;
        nova_engine::durable::file(&file)?;
        fs::rename(&temporary, path)?;
        nova_engine::durable::step(path);
        nova_engine::durable::parent(path)
    };
    write().with_context(|| format!("failed to write {}", path.display()))
}

/// The address of the primary at `place`. A voter that learned of it from a beat has no address in the message, so it
/// takes the one that the list of voters has for that place.
fn primary_address<'a>(voters: &'a [String], place: usize, address: &'a str) -> &'a str {
    if address.is_empty() {
        &voters[place]
    } else {
        address
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// When the voters don't elect a replica, `REPLICA PROMOTE` names those that refused it. For `OLD_DATA`, it says
    /// what `FORCE` does instead of suggesting `ALONE`.
    #[test]
    fn a_failed_promotion_names_the_refusals() {
        let wait = Duration::from_secs(10);
        let text = not_elected(&[], wait);
        assert!(
            text.contains("within 10 seconds") && text.contains("ALONE"),
            "{text}"
        );
        let refused = [("10.0.0.7:7422".to_owned(), "LEASE_HELD")];
        let text = not_elected(&refused, wait);
        assert!(
            text.contains("refused it: 10.0.0.7:7422 LEASE_HELD") && text.contains("ALONE"),
            "{text}"
        );
        let refused = [
            ("10.0.0.7:7422".to_owned(), "OLD_DATA"),
            ("10.0.0.6:7422".to_owned(), "OLD_DATA"),
        ];
        let text = not_elected(&refused, wait);
        assert!(
            text.contains("10.0.0.7:7422 OLD_DATA, 10.0.0.6:7422 OLD_DATA")
                && text.contains("REPLICA PROMOTE FORCE takes over without them")
                && !text.contains("ALONE"),
            "{text}"
        );
    }

    #[test]
    fn a_primary_learned_from_a_beat_is_named_by_its_place() {
        let voters: Vec<String> = ["10.0.0.5:7001", "10.0.0.6:7001"].map(String::from).into();
        assert_eq!(primary_address(&voters, 1, ""), "10.0.0.6:7001");
        assert_eq!(
            primary_address(&voters, 1, "10.0.0.6:7001"),
            "10.0.0.6:7001"
        );
    }

    #[test]
    fn this_server_is_found_by_its_port_and_an_address_of_this_machine() {
        let voters: Vec<String> = ["127.0.0.1:7001", "127.0.0.1:7002", "localhost:7003"]
            .map(String::from)
            .into();
        assert_eq!(find_me(&voters, &["127.0.0.1:7002".into()]).unwrap(), 1);
        assert_eq!(find_me(&voters, &["0.0.0.0:7003".into()]).unwrap(), 2);
        assert_eq!(
            find_me(&voters, &["[::]:7001".into(), "off".into()]).unwrap(),
            0
        );
        let error = find_me(&voters, &["127.0.0.1:7004".into()]).unwrap_err();
        assert!(error.to_string().contains("none of the voters"), "{error}");
        // Another machine with the same port isn't this one.
        let voters: Vec<String> = ["192.0.2.1:7001", "127.0.0.1:7001"]
            .map(String::from)
            .into();
        assert_eq!(find_me(&voters, &["0.0.0.0:7001".into()]).unwrap(), 1);
    }

    #[test]
    fn vote_is_recognised_with_its_versions_and_place() {
        assert_eq!(parse_vote("vote 1 1 2").unwrap().unwrap(), (1, 1, 2));
        assert!(parse_vote("VOTES 1 1 2").is_none());
        for line in ["VOTE 1 1", "VOTE 2 1 1", "VOTE 1 1 2 3", "VOTE a 1 2"] {
            assert_eq!(parse_vote(line).unwrap().unwrap_err().code, "WRONG_ARITY");
        }
    }

    #[test]
    fn settings_need_three_different_voters_and_this_server_among_them() {
        let directory = tempfile::tempdir().unwrap();
        let mut settings = FailoverSettings {
            mode: FailoverMode::Observe,
            listen: vec!["127.0.0.1:7002".into()],
            ..FailoverSettings::default()
        };
        let fails = |settings: &FailoverSettings, text: &str| {
            let error = plan(directory.path(), settings).err().unwrap();
            assert!(format!("{error:#}").contains(text), "{error:#}");
        };
        fails(&settings, "needs the setting voters");
        settings.voters = "127.0.0.1:7001,127.0.0.1:7002".parse().ok();
        fails(&settings, "at least three voters");
        settings.voters = "127.0.0.1:7001,127.0.0.1:7002,127.0.0.1:7001".parse().ok();
        fails(&settings, "is in voters twice");
        settings.voters = "127.0.0.1:7001, 127.0.0.1:7002 ,127.0.0.1:7003"
            .parse()
            .ok();
        let plan = plan(directory.path(), &settings).unwrap().unwrap();
        assert_eq!(plan.me, 1);
        assert!(plan.links[1].is_none() && plan.links[0].is_some());
        settings.mode = FailoverMode::On;
        let mut on = super::plan(directory.path(), &settings).unwrap().unwrap();
        assert!(on.follows.is_empty());
        on.add_follows(|address| Ok(nova_client::Options::new(address)))
            .unwrap();
        assert!(on.follows[1].is_none() && on.follows[2].is_some());
        let error = on.add_follows(|_| bail!("no password")).unwrap_err();
        assert!(
            format!("{error:#}").contains("may have to follow the voter 1 of voters"),
            "{error:#}"
        );
        settings.mode = FailoverMode::Off;
        settings.witness = true;
        fails(&settings, "witness needs");
        settings.witness = false;
        settings.mode = FailoverMode::Observe;
        settings.voters = "192.0.2.1:7001,127.0.0.1:7002,192.0.2.3:7003".parse().ok();
        fails(&settings, "voters_tls");
        assert!(" , ".parse::<Voters>().is_err());
    }

    /// It goes into the log and into the answer to `REPLICA PROMOTE`.
    #[tokio::test]
    async fn what_another_voter_says_is_one_line_that_is_not_long() {
        let envelope = Envelope {
            stream: StreamId::from_bytes([7; 16]),
            voters: VotersChecksum::of(&["a"]),
            term: 3,
            sender: nova_replication::ServerId::from_bytes([7; 16]),
        };
        let mut bytes = Vec::new();
        for address in [
            "10.0.0.7:7422".to_owned(),
            "a\nb".to_owned(),
            "x".repeat(9999),
        ] {
            let message = VoterMessage::NewPrimary {
                term: 3,
                term_id: TermId::from_bytes([7; 16]),
                address,
            };
            encode_voter(&envelope, &message, &mut bytes);
        }
        let mut messages = Messages {
            reader: &bytes[..],
            input: Vec::new(),
        };
        let mut addresses = Vec::new();
        while let Some((_, message)) = messages.next().await.unwrap() {
            let VoterMessage::NewPrimary { address, .. } = message else {
                panic!("another message arrived: {message:?}");
            };
            addresses.push(address);
        }
        assert_eq!(addresses[..2], ["10.0.0.7:7422", "a\\nb"]);
        assert!(addresses[2].len() < 3000 && addresses[2].ends_with("x..."));
    }
}
