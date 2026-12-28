//! What nearly every request asks: which key or sign-in this is, and whose database. Kept in memory, so that a
//! request goes straight to its database and never waits for Postgres, which may be far away.
//!
//! Postgres stays the truth. Every change is written there first and then here. Everything is also read again each
//! minute, in case something changed elsewhere, such as in another copy of the console during a deploy.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use axum::http::StatusCode;
use deadpool_postgres::Pool;
use tokio_postgres::Row;
use uuid::Uuid;

use crate::{
    App,
    auth::User,
    error::{ApiError, ApiResult},
    limits::{Plan, RateLimit},
    time,
};

/// How often everything is read again, and the times keys were last used are stored.
const REFRESH: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct Key {
    pub id: Uuid,
    pub database: Uuid,
    pub can_read: bool,
    pub can_write: bool,
}

#[derive(Clone)]
struct Session {
    user: User,
    /// Milliseconds since 1970.
    expires_at: i64,
}

pub struct Cache {
    /// By the hash of the key.
    keys: RwLock<HashMap<Vec<u8>, Key>>,
    /// By the hash of the token in the cookie.
    sessions: RwLock<HashMap<Vec<u8>, Session>>,
    /// The owner of each database.
    owners: RwLock<HashMap<Uuid, Uuid>>,
    /// Who pays for Pro. Everybody else has Free.
    paying: RwLock<HashSet<Uuid>>,
    /// Keys used since their times were last stored.
    used: Mutex<HashSet<Uuid>>,
    /// Counts every change, so that a reading of Postgres that a change overtook isn't used. Otherwise a key that
    /// was just deleted could work again for a minute.
    changes: AtomicU64,
    /// A secret that isn't here is looked up in Postgres, because it may be new. Only this often, so that somebody
    /// who guesses can't keep Postgres busy.
    misses: RateLimit,
}

impl Cache {
    pub async fn load(postgres: &Pool) -> anyhow::Result<Self> {
        let cache = Self {
            keys: RwLock::default(),
            sessions: RwLock::default(),
            owners: RwLock::default(),
            paying: RwLock::default(),
            used: Mutex::default(),
            changes: AtomicU64::new(0),
            misses: RateLimit::new(20.0),
        };
        cache.refresh(postgres).await?;
        Ok(cache)
    }

    /// Reads everything again. Does nothing if something changed meanwhile, as the next time will do.
    async fn refresh(&self, postgres: &Pool) -> anyhow::Result<()> {
        let before = self.changes.load(Ordering::SeqCst);
        let client = postgres.get().await?;
        let keys = client.query(KEYS, &[]).await?;
        let sessions = client.query(SESSIONS, &[]).await?;
        let owners = client
            .query("SELECT id, user_id FROM databases", &[])
            .await?;
        let paying = client.query(PAYING, &[]).await?;
        drop(client);
        let keys = keys.iter().map(|row| (row.get(0), key_of(row))).collect();
        let sessions = sessions
            .iter()
            .map(|row| (row.get(0), session_of(row)))
            .collect();
        let owners = owners.iter().map(|row| (row.get(0), row.get(1))).collect();
        let paying = paying.iter().map(|row| row.get(0)).collect();
        // All at once, so that no change can come between them.
        let mut held = (
            write(&self.keys),
            write(&self.sessions),
            write(&self.owners),
            write(&self.paying),
        );
        if self.changes.load(Ordering::SeqCst) == before {
            (*held.0, *held.1, *held.2, *held.3) = (keys, sessions, owners, paying);
        }
        Ok(())
    }

    /// Nobody knows whether a secret that wasn't looked up exists. So the answer can't be that it doesn't: a program with
    /// a new key would give up, and somebody who has just signed in would be sent away.
    fn check_guesses(&self) -> ApiResult<()> {
        self.misses.take().map_err(|_| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "TRY_AGAIN",
                "Too many unknown keys and sessions arrive at the moment, so yours couldn't be checked. Please try \
                 again in a moment.",
            )
        })
    }

    fn changed(&self) {
        self.changes.fetch_add(1, Ordering::SeqCst);
    }

    pub async fn key(&self, postgres: &Pool, hash: &[u8]) -> ApiResult<Option<Key>> {
        if let Some(key) = read(&self.keys).get(hash) {
            lock(&self.used).insert(key.id);
            return Ok(Some(key.clone()));
        }
        self.check_guesses()?;
        let before = self.changes.load(Ordering::SeqCst);
        let client = postgres.get().await?;
        let query = format!("{KEYS} WHERE key_hash = $1");
        let Some(row) = client.query_opt(&query, &[&hash]).await? else {
            return Ok(None);
        };
        let key = key_of(&row);
        let mut keys = write(&self.keys);
        if self.changes.load(Ordering::SeqCst) == before {
            keys.insert(hash.to_vec(), key.clone());
        }
        lock(&self.used).insert(key.id);
        Ok(Some(key))
    }

    /// The plan of a person.
    pub fn plan(&self, user: Uuid) -> Plan {
        match read(&self.paying).contains(&user) {
            true => Plan::Pro,
            false => Plan::Free,
        }
    }

    /// The plan of the owner of a database.
    pub fn plan_of_database(&self, database: Uuid) -> Plan {
        read(&self.owners)
            .get(&database)
            .map_or(Plan::Free, |owner| self.plan(*owner))
    }

    /// Returns whether the plan changed.
    pub fn set_plan(&self, user: Uuid, plan: Plan) -> bool {
        self.changed();
        let mut paying = write(&self.paying);
        match plan {
            Plan::Pro => paying.insert(user),
            Plan::Free => paying.remove(&user),
        }
    }

    /// The databases of a person.
    pub fn databases_of(&self, user: Uuid) -> Vec<Uuid> {
        let owners = read(&self.owners);
        owners
            .iter()
            .filter(|(_, owner)| **owner == user)
            .map(|(database, _)| *database)
            .collect()
    }

    pub fn add_key(&self, hash: Vec<u8>, key: Key) {
        self.changed();
        write(&self.keys).insert(hash, key);
    }

    pub fn remove_key(&self, id: Uuid) {
        self.changed();
        write(&self.keys).retain(|_, key| key.id != id);
    }

    pub async fn user(&self, postgres: &Pool, hash: &[u8]) -> ApiResult<Option<User>> {
        if let Some(session) = read(&self.sessions).get(hash) {
            return Ok((session.expires_at > time::now()).then(|| session.user.clone()));
        }
        self.check_guesses()?;
        let before = self.changes.load(Ordering::SeqCst);
        let client = postgres.get().await?;
        let query = format!("{SESSIONS} AND token_hash = $1");
        let Some(row) = client.query_opt(&query, &[&hash]).await? else {
            return Ok(None);
        };
        let session = session_of(&row);
        let mut sessions = write(&self.sessions);
        if self.changes.load(Ordering::SeqCst) == before {
            sessions.insert(hash.to_vec(), session.clone());
        }
        Ok(Some(session.user))
    }

    /// Whether somebody is still signed in with a session that was looked up before.
    pub fn has_session(&self, hash: &[u8]) -> bool {
        let sessions = read(&self.sessions);
        sessions
            .get(hash)
            .is_some_and(|session| session.expires_at > time::now())
    }

    pub fn add_session(&self, hash: Vec<u8>, user: User, expires_at: i64) {
        self.changed();
        write(&self.sessions).insert(hash, Session { user, expires_at });
    }

    pub fn remove_session(&self, hash: &[u8]) {
        self.changed();
        write(&self.sessions).remove(hash);
    }

    /// Whether this person owns this database. Somebody who isn't signed in never gets here.
    pub async fn owns(&self, postgres: &Pool, user: Uuid, database: Uuid) -> ApiResult<bool> {
        if let Some(owner) = read(&self.owners).get(&database) {
            return Ok(*owner == user);
        }
        let before = self.changes.load(Ordering::SeqCst);
        let client = postgres.get().await?;
        let query = "SELECT user_id FROM databases WHERE id = $1";
        let Some(row) = client.query_opt(query, &[&database]).await? else {
            return Ok(false);
        };
        let owner: Uuid = row.get(0);
        let mut owners = write(&self.owners);
        if self.changes.load(Ordering::SeqCst) == before {
            owners.insert(database, owner);
        }
        Ok(owner == user)
    }

    pub fn add_database(&self, database: Uuid, owner: Uuid) {
        self.changed();
        write(&self.owners).insert(database, owner);
    }

    /// Its keys go with it, as they do in Postgres.
    pub fn remove_database(&self, database: Uuid) {
        self.changed();
        write(&self.keys).retain(|_, key| key.database != database);
        write(&self.owners).remove(&database);
    }

    /// Everything of a person that was deleted: sessions, databases, their keys, and the plan.
    pub fn remove_user(&self, user: Uuid, databases: &[Uuid]) {
        self.changed();
        write(&self.sessions).retain(|_, session| session.user.id != user);
        write(&self.keys).retain(|_, key| !databases.contains(&key.database));
        write(&self.owners)
            .retain(|database, owner| *owner != user && !databases.contains(database));
        write(&self.paying).remove(&user);
    }

    /// Every database there is.
    pub fn databases(&self) -> Vec<Uuid> {
        read(&self.owners).keys().copied().collect()
    }

    /// Stores when keys were last used. They are put back if that fails, to try again next time.
    async fn store_use(&self, postgres: &Pool) -> anyhow::Result<()> {
        let used: Vec<Uuid> = lock(&self.used).drain().collect();
        if used.is_empty() {
            return Ok(());
        }
        let stored = async {
            let client = postgres.get().await?;
            let query = "UPDATE api_keys SET last_used_at = now() WHERE id = ANY($1)";
            client.execute(query, &[&used]).await?;
            anyhow::Ok(())
        };
        if let Err(error) = stored.await {
            lock(&self.used).extend(used);
            return Err(error);
        }
        Ok(())
    }

    /// For the end: what is only in memory.
    pub async fn store(&self, postgres: &Pool) -> anyhow::Result<()> {
        self.store_use(postgres).await
    }
}

/// Keeps the memory and Postgres in step, again and again.
pub async fn keep(app: Arc<App>) {
    let mut interval = tokio::time::interval(REFRESH);
    interval.tick().await;
    loop {
        interval.tick().await;
        let result = app.cache.store_use(&app.postgres).await;
        if let Err(error) = result.and(app.cache.refresh(&app.postgres).await) {
            tracing::warn!(
                error = format!("{error:#}"),
                "keys and sign-ins weren't read again"
            );
        }
    }
}

const KEYS: &str = "SELECT key_hash, id, database_id, can_read, can_write FROM api_keys";
/// Everybody with a subscription that gives access, once, however many they have. While a renewal is retried, people
/// keep what they paid for.
pub const PAYING: &str =
    "SELECT user_id FROM main_subscriptions WHERE status IN ('trialing', 'active', 'past_due')";
const SESSIONS: &str = "SELECT token_hash, (extract(epoch FROM expires_at) * 1000)::bigint,
        users.id, login, name, avatar_url
    FROM sessions JOIN users ON users.id = user_id WHERE expires_at > now()";

fn key_of(row: &Row) -> Key {
    Key {
        id: row.get(1),
        database: row.get(2),
        can_read: row.get(3),
        can_write: row.get(4),
    }
}

fn session_of(row: &Row) -> Session {
    Session {
        expires_at: row.get(1),
        user: User {
            id: row.get(2),
            login: row.get(3),
            name: row.get(4),
            avatar_url: row.get(5),
        },
    }
}

/// A panic elsewhere can't leave these half changed, as each change is a single step.
fn read<T>(lock: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|error| error.into_inner())
}

fn write<T>(lock: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(|error| error.into_inner())
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}
