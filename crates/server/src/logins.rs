//! Checking passwords, and making it slow to guess them.
//!
//! Only whoever guesses is slowed down. Clients that are connected, or that connect from other addresses,
//! notice nothing.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt,
    net::{IpAddr, Ipv6Addr},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, RwLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::ensure;
use nova_protocol::Login;
use sha2::{Digest as _, Sha256};
use tokio::{
    sync::watch,
    time::{Instant, sleep, sleep_until},
};
use tracing::warn;

use crate::{
    password::random_bytes,
    users::{PasswordHash, Rights, UserChanges, Users, hash},
};

/// How many wrong passwords an address can try before it has to wait for each.
const BUDGET: u32 = 10;
/// How many attempts of an address can wait for their turn.
const MAX_WAITING: u32 = 10;
/// How long it takes until an address can try one more, and how long the answer to a wrong password takes.
const PERIOD: Duration = Duration::from_secs(1);
/// For how many addresses attempts are counted. All others share a budget.
const MAX_ORIGINS: usize = 10_000;
/// How many wrong passwords are remembered for each address.
const MAX_REMEMBERED: usize = 8;
/// How often there is a message about wrong passwords from one address.
const LOG_PERIOD: Duration = Duration::from_secs(60);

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
    /// What each user and password may do.
    rights: RwLock<HashMap<Digest, Rights>>,
    /// The same users, to tell what a change of them changes.
    current: Mutex<Current>,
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

/// Stands for a user and a password, and says nothing about them.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct Fingerprint(Digest);

#[derive(Default)]
struct State {
    origins: HashMap<Origin, Attempts>,
    /// Of all addresses for which there was no place.
    others: Option<Attempts>,
    cleaned: Option<Instant>,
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

    /// Takes one from the budget. Returns for how long the attempt has to wait, or `None` if too many do
    /// already.
    fn spend(&mut self, now: Instant) -> Option<Duration> {
        let full_at = self.full_at.max(now) + PERIOD;
        let wait = full_at.duration_since(now).saturating_sub(PERIOD * BUDGET);
        if wait > PERIOD * MAX_WAITING {
            return None;
        }
        self.full_at = full_at;
        Some(wait)
    }

    /// Whether there is something left of the budget.
    fn has_budget(&self, now: Instant) -> bool {
        self.full_at.max(now).duration_since(now) + PERIOD <= PERIOD * BUDGET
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

    fn can_be_forgotten(&self, now: Instant) -> bool {
        self.full_at <= now
            && self
                .logged
                .is_none_or(|logged| now.duration_since(logged) >= LOG_PERIOD)
    }
}

/// What to do about an attempt.
enum Decision {
    Accept(Rights),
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
            rights: RwLock::default(),
            current: Mutex::default(),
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
        let rights = users
            .passwords()
            .map(|(user, hash, rights)| (digest(&self.key, user, hash), rights))
            .collect();
        *self.rights.write().unwrap_or_else(PoisonError::into_inner) = rights;
        self.users.store(users.len(), Ordering::Relaxed);
        // A password that was wrong can be right now.
        let mut state = self.lock();
        let State {
            origins, others, ..
        } = &mut *state;
        for attempts in origins.values_mut().chain(others) {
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

    /// Returns what a user may do who has logged in before, or nothing if that isn't possible anymore.
    pub fn rights(&self, Fingerprint(digest): Fingerprint) -> Option<Rights> {
        let rights = self.rights.read().unwrap_or_else(PoisonError::into_inner);
        rights.get(&digest).copied()
    }

    pub fn users(&self) -> usize {
        self.users.load(Ordering::Relaxed)
    }

    /// Tells when [`Self::rights`] could have another answer.
    pub fn changes(&self) -> watch::Receiver<()> {
        self.changes.subscribe()
    }

    /// Two logins have the same fingerprint only if they are the same.
    pub fn fingerprint(&self, login: &Login) -> Fingerprint {
        Fingerprint(digest(&self.key, &login.user, &hash(&login.password)))
    }

    /// Checks a user and a password, and returns what the user may do. Wrong ones take a while, and also others if there were too many before.
    ///
    /// An attempt counts in the same way if this is cancelled.
    pub async fn check(&self, origin: Origin, login: &Login) -> Result<Rights, LoginError> {
        let digest = digest(&self.key, &login.user, &hash(&login.password));
        let decision = self.decide(origin, digest, Instant::now());
        match decision {
            Decision::Accept(rights) => return Ok(rights),
            Decision::TooMany => return Err(LoginError::TooMany),
            Decision::Refuse => {}
            Decision::Wait(wait) => {
                sleep_until(Instant::now() + wait).await;
                if let Some(rights) = self.rights(Fingerprint(digest)) {
                    return Ok(rights);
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
        let rights = self.rights(Fingerprint(digest));
        let decision = self.with_attempts(origin, now, |attempts| {
            if attempts.remembered.contains(&digest) {
                return Decision::Refuse;
            }
            if attempts.has_budget(now) {
                if let Some(rights) = rights {
                    return Decision::Accept(rights);
                }
                attempts.remember(digest);
                attempts.spend(now);
                return Decision::Refuse;
            }
            attempts
                .spend(now)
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

    fn with_attempts<T>(
        &self,
        origin: Origin,
        now: Instant,
        change: impl FnOnce(&mut Attempts) -> T,
    ) -> T {
        let mut state = self.lock();
        let State {
            origins,
            others,
            cleaned,
        } = &mut *state;
        if origins.len() >= MAX_ORIGINS
            && !origins.contains_key(&origin)
            && cleaned.is_none_or(|cleaned| now.duration_since(cleaned) >= PERIOD)
        {
            *cleaned = Some(now);
            origins.retain(|_, attempts| !attempts.can_be_forgotten(now));
        }
        if origins.len() >= MAX_ORIGINS && !origins.contains_key(&origin) {
            return change(others.get_or_insert_with(|| Attempts::new(now)));
        }
        change(origins.entry(origin).or_insert_with(|| Attempts::new(now)))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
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
        (result, started.elapsed().as_millis())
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
            assert_eq!(result, Err(LoginError::Wrong), "{user} {password}");
        }
        let login = Login::parse(["default", RIGHT]).unwrap();
        assert_eq!(
            logins.check(origin("1.1.1.1"), &login).await,
            Ok(Rights::ALL)
        );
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
            let found = logins.check(from, &login).await;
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
    async fn many_addresses_take_a_limited_amount_of_memory() {
        let logins = logins();
        let now = Instant::now();
        let wrong = digest(&logins.key, "", &hash("wrong"));
        for number in 0..MAX_ORIGINS + 500 {
            let address = Ipv6Addr::from_bits((number as u128) << 64);
            logins.decide(Origin::new(IpAddr::V6(address)), wrong, now);
        }
        assert_eq!(logins.lock().origins.len(), MAX_ORIGINS);
        // Those without a place share a budget, which is used up by the same password only once.
        assert_eq!(
            attempt(&logins, "1.1.1.1", RIGHT).await,
            (Ok(Rights::ALL), 0)
        );
        sleep(PERIOD).await;
        exhaust(&logins, "1.1.1.1");
        assert_eq!(attempt(&logins, "1.1.1.2", RIGHT).await.1, 1_000);

        sleep(LOG_PERIOD).await;
        let wrong = attempt(&logins, "1.1.1.1", "wrong").await;
        assert_eq!(wrong.0, Err(LoginError::Wrong));
        assert_eq!(logins.lock().origins.len(), 1);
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
}
