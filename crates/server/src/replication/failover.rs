//! Automatic failover on the server ([RFC 0026](../../../../docs/rfcs/0026-automatic-failover.md)): voters confirm
//! the primary's lease, and choose a replica when it ends.
//!
//! One task owns the voter ([`Node`]) and nothing else touches it: messages from the other voters, and the ticks of a
//! clock that can't be set, reach it through a channel. What it returns is carried out in order. `VOTES` is stored on
//! a thread for blocking work, and nothing after it leaves before it is on the disk. Each other voter has a task that
//! keeps a connection to it and sends what the voter task hands it, and each connection from another voter has a task
//! that reads its messages. Nothing that a client writes waits for any of them, and none waits for a client.
//!
//! In this version, failover only observes: it votes, and logs what it would do, but changes no role.

use std::{
    fmt,
    fs::{self, File},
    io::{self, Write},
    net::{IpAddr, ToSocketAddrs, UdpSocket},
    path::{Path, PathBuf},
    str::FromStr,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use nova_replication::{
    Position, Role, StreamId,
    failover::{
        Envelope, History, Millis, Node, Output, Setup, Timing, VOTES_FILE_NAME, VoterMessage,
        VotersChecksum, Votes, decode_voter, encode_voter,
    },
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    sync::{mpsc, watch},
    task::JoinSet,
    time::{MissedTickBehavior, interval, sleep, timeout},
};
use tracing::{info, warn};

use super::{Hub, ReplicationState, encrypt, is_local};
use crate::commands::Refusal;

/// The versions of the messages between voters that this server speaks.
const VERSION: u32 = 1;
/// How often the voter looks at its clock.
const TICK: Duration = Duration::from_millis(50);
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
    path: PathBuf,
    /// What `VOTES` held, if it exists.
    stored: Option<Votes>,
}

/// Checks the settings for failover, and reads `VOTES`. Returns `None` if failover is off.
///
/// # Errors
///
/// Returns an error if the settings don't fit together, if this server isn't in the list of voters, or if `VOTES` is
/// damaged.
pub fn plan(directory: &Path, settings: &FailoverSettings) -> anyhow::Result<Option<Plan>> {
    if settings.mode == FailoverMode::Off {
        if settings.witness {
            bail!("witness needs the setting failover, observe for now");
        }
        return Ok(None);
    }
    if settings.mode == FailoverMode::On {
        bail!(
            "failover = \"on\" comes in a later version. This one has failover = \"observe\", which votes and logs \
             what it would do"
        );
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
    let stored = match fs::read(&path) {
        Ok(bytes) => {
            Some(Votes::decode(&bytes).with_context(|| format!("{} is damaged", path.display()))?)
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
        path,
        stored,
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
    /// Until when the primary's lease lasts.
    lease_until: Option<Instant>,
    /// Voters that this one heard from within a lease, itself included.
    pub reachable: usize,
    /// Elections that this server won.
    pub wins: u64,
    /// Why failover can't do its work, if it can't.
    pub failing: Option<String>,
}

impl FailoverReport {
    /// How long the lease lasts still.
    #[must_use]
    pub fn lease_left(&self) -> Duration {
        self.lease_until.map_or(Duration::ZERO, |until| {
            until.saturating_duration_since(Instant::now())
        })
    }
}

/// What the voter task and the connections share.
pub struct Voting {
    plan: Plan,
    inbox: mpsc::Sender<Received>,
    taken: Mutex<Option<mpsc::Receiver<Received>>>,
    report: Mutex<FailoverReport>,
}

impl Voting {
    pub(super) fn new(plan: Plan) -> Self {
        let (inbox, taken) = mpsc::channel(INBOX);
        let report = FailoverReport {
            mode: plan.mode,
            voters: plan.voters.len(),
            reachable: 1,
            ..FailoverReport::default()
        };
        Self {
            plan,
            inbox,
            taken: Mutex::new(Some(taken)),
            report: Mutex::new(report),
        }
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
            return Err(Refusal::new(
                "REPLICATION_VERSION",
                format!(
                    "the other voter speaks versions {lowest} to {highest} of VOTE, and this one only {VERSION}. \
                     Upgrade the older one"
                ),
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
                return Ok(Some((envelope, message)));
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

/// Votes until the server stops. Starts once the server knows its stream, which a new replica learns from its first
/// copy.
pub async fn vote(hub: Arc<Hub>, mut shutdown: watch::Receiver<bool>) {
    let Some(voting) = hub.voting.as_ref() else {
        return;
    };
    let Some(mut inbox) = voting
        .taken
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
    else {
        return;
    };
    let plan = &voting.plan;
    let mut wait = interval(Duration::from_secs(1));
    let (state, witness) = loop {
        let state = hub.lock_state().clone();
        let witness = state.role == Role::Witness;
        if witness || !state.stream.is_none() && !hub.has_copy() {
            break (state, witness);
        }
        tokio::select! {
            _ = wait.tick() => {}
            _ = shutdown.changed() => return,
        }
    };
    let mut outboxes = Vec::with_capacity(plan.voters.len());
    let mut links = JoinSet::new();
    for (index, options) in plan.links.iter().enumerate() {
        let Some(options) = options.clone() else {
            outboxes.push(None);
            continue;
        };
        let (sender, receiver) = mpsc::channel(OUTBOX);
        outboxes.push(Some(sender));
        links.spawn(link(options, plan.me, receiver, Arc::clone(&hub), index));
    }
    let clock = Instant::now();
    let now = || u64::try_from(clock.elapsed().as_millis()).unwrap_or(u64::MAX);
    let (history, may_stand) = history_of(&hub, plan, witness);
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
    let seed = seed(&state);
    let mut node = Node::new(setup, votes, primary, history, seed, now());
    node.set_history(history, may_stand);
    info!(
        mode = %plan.mode,
        place = plan.me + 1,
        voters = plan.voters.len(),
        term = node.votes().term,
        witness,
        "failover votes"
    );
    let mut heard = vec![None; plan.voters.len()];
    let mut ticks = interval(TICK);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        let outputs = tokio::select! {
            _ = ticks.tick() => {
                if !witness {
                    let (history, may_stand) = history_of(&hub, plan, false);
                    node.set_history(history, may_stand);
                }
                node.tick(now())
            }
            Some(received) = inbox.recv() => {
                heard[received.from] = Some(Instant::now());
                node.receive(received.from, &received.envelope, received.message, now())
            }
            _ = shutdown.changed() => break,
        };
        if let Err(error) = carry_out(voting, &outboxes, outputs).await {
            warn!(%error, "failover stops: this voter can't store its votes, so it can't vote safely");
            voting.lock_report().failing =
                Some(format!("can't store {VOTES_FILE_NAME}: {error:#}"));
            break;
        }
        note(voting, &node, &heard, now());
    }
    // Ends the connections to the others.
    drop(outboxes);
    links.shutdown().await;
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
    let state = hub.lock_state();
    let term = state.terms.last().number;
    let role = state.role;
    let known = !state.stream.is_none();
    drop(state);
    let position = Position::new(hub.engine.replication_position().unwrap_or(0));
    let may_stand = role == Role::Replica
        && known
        && !hub.has_copy()
        && hub
            .lag_at_last_contact_ms()
            .is_some_and(|behind| behind <= plan.max_lag_ms);
    (History { term, position }, may_stand)
}

/// Does what the voter returned, in order. Stops at the first `VOTES` that can't be stored, so that nothing after it
/// leaves.
async fn carry_out(
    voting: &Voting,
    outboxes: &[Option<mpsc::Sender<Vec<u8>>>],
    outputs: Vec<Output>,
) -> anyhow::Result<()> {
    let plan = &voting.plan;
    for output in outputs {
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
                if let Some(Some(outbox)) = outboxes.get(to) {
                    let mut bytes = Vec::new();
                    encode_voter(&envelope, &message, &mut bytes);
                    // A full outbox means that the connection is gone or slow. The voter copes with lost messages.
                    let _ = outbox.try_send(bytes);
                }
            }
            Output::Promote { term, .. } => {
                voting.lock_report().wins += 1;
                info!(
                    term,
                    "failover would make this server the primary now, but only observes"
                );
            }
            Output::StepDown { term } => {
                info!(
                    term,
                    "failover would stop writes on this server now, since another voter knows a newer term"
                );
            }
            Output::Follow {
                voter,
                term,
                address,
            } => {
                info!(term, primary = %address, place = voter + 1, "the voters have a new primary");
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

/// Notes where failover stands.
fn note(voting: &Voting, node: &Node, heard: &[Option<Instant>], now: Millis) {
    let plan = &voting.plan;
    let lease = Duration::from_millis(plan.timing.lease_ms);
    let reachable = heard
        .iter()
        .enumerate()
        .filter(|&(index, at)| index == plan.me || at.is_some_and(|at| at.elapsed() < lease))
        .count();
    let mut report = voting.lock_report();
    report.term = node.votes().term;
    report.is_primary = node.is_primary();
    report.primary = node.primary().map(|index| plan.voters[index].clone());
    let left = node.lease_left(now);
    report.lease_until = (left > 0).then(|| Instant::now() + Duration::from_millis(left));
    report.reachable = reachable;
    let majority = plan.voters.len() / 2 + 1;
    if report
        .failing
        .as_deref()
        .is_some_and(|failing| failing.starts_with("can't store"))
    {
        return;
    }
    report.failing = (reachable < majority).then(|| {
        format!(
            "{reachable} of {} voters can be reached, and {majority} are needed",
            plan.voters.len()
        )
    });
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
            Ok(switched) if switched.answer.starts_with("OK 1 ") => {
                pause = FIRST_PAUSE;
                last_failure.clear();
                send_all(switched, &mut outbox).await
            }
            Ok(switched) => Err(anyhow::anyhow!("it refused: {}", switched.answer)),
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
        let mut file = File::create(&temporary)?;
        file.write_all(&votes.encode())?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        if let Some(directory) = path.parent() {
            File::open(directory)?.sync_all()?;
        }
        Ok(())
    };
    write().with_context(|| format!("failed to write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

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
        fails(&settings, "later version");
        settings.mode = FailoverMode::Off;
        settings.witness = true;
        fails(&settings, "witness needs");
        settings.witness = false;
        settings.mode = FailoverMode::Observe;
        settings.voters = "192.0.2.1:7001,127.0.0.1:7002,192.0.2.3:7003".parse().ok();
        fails(&settings, "voters_tls");
        assert!(" , ".parse::<Voters>().is_err());
    }
}
