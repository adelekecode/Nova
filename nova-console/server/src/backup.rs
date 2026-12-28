//! Nightly backups of every database to Cloudflare R2, or any storage that speaks S3.
//!
//! Each database stops for the seconds it takes to copy its folder, so that the copy is whole. The copy is packed,
//! compressed, and encrypted here, so the storage only ever holds what nobody can read without the key. This server
//! never deletes a backup: rules of the bucket keep each one for a week, and delete it afterwards.
//!
//! Those rules only know how old a backup is, and not whether it is any good. So the backups of a database that is
//! damaged or doesn't start say so in their names, and until it is whole again, the last one from before that is stored
//! again and again before it gets too old.

use std::{
    fs::{self, File, TryLockError},
    io::{self, BufReader, BufWriter, Read, Write},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use base64::{Engine, prelude::BASE64_STANDARD};
use chacha20poly1305::{
    KeyInit, XChaCha20Poly1305,
    aead::{
        Payload,
        stream::{DecryptorBE32, EncryptorBE32},
    },
};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use futures_util::StreamExt;
use hmac::{Hmac, Mac};
use reqwest::{Method, header::CONTENT_LENGTH};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use tracing::{info, warn};
use url::Url;
use uuid::Uuid;

use crate::{
    App, damage, db,
    instances::{SYSTEM, State, size_of},
    space,
    time::{self, DAY, HOUR},
    together::together,
};

/// The beginning of every backup, so that a wrong file is recognized. After it come the mark of the key, the nonce, and
/// the encrypted parts. Each part can only be read as what it is: a part of this backup of this database.
const MAGIC: &[u8; 8] = b"NOVABAK2";
/// The format from before has no mark of the key, and doesn't say whose backup it is. Once new ones aren't written in it
/// anymore, the bucket deletes the last after 8 days, and a later version doesn't need to read them.
const MAGIC_BEFORE: &[u8; 8] = b"NOVABAK1";
/// Tells one key from another, and nothing about either.
const KEY_MARK: usize = 8;
/// Whether new backups are bound to what they are. Every server that can read them can write them, but the one before
/// it can't read them. So this version only reads them, and the next one writes them: then a server can go back by one
/// version and still restore everything.
const WRITES_BOUND: bool = false;
/// Bytes that are encrypted together. Each part can be checked on its own, so a backup of any size needs little memory.
const PART: usize = 64 * 1024;
/// What encryption adds to each part.
const TAG: usize = 16;
/// The nonce of XChaCha20, without the bytes that count the parts.
const NONCE: usize = 19;
/// A transfer can take as long as it needs, as long as something moves in this time.
const STALLED_AFTER: Duration = Duration::from_secs(60);
/// Only so that nothing goes on forever.
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(86_400);
/// The storage copies within itself.
const COPY_TIMEOUT: Duration = Duration::from_secs(600);
/// Backups on their way at the same time. Each needs a buffer of a few KB, and its packed file on the disk. They are
/// packed one after the other, as that takes the processor from the databases.
const SENT_AT_ONCE: usize = 4;
/// How often a night tries what failed, and how long it waits before each. Most troubles of a storage are over by then.
const ATTEMPTS: u32 = 4;
const TRIED_AGAIN_AFTER: Duration = Duration::from_secs(15 * 60);
/// After a start, the databases start first, and those that are lost get their backups.
const SETTLES: Duration = Duration::from_secs(5 * 60);
const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);
/// How often the storage is asked whether it has a new backup, if it doesn't answer.
const CONFIRM_TRIES: u32 = 3;
const CONFIRM_PAUSE: Duration = Duration::from_secs(2);
/// How old the last good backup gets before it is stored again, in days. The bucket keeps each for 8, so the storage can
/// be away for a few nights.
const STORED_AGAIN_AFTER: i64 = 3;
/// Why nobody can say which backup of a database is kept, although there was one.
const NONE_LEFT: &str = "the storage has no good backup of it, although there was one";
/// The newest `greatest` of times leaves out one that isn't known.
const KNOWN: &str =
    "UPDATE databases SET backup_at = greatest(backup_at, to_timestamp($2::bigint / 1000.0))
                     WHERE id = $1";
/// How long a database can take to start after its folder was copied, until its backup counts as one that doesn't.
const STARTS_WITHIN: Duration = Duration::from_secs(30);

pub struct Backups {
    /// Such as `https://<account>.r2.cloudflarestorage.com`.
    url: Url,
    bucket: String,
    access_key_id: String,
    secret_access_key: String,
    pub key: [u8; 32],
    /// Of the day, in UTC.
    pub hour: i64,
}

impl Backups {
    /// `None` without `BACKUP_URL`. Then nothing is backed up.
    pub fn load(setting: impl Fn(&str) -> Option<String>) -> anyhow::Result<Option<Self>> {
        let Some(url) = setting("BACKUP_URL") else {
            return Ok(None);
        };
        let needed = |name: &str| {
            setting(name).with_context(|| format!("BACKUP_URL is set, so {name} has to be"))
        };
        let bucket = needed("BACKUP_BUCKET")?;
        if !bucket
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        {
            bail!("BACKUP_BUCKET can only have small letters, digits, and dashes");
        }
        let key = BASE64_STANDARD
            .decode(needed("BACKUP_KEY")?.trim())
            .ok()
            .and_then(|key| <[u8; 32]>::try_from(key).ok())
            .context(
                "BACKUP_KEY has to be 32 bytes in base64, as `openssl rand -base64 32` makes them",
            )?;
        let hour = match setting("BACKUP_HOUR") {
            Some(hour) => hour
                .trim()
                .parse()
                .ok()
                .filter(|hour| (0..24).contains(hour)),
            None => Some(3),
        };
        Ok(Some(Self {
            url: url.trim().parse().context("BACKUP_URL is not an address")?,
            bucket,
            access_key_id: needed("BACKUP_ACCESS_KEY_ID")?.trim().to_owned(),
            secret_access_key: needed("BACKUP_SECRET_ACCESS_KEY")?.trim().to_owned(),
            key,
            hour: hour.context("BACKUP_HOUR is a whole number from 0 to 23")?,
        }))
    }

    pub fn name(database: Uuid, stamp: &str) -> String {
        format!("{}{stamp}.nbk", Self::folder(database))
    }

    fn folder(database: Uuid) -> String {
        format!("backups/{database}/")
    }
}

/// Backs up every database each night, a few at a time. What a night left out is made up for: later in the same night if
/// something failed, and after the next start if the console wasn't there.
pub async fn keep(app: Arc<App>) {
    let Some(backups) = &app.config.backups else {
        return;
    };
    if let Err(error) = expect_nights(&app).await {
        warn!(
            error = format!("{error:#}"),
            "it wasn't noted since when there should be backups"
        );
    }
    tokio::time::sleep(part_of_day(SETTLES)).await;
    let mut is_first = true;
    loop {
        let now = time::now();
        let next = now + until(backups.hour, now, day());
        keep_night(&app, backups, next - day(), next, is_first).await;
        is_first = false;
        let wait = u64::try_from(next - time::now()).unwrap_or(0);
        tokio::time::sleep(Duration::from_millis(wait)).await;
    }
}

/// Backs up every database that has no backup since `since`, and tries those that fail again before `next`.
async fn keep_night(app: &App, backups: &Backups, since: i64, next: i64, is_first: bool) {
    let mut done = 0;
    for attempt in 1..=ATTEMPTS {
        let due = match due(app, since).await {
            Ok(due) => due,
            Err(error) => {
                warn!(
                    error = format!("{error:#}"),
                    "Postgres doesn't say which databases need a backup, so all of them get one"
                );
                let all = app.cache.databases().into_iter();
                all.filter(|id| *id != SYSTEM).collect()
            }
        };
        // Right after a start, that only means that the night before was complete.
        if due.is_empty() && (is_first || attempt > 1) {
            return;
        }
        let (stored, failed) = back_up_all(app, backups, due).await;
        done += stored;
        info!(done, failed, "the backups of tonight are finished");
        if let Err(error) = note_night(app, done, failed).await {
            warn!(
                error = format!("{error:#}"),
                "the end of the night wasn't noted"
            );
        }
        let pause = part_of_day(TRIED_AGAIN_AFTER);
        let resumes = time::now() + i64::try_from(pause.as_millis()).unwrap_or(i64::MAX / 2);
        if failed == 0 || attempt == ATTEMPTS || resumes >= next {
            return;
        }
        tokio::time::sleep(pause).await;
    }
}

/// The databases that were there at that time and have no backup since then.
async fn due(app: &App, since: i64) -> anyhow::Result<Vec<Uuid>> {
    let client = app.postgres.get().await?;
    // An older server only notes the good ones, in case one ran here for a while.
    let query = "SELECT id FROM databases
                 WHERE created_at < to_timestamp($1::bigint / 1000.0)
                     AND (greatest(backup_at, good_backup_at) < to_timestamp($1::bigint / 1000.0)) IS NOT FALSE
                 ORDER BY greatest(backup_at, good_backup_at) NULLS FIRST";
    let rows = client.query(query, &[&since]).await?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}

/// Returns how many were stored, and how many weren't.
async fn back_up_all(app: &App, backups: &Backups, due: Vec<Uuid>) -> (i32, i32) {
    // No database has to stop for a storage that takes nothing. This one has no backups, so the answer is short.
    let storage = list(&app.http, backups, SYSTEM).await;
    let problem = storage.err().map(|trouble| trouble.to_string());
    let packing = Semaphore::new(1);
    let all = due.into_iter().map(|database| {
        let (problem, packing) = (problem.as_deref(), &packing);
        async move { back_up_and_note(app, backups, database, problem, packing).await }
    });
    let results = together(SENT_AT_ONCE, all.collect()).await;
    let count = |wanted: bool| {
        let found = results.iter().filter(|stored| **stored == Some(wanted));
        i32::try_from(found.count()).unwrap_or(i32::MAX)
    };
    (count(true), count(false))
}

/// Backs up one database, and looks after its last good backup. Returns whether that worked, or `None` if it has no
/// files. With a `problem` of the storage, it is only noted.
async fn back_up_and_note(
    app: &App,
    backups: &Backups,
    database: Uuid,
    problem: Option<&str>,
    packing: &Semaphore,
) -> Option<bool> {
    let result = match problem {
        Some(problem) => Err(anyhow::anyhow!("{problem}")),
        None => back_up(app, backups, database, packing).await,
    };
    let (mut made, mut stored_one) = (None, None);
    match result {
        Ok(Some(stored)) => {
            stored_one = Some(true);
            info!(%database, name = stored.name, bytes = stored.bytes, "backed up");
            let (damaged, whole): (&[Uuid], &[Uuid]) = match stored.kind {
                Kind::Damaged => (&[database], &[]),
                Kind::Whole => (&[], &[database]),
                Kind::Broken | Kind::Unchecked => (&[], &[]),
            };
            if let Err(error) = note_known(app, database, stored.at).await {
                warn!(%database, error = format!("{error:#}"), "it wasn't noted that a database has a backup");
            }
            if let Err(error) = damage::note(app, damaged, whole).await {
                warn!(%database, error = format!("{error:#}"), "it wasn't noted whether a database is damaged");
            }
            made = Some(stored);
        }
        Ok(None) => {}
        Err(error) => {
            stored_one = Some(false);
            let error = format!("{error:#}");
            warn!(%database, error, "a database wasn't backed up");
            let what = "It wasn't backed up";
            app.instances.reports.add(database, what, &error);
        }
    }
    let good = match (made, problem) {
        (Some(made), _) if made.kind == Kind::Whole => Ok(Some(made.at)),
        (_, Some(problem)) => Err(anyhow::anyhow!("{problem}")),
        // Also if there is none from tonight at all: the older ones get older all the same.
        _ => {
            let is_lost = app.instances.is_lost(database);
            keep_last_good(&app.http, backups, database, is_lost).await
        }
    };
    let good = good.map_err(|error| {
        let error = format!("{error:#}");
        warn!(%database, error, "the last good backup can't be looked after, and is tried again later");
        let what = "Its last good backup couldn't be looked after";
        app.instances.reports.add(database, what, &error);
        error
    });
    if let Err(error) = note_good(app, database, good).await {
        warn!(%database, error = format!("{error:#}"), "the time of the last good backup wasn't noted");
    }
    stored_one
}

/// Milliseconds until `hour` o'clock in UTC, always ahead.
fn until(hour: i64, now: i64, day: i64) -> i64 {
    let today = now.div_euclid(day) * day + hour * day / 24;
    if today > now {
        today - now
    } else {
        today + day - now
    }
}

/// How long a day is.
fn day() -> i64 {
    // For tests, which can't wait for many nights. A program that is built for use doesn't have it.
    #[cfg(debug_assertions)]
    if let Some(day) = std::env::var("TEST_DAY_MS")
        .ok()
        .and_then(|day| day.parse().ok())
    {
        return day;
    }
    DAY
}

/// The same part of a day, however long a day is.
fn part_of_day(time: Duration) -> Duration {
    let ms = i64::try_from(time.as_millis()).unwrap_or(DAY);
    Duration::from_millis((ms * day() / DAY).unsigned_abs())
}

/// Stores the last good backup of a database again if the bucket would delete it soon. Returns when it was made, or
/// `None` if there isn't any. One that is lost and waits needs whichever backup there is, so without a good one, the best
/// of the others stays.
async fn keep_last_good(
    http: &reqwest::Client,
    backups: &Backups,
    database: Uuid,
    is_lost: bool,
) -> anyhow::Result<Option<i64>> {
    let all = list(http, backups, database).await;
    let all = all.map_err(|trouble| anyhow::anyhow!("{trouble}"))?;
    let Some(kept) = to_keep(&all, is_lost) else {
        return Ok(None);
    };
    let now = time::now();
    if now - kept.stored_at >= STORED_AGAIN_AFTER * day() {
        let again = kept.again(now);
        copy(http, backups, database, &kept.name, &again).await?;
        info!(%database, name = again, "the backup that is kept is stored again, so that it isn't deleted");
    }
    Ok(Some(kept.at).filter(|_| kept.kind == Kind::Whole))
}

/// Which backup must not go, of a list in the order of `list`.
fn to_keep(all: &[Stored], is_lost: bool) -> Option<&Stored> {
    last_good(all).or_else(|| {
        // Stored more than once, it is there more than once. The first is the one that was stored last.
        all.first().filter(|_| is_lost)
    })
}

/// The newest backup of a whole database. If it was stored more than once, the one that stays the longest.
fn last_good(all: &[Stored]) -> Option<&Stored> {
    all.iter()
        .filter(|stored| stored.kind == Kind::Whole)
        .max_by_key(|stored| (stored.at, stored.stored_at))
}

/// Remembers when the last good backup was made, or why nobody knows whether it is still there.
async fn note_good(
    app: &App,
    database: Uuid,
    good: Result<Option<i64>, String>,
) -> anyhow::Result<()> {
    let client = app.postgres.get().await?;
    match good {
        Ok(Some(good)) => {
            let query = "UPDATE databases SET good_backup_at = to_timestamp($2::bigint / 1000.0),
                                kept_problem = NULL, kept_problem_since = NULL
                         WHERE id = $1";
            client.execute(query, &[&database, &good]).await?;
        }
        // If there was one, that isn't forgotten: it can be the wrong storage that says so.
        Ok(None) => {
            let query = "UPDATE databases SET
                                kept_problem = CASE WHEN good_backup_at IS NOT NULL THEN $2 END,
                                kept_problem_since = CASE WHEN good_backup_at IS NOT NULL
                                    THEN coalesce(kept_problem_since, now()) END
                         WHERE id = $1";
            client.execute(query, &[&database, &NONE_LEFT]).await?;
        }
        Err(problem) => {
            let query = "UPDATE databases SET kept_problem = $2,
                                kept_problem_since = coalesce(kept_problem_since, now())
                         WHERE id = $1";
            client.execute(query, &[&database, &problem]).await?;
        }
    }
    Ok(())
}

/// Remembers that a database has a backup, however good that is.
pub async fn note_known(app: &App, database: Uuid, at: i64) -> anyhow::Result<()> {
    let client = app.postgres.get().await?;
    client.execute(KNOWN, &[&database, &at]).await?;
    Ok(())
}

/// Remembers from when on there should be backups, unless that is known already.
async fn expect_nights(app: &App) -> anyhow::Result<()> {
    let client = app.postgres.get().await?;
    let query = "INSERT INTO backup_night DEFAULT VALUES ON CONFLICT DO NOTHING";
    client.execute(query, &[]).await?;
    Ok(())
}

async fn note_night(app: &App, done: i32, failed: i32) -> anyhow::Result<()> {
    let client = app.postgres.get().await?;
    let query = "INSERT INTO backup_night (ended_at, done, failed) VALUES (now(), $1, $2)
                 ON CONFLICT (is_only) DO UPDATE SET ended_at = now(), done = $1, failed = $2";
    client.execute(query, &[&done, &failed]).await?;
    Ok(())
}

/// Tells what a folder that was just copied is worth. Whatever is wrong with its files shows when Nova opens them,
/// which it does right after they are copied, and not before.
async fn judge(app: &App, database: Uuid, was_running: bool) -> Kind {
    let until = Instant::now() + STARTS_WITHIN;
    loop {
        if let Some(instance) = app.instances.get(database)
            && let Ok(status) = instance.client.info().await
        {
            return match damage::is_in(&status) {
                Some(true) => Kind::Damaged,
                Some(false) => Kind::Whole,
                None => Kind::Unchecked,
            };
        }
        match app.instances.state(database) {
            State::Stopped => return Kind::Unchecked,
            // One that ran a moment ago can have failed for another reason, and is tried again.
            State::Failed { .. } if !was_running || Instant::now() > until => return Kind::Broken,
            _ if Instant::now() > until => return Kind::Unchecked,
            _ => tokio::time::sleep(Duration::from_millis(200)).await,
        }
    }
}

/// Returns the backup, or `None` for a database without files yet.
async fn back_up(
    app: &App,
    backups: &Backups,
    database: Uuid,
    packing: &Semaphore,
) -> anyhow::Result<Option<Stored>> {
    let place = packing.acquire().await?;
    let root = app.instances.root().to_owned();
    let staging = root.join(".backups");
    let copy = staging.join(database.to_string());
    let packed = staging.join(format!("{database}.nbk"));
    // Before the database stops for it. What can't be compressed needs its whole size twice, next to the database.
    let room = blocking(move || {
        let needed = size_of(&root.join(database.to_string())).saturating_mul(2);
        room_for(&root, needed)
    })
    .await?;
    let result = async {
        let was_running = app.instances.get(database).is_some();
        let target = copy.clone();
        let copied = app
            .instances
            .while_still(database, async |folder| {
                let folder = folder.to_owned();
                blocking(move || {
                    remove(&target)?;
                    if !folder.is_dir() {
                        return Ok(None);
                    }
                    // Nothing is written from now on, so the backup has everything from before.
                    let at = in_seconds(time::now());
                    copy_folder(&folder, &target)?;
                    Ok(Some(at))
                })
                .await
            })
            .await?;
        let Some(at) = copied else {
            return Ok(None);
        };
        let about = About {
            database,
            at,
            kind: judge(app, database, was_running).await,
        };
        let (from, to, key) = (copy.clone(), packed.clone(), backups.key);
        // The copy goes as soon as it is packed, as sending can take long.
        blocking(move || {
            pack(&from, &to, &key, &about, writes_bound())?;
            remove(&from)
        })
        .await?;
        // What is packed is on the disk now, so the free space is without it.
        drop((room, place));
        let sent = send(&app.http, backups, &about, &packed).await;
        Ok(Some(sent?))
    }
    .await;
    // Whatever happened, the copies don't stay.
    let (copy, packed) = (copy.clone(), packed.clone());
    let _ = blocking(move || {
        remove(&copy)?;
        remove(&packed)
    })
    .await;
    result
}

/// Takes room on the disk for a backup. A disk that it fills would stop every database there.
fn room_for(folder: &Path, needed: u64) -> anyhow::Result<space::Taken> {
    let taken = space::take(folder, needed)?;
    taken.context("there isn't enough free space to make its backup")
}

/// Sends what was packed, and only counts it as a backup once the storage lists it with its size.
async fn send(
    http: &reqwest::Client,
    backups: &Backups,
    about: &About,
    packed: &Path,
) -> anyhow::Result<Stored> {
    let About { database, at, kind } = *about;
    let name = about.name();
    let bytes = upload(http, backups, &Backups::name(database, &name), packed).await?;
    confirm(http, backups, database, &name, bytes).await?;
    Ok(Stored {
        name,
        at,
        stored_at: at,
        kind,
        bytes,
    })
}

/// Asks the storage for the size of a backup that it took. Anything can answer that all went well, such as a proxy.
async fn confirm(
    http: &reqwest::Client,
    backups: &Backups,
    database: Uuid,
    name: &str,
    bytes: u64,
) -> anyhow::Result<()> {
    let mut tries = 1;
    let all = loop {
        match list(http, backups, database).await {
            Err(Trouble::Unreachable(_) | Trouble::Wrong(_)) if tries < CONFIRM_TRIES => {
                tries += 1;
                tokio::time::sleep(CONFIRM_PAUSE).await;
            }
            all => {
                break all.map_err(|trouble| {
                    anyhow::anyhow!("nobody knows whether the storage has it: {trouble}")
                })?;
            }
        }
    };
    match all.iter().find(|stored| stored.name == name) {
        Some(stored) if stored.bytes == bytes => Ok(()),
        Some(Stored { bytes: found, .. }) => {
            bail!("the storage has {found} bytes of it, and {bytes} were sent")
        }
        None => bail!("the storage accepted it, but doesn't list it"),
    }
}

/// `nova-console backup <database>`: backs up one database now. The console has to be stopped.
pub async fn by_hand(arguments: &[String]) -> anyhow::Result<()> {
    let [database] = arguments else {
        bail!(
            "use: nova-console backup <database>, such as \
             nova-console backup 1d3514ef-09fc-45b2-b5ed-5194dcc86139"
        );
    };
    let database: Uuid = database
        .parse()
        .context("the database is named by its id")?;
    let config = crate::config::Config::load()?;
    let backups = config.backups.as_ref().context("BACKUP_URL is not set")?;
    let folder = config.data_dir.join(database.to_string());
    if !folder.is_dir() {
        bail!("there is no database in {}", folder.display());
    }
    let _held = hold(&folder)?;
    let staging = config.data_dir.join(".backups");
    fs::create_dir_all(&staging)?;
    let packed = staging.join(format!("{database}.nbk"));
    let http = reqwest::Client::builder()
        .user_agent("nova-console")
        .build()?;
    let sent = async {
        let _room = room_for(&staging, size_of(&folder))?;
        let about = About {
            database,
            at: in_seconds(time::now()),
            // Nothing opens the database here, so nobody knows whether it is whole.
            kind: Kind::Unchecked,
        };
        pack(&folder, &packed, &backups.key, &about, writes_bound())?;
        send(&http, backups, &about, &packed).await
    }
    .await;
    remove(&packed)?;
    let Stored {
        name, bytes, at, ..
    } = sent?;
    println!("Backed up {bytes} bytes as {name}");
    let noted = async {
        let postgres =
            db::connect(&config.database_url, config.database_ca_file.as_deref()).await?;
        postgres
            .get()
            .await?
            .execute(KNOWN, &[&database, &at])
            .await?;
        anyhow::Ok(())
    };
    if let Err(error) = noted.await {
        println!("Postgres couldn't be told about it, which changes nothing: {error:#}");
    }
    Ok(())
}

/// Keeps a database from being opened while this program works on its folder by hand. `None` if it has no files yet.
/// Fails if a server has it open, whose writes would get lost, or be in the backup only by half.
pub fn hold(folder: &Path) -> anyhow::Result<Option<File>> {
    // Every Nova server holds a lock on this file for as long as it runs, also if it was started by another container.
    let path = folder.join("data").join("nova.lock");
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("can't open {}", path.display())),
    };
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => bail!(
            "the database is running, so nothing was done. Stop the console first, with `docker compose stop server` \
             where it runs in Docker, and then run this again"
        ),
        Err(TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("can't lock {}", path.display()))
        }
    }
}

pub async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    tokio::task::spawn_blocking(work).await?
}

pub fn remove(path: &Path) -> anyhow::Result<()> {
    let removed = if path.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    match removed {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

fn copy_folder(from: &Path, to: &Path) -> anyhow::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copy_folder(&entry.path(), &target)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Whose backup it is, from when, and what it is worth. It is encrypted into every part, so a backup under the name of
/// another one can't be read.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct About {
    pub database: Uuid,
    pub at: i64,
    pub kind: Kind,
}

impl About {
    /// Without the folder and the ending.
    fn name(&self) -> String {
        format!("{}{}", stamp(self.at), self.kind.mark())
    }

    fn bound(&self) -> Vec<u8> {
        Backups::name(self.database, &self.name()).into_bytes()
    }
}

/// The backup was made with another key, so it can be whole.
#[derive(Debug)]
pub struct OtherKey;

impl std::fmt::Display for OtherKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the backup was made with another BACKUP_KEY")
    }
}

impl std::error::Error for OtherKey {}

/// `WRITES_BOUND`, unless a test wants them bound. A program that is built for use has no such switch.
fn writes_bound() -> bool {
    WRITES_BOUND || (cfg!(debug_assertions) && std::env::var_os("TEST_BOUND_BACKUPS").is_some())
}

fn mark_of(key: &[u8; 32]) -> anyhow::Result<[u8; KEY_MARK]> {
    let mark = hmac(key, "the mark of the key in a backup of Nova Console")?;
    Ok(mark[..KEY_MARK].try_into()?)
}

/// Packs a folder into one encrypted file: the magic bytes, the mark of the key, the nonce, and then the encrypted parts
/// of a `.tar.gz`.
///
/// Without `is_bound`, it has the format from before, with neither the mark nor what the backup is.
fn pack(
    folder: &Path,
    to: &Path,
    key: &[u8; 32],
    about: &About,
    is_bound: bool,
) -> anyhow::Result<()> {
    let mut file = BufWriter::new(File::create(to)?);
    let mut nonce = [0; NONCE];
    getrandom::fill(&mut nonce).map_err(|error| anyhow::anyhow!("no random numbers: {error}"))?;
    if is_bound {
        file.write_all(MAGIC)?;
        file.write_all(&mark_of(key)?)?;
    } else {
        file.write_all(MAGIC_BEFORE)?;
    }
    file.write_all(&nonce)?;
    let encryptor = EncryptorBE32::from_aead(XChaCha20Poly1305::new(key.into()), (&nonce).into());
    let sealing = Sealing {
        encryptor: Some(encryptor),
        bound: if is_bound { about.bound() } else { Vec::new() },
        buffer: Vec::with_capacity(PART),
        out: file,
    };
    let mut archive = tar::Builder::new(GzEncoder::new(sealing, Compression::default()));
    archive.follow_symlinks(false);
    archive.append_dir_all(".", folder)?;
    let sealing = archive.into_inner()?.finish()?;
    let file = sealing.finish()?;
    file.into_inner()
        .map_err(io::IntoInnerError::into_error)?
        .sync_all()?;
    Ok(())
}

/// Unpacks what `pack` made into a folder that doesn't exist yet.
pub fn unpack(from: &Path, folder: &Path, key: &[u8; 32], about: &About) -> anyhow::Result<()> {
    let mut archive = open(from, key, about)?;
    fs::create_dir(folder)?;
    // It refuses names that would leave the folder.
    archive.unpack(folder)?;
    Ok(())
}

/// Reads a whole backup without keeping any of it, and returns how many bytes its files have. It fails if anything in
/// it was changed or is missing, or if it is another backup than `about` says. With another key, the error is `OtherKey`.
pub fn check(from: &Path, key: &[u8; 32], about: &About) -> anyhow::Result<u64> {
    let mut archive = open(from, key, about)?;
    let mut bytes = 0;
    for entry in archive.entries()? {
        bytes += io::copy(&mut entry?, &mut io::sink())?;
    }
    // What follows the last file is part of what was encrypted, too.
    io::copy(&mut archive.into_inner(), &mut io::sink())?;
    Ok(bytes)
}

type Archive = tar::Archive<GzDecoder<Opening<BufReader<File>>>>;

fn open(from: &Path, key: &[u8; 32], about: &About) -> anyhow::Result<Archive> {
    let mut file = BufReader::new(File::open(from)?);
    let mut magic = [0; MAGIC.len()];
    let mut nonce = [0; NONCE];
    file.read_exact(&mut magic)?;
    let bound = if &magic == MAGIC {
        let mut mark = [0; KEY_MARK];
        file.read_exact(&mut mark)?;
        if mark != mark_of(key)? {
            return Err(OtherKey.into());
        }
        about.bound()
    } else if &magic == MAGIC_BEFORE {
        Vec::new()
    } else {
        bail!("{} is not a backup of Nova", from.display());
    };
    file.read_exact(&mut nonce)?;
    let decryptor = DecryptorBE32::from_aead(XChaCha20Poly1305::new(key.into()), (&nonce).into());
    let opening = Opening {
        decryptor: Some(decryptor),
        bound,
        input: file,
        plain: Vec::new(),
        at: 0,
        ahead: None,
    };
    Ok(tar::Archive::new(GzDecoder::new(opening)))
}

/// Encrypts what is written to it, part by part.
struct Sealing<W: Write> {
    encryptor: Option<EncryptorBE32<XChaCha20Poly1305>>,
    /// What each part can only be read with.
    bound: Vec<u8>,
    buffer: Vec<u8>,
    out: W,
}

impl<W: Write> Sealing<W> {
    /// The last part is encrypted differently, so that a backup that was cut short is noticed.
    fn finish(mut self) -> io::Result<W> {
        let encryptor = self.encryptor.take().ok_or_else(broken)?;
        let sealed = encryptor
            .encrypt_last(Payload {
                msg: &self.buffer,
                aad: &self.bound,
            })
            .map_err(|_| broken())?;
        self.out.write_all(&sealed)?;
        self.out.flush()?;
        Ok(self.out)
    }
}

impl<W: Write> Write for Sealing<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut rest = data;
        while !rest.is_empty() {
            // A full part is only encrypted once more follows, as it could be the last.
            if self.buffer.len() == PART {
                let encryptor = self.encryptor.as_mut().ok_or_else(broken)?;
                let sealed = encryptor
                    .encrypt_next(Payload {
                        msg: &self.buffer,
                        aad: &self.bound,
                    })
                    .map_err(|_| broken())?;
                self.out.write_all(&sealed)?;
                self.buffer.clear();
            }
            let taken = (PART - self.buffer.len()).min(rest.len());
            self.buffer.extend_from_slice(&rest[..taken]);
            rest = &rest[taken..];
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// Decrypts what is read from it, and fails for anything that was changed, cut short, or encrypted with another key.
struct Opening<R: Read> {
    decryptor: Option<DecryptorBE32<XChaCha20Poly1305>>,
    bound: Vec<u8>,
    input: R,
    plain: Vec<u8>,
    at: usize,
    /// The next encrypted part. Only once it is read is it known whether the one before was the last.
    ahead: Option<Vec<u8>>,
}

impl<R: Read> Opening<R> {
    fn next_part(&mut self) -> io::Result<Vec<u8>> {
        let mut part = vec![0; PART + TAG];
        let mut filled = 0;
        while filled < part.len() {
            match self.input.read(&mut part[filled..])? {
                0 => break,
                read => filled += read,
            }
        }
        part.truncate(filled);
        Ok(part)
    }

    /// Returns false at the end.
    fn refill(&mut self) -> io::Result<bool> {
        if self.decryptor.is_none() {
            return Ok(false);
        }
        let current = match self.ahead.take() {
            Some(part) => part,
            None => self.next_part()?,
        };
        let next = self.next_part()?;
        let wrong = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "the backup was changed, or is of another database or time, or needs another key",
            )
        };
        let payload = Payload {
            msg: &current,
            aad: &self.bound,
        };
        self.plain = if next.is_empty() {
            let decryptor = self.decryptor.take().ok_or_else(broken)?;
            decryptor.decrypt_last(payload).map_err(|_| wrong())?
        } else {
            let decryptor = self.decryptor.as_mut().ok_or_else(broken)?;
            self.ahead = Some(next);
            decryptor.decrypt_next(payload).map_err(|_| wrong())?
        };
        self.at = 0;
        Ok(true)
    }
}

impl<R: Read> Read for Opening<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.at == self.plain.len() {
            if !self.refill()? {
                return Ok(0);
            }
        }
        let taken = (self.plain.len() - self.at).min(out.len());
        out[..taken].copy_from_slice(&self.plain[self.at..self.at + taken]);
        self.at += taken;
        Ok(taken)
    }
}

fn broken() -> io::Error {
    io::Error::other("encryption failed")
}

/// Sends a file and returns its size.
async fn upload(
    http: &reqwest::Client,
    backups: &Backups,
    name: &str,
    file: &Path,
) -> anyhow::Result<u64> {
    let bytes = tokio::fs::metadata(file).await?.len();
    let sent = Arc::new(AtomicU64::new(0));
    let counted = Arc::clone(&sent);
    let stream = tokio_util::io::ReaderStream::new(tokio::fs::File::open(file).await?);
    let stream = stream.inspect(move |part| {
        let bytes = part.as_ref().map_or(0, |part| part.len());
        counted.fetch_add(bytes as u64, Ordering::Relaxed);
    });
    let (url, headers) = sign(backups, &Method::PUT, Some(name), &[], time::now())?;
    let request = http
        .put(url)
        .headers(headers)
        .header(CONTENT_LENGTH, bytes)
        .body(reqwest::Body::wrap_stream(stream))
        .timeout(TRANSFER_TIMEOUT)
        .send();
    let response = while_it_moves(STALLED_AFTER, request, || sent.load(Ordering::Relaxed)).await;
    let response = response.context("the storage stopped taking it")??;
    if !response.status().is_success() {
        // Not all that it says, as that can name keys.
        bail!("{}", Trouble::from(response).await);
    }
    Ok(bytes)
}

/// Waits for `work`, unless what `moved` counts stays the same for so long. Then it returns `None`.
async fn while_it_moves<T>(
    patience: Duration,
    work: impl Future<Output = T>,
    moved: impl Fn() -> u64,
) -> Option<T> {
    let mut work = std::pin::pin!(work);
    let mut before = None;
    loop {
        if let Ok(result) = tokio::time::timeout(patience, &mut work).await {
            return Some(result);
        }
        let now = moved();
        if before == Some(now) {
            return None;
        }
        before = Some(now);
    }
}

/// Why a backup can't be had.
#[derive(Debug)]
pub enum Trouble {
    /// That passes by itself, such as when the network or the storage is down.
    Unreachable(String),
    /// Somebody has to change a setting: the storage doesn't accept the login, or has no such bucket.
    Refused(String),
    /// The storage answers, but doesn't have this one.
    Missing,
    /// It answers what can't be true.
    Wrong(String),
}

impl Trouble {
    async fn from(response: reqwest::Response) -> Self {
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        // Such as `<Error><Code>NoSuchBucket</Code>`. The rest can name keys.
        let code = between(&text, "<Code>", "</Code>").next().unwrap_or("");
        let text = format!("the storage answered {status} {code}")
            .trim_end()
            .to_owned();
        match status.as_u16() {
            408 | 429 | 500.. => Self::Unreachable(text),
            404 if code != "NoSuchBucket" => Self::Missing,
            _ if code == "RequestTimeTooSkewed" => {
                Self::Refused(format!("{text}: the clock of this machine is wrong"))
            }
            _ => Self::Refused(text),
        }
    }
}

impl std::fmt::Display for Trouble {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreachable(text) | Self::Refused(text) | Self::Wrong(text) => f.write_str(text),
            Self::Missing => f.write_str("the storage doesn't have it"),
        }
    }
}

impl From<reqwest::Error> for Trouble {
    fn from(error: reqwest::Error) -> Self {
        // The address names the bucket and the database, which the log has anyway.
        let mut text = error.to_string();
        let mut source = std::error::Error::source(&error);
        while let Some(error) = source {
            text = format!("{text}: {error}");
            source = error.source();
        }
        Self::Unreachable(text)
    }
}

/// What is known about the database in a backup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// It started and missed nothing. Also those from before there were marks, so that none of them is lost too early.
    Whole,
    /// It started, but points can be missing.
    Damaged,
    /// It didn't start.
    Broken,
    /// It was stopped, so nobody knows.
    Unchecked,
}

impl Kind {
    /// What follows the time in the name of a backup. Servers from before there were marks only see whole ones.
    fn mark(self) -> &'static str {
        match self {
            Self::Whole => "",
            Self::Damaged => ".damaged",
            Self::Broken => ".broken",
            Self::Unchecked => ".unchecked",
        }
    }
}

/// Before the time at which a backup was stored again.
const AGAIN: &str = ".again-";

/// A backup in the storage.
#[derive(Clone, Debug, PartialEq)]
pub struct Stored {
    /// Such as `2026-12-15T03-00-00Z`, or `2026-12-15T03-00-00Z.damaged`.
    pub name: String,
    /// When it was made.
    pub at: i64,
    /// When it was stored last. The bucket deletes it some days after that.
    pub stored_at: i64,
    pub kind: Kind,
    pub bytes: u64,
}

impl Stored {
    /// Reads the name of a backup. Returns `None` for any other name.
    pub fn read(name: &str, bytes: u64) -> Option<Self> {
        let (time, mark) = name.split_at_checked(name.find('.').unwrap_or(name.len()))?;
        let at = read_stamp(time)?;
        let (mark, stored_at) = match mark.split_once(AGAIN) {
            Some((mark, again)) => (mark, read_stamp(again)?),
            None => (mark, at),
        };
        let kinds = [Kind::Whole, Kind::Damaged, Kind::Broken, Kind::Unchecked];
        let kind = kinds.into_iter().find(|kind| kind.mark() == mark)?;
        Some(Self {
            name: name.to_owned(),
            at,
            stored_at,
            kind,
            bytes,
        })
    }

    /// What is encrypted into it. A copy that was stored again is still the same backup.
    pub fn about(&self, database: Uuid) -> About {
        let Self { at, kind, .. } = *self;
        About { database, at, kind }
    }

    /// The name for another copy of it.
    fn again(&self, now: i64) -> String {
        format!(
            "{}{}{AGAIN}{}",
            stamp(self.at),
            self.kind.mark(),
            stamp(now)
        )
    }
}

/// Every backup of a database in the order in which they are worth restoring: the newest first, but those of a database
/// that didn't start after all others.
pub async fn list(
    http: &reqwest::Client,
    backups: &Backups,
    database: Uuid,
) -> Result<Vec<Stored>, Trouble> {
    let folder = Backups::folder(database);
    let mut found: Vec<Stored> = Vec::new();
    let mut after = String::new();
    loop {
        // In the order of their names, as the signature needs them.
        let mut query = vec![("list-type", "2"), ("prefix", folder.as_str())];
        if !after.is_empty() {
            query.push(("start-after", after.as_str()));
        }
        let (url, headers) = sign(backups, &Method::GET, None, &query, time::now())
            .map_err(|error| Trouble::Refused(format!("{error:#}")))?;
        let request = http.get(url).headers(headers);
        let response = request.timeout(ANSWER_TIMEOUT).send().await?;
        if !response.status().is_success() {
            return Err(match Trouble::from(response).await {
                // A list can't be missing, so the address is wrong.
                Trouble::Missing => Trouble::Refused("the storage has no such bucket".to_owned()),
                trouble => trouble,
            });
        }
        let page = response.text().await?;
        if !page.contains("<ListBucketResult") {
            let text = "what answers at BACKUP_URL isn't a storage that speaks S3";
            return Err(Trouble::Refused(text.to_owned()));
        }
        // What is missing at its end must not look as if it didn't exist.
        if !page.contains("</ListBucketResult>") {
            let text = "the list of the storage ends in the middle";
            return Err(Trouble::Wrong(text.to_owned()));
        }
        found.extend(
            between(&page, "<Contents>", "</Contents>").filter_map(|entry| {
                let name = between(entry, "<Key>", "</Key>").next()?;
                let name = name.strip_prefix(&folder)?.strip_suffix(".nbk")?;
                let bytes = between(entry, "<Size>", "</Size>").next()?.parse().ok()?;
                Stored::read(name, bytes)
            }),
        );
        if !page.contains("<IsTruncated>true</IsTruncated>") {
            break;
        }
        let last = between(&page, "<Key>", "</Key>").last().unwrap_or("");
        if last <= after.as_str() {
            let text = "the storage says that its list goes on, but not where";
            return Err(Trouble::Wrong(text.to_owned()));
        }
        after = last.to_owned();
    }
    sort(&mut found);
    Ok(found)
}

fn sort(backups: &mut [Stored]) {
    backups.sort_by_key(|stored| {
        std::cmp::Reverse((stored.kind != Kind::Broken, stored.at, stored.stored_at))
    });
}

/// Stores a backup under another name as well, without sending it again.
async fn copy(
    http: &reqwest::Client,
    backups: &Backups,
    database: Uuid,
    from: &str,
    to: &str,
) -> anyhow::Result<()> {
    let source = format!("/{}/{}", backups.bucket, Backups::name(database, from));
    let to = Backups::name(database, to);
    let (url, headers) = sign_copy(
        backups,
        &Method::PUT,
        Some(&to),
        &[],
        time::now(),
        Some(&source),
    )?;
    let request = http.put(url).headers(headers).header(CONTENT_LENGTH, 0);
    let response = request.timeout(COPY_TIMEOUT).send().await?;
    if !response.status().is_success() {
        bail!("{}", Trouble::from(response).await);
    }
    // A storage can begin with a good answer, and only then notice that it didn't work.
    let answer = response.text().await?;
    if !answer.contains("<CopyObjectResult") {
        let code = between(&answer, "<Code>", "</Code>").next();
        bail!(
            "the storage didn't copy it: {}",
            code.unwrap_or("it doesn't say why")
        );
    }
    Ok(())
}

/// Every text between two marks. The names of backups need no more of XML than that.
fn between<'a>(text: &'a str, start: &'a str, end: &'a str) -> impl Iterator<Item = &'a str> {
    text.split(start)
        .skip(1)
        .filter_map(move |rest| Some(rest.split_once(end)?.0))
}

/// Writes a backup to a file while it arrives, so that its size doesn't matter for the memory. Returns how many bytes
/// came.
pub async fn download(
    http: &reqwest::Client,
    backups: &Backups,
    name: &str,
    file: &Path,
) -> anyhow::Result<Result<u64, Trouble>> {
    use tokio::io::AsyncWriteExt;
    let (url, headers) = sign(backups, &Method::GET, Some(name), &[], time::now())?;
    let request = http.get(url).headers(headers).timeout(TRANSFER_TIMEOUT);
    let stalled = || Trouble::Unreachable("the storage stopped sending it".to_owned());
    let mut response = match tokio::time::timeout(STALLED_AFTER, request.send()).await {
        Ok(Ok(response)) if response.status().is_success() => response,
        Ok(Ok(response)) => return Ok(Err(Trouble::from(response).await)),
        Ok(Err(error)) => return Ok(Err(error.into())),
        Err(_) => return Ok(Err(stalled())),
    };
    let mut out = tokio::fs::File::create(file).await?;
    let mut bytes = 0;
    loop {
        match tokio::time::timeout(STALLED_AFTER, response.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                out.write_all(&chunk).await?;
                bytes += chunk.len() as u64;
            }
            Ok(Ok(None)) => break,
            Ok(Err(error)) => return Ok(Err(error.into())),
            Err(_) => return Ok(Err(stalled())),
        }
    }
    out.sync_all().await?;
    Ok(Ok(bytes))
}

/// Signs a request as S3 expects it, with AWS's signature version 4. R2's region is always `auto`. The content is
/// not part of the signature, so that it can be sent while it is read.
fn sign(
    backups: &Backups,
    method: &Method,
    name: Option<&str>,
    query: &[(&str, &str)],
    now: i64,
) -> anyhow::Result<(Url, reqwest::header::HeaderMap)> {
    sign_copy(backups, method, name, query, now, None)
}

/// The same for a request that copies `source`, which the signature has to name.
fn sign_copy(
    backups: &Backups,
    method: &Method,
    name: Option<&str>,
    query: &[(&str, &str)],
    now: i64,
    source: Option<&str>,
) -> anyhow::Result<(Url, reqwest::header::HeaderMap)> {
    let host = match (backups.url.host_str(), backups.url.port()) {
        (Some(host), Some(port)) => format!("{host}:{port}"),
        (Some(host), None) => host.to_owned(),
        (None, _) => bail!("BACKUP_URL has no host"),
    };
    let path = match name {
        Some(name) => format!("/{}/{name}", backups.bucket),
        None => format!("/{}", backups.bucket),
    };
    let query: Vec<_> = query
        .iter()
        .map(|(name, value)| format!("{name}={}", escaped(value)))
        .collect();
    let query = query.join("&");
    let mut url = backups.url.join(&path)?;
    url.set_query(Some(query.as_str()).filter(|query| !query.is_empty()));
    let (date, day) = (amz_date(now), &amz_date(now)[..8]);
    let (copied, signed) = match source {
        Some(source) => (
            format!("x-amz-copy-source:{source}\n"),
            "host;x-amz-content-sha256;x-amz-copy-source;x-amz-date",
        ),
        None => (String::new(), "host;x-amz-content-sha256;x-amz-date"),
    };
    let canonical = format!(
        "{method}\n{path}\n{query}\nhost:{host}\nx-amz-content-sha256:UNSIGNED-PAYLOAD\n{copied}x-amz-date:{date}\n\n\
         {signed}\nUNSIGNED-PAYLOAD"
    );
    let scope = format!("{day}/auto/s3/aws4_request");
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{date}\n{scope}\n{}",
        hex(&Sha256::digest(canonical))
    );
    let mut key = format!("AWS4{}", backups.secret_access_key).into_bytes();
    for part in [day, "auto", "s3", "aws4_request"] {
        key = hmac(&key, part)?;
    }
    let signature = hex(&hmac(&key, &to_sign)?);
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, \
         Signature={signature}",
        backups.access_key_id
    );
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("x-amz-date", date.parse()?);
    headers.insert("x-amz-content-sha256", "UNSIGNED-PAYLOAD".parse()?);
    if let Some(source) = source {
        headers.insert("x-amz-copy-source", source.parse()?);
    }
    headers.insert(reqwest::header::AUTHORIZATION, authorization.parse()?);
    Ok((url, headers))
}

/// As the signature needs a value in an address: everything but the plainest letters as `%` and two digits.
fn escaped(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

fn hmac(key: &[u8], text: &str) -> anyhow::Result<Vec<u8>> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key)?;
    mac.update(text.as_bytes());
    Ok(mac.finalize().into_bytes().to_vec())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Year, month, day, hour, minute, and second in UTC.
fn utc(ms: i64) -> [i64; 6] {
    // Howard Hinnant's `civil_from_days`.
    let (days, seconds) = (ms.div_euclid(DAY), ms.rem_euclid(DAY) / 1000);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let of_era = z - era * 146_097;
    let year_of_era = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * of_year + 2) / 153;
    let day = of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    [
        year,
        month,
        day,
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60,
    ]
}

/// Such as `20261215T030000Z`.
fn amz_date(ms: i64) -> String {
    let [year, month, day, hour, minute, second] = utc(ms);
    format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z")
}

/// Without milliseconds, as in the name of a backup, so that its time is the same wherever it is noted.
fn in_seconds(ms: i64) -> i64 {
    ms / 1000 * 1000
}

/// Such as `2026-12-15T03-00-00Z`, which sorts by time and needs no escaping in an address.
pub fn stamp(ms: i64) -> String {
    let [year, month, day, hour, minute, second] = utc(ms);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}-{minute:02}-{second:02}Z")
}

/// The time in the name of a backup, or `None` for any other name.
pub fn read_stamp(text: &str) -> Option<i64> {
    if text.len() != 20 {
        return None;
    }
    let parts: Vec<i64> = text
        .strip_suffix('Z')?
        .split(['-', 'T'])
        .map(|part| part.parse().ok())
        .collect::<Option<_>>()?;
    let [year, month, day, hour, minute, second] = parts.try_into().ok()?;
    if !(1..=12).contains(&month) || !(1970..=9999).contains(&year) {
        return None;
    }
    // Howard Hinnant's `days_from_civil`.
    let shifted = if month > 2 { year } else { year - 1 };
    let era = shifted.div_euclid(400);
    let of_era = shifted - era * 400;
    let of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let days = era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468;
    let ms = days * DAY + hour * HOUR + (minute * 60 + second) * 1000;
    // Written again, it is only the same if every part was possible.
    (stamp(ms) == text).then_some(ms)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn folder(name: &str) -> PathBuf {
        let folder =
            std::env::temp_dir().join(format!("nova-backup-test-{name}-{}", Uuid::new_v4()));
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    /// Sends a backup to the real storage and reads it back, with the settings in `nova-console/deploy/.env`:
    /// `cargo test real_storage -- --ignored --nocapture`. It leaves the file under `checks/`, which no lock holds.
    #[tokio::test]
    #[ignore = "needs the BACKUP_ settings and the internet"]
    async fn real_storage() {
        let _ = dotenvy::from_path("../deploy/.env");
        let setting = |name: &str| {
            std::env::var(name)
                .ok()
                .filter(|value| !value.trim().is_empty())
        };
        let backups = Backups::load(setting).unwrap().expect("BACKUP_URL is set");
        let source = folder("real-source");
        let large: Vec<u8> = (0..3 * PART + 17)
            .map(|index| (index * 13 % 251) as u8)
            .collect();
        fs::write(source.join("segment"), &large).unwrap();
        let work = folder("real-work");
        let (packed, fetched, back) = (
            work.join("up.nbk"),
            work.join("down.nbk"),
            work.join("back"),
        );
        let about = About {
            database: Uuid::new_v4(),
            at: time::now(),
            kind: Kind::Whole,
        };
        pack(&source, &packed, &backups.key, &about, true).unwrap();
        let name = format!("checks/server-test-{}.nbk", Uuid::new_v4());
        let http = reqwest::Client::new();
        let bytes = upload(&http, &backups, &name, &packed).await.unwrap();
        let answer = download(&http, &backups, &name, &fetched).await.unwrap();
        answer.unwrap();
        // The list needs another signature. This one is of a database that doesn't exist.
        assert_eq!(list(&http, &backups, Uuid::new_v4()).await.unwrap(), []);
        assert_eq!(fs::read(&fetched).unwrap(), fs::read(&packed).unwrap());
        unpack(&fetched, &back, &backups.key, &about).unwrap();
        assert_eq!(fs::read(back.join("segment")).unwrap(), large);
        println!("stored and read back {bytes} bytes as {name}");
        let _ = fs::remove_dir_all(source);
        let _ = fs::remove_dir_all(work);
    }

    #[test]
    fn times_are_written_in_utc() {
        assert_eq!(stamp(1_797_287_400_000), "2026-12-14T22-30-00Z");
        for ms in [0, 951_782_400_000, 1_709_164_799_000, 1_797_287_400_000] {
            assert_eq!(read_stamp(&stamp(ms)), Some(ms));
        }
        for wrong in [
            "2026-02-30T00-00-00Z",
            "2026-13-01T00-00-00Z",
            "2026-12-14T24-00-00Z",
            "2026-12-14 22-30-00Z",
            "2026-12-14T22-30-00",
            "",
        ] {
            assert_eq!(read_stamp(wrong), None, "{wrong}");
        }
        assert_eq!(amz_date(0), "19700101T000000Z");
        assert_eq!(amz_date(951_782_400_000), "20000229T000000Z");
    }

    #[test]
    fn names_say_what_a_backup_is_worth() {
        let read = |name: &str| Stored::read(name, 1).unwrap();
        let [monday, tuesday, friday] = [14, 15, 18].map(|day| format!("2026-12-{day}T03-00-00Z"));
        // Servers from before there were marks only wrote names like this one.
        assert_eq!(read(&monday).kind, Kind::Whole);
        for kind in [Kind::Whole, Kind::Damaged, Kind::Broken, Kind::Unchecked] {
            let stored = read(&format!("{tuesday}{}", kind.mark()));
            assert_eq!((stored.kind, stored.at), (kind, stored.stored_at));
        }
        let again = read(&read(&monday).again(read_stamp(&friday).unwrap()));
        assert_eq!(again.name, format!("{monday}.again-{friday}"));
        assert_eq!((again.kind, again.at), (Kind::Whole, read(&monday).at));
        assert_eq!(again.stored_at, read(&friday).at);
        // One that isn't good stays what it is.
        let again = read(&read(&format!("{monday}.damaged")).again(again.stored_at));
        assert_eq!(again.name, format!("{monday}.damaged.again-{friday}"));
        assert_eq!(
            (again.kind, again.stored_at),
            (Kind::Damaged, read(&friday).at)
        );
        let again = read(&read(&monday).again(again.stored_at));
        // Stored once more, the name doesn't grow.
        assert_eq!(again.again(again.stored_at).len(), again.name.len());
        for wrong in [
            "",
            ".",
            ".damaged",
            "2026-12-15",
            "2026-12-15T03-00-00Z.",
            "2026-12-15T03-00-00Z.again-x",
        ] {
            assert_eq!(Stored::read(wrong, 1), None, "{wrong}");
        }

        let names = [
            format!("{friday}.broken"),
            monday.clone(),
            again.name.clone(),
            format!("{tuesday}.damaged"),
            format!("{tuesday}.unchecked"),
        ];
        let mut all: Vec<Stored> = names.iter().map(|name| read(name)).collect();
        assert_eq!(last_good(&all).unwrap().name, again.name);
        sort(&mut all);
        let sorted: Vec<&str> = all.iter().map(|stored| stored.name.as_str()).collect();
        // Those of a database that didn't start are the last resort, and what is as old stays as it was listed.
        assert_eq!(
            sorted,
            [&names[3], &names[4], &names[2], &names[1], &names[0]]
        );
        assert_eq!(last_good(&[read(&names[0]), read(&names[3])]), None);
    }

    #[test]
    fn the_next_backup_is_always_ahead() {
        let three = 3 * HOUR;
        assert_eq!(until(3, 0, DAY), three);
        assert_eq!(until(3, three, DAY), DAY);
        assert_eq!(until(3, three + 1, DAY), DAY - 1);
    }

    #[tokio::test]
    async fn only_what_stands_still_is_given_up() {
        let (patience, moved) = (Duration::from_millis(100), AtomicU64::new(0));
        let count = || moved.load(Ordering::Relaxed);
        // It takes much longer than that, but something moves all the time.
        let slow = async {
            for _ in 0..20 {
                tokio::time::sleep(Duration::from_millis(20)).await;
                moved.fetch_add(1, Ordering::Relaxed);
            }
            "done"
        };
        assert_eq!(while_it_moves(patience, slow, count).await, Some("done"));
        let stuck = std::future::pending::<()>();
        assert_eq!(while_it_moves(patience, stuck, count).await, None);
    }

    #[test]
    fn a_folder_comes_back_as_it_was() {
        let source = folder("source");
        fs::create_dir(source.join("segments")).unwrap();
        // Exactly two parts and one more byte, so that the last part is short.
        let large: Vec<u8> = (0..2 * PART + 1)
            .map(|index| (index * 7 % 251) as u8)
            .collect();
        fs::write(source.join("segments/one"), &large).unwrap();
        fs::write(source.join("RULES"), b"").unwrap();
        let work = folder("work");
        let (packed, back) = (work.join("packed.nbk"), work.join("back"));
        let key = [7; 32];
        let about = About {
            database: Uuid::new_v4(),
            at: time::now(),
            kind: Kind::Whole,
        };
        pack(&source, &packed, &key, &about, true).unwrap();
        // The name only has the seconds, and has to be enough.
        let stored = Stored::read(&about.name(), 1).unwrap();
        assert!(check(&packed, &key, &stored.about(about.database)).unwrap() > 0);
        unpack(&packed, &back, &key, &about).unwrap();
        assert_eq!(fs::read(back.join("segments/one")).unwrap(), large);
        assert!(back.join("RULES").exists());

        // Another key opens nothing, and is told apart from everything else.
        let error = check(&packed, &[8; 32], &about).unwrap_err();
        assert!(error.is::<OtherKey>());
        assert!(unpack(&packed, &work.join("wrong-key"), &[8; 32], &about).is_err());
        // It isn't the backup of another database, from another time, or worth more than it is.
        for other in [
            About {
                database: Uuid::new_v4(),
                ..about
            },
            About {
                at: about.at + 1000,
                ..about
            },
            About {
                kind: Kind::Damaged,
                ..about
            },
        ] {
            let error = check(&packed, &key, &other).unwrap_err();
            assert!(!error.is::<OtherKey>(), "{other:?}");
        }
        let mut changed = fs::read(&packed).unwrap();
        let middle = changed.len() / 2;
        changed[middle] ^= 1;
        fs::write(&packed, &changed).unwrap();
        assert!(unpack(&packed, &work.join("changed"), &key, &about).is_err());
        assert!(check(&packed, &key, &about).is_err());
        let _ = fs::remove_dir_all(source);
        let _ = fs::remove_dir_all(work);
    }

    #[test]
    fn a_backup_from_before_can_still_be_read() {
        let (source, work) = (folder("old-source"), folder("old-work"));
        fs::write(source.join("RULES"), b"kept").unwrap();
        let (key, packed) = ([7; 32], work.join("old.nbk"));
        let about = Stored::read("2026-12-15T03-00-00Z", 1)
            .unwrap()
            .about(Uuid::new_v4());
        pack(&source, &packed, &key, &about, false).unwrap();
        assert!(fs::read(&packed).unwrap().starts_with(MAGIC_BEFORE));
        assert_eq!(check(&packed, &key, &about).unwrap(), 4);
        unpack(&packed, &work.join("back"), &key, &about).unwrap();
        assert_eq!(fs::read(work.join("back/RULES")).unwrap(), b"kept");
        // It has no mark of its key, so nobody can tell why it can't be read.
        assert!(
            !check(&packed, &[8; 32], &about)
                .unwrap_err()
                .is::<OtherKey>()
        );
        let _ = fs::remove_dir_all(source);
        let _ = fs::remove_dir_all(work);
    }

    #[test]
    fn parts_of_every_size_are_sealed_and_opened() {
        for size in [0, 1, PART - 1, PART, PART + 1, 3 * PART] {
            let plain: Vec<u8> = (0..size).map(|index| (index % 256) as u8).collect();
            let encryptor = EncryptorBE32::from_aead(
                XChaCha20Poly1305::new(&[1; 32].into()),
                (&[2; NONCE]).into(),
            );
            let mut sealing = Sealing {
                encryptor: Some(encryptor),
                bound: b"its name".to_vec(),
                buffer: Vec::new(),
                out: Vec::new(),
            };
            sealing.write_all(&plain).unwrap();
            let sealed = sealing.finish().unwrap();
            let decryptor = DecryptorBE32::from_aead(
                XChaCha20Poly1305::new(&[1; 32].into()),
                (&[2; NONCE]).into(),
            );
            let mut opening = Opening {
                decryptor: Some(decryptor),
                bound: b"its name".to_vec(),
                input: sealed.as_slice(),
                plain: Vec::new(),
                at: 0,
                ahead: None,
            };
            let mut back = Vec::new();
            opening.read_to_end(&mut back).unwrap();
            assert_eq!(back, plain, "{size} bytes");
        }
    }

    #[test]
    fn a_backup_cut_short_is_noticed() {
        let plain = vec![5; 2 * PART];
        let encryptor = EncryptorBE32::from_aead(
            XChaCha20Poly1305::new(&[1; 32].into()),
            (&[2; NONCE]).into(),
        );
        let mut sealing = Sealing {
            encryptor: Some(encryptor),
            bound: Vec::new(),
            buffer: Vec::new(),
            out: Vec::new(),
        };
        sealing.write_all(&plain).unwrap();
        let sealed = sealing.finish().unwrap();
        let decryptor = DecryptorBE32::from_aead(
            XChaCha20Poly1305::new(&[1; 32].into()),
            (&[2; NONCE]).into(),
        );
        let mut opening = Opening {
            decryptor: Some(decryptor),
            bound: Vec::new(),
            input: &sealed[..PART + TAG],
            plain: Vec::new(),
            at: 0,
            ahead: None,
        };
        assert!(opening.read_to_end(&mut Vec::new()).is_err());
    }
}
