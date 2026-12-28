//! Checking passwords, and making it slow to guess them.
//!
//! Only whoever guesses is slowed down. Clients that are connected, or that connect from other addresses,
//! notice nothing.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, RwLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::ensure;
use nova_engine::Engine;
use nova_protocol::Login;
use nova_types::MetricName;
use sha2::{Digest as _, Sha256};
use tokio::{
    sync::watch,
    time::{Instant, sleep, sleep_until},
};
use tracing::warn;

use crate::{
    connection::Unsent,
    password::random_bytes,
    users::{MetricPatterns, PasswordHash, Rights, UserChanges, UserLimits, Users, View, hash},
};

/// How many wrong passwords an address can try before it has to wait for each.
const BUDGET: u32 = 10;
/// How many attempts of an address can wait for their turn.
const MAX_WAITING: u32 = 10;
/// How long it takes until an address can try one more, and how long the answer to a wrong password takes.
const PERIOD: Duration = Duration::from_secs(1);
/// What an address may try.
const ADDRESS: Level = Level {
    budget: BUDGET,
    period: PERIOD,
};
/// What all addresses of a network may try together: ten times as much. Whoever has many addresses of one network
/// gets no more than that. Private addresses have no such budget, since those of a network aren't one customer there.
const NETWORK: Level = Level {
    budget: 10 * BUDGET,
    period: Duration::from_millis(100),
};
/// For how many addresses attempts are counted, and for how many networks. A new address takes the place of one from
/// the network that has the most. Networks without a place share a budget.
const MAX_ORIGINS: usize = if cfg!(test) { 1_000 } else { 10_000 };
/// How long an address from which a user logged in only needs its own budget, and not that of its network.
const KNOWN_FOR: Duration = Duration::from_secs(24 * 60 * 60);
/// How many wrong passwords are remembered for each address.
const MAX_REMEMBERED: usize = 8;
/// How often there is a message about wrong passwords from one address.
const LOG_PERIOD: Duration = Duration::from_secs(60);

/// Returns how many names there are, and the first ten of them in order, with how many more there are.
pub fn some_names<'a>(names: impl Iterator<Item = &'a String>) -> (usize, String) {
    let mut names: Vec<_> = names.map(String::as_str).collect();
    names.sort_unstable();
    let count = names.len();
    let mut text = names[..count.min(10)].join(", ");
    if count > 10 {
        text.push_str(" and ");
        text.push_str(&(count - 10).to_string());
        text.push_str(" more");
    }
    (count, text)
}

/// Where a client connects from.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Origin(IpAddr);

impl Origin {
    /// One machine usually has all addresses that begin with the same 64 bits, so they count as one.
    pub fn new(address: IpAddr) -> Self {
        Self(match address.to_canonical() {
            IpAddr::V6(address) => {
                let network = address.to_bits() >> 64 << 64;
                IpAddr::V6(Ipv6Addr::from_bits(network))
            }
            address @ IpAddr::V4(_) => address,
        })
    }
}

impl Origin {
    /// The network of an address: the first 48 bits of one of IPv6, or the first 24 of one of IPv4. Providers often
    /// give each customer one of those.
    fn network(self) -> Network {
        Network(match self.0 {
            IpAddr::V6(address) => IpAddr::V6(Ipv6Addr::from_bits(address.to_bits() >> 80 << 80)),
            IpAddr::V4(address) => IpAddr::V4(Ipv4Addr::from_bits(address.to_bits() >> 8 << 8)),
        })
    }

    /// Whether it is an address of the same machine, or of a private network, which nobody elsewhere can have.
    fn is_private(self) -> bool {
        match self.0 {
            // The first 64 bits of `::1` are zeros.
            IpAddr::V6(address) => {
                address.is_unspecified()
                    || address.is_unique_local()
                    || address.is_unicast_link_local()
            }
            IpAddr::V4(address) => {
                address.is_private() || address.is_loopback() || address.is_link_local()
            }
        }
    }
}

/// Addresses that likely belong to the same customer of a provider, as the first of them.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct Network(IpAddr);

impl fmt::Display for Origin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            IpAddr::V4(address) => write!(formatter, "{address}"),
            IpAddr::V6(address) => write!(formatter, "{address}/64"),
        }
    }
}

/// Why a login failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoginError {
    /// The user or the password is wrong.
    Wrong,
    /// Too many attempts from the same address wait already. This one wasn't checked.
    TooMany,
}

/// Knows the passwords, and who tried wrong ones.
pub struct Logins {
    /// Nobody else knows this. So the time that it takes to look for a digest tells nothing about the passwords, or
    /// about which users there are.
    key: [u8; 32],
    /// What each user and password may do, and its account. Both are in one map, so that nobody has one without
    /// the other, or the two of different readings of the users file.
    entries: RwLock<HashMap<Digest, Entry>>,
    /// The same users, to tell what a change of them changes.
    current: Mutex<Current>,
    /// Each user, also after the file was read again, so that what its connections hold stays counted.
    by_name: Mutex<HashMap<String, Arc<Account>>>,
    /// How many there are. Some have two passwords.
    users: AtomicUsize,
    /// Says that these are others now.
    changes: watch::Sender<()>,
    state: Mutex<State>,
}

impl fmt::Debug for Logins {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Logins").finish_non_exhaustive()
    }
}

/// Who may connect to a server. All copies of this change together.
#[derive(Clone, Debug)]
pub struct Access(pub(crate) Option<Arc<Logins>>);

impl Access {
    /// Lets these users connect, or everyone if there are none.
    ///
    /// # Errors
    ///
    /// Returns an error if the system has no random numbers.
    pub fn new(users: &Users) -> anyhow::Result<Self> {
        Ok(Self(if users.is_empty() {
            None
        } else {
            Some(Arc::new(Logins::new(users)?))
        }))
    }

    /// Lets others connect from now on. Whoever isn't among them anymore is disconnected.
    ///
    /// # Errors
    ///
    /// Returns an error if a login is needed only before or only after this. Only a restart can change that.
    pub fn replace(&self, users: &Users) -> anyhow::Result<()> {
        self.change(users).map(|_| ())
    }

    /// Does the same, and returns which users that changes.
    pub(crate) fn change(&self, users: &Users) -> anyhow::Result<UserChanges> {
        ensure!(
            self.0.is_some() != users.is_empty(),
            "only a restart can add the first password or remove the last one"
        );
        Ok(match &self.0 {
            Some(logins) => logins.replace(users),
            None => UserChanges::default(),
        })
    }
}

type Digest = [u8; 32];

/// The users who may connect.
#[derive(Default)]
struct Current {
    users: Users,
    /// Digests of the names, so that the time it takes to look for one tells nothing about them.
    names: HashSet<Digest>,
}

/// What a user and a password may do, and the account of that user.
#[derive(Clone, Debug)]
pub struct Entry {
    pub rights: Rights,
    pub account: Arc<Account>,
}

/// Stands for a user and a password, and says nothing about them.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct Fingerprint(Digest);

#[derive(Default)]
struct State {
    origins: Origins,
    networks: HashMap<Network, Attempts>,
    /// Of all networks for which there was no place.
    others: Option<Attempts>,
    /// The addresses from which a user logged in, with when.
    known: HashMap<Origin, Instant>,
    cleaned: Option<Instant>,
    networks_cleaned: Option<Instant>,
}

/// The attempts of each address, and which network has the most addresses here. Whoever has many addresses makes a new
/// one take the place of another each time, while other logins wait. So that takes a few steps, and doesn't go through
/// all of them.
#[derive(Default)]
struct Origins {
    /// Sorted, so those of a network are next to each other.
    attempts: BTreeMap<Origin, Attempts>,
    counts: HashMap<Network, usize>,
    /// The same counts, with the most addresses last.
    by_count: BTreeSet<(usize, Network)>,
}

impl Origins {
    fn len(&self) -> usize {
        self.attempts.len()
    }

    fn contains(&self, origin: Origin) -> bool {
        self.attempts.contains_key(&origin)
    }

    /// Returns the attempts of an address, which begin now if there are none.
    fn get_or_add(&mut self, origin: Origin, now: Instant) -> &mut Attempts {
        if !self.contains(origin) {
            self.count(origin.network(), |count| count + 1);
        }
        self.attempts
            .entry(origin)
            .or_insert_with(|| Attempts::new(now))
    }

    /// Forgets an address of the network that has the most, so that a new one has a place. Whoever has many addresses
    /// then loses some of theirs, and a newcomer from elsewhere is never held up by them. Its network still counts what
    /// they try.
    fn forget_from_fullest_network(&mut self) {
        let Some(&(_, network)) = self.by_count.last() else {
            return;
        };
        let forgotten = self.attempts.range(Origin(network.0)..).next();
        if let Some(origin) = forgotten.map(|(origin, _)| *origin) {
            self.attempts.remove(&origin);
            self.count(origin.network(), |count| count - 1);
        }
    }

    /// Forgets all addresses whose attempts don't matter anymore. This goes through all of them.
    fn clean(&mut self, now: Instant) {
        self.attempts
            .retain(|_, attempts| !attempts.can_be_forgotten(now));
        self.counts.clear();
        for origin in self.attempts.keys() {
            *self.counts.entry(origin.network()).or_default() += 1;
        }
        let counts = self.counts.iter();
        self.by_count = counts.map(|(network, count)| (*count, *network)).collect();
    }

    fn count(&mut self, network: Network, change: impl FnOnce(usize) -> usize) {
        let before = self.counts.get(&network).copied().unwrap_or(0);
        let after = change(before);
        self.by_count.remove(&(before, network));
        if after == 0 {
            self.counts.remove(&network);
        } else {
            self.counts.insert(network, after);
            self.by_count.insert((after, network));
        }
    }
}

/// How much can be tried at once, and how fast it comes back.
struct Level {
    budget: u32,
    period: Duration,
}

/// The wrong attempts from one address.
#[derive(Debug)]
struct Attempts {
    /// When the whole budget is available again. Each attempt moves this by [`PERIOD`].
    full_at: Instant,
    /// The latest ones, so that a client with an old password doesn't use up the budget of its address.
    remembered: VecDeque<Digest>,
    /// When there was a message about this address, and how many wrong passwords it has tried since then.
    logged: Option<Instant>,
    unlogged: u64,
}

impl Attempts {
    const fn new(now: Instant) -> Self {
        Self {
            full_at: now,
            remembered: VecDeque::new(),
            logged: None,
            unlogged: 0,
        }
    }

    /// Returns what taking one from the budget would make of it, and for how long the attempt has to wait then, or
    /// `None` if too many wait already.
    fn cost(&self, now: Instant, level: &Level) -> Option<(Instant, Duration)> {
        let full_at = self.full_at.max(now) + level.period;
        let wait = full_at
            .duration_since(now)
            .saturating_sub(level.period * level.budget);
        (wait <= PERIOD * MAX_WAITING).then_some((full_at, wait))
    }

    /// Whether there is something left of the budget.
    fn has_budget(&self, now: Instant, level: &Level) -> bool {
        self.full_at.max(now).duration_since(now) + level.period <= level.period * level.budget
    }

    fn remember(&mut self, digest: Digest) {
        if !self.remembered.contains(&digest) {
            self.remembered.truncate(MAX_REMEMBERED - 1);
            self.remembered.push_front(digest);
        }
    }

    /// Counts a wrong password, and returns how many there were if it is time for a message.
    fn count(&mut self, now: Instant) -> Option<u64> {
        self.unlogged += 1;
        if self
            .logged
            .is_some_and(|logged| now.duration_since(logged) < LOG_PERIOD)
        {
            return None;
        }
        self.logged = Some(now);
        Some(std::mem::take(&mut self.unlogged))
    }

    /// Takes one from the budget of an address, and maybe of its network, if both have room for another attempt
    /// that waits. Returns for how long it waits, or `None` if too many do already, which costs nothing.
    fn spend(&mut self, network: Option<&mut Self>, now: Instant) -> Option<Duration> {
        let (full_at, wait) = self.cost(now, &ADDRESS)?;
        let network_cost = match &network {
            Some(network) => Some(network.cost(now, &NETWORK)?),
            None => None,
        };
        self.full_at = full_at;
        if let (Some(network), Some((network_full_at, network_wait))) = (network, network_cost) {
            network.full_at = network_full_at;
            return Some(wait.max(network_wait));
        }
        Some(wait)
    }

    fn can_be_forgotten(&self, now: Instant) -> bool {
        self.full_at <= now
            && self
                .logged
                .is_none_or(|logged| now.duration_since(logged) >= LOG_PERIOD)
    }
}

/// What to do about an attempt.
enum Decision {
    Accept(Entry),
    /// It is wrong, and the answer takes as long as always.
    Refuse,
    /// Check it after this time.
    Wait(Duration),
    TooMany,
}

impl Logins {
    pub fn new(users: &Users) -> anyhow::Result<Self> {
        let logins = Self {
            key: random_bytes()?,
            entries: RwLock::default(),
            current: Mutex::default(),
            by_name: Mutex::default(),
            users: AtomicUsize::new(0),
            changes: watch::Sender::default(),
            state: Mutex::default(),
        };
        logins.replace(users);
        Ok(logins)
    }

    /// Accepts the passwords of these users from now on, and no others. Returns which users that changes.
    fn replace(&self, users: &Users) -> UserChanges {
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        let changes = current.users.changes(users);
        *current = Current {
            users: users.clone(),
            names: users.names().map(|name| self.name(name)).collect(),
        };
        drop(current);
        let mut by_name = self.by_name.lock().unwrap_or_else(PoisonError::into_inner);
        let old = std::mem::take(&mut *by_name);
        for ((name, limits), (_, metrics)) in users.limits().zip(users.metrics()) {
            let account = old
                .get(name)
                .cloned()
                .unwrap_or_else(|| Arc::new(Account::new(name)));
            account.set(limits, metrics);
            by_name.insert(name.to_owned(), account);
        }
        let entries = users.passwords().map(|(user, hash, rights)| {
            let account = Arc::clone(&by_name[user]);
            (digest(&self.key, user, hash), Entry { rights, account })
        });
        *self.entries.write().unwrap_or_else(PoisonError::into_inner) = entries.collect();
        drop(by_name);
        self.users.store(users.len(), Ordering::Relaxed);
        // A password that was wrong can be right now.
        let mut state = self.lock();
        let State {
            origins, others, ..
        } = &mut *state;
        for attempts in origins.attempts.values_mut().chain(others) {
            attempts.remembered.clear();
        }
        drop(state);
        self.changes.send_replace(());
        changes
    }

    fn name(&self, user: &str) -> Digest {
        digest(&self.key, user, &PasswordHash::default())
    }

    /// Returns the name in a login if there is such a user. Anything else could be a password.
    pub fn existing_user(&self, login: &Login) -> Option<Arc<str>> {
        let name = self.name(&login.user);
        let current = self.current.lock();
        let current = current.unwrap_or_else(PoisonError::into_inner);
        current
            .names
            .contains(&name)
            .then(|| login.user.as_str().into())
    }

    /// Returns what a user may do who has logged in before, and its account, or nothing if that isn't possible
    /// anymore.
    pub fn entry(&self, Fingerprint(digest): Fingerprint) -> Option<Entry> {
        let entries = self.entries.read().unwrap_or_else(PoisonError::into_inner);
        entries.get(&digest).cloned()
    }

    pub fn users(&self) -> usize {
        self.users.load(Ordering::Relaxed)
    }

    /// Makes the views of users that may only use some metrics again whenever the rules or the users file change, so
    /// that the log says at once what that changes for them, also for those that send nothing.
    pub async fn watch_views(self: Arc<Self>, engine: Arc<Engine>) {
        let mut users = self.changes();
        let mut seen = None;
        loop {
            let changes = engine.rules_changes();
            if seen != Some(changes) || users.has_changed().unwrap_or(false) {
                users.mark_unchanged();
                seen = Some(changes);
                for account in self.accounts() {
                    account.view(&engine);
                }
            }
            // Rules also change through replication, which says nothing, and reading the number is cheap.
            tokio::select! {
                _ = users.changed() => {}
                () = sleep(PERIOD) => {}
            }
        }
    }

    /// Returns every user, in the order of their names.
    pub fn accounts(&self) -> Vec<Arc<Account>> {
        let by_name = self.by_name.lock().unwrap_or_else(PoisonError::into_inner);
        let mut accounts: Vec<_> = by_name.values().cloned().collect();
        accounts.sort_by(|one, other| one.name.cmp(&other.name));
        accounts
    }

    /// Tells when [`Self::entry`] could have another answer.
    pub fn changes(&self) -> watch::Receiver<()> {
        self.changes.subscribe()
    }

    /// Two logins have the same fingerprint only if they are the same.
    pub fn fingerprint(&self, login: &Login) -> Fingerprint {
        Fingerprint(digest(&self.key, &login.user, &hash(&login.password)))
    }

    /// Checks a user and a password, and returns what the user may do, with its account. Wrong ones take a while, and
    /// also others if there were too many before.
    ///
    /// An attempt counts in the same way if this is cancelled.
    pub async fn check(&self, origin: Origin, login: &Login) -> Result<Entry, LoginError> {
        let digest = digest(&self.key, &login.user, &hash(&login.password));
        let decision = self.decide(origin, digest, Instant::now());
        match decision {
            Decision::Accept(entry) => {
                self.know(origin, Instant::now());
                return Ok(entry);
            }
            Decision::TooMany => return Err(LoginError::TooMany),
            Decision::Refuse => {}
            Decision::Wait(wait) => {
                sleep_until(Instant::now() + wait).await;
                if let Some(entry) = self.entry(Fingerprint(digest)) {
                    self.know(origin, Instant::now());
                    return Ok(entry);
                }
                let now = Instant::now();
                self.with_attempts(origin, now, |attempts| attempts.remember(digest));
                self.report(origin, now);
            }
        }
        sleep(PERIOD).await;
        Err(LoginError::Wrong)
    }

    fn decide(&self, origin: Origin, digest: Digest, now: Instant) -> Decision {
        let entry = self.entry(Fingerprint(digest));
        let decision = self.with_both(origin, now, |attempts, mut network| {
            if attempts.remembered.contains(&digest) {
                return Decision::Refuse;
            }
            let network_has_budget = network
                .as_deref()
                .is_none_or(|network| network.has_budget(now, &NETWORK));
            if attempts.has_budget(now, &ADDRESS) && network_has_budget {
                if let Some(entry) = entry {
                    return Decision::Accept(entry);
                }
                attempts.remember(digest);
                attempts.spend(network, now);
                return Decision::Refuse;
            }
            attempts
                .spend(network.take(), now)
                .map_or(Decision::TooMany, Decision::Wait)
        });
        if matches!(decision, Decision::Refuse) {
            self.report(origin, now);
        }
        decision
    }

    /// Says that there was a wrong password, but not which one or for whom.
    fn report(&self, origin: Origin, now: Instant) {
        let attempts = self.with_attempts(origin, now, |attempts| attempts.count(now));
        if let Some(attempts) = attempts {
            warn!(%origin, attempts, "wrong password");
        }
    }

    /// Notes that a user logged in from an address. Only a known address can take the place of another.
    fn know(&self, origin: Origin, now: Instant) {
        let mut state = self.lock();
        let known = &mut state.known;
        if known.len() >= MAX_ORIGINS && !known.contains_key(&origin) {
            known.retain(|_, at| now.duration_since(*at) < KNOWN_FOR);
            if known.len() >= MAX_ORIGINS {
                let oldest = known
                    .iter()
                    .min_by_key(|(_, at)| **at)
                    .map(|(origin, _)| *origin);
                oldest.map(|oldest| known.remove(&oldest));
            }
        }
        known.insert(origin, now);
    }

    fn with_attempts<T>(
        &self,
        origin: Origin,
        now: Instant,
        change: impl FnOnce(&mut Attempts) -> T,
    ) -> T {
        self.with_both(origin, now, |attempts, _| change(attempts))
    }

    /// Changes the attempts of an address, and those of its network, unless the address is private, or a user logged in
    /// from it in the last day.
    fn with_both<T>(
        &self,
        origin: Origin,
        now: Instant,
        change: impl FnOnce(&mut Attempts, Option<&mut Attempts>) -> T,
    ) -> T {
        let mut state = self.lock();
        let State {
            origins,
            networks,
            others,
            known,
            cleaned,
            networks_cleaned,
        } = &mut *state;
        if origins.len() >= MAX_ORIGINS && !origins.contains(origin) {
            if cleaned.is_none_or(|cleaned| now.duration_since(cleaned) >= PERIOD) {
                *cleaned = Some(now);
                origins.clean(now);
            }
            if origins.len() >= MAX_ORIGINS {
                origins.forget_from_fullest_network();
            }
        }
        let attempts = origins.get_or_add(origin, now);
        let is_known = known
            .get(&origin)
            .is_some_and(|at| now.duration_since(*at) < KNOWN_FOR);
        if is_known || origin.is_private() {
            return change(attempts, None);
        }
        let network = origin.network();
        if networks.len() >= MAX_ORIGINS && !networks.contains_key(&network) {
            if networks_cleaned.is_none_or(|cleaned| now.duration_since(cleaned) >= PERIOD) {
                *networks_cleaned = Some(now);
                networks.retain(|_, attempts| attempts.full_at > now);
            }
            if networks.len() >= MAX_ORIGINS {
                return change(
                    attempts,
                    Some(others.get_or_insert_with(|| Attempts::new(now))),
                );
            }
        }
        let network = networks
            .entry(network)
            .or_insert_with(|| Attempts::new(now));
        change(attempts, Some(network))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What the connections of one user hold together, and its limits for that.
#[derive(Debug)]
pub struct Account {
    name: String,
    /// What the answers of its connections take that wait for their clients, and its `max_waiting_bytes`. Counted
    /// also without a limit, so that one can be set while connections are there.
    waiting: Arc<Unsent>,
    /// Zero if there is no limit.
    max_connections: AtomicUsize,
    connections: AtomicUsize,
    /// How many logins were refused because of `max_connections`.
    refused: AtomicU64,
    /// Zero if there is no limit.
    max_waiting_bytes: AtomicUsize,
    /// The only metrics that it may use, if there is a limit. The limits above change only while this is locked for
    /// writing, so that [`Account::settings`] has those of one reading of the users file.
    metrics: RwLock<Option<Arc<MetricPatterns>>>,
    /// The view that was made last for those metrics, with the number of changes of the rules then.
    view: Mutex<Option<(u64, Arc<View>)>>,
    /// Whether there are metrics above, so that a user without them needs no lock to learn it.
    has_metrics: AtomicBool,
    /// How often the users file gave the account its settings, so that a connection knows when to look again.
    settings_changes: AtomicU64,
    /// Different for each account there ever was in the process, from one.
    number: u64,
}

/// For which account, and after how many changes of the rules and of its settings, a connection has its view.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ViewStamp {
    account: u64,
    rules: u64,
    settings: u64,
}

/// The limits and the metrics of a user, as one reading of the users file has them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Settings {
    pub max_connections: Option<usize>,
    pub max_waiting_bytes: Option<usize>,
    /// The only metrics that the user may use, if there is a limit.
    pub metrics: Option<Arc<MetricPatterns>>,
}

impl Account {
    fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            waiting: Arc::new(Unsent::new(usize::MAX)),
            max_connections: AtomicUsize::new(0),
            connections: AtomicUsize::new(0),
            refused: AtomicU64::new(0),
            max_waiting_bytes: AtomicUsize::new(0),
            metrics: RwLock::default(),
            view: Mutex::default(),
            has_metrics: AtomicBool::new(false),
            settings_changes: AtomicU64::new(0),
            number: {
                static ACCOUNTS: AtomicU64 = AtomicU64::new(0);
                ACCOUNTS.fetch_add(1, Ordering::Relaxed) + 1
            },
        }
    }

    /// Keeps the view of a connection as [`Account::view`] would make it now. In the usual case, that it hasn't
    /// changed, this only reads counters that change with the rules and the users file, and takes no lock.
    pub fn keep_view(&self, engine: &Engine, stamp: &mut ViewStamp, view: &mut Option<Arc<View>>) {
        if !self.has_metrics.load(Ordering::Acquire) {
            *view = None;
            return;
        }
        // Before the view is made, so that a change in between makes it again for the next request.
        let now = ViewStamp {
            account: self.number,
            rules: engine.rules_changes(),
            settings: self.settings_changes.load(Ordering::Acquire),
        };
        if *stamp != now || view.is_none() {
            *view = self.view(engine);
            *stamp = now;
        }
    }

    /// Returns what the user may use if it may only use some metrics: its patterns, without the metrics that rules
    /// calculate from points of others. It is made again only after the rules or the users file changed, and the log
    /// says then what that changes for the user.
    pub fn view(&self, engine: &Engine) -> Option<Arc<View>> {
        // Before the rules are read, so that a change after this makes the view again.
        let changes = engine.rules_changes();
        let patterns = self.metrics();
        let mut known = self.view.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(patterns) = patterns else {
            *known = None;
            return None;
        };
        let current = known
            .as_ref()
            .filter(|(at, view)| *at == changes && Arc::ptr_eq(view.patterns(), &patterns));
        if let Some((_, view)) = current {
            return Some(Arc::clone(view));
        }
        let derived = engine.derived_metrics();
        let view = Arc::new(View::new(patterns, &derived));
        let before = known.as_ref().map(|(_, view)| Arc::clone(view));
        self.log_changes(before.as_deref(), &view, &derived);
        *known = Some((changes, Arc::clone(&view)));
        Some(view)
    }

    /// Says once for each metric that the user can learn that its name exists, and when values that it couldn't read
    /// before can be read now, because the rule that calculated them is gone.
    ///
    /// Each is one line for the user, with at most ten names and how many there are, so that many rules don't fill the
    /// log.
    fn log_changes(&self, before: Option<&View>, after: &View, derived: &[(String, MetricName)]) {
        let user = self.name.as_str();
        let hidden = after
            .hidden()
            .iter()
            .filter(|metric| before.is_none_or(|before| !before.hidden().contains(*metric)));
        let (count, metrics) = some_names(hidden);
        if count > 0 {
            warn!(
                user,
                count,
                metrics,
                "these metrics fit the metrics of the user, but have values calculated from others; they are refused \
                 to the user, which can learn only that the names exist. Names outside its metrics avoid that"
            );
        }
        let calculated: HashSet<&str> = derived.iter().map(|(name, _)| name.as_str()).collect();
        let readable = before
            .iter()
            .flat_map(|before| before.hidden())
            .filter(|metric| !calculated.contains(metric.as_str()) && after.allows(metric));
        let (count, metrics) = some_names(readable);
        if count > 0 {
            warn!(
                user,
                count,
                metrics,
                "the rules that calculated these metrics from others are gone, and their values stay as ordinary \
                 series, which the user can read now"
            );
        }
    }

    /// Returns the limits and the metrics of the user, all of them as the same reading of the users file has them. A
    /// request takes them once, so that a reload while it runs can't give it some of each.
    pub fn settings(&self) -> Settings {
        let metrics = self.metrics.read().unwrap_or_else(PoisonError::into_inner);
        Settings {
            max_connections: self.max_connections(),
            max_waiting_bytes: self.max_waiting_bytes(),
            metrics: metrics.clone(),
        }
    }

    /// Returns the only metrics that the user may use, as the users file says now, if there is a limit.
    pub fn metrics(&self) -> Option<Arc<MetricPatterns>> {
        self.settings().metrics
    }

    /// Changes the limits and the metrics at once.
    fn set(&self, limits: UserLimits, metrics: Option<&Arc<MetricPatterns>>) {
        let mut current = self.metrics.write().unwrap_or_else(PoisonError::into_inner);
        self.set_limits(limits);
        *current = metrics.cloned();
        self.has_metrics.store(metrics.is_some(), Ordering::Release);
        self.settings_changes.fetch_add(1, Ordering::Release);
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    fn set_limits(&self, limits: UserLimits) {
        let max = limits.max_connections.unwrap_or(0);
        self.max_connections.store(max, Ordering::Relaxed);
        let max = limits.max_waiting_bytes.unwrap_or(0);
        self.max_waiting_bytes.store(max, Ordering::Relaxed);
        self.waiting
            .set_limit(limits.max_waiting_bytes.unwrap_or(usize::MAX));
    }

    /// What the answers of the user's connections take that wait for their clients.
    pub const fn waiting(&self) -> &Arc<Unsent> {
        &self.waiting
    }

    pub fn max_waiting_bytes(&self) -> Option<usize> {
        Some(self.max_waiting_bytes.load(Ordering::Relaxed)).filter(|&max| max > 0)
    }

    /// Whether the user has a limit of its own.
    pub fn is_limited(&self) -> bool {
        self.max_connections().is_some() || self.max_waiting_bytes().is_some()
    }

    pub fn max_connections(&self) -> Option<usize> {
        Some(self.max_connections.load(Ordering::Relaxed)).filter(|&max| max > 0)
    }

    /// How many connections are logged in as the user.
    pub fn connections(&self) -> usize {
        self.connections.load(Ordering::Relaxed)
    }

    /// How many logins were refused since the start because the user had as many connections as it may.
    pub fn refused(&self) -> u64 {
        self.refused.load(Ordering::Relaxed)
    }

    /// Counts one more connection of the user, unless it has as many as it may. Then the refusal is counted, and the
    /// limit returned. A lower limit doesn't end connections that are there, as in Redis.
    pub fn take_seat(self: &Arc<Self>) -> Result<Seat, usize> {
        let max = self.max_connections();
        let added = self
            .connections
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                max.is_none_or(|max| count < max).then_some(count + 1)
            });
        match (added, max) {
            (Ok(_), _) | (Err(_), None) => Ok(Seat(Arc::clone(self))),
            (Err(_), Some(max)) => {
                self.refused.fetch_add(1, Ordering::Relaxed);
                Err(max)
            }
        }
    }
}

/// One connection that is logged in as a user. It counts until it is dropped.
#[derive(Debug)]
pub struct Seat(Arc<Account>);

impl Seat {
    pub const fn account(&self) -> &Arc<Account> {
        &self.0
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        self.0.connections.fetch_sub(1, Ordering::Relaxed);
    }
}

/// This is fast on purpose. A slow one would protect passwords in a stolen file, but the server's is readable
/// there anyway, and anyone who can connect could keep the processor busy.
fn digest(key: &[u8; 32], user: &str, password: &PasswordHash) -> Digest {
    let mut hash = Sha256::new();
    hash.update(key);
    hash.update((user.len() as u64).to_le_bytes());
    hash.update(user);
    hash.update(password);
    hash.finalize().into()
}

#[cfg(test)]
mod tests {
    use nova_protocol::DEFAULT_USER;

    use super::*;
    use crate::{Password, users::Right};

    const RIGHT: &str = "correct-horse-battery";

    fn logins() -> Logins {
        let password = Password::new(RIGHT.to_owned()).unwrap();
        Logins::new(&Users::new(Some(&password))).unwrap()
    }

    fn origin(address: &str) -> Origin {
        Origin::new(address.parse().unwrap())
    }

    /// Returns the result of an attempt, and how many milliseconds it took.
    async fn attempt(
        logins: &Logins,
        from: &str,
        password: &str,
    ) -> (Result<Rights, LoginError>, u128) {
        let started = Instant::now();
        let login = Login::parse([password]).unwrap();
        let result = logins.check(origin(from), &login).await;
        (
            result.map(|entry| entry.rights),
            started.elapsed().as_millis(),
        )
    }

    /// Uses up the whole budget of an address without waiting for the answers.
    fn exhaust(logins: &Logins, from: &str) {
        for number in 0..BUDGET {
            let digest = digest(&logins.key, "exhaust", &hash(&number.to_string()));
            let decision = logins.decide(origin(from), digest, Instant::now());
            assert!(matches!(decision, Decision::Refuse));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn accepts_only_the_right_user_and_password() {
        let logins = logins();
        assert_eq!(
            attempt(&logins, "1.1.1.1", RIGHT).await,
            (Ok(Rights::ALL), 0)
        );
        for (user, password) in [
            ("default", ""),
            ("default", "correct-horse-batter"),
            ("default", "correct-horse-battery "),
            ("Default", RIGHT),
            ("", RIGHT),
            // The same letters, if one only looked at them together.
            ("defaultcorrect-", "horse-battery"),
        ] {
            let login = Login {
                user: user.to_owned(),
                password: password.to_owned(),
            };
            let result = logins.check(origin("1.1.1.1"), &login).await;
            assert_eq!(result.err(), Some(LoginError::Wrong), "{user} {password}");
        }
        let login = Login::parse(["default", RIGHT]).unwrap();
        let found = logins.check(origin("1.1.1.1"), &login).await;
        assert_eq!(found.map(|entry| entry.rights), Ok(Rights::ALL));
    }

    /// Each has rights of its own, and a wrong user takes the same way as a wrong password.
    #[tokio::test(start_paused = true)]
    async fn users_have_their_own_passwords_and_rights() {
        let entry = |name: &str, rights: &[Right], password: &str| {
            let password = Password::new(password.to_owned()).unwrap();
            crate::users::describe_user(name, rights, &password).unwrap()
        };
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("users.toml");
        let ann = entry("ann", &[Right::Read], "the-password-of-ann");
        let ben = entry("ben", &[Right::Write], "the-password-of-ben");
        std::fs::write(&file, ann + &ben).unwrap();
        let users = Users::default().with_file(&file).unwrap();
        let logins = Logins::new(&users).unwrap();
        let from = origin("1.1.1.1");
        for (user, password, expected) in [
            ("ann", "the-password-of-ann", Some(Right::Read)),
            ("ben", "the-password-of-ben", Some(Right::Write)),
            ("ann", "the-password-of-ben", None),
            ("cleo", "the-password-of-ann", None),
            (DEFAULT_USER, "the-password-of-ann", None),
        ] {
            let login = Login::parse([user, password]).unwrap();
            let started = Instant::now();
            let found = logins.check(from, &login).await.map(|entry| {
                assert_eq!(entry.account.name(), user);
                entry.rights
            });
            let expected = expected.map(|right| Rights::from_iter([right]));
            assert_eq!(found, expected.ok_or(LoginError::Wrong), "{user}");
            assert_eq!(started.elapsed().is_zero(), expected.is_some());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_wrong_password_takes_a_second() {
        let logins = logins();
        let wrong = attempt(&logins, "1.1.1.1", "wrong").await;
        assert_eq!(wrong, (Err(LoginError::Wrong), 1_000));
        // Others, and the right one from the same address, don't have to wait.
        assert_eq!(
            attempt(&logins, "1.1.1.1", RIGHT).await,
            (Ok(Rights::ALL), 0)
        );
        assert_eq!(
            attempt(&logins, "1.1.1.2", RIGHT).await,
            (Ok(Rights::ALL), 0)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn one_password_is_checked_each_second_without_a_budget() {
        let logins = logins();
        exhaust(&logins, "1.1.1.1");
        // The right one gives away nothing by its time either.
        assert_eq!(
            attempt(&logins, "1.1.1.2", RIGHT).await,
            (Ok(Rights::ALL), 0)
        );
        let attempts = tokio::join!(
            attempt(&logins, "1.1.1.1", "a"),
            attempt(&logins, "1.1.1.1", RIGHT),
            attempt(&logins, "1.1.1.1", "b"),
        );
        assert_eq!(attempts.0, (Err(LoginError::Wrong), 2_000));
        assert_eq!(attempts.1, (Ok(Rights::ALL), 2_000));
        assert_eq!(attempts.2, (Err(LoginError::Wrong), 4_000));

        // The budget comes back, one each second.
        sleep(PERIOD * BUDGET).await;
        assert_eq!(
            attempt(&logins, "1.1.1.1", RIGHT).await,
            (Ok(Rights::ALL), 0)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn only_so_many_attempts_wait() {
        let logins = logins();
        exhaust(&logins, "1.1.1.1");
        let now = Instant::now();
        // Hanging up doesn't give a place back, which is the same as not waiting for them here.
        for number in 0..MAX_WAITING {
            let digest = digest(&logins.key, "wait", &hash(&number.to_string()));
            let decision = logins.decide(origin("1.1.1.1"), digest, now);
            let Decision::Wait(wait) = decision else {
                panic!("attempt {number} doesn't wait");
            };
            assert_eq!(wait, PERIOD * (number + 1));
        }
        for password in ["wrong", RIGHT] {
            let refused = attempt(&logins, "1.1.1.1", password).await;
            assert_eq!(refused, (Err(LoginError::TooMany), 0));
        }
        assert_eq!(
            attempt(&logins, "1.1.1.2", RIGHT).await,
            (Ok(Rights::ALL), 0)
        );
        // Being refused costs nothing, so this ends by itself.
        sleep(PERIOD).await;
        assert_eq!(
            attempt(&logins, "1.1.1.1", RIGHT).await,
            (Ok(Rights::ALL), 10_000)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_old_password_costs_only_once() {
        let logins = logins();
        for _ in 0..100 {
            let wrong = attempt(&logins, "1.1.1.1", "old").await;
            assert_eq!(wrong, (Err(LoginError::Wrong), 1_000));
        }
        exhaust(&logins, "1.1.1.1");
        // It doesn't take a turn from others either. The budget is used up, and eight others were tried.
        let login = Login::parse(["new"]).unwrap();
        let _ = logins.check(origin("1.1.1.1"), &login).await;
        let wrong = attempt(&logins, "1.1.1.1", "new").await;
        assert_eq!(wrong, (Err(LoginError::Wrong), 1_000));
    }

    #[tokio::test(start_paused = true)]
    async fn many_addresses_take_a_limited_amount_of_memory_and_hold_up_nobody_else() {
        let logins = logins();
        // From the network that guesses next, before.
        assert_eq!(
            attempt(&logins, "0:0:0:ffff::1", RIGHT).await,
            (Ok(Rights::ALL), 0)
        );
        let now = Instant::now();
        let wrong = |text: &str| digest(&logins.key, "", &hash(text));
        // Many addresses of one network.
        for number in 0..MAX_ORIGINS + 500 {
            let address = Ipv6Addr::from_bits((number as u128) << 64);
            logins.decide(Origin::new(IpAddr::V6(address)), wrong("wrong"), now);
        }
        assert!(logins.lock().origins.len() <= MAX_ORIGINS);
        assert_eq!(logins.lock().networks.len(), 1);
        // Together they have the budget of their network, and the attempts that wait for it.
        let other = origin("0:0:0:fffe::1");
        let decision = logins.decide(other, wrong("other"), now);
        assert!(matches!(decision, Decision::TooMany));
        // Someone from elsewhere, and someone of the same network who logged in before, get in at once.
        assert_eq!(
            attempt(&logins, "1.1.1.1", RIGHT).await,
            (Ok(Rights::ALL), 0)
        );
        assert_eq!(
            attempt(&logins, "0:0:0:ffff::1", RIGHT).await,
            (Ok(Rights::ALL), 0)
        );

        // Networks without a place share a budget, which doesn't hold up an address that is known.
        let now = Instant::now();
        for number in 1..=MAX_ORIGINS {
            let address = Ipv6Addr::from_bits((number as u128) << 80);
            logins.decide(Origin::new(IpAddr::V6(address)), wrong("wrong"), now);
        }
        assert_eq!(logins.lock().networks.len(), MAX_ORIGINS);
        for number in 0..2 * NETWORK.budget {
            let address = Ipv6Addr::from_bits((u128::from(number) + 1) << 100);
            logins.decide(Origin::new(IpAddr::V6(address)), wrong("wrong"), now);
        }
        let decision = logins.decide(origin("3000::1"), wrong("other"), now);
        assert!(matches!(decision, Decision::TooMany));
        assert_eq!(
            attempt(&logins, "1.1.1.1", RIGHT).await,
            (Ok(Rights::ALL), 0)
        );

        // Places come back once their attempts are forgotten.
        sleep(LOG_PERIOD + PERIOD * MAX_WAITING).await;
        let wrong = attempt(&logins, "1.1.1.2", "wrong").await;
        assert_eq!(wrong.0, Err(LoginError::Wrong));
        assert!(logins.lock().origins.len() <= 3);
        assert!(logins.lock().networks.len() <= 2);
    }

    /// Addresses of one network that are new each time try no more than the network may.
    #[tokio::test(start_paused = true)]
    async fn a_network_has_a_budget_of_its_own() {
        let logins = logins();
        let now = Instant::now();
        for number in 0..NETWORK.budget {
            let address = Ipv6Addr::from_bits(0x2001_0db8 << 96 | u128::from(number) << 64);
            let digest = digest(&logins.key, "", &hash(&number.to_string()));
            let decision = logins.decide(Origin::new(IpAddr::V6(address)), digest, now);
            assert!(matches!(decision, Decision::Refuse), "attempt {number}");
        }
        let digest = digest(&logins.key, "", &hash("next"));
        let decision = logins.decide(origin("2001:db8:0:ffff::1"), digest, now);
        assert!(matches!(decision, Decision::Wait(wait) if wait == NETWORK.period));
        let decision = logins.decide(origin("2001:db9::1"), digest, now);
        assert!(matches!(decision, Decision::Refuse));
    }

    /// In a private network, many machines have addresses next to each other. Some with a wrong password must not hold up
    /// the others, so only each address has a budget there.
    #[tokio::test(start_paused = true)]
    async fn private_networks_have_no_budget_together() {
        let private = [
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.1",
            "192.168.1.1",
            "127.0.0.1",
            "169.254.1.1",
            "::ffff:10.0.0.1",
            "::1",
            "fc00::1",
            "fdff::1",
            "fe80::1",
        ];
        for address in private {
            assert!(origin(address).is_private(), "{address}");
        }
        for address in [
            "1.1.1.1",
            "172.32.0.1",
            "192.169.0.1",
            "::ffff:1.1.1.1",
            "2001:db8::1",
            "0:0:0:1::1",
        ] {
            assert!(!origin(address).is_private(), "{address}");
        }

        let logins = logins();
        for machine in 1..=50 {
            exhaust(&logins, &format!("10.0.0.{machine}"));
        }
        assert_eq!(
            attempt(&logins, "10.0.0.200", RIGHT).await,
            (Ok(Rights::ALL), 0)
        );
        // Each still has its own.
        let waited = attempt(&logins, "10.0.0.1", RIGHT).await;
        assert_eq!(waited, (Ok(Rights::ALL), 1_000));
        assert!(logins.lock().networks.is_empty());
    }

    /// A server that logged in and connects again later the same day isn't held up by others of its network.
    #[tokio::test(start_paused = true)]
    async fn an_address_is_known_for_a_day() {
        let logins = logins();
        let from = "2001:db8:0:1::1";
        assert_eq!(attempt(&logins, from, RIGHT).await, (Ok(Rights::ALL), 0));
        let use_up_network = || {
            for number in 0..2 * NETWORK.budget {
                let address = Ipv6Addr::from_bits(0x2001_0db8 << 96 | u128::from(number + 9) << 64);
                let digest = digest(&logins.key, "", &hash(&number.to_string()));
                logins.decide(Origin::new(IpAddr::V6(address)), digest, Instant::now());
            }
        };
        sleep(KNOWN_FOR - PERIOD).await;
        use_up_network();
        assert_eq!(attempt(&logins, from, RIGHT).await, (Ok(Rights::ALL), 0));
        // That made it known again.
        sleep(KNOWN_FOR).await;
        use_up_network();
        let (result, waited) = attempt(&logins, from, RIGHT).await;
        assert!(result.is_err() || waited > 0);
    }

    /// The counts of networks stay right, and a new address takes the place of one from the fullest.
    #[test]
    fn the_fullest_network_gives_up_a_place() {
        let now = Instant::now();
        let mut origins = Origins::default();
        let check = |origins: &Origins| {
            let mut counts: HashMap<Network, usize> = HashMap::new();
            for origin in origins.attempts.keys() {
                *counts.entry(origin.network()).or_default() += 1;
            }
            assert_eq!(origins.counts, counts);
            let by_count = counts.iter().map(|(network, count)| (*count, *network));
            assert_eq!(origins.by_count, by_count.collect());
        };
        origins.forget_from_fullest_network();
        let addresses = [
            "1.1.1.1",
            "2.2.2.1",
            "2.2.2.2",
            "2.2.2.3",
            "2.2.3.1",
            "2001:db8::1",
            "2001:db8:0:1::1",
        ];
        for address in addresses {
            origins.get_or_add(origin(address), now).full_at = now + PERIOD;
            // Twice is the same as once.
            origins.get_or_add(origin(address), now);
            check(&origins);
        }
        assert_eq!(origins.len(), addresses.len());
        origins.forget_from_fullest_network();
        check(&origins);
        let left = origins
            .attempts
            .keys()
            .filter(|left| left.network() == origin("2.2.2.1").network());
        assert_eq!(left.count(), 2);
        assert!(origins.contains(origin("1.1.1.1")) && origins.contains(origin("2.2.3.1")));

        origins.get_or_add(origin("1.1.1.2"), now + PERIOD).full_at = now + PERIOD * 9;
        origins.clean(now + PERIOD);
        check(&origins);
        assert_eq!(
            origins.attempts.keys().collect::<Vec<_>>(),
            [&origin("1.1.1.2")]
        );
        origins.forget_from_fullest_network();
        check(&origins);
        assert_eq!(origins.len(), 0);
    }

    #[test]
    fn addresses_of_one_network_count_as_one() {
        assert_eq!(origin("2001:db8::1"), origin("2001:db8::ffff:1:2:3"));
        assert_ne!(origin("2001:db8::1"), origin("2001:db8:0:1::1"));
        assert_eq!(origin("::ffff:1.2.3.4"), origin("1.2.3.4"));
        assert_ne!(origin("1.2.3.4"), origin("1.2.3.5"));
        assert_eq!(origin("2001:db8::1").to_string(), "2001:db8::/64");
    }

    #[test]
    fn logs_at_most_once_a_minute() {
        let now = Instant::now();
        let mut attempts = Attempts::new(now);
        assert_eq!(attempts.count(now), Some(1));
        assert_eq!(attempts.count(now), None);
        assert_eq!(attempts.count(now + LOG_PERIOD / 2), None);
        assert_eq!(attempts.count(now + LOG_PERIOD), Some(3));
    }

    #[test]
    fn seats_are_counted_by_user_also_after_the_file_is_read_again() {
        let password = Password::new(RIGHT.to_owned()).unwrap();
        let read = |limit: &str| {
            let directory = tempfile::tempdir().unwrap();
            let file = directory.path().join("users.toml");
            let user = crate::users::describe_user("team", &[Right::Read], &password).unwrap();
            std::fs::write(&file, format!("{user}{limit}")).unwrap();
            Users::new(None).with_file(&file).unwrap()
        };
        let logins = Logins::new(&read("max_connections = 1\n")).unwrap();
        let login = Login::parse(["team", RIGHT]).unwrap();
        let account = logins.entry(logins.fingerprint(&login)).unwrap().account;
        assert_eq!(account.max_connections(), Some(1));
        let seat = account.take_seat().unwrap();
        assert_eq!(account.take_seat().unwrap_err(), 1);
        assert_eq!((account.connections(), account.refused()), (1, 1));

        // A higher limit lets one more in, and the seat there stays counted.
        logins.replace(&read("max_connections = 2\n"));
        let again = logins.entry(logins.fingerprint(&login)).unwrap().account;
        assert!(Arc::ptr_eq(&account, &again));
        let other = again.take_seat().unwrap();
        assert!(again.take_seat().is_err());
        drop((seat, other));
        assert_eq!(again.connections(), 0);

        // Without a limit, nothing is refused, and what was refused stays counted.
        logins.replace(&read(""));
        let seats: Vec<_> = (0..5).map(|_| again.take_seat().unwrap()).collect();
        assert_eq!(
            (
                again.connections(),
                again.refused(),
                again.max_connections()
            ),
            (5, 2, None)
        );
        drop(seats);
        let names: Vec<_> = logins
            .accounts()
            .iter()
            .map(|account| account.name().to_owned())
            .collect();
        assert_eq!(names, ["team"]);
    }

    #[test]
    fn at_most_ten_names_are_said() {
        let names: Vec<String> = (0..12).map(|number| format!("m{number:02}")).collect();
        assert_eq!(some_names(names[..2].iter()), (2, "m00, m01".to_owned()));
        let (count, text) = some_names(names.iter().rev());
        assert_eq!(count, 12);
        assert_eq!(
            text,
            "m00, m01, m02, m03, m04, m05, m06, m07, m08, m09 and 2 more"
        );
        assert_eq!(some_names([].iter()), (0, String::new()));
    }

    /// A user that a new reading of the users file adds has its account from the start, so that nobody can log in as
    /// it without the metrics and limits that the file gives it.
    #[test]
    fn rights_come_with_the_account_of_the_same_reading() {
        let password = Password::new(RIGHT.to_owned()).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let read = |users: &[&str]| {
            let file = directory.path().join("users.toml");
            let mut text = String::new();
            for name in users {
                text += &crate::users::describe_user(name, &[Right::Read], &password).unwrap();
                text.push_str("metrics = [\"");
                text.push_str(name);
                text.push_str("_*\"]\n");
            }
            std::fs::write(&file, text).unwrap();
            Users::new(None).with_file(&file).unwrap()
        };
        let (without, with) = (read(&["admin"]), read(&["admin", "team"]));
        let logins = Logins::new(&without).unwrap();
        let fingerprint = logins.fingerprint(&Login::parse(["team", RIGHT]).unwrap());
        let stop = std::sync::atomic::AtomicBool::new(false);
        let mut found = 0;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..2_000 {
                    logins.replace(&with);
                    logins.replace(&without);
                }
                stop.store(true, Ordering::Relaxed);
            });
            while !stop.load(Ordering::Relaxed) {
                if let Some(entry) = logins.entry(fingerprint) {
                    let metrics = entry.account.settings().metrics.expect("team has patterns");
                    assert!(metrics.allows("team_cpu") && !metrics.allows("admin_cpu"));
                    found += 1;
                }
            }
        });
        assert!(found > 0);
    }

    /// A connection keeps its view while nothing changes, and gets another after the rules or the users file change.
    #[test]
    fn a_view_is_made_again_only_after_a_change() {
        let password = Password::new(RIGHT.to_owned()).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let read = |settings: &str| {
            let file = directory.path().join("users.toml");
            let user = crate::users::describe_user("team", &[Right::Read], &password).unwrap();
            std::fs::write(&file, format!("{user}{settings}")).unwrap();
            Users::new(None).with_file(&file).unwrap()
        };
        let data = tempfile::tempdir().unwrap();
        let engine = Engine::open(data.path()).unwrap();
        let logins = Logins::new(&read("metrics = [\"team_*\"]\n")).unwrap();
        let login = Login::parse(["team", RIGHT]).unwrap();
        let account = logins.entry(logins.fingerprint(&login)).unwrap().account;
        let (mut stamp, mut view) = (ViewStamp::default(), None);
        account.keep_view(&engine, &mut stamp, &mut view);
        let first = view.clone().expect("team has patterns");
        assert!(first.allows("team_copy"));
        account.keep_view(&engine, &mut stamp, &mut view);
        assert!(Arc::ptr_eq(&first, view.as_ref().unwrap()));

        let (source, destination): (nova_types::SeriesKey, nova_types::SeriesKey) =
            ("other_cpu".parse().unwrap(), "team_copy".parse().unwrap());
        for key in [&source, &destination] {
            let description = nova_engine::Description::default();
            engine.create_series(key.clone(), description).unwrap();
        }
        let max = nova_engine::RollupFunctions::MAX;
        engine
            .create_rule(&source, &destination, max, 1_000)
            .unwrap();
        account.keep_view(&engine, &mut stamp, &mut view);
        assert!(!view.as_ref().unwrap().allows("team_copy"));

        logins.replace(&read(""));
        account.keep_view(&engine, &mut stamp, &mut view);
        assert!(view.is_none());
        logins.replace(&read("metrics = [\"other_*\"]\n"));
        account.keep_view(&engine, &mut stamp, &mut view);
        assert!(view.as_ref().unwrap().allows("other_cpu"));
    }

    /// Whoever reads the settings of a user while the users file is read again gets those of one reading, never the
    /// limits of one and the metrics of the other.
    #[test]
    fn settings_come_from_one_reading_of_the_users_file() {
        let password = Password::new(RIGHT.to_owned()).unwrap();
        let read = |settings: &str| {
            let directory = tempfile::tempdir().unwrap();
            let file = directory.path().join("users.toml");
            let user = crate::users::describe_user("team", &[Right::Read], &password).unwrap();
            std::fs::write(&file, format!("{user}{settings}")).unwrap();
            Users::new(None).with_file(&file).unwrap()
        };
        let one = read("max_waiting_bytes = 100\nmax_connections = 1\nmetrics = [\"a_*\"]\n");
        let other = read("max_waiting_bytes = 200\nmax_connections = 2\nmetrics = [\"b_*\"]\n");
        let logins = Logins::new(&one).unwrap();
        let login = Login::parse(["team", RIGHT]).unwrap();
        let account = logins.entry(logins.fingerprint(&login)).unwrap().account;
        let first = account.settings();
        logins.replace(&other);
        let second = account.settings();
        assert_ne!(first, second);
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..2_000 {
                    logins.replace(&one);
                    logins.replace(&other);
                }
                stop.store(true, Ordering::Relaxed);
            });
            while !stop.load(Ordering::Relaxed) {
                let settings = account.settings();
                assert!(settings == first || settings == second, "{settings:?}");
            }
        });
    }
}
