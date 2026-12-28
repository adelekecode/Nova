//! Brings databases back whose files are missing.
//!
//! Postgres knows every database, also after its folder is gone, as it is when a server without a volume is replaced.
//! Starting such a database would make a new and empty one. So it doesn't start: the newest backup that can be read
//! takes the place of its folder first. One that never had a backup starts empty, and its owner is told so. If there was
//! one, and the storage says that there is none, it waits: only its owner can decide to start without it. It also waits
//! for a backup that the storage lists but doesn't send as listed, for an hour. Then the one before it is taken.
//!
//! Until the last step, a restore only touches the folder `.backups`, which every start empties. The last step gives
//! the finished folder its name, so a server that ends in between finds the database missing again, and starts over.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use futures_util::future::join_all;
use tokio::sync::Semaphore;
use tracing::{error, warn};
use uuid::Uuid;

use crate::{
    App,
    activity::Event,
    backup::{self, Backups, OtherKey, Stored, Trouble, blocking, remove, stamp},
    db,
    instances::{Obstacle, SYSTEM, State},
    space::{self, NoRoom, Taken},
    time::{self, MINUTE},
};

/// A database gets its folder right after its row in Postgres. A younger one may still be on the way.
const YOUNG: i64 = 10 * MINUTE;
/// Every one is written to the disk as it arrives, so more would mostly wait for each other.
const RESTORES_AT_ONCE: usize = 4;
const FIRST_PAUSE: Duration = Duration::from_secs(5);
const LONGEST_PAUSE: Duration = Duration::from_secs(300);
/// The log says why databases wait after this time, and again after a day, or once twice as many do.
const TOLD_EVERY: Duration = Duration::from_secs(3);
const TOLD_AGAIN: Duration = Duration::from_secs(86_400);
/// How often a database that waits is looked at, in case somebody has settled it.
const LOOKS_EVERY: Duration = Duration::from_secs(10);
/// Between attempts that read whole backups each time.
const COSTLY_PAUSE: Duration = Duration::from_secs(3600);
/// How long a backup is asked for that the storage lists, but doesn't have, or sends with another size. Most troubles
/// of a storage are over by then, and an older backup lacks points for good.
const PATIENCE: Duration = Duration::from_secs(3600);

/// What is in the way of a backup.
#[derive(Debug)]
enum Problem {
    Unreachable(String),
    Refused(String),
    /// The storage contradicts itself.
    Wrong(String),
    /// It lists a backup that it doesn't send as listed. After a while, an older one is taken.
    Doubtful(String),
    /// The storage has no backup, but there was one. That can be the wrong storage, so nothing starts empty for it.
    Gone,
    /// There was a backup, but no storage is set.
    NoSettings,
    /// The newest backup that isn't damaged needs another key, which only somebody can put back. An older one would lack
    /// points for good, so it isn't taken for it.
    OtherKey(String),
    /// There are backups, but none can be read. That can be a wrong key as well, so nothing starts empty for it.
    Unreadable(usize),
    NoRoom(NoRoom),
    Other(anyhow::Error),
}

impl Problem {
    /// For the owner of the database, who can't do much about it but wait or give up.
    fn for_people(&self) -> &'static str {
        match self {
            Self::Unreachable(_) => {
                "The storage with its backups can't be reached at the moment. The console keeps trying, and the \
                 database starts as soon as its backup is back."
            }
            Self::Refused(_) => {
                "The storage with its backups refuses the console. That doesn't pass by itself: the people who run \
                 this console have to correct its settings."
            }
            Self::Wrong(_) => {
                "The storage with its backups gives wrong answers at the moment. The console keeps trying, and the \
                 database starts as soon as its backup is back."
            }
            Self::Doubtful(_) => {
                "The storage with its backups gives wrong answers at the moment: it lists a backup, but doesn't send it \
                 as it was stored. The console keeps asking for about an hour, and then takes the one before it, if \
                 there is one. That can lack the newest points."
            }
            Self::Gone => {
                "The storage says that it has no backup of this database, although there was one. The console keeps \
                 looking for it, and the people who run this console have to look at its settings."
            }
            Self::NoSettings => {
                "There was a backup of this database, but this console has no storage for backups at the moment. The \
                 people who run it have to correct its settings."
            }
            Self::OtherKey(_) => {
                "Its newest backup was made with another key than this console has now. That doesn't pass by itself: \
                 the people who run this console have to put that key back. Until then, the database waits, so that no \
                 older backup takes its place."
            }
            Self::Unreadable(_) => {
                "None of its backups can be read. That doesn't pass by itself: the people who run this console have \
                 to look at it."
            }
            Self::NoRoom(_) => {
                "The server doesn't have enough free space for its backup. The people who run this console have to \
                 make room."
            }
            Self::Other(_) => "Restoring its backup didn't work. The console keeps trying.",
        }
    }

    fn pause(&self, usual: Duration) -> Duration {
        match self {
            Self::OtherKey(_) | Self::Unreadable(_) | Self::NoRoom(_) | Self::NoSettings => {
                COSTLY_PAUSE
            }
            _ => usual,
        }
    }
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreachable(text) => write!(f, "the storage can't be reached: {text}"),
            Self::Refused(text) => write!(
                f,
                "the storage refuses the console, so the BACKUP_ settings have to be corrected: {text}"
            ),
            Self::Wrong(text) | Self::Doubtful(text) => f.write_str(text),
            Self::Gone => f.write_str(
                "the storage has no backup of it, although there was one: BACKUP_URL or BACKUP_BUCKET may name another \
                 storage",
            ),
            Self::NoSettings => {
                f.write_str("there was a backup of it, but BACKUP_URL is not set")
            }
            Self::OtherKey(name) => write!(
                f,
                "its newest backup {name} was made with another BACKUP_KEY. Put that key back, or restore an older \
                 backup by hand"
            ),
            Self::Unreadable(count) => write!(
                f,
                "none of its {count} backups can be read: BACKUP_KEY is another one, or they are damaged"
            ),
            Self::NoRoom(problem) => write!(f, "{problem}"),
            Self::Other(error) => write!(f, "{error:#}"),
        }
    }
}

impl From<anyhow::Error> for Problem {
    fn from(error: anyhow::Error) -> Self {
        Self::Other(error)
    }
}

/// Finds the databases without their files, and keeps them from starting. Also logs those that lost their files before
/// anybody looked for that.
pub async fn find_lost(app: &App) -> anyhow::Result<Vec<Uuid>> {
    let root = app.instances.root().to_owned();
    // Whatever an earlier server was busy with when it ended.
    let staging = root.join(".backups");
    if let Err(error) = blocking(move || remove(&staging)).await {
        // Each backup and each restore removes its own rest once more before it begins.
        warn!(
            error = format!("{error:#}"),
            "what earlier backups and restores left can't be removed"
        );
    }
    let client = app.postgres.get().await?;
    let rows = client
        .query(
            "SELECT id, (extract(epoch FROM created_at) * 1000)::bigint,
                    (extract(epoch FROM now() - created_at) * 1000)::bigint,
                    lost_at IS NOT NULL OR restored_from IS NOT NULL
             FROM databases",
            &[],
        )
        .await?;
    drop(client);
    let known: Vec<Uuid> = rows.iter().map(|row| row.get(0)).collect();
    let (unfinished, strangers) = blocking({
        let root = root.clone();
        move || {
            Ok((
                finish_by_hand(&root, &known),
                without_database(&root, &known),
            ))
        }
    })
    .await?;
    // Only told, as it can also be Postgres that lacks something.
    match strangers {
        Ok(strangers) if strangers.is_empty() => {}
        Ok(strangers) => warn!(
            folders = strangers.join(", "),
            "these folders have data of databases that Postgres doesn't know. They are left as they are. If those were \
             deleted, delete the folders too"
        ),
        Err(error) => warn!(
            error = format!("{error:#}"),
            "nobody could look for folders without a database"
        ),
    }
    let mut lost = Vec::new();
    for row in rows {
        let (id, created_at): (Uuid, i64) = (row.get(0), row.get(1));
        let (age, is_known): (i64, bool) = (row.get(2), row.get(3));
        let folder = root.join(id.to_string());
        match fs::metadata(&folder) {
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && (age > YOUNG || unfinished.contains(&id)) =>
            {
                app.instances.set_lost(id);
                lost.push(id);
            }
            Ok(_) if !is_known => {
                // Written once, when the database first started.
                let first_start = fs::metadata(folder.join("password"))
                    .and_then(|about| about.modified())
                    .ok()
                    .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                    .and_then(|at| i64::try_from(at.as_millis()).ok());
                if let Some(first_start) = first_start.filter(|at| *at > created_at + YOUNG) {
                    warn!(
                        database = %id,
                        created = stamp(created_at),
                        files_since = stamp(first_start),
                        "the files of a database are much newer than the database: it was probably emptied by an earlier deploy"
                    );
                }
            }
            _ => {}
        }
    }
    Ok(lost)
}

/// The folders in `root` that are named after databases which aren't among the known ones.
fn without_database(root: &Path, known: &[Uuid]) -> anyhow::Result<Vec<String>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(root)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        // A restore by hand adds something after the id.
        let id = name
            .split('.')
            .next()
            .and_then(|id| Uuid::parse_str(id).ok());
        if id.is_some_and(|id| id != SYSTEM && !known.contains(&id)) {
            found.push(name);
        }
    }
    found.sort();
    Ok(found)
}

/// Where a backup that was chosen by hand is, whole, until the folder from before is out of its way.
fn chosen(root: &Path, id: Uuid) -> PathBuf {
    root.join(format!("{id}.chosen"))
}

/// Ends restores by hand that were interrupted at one of their last steps. Returns the databases for which that failed.
/// Those of them that have no folder wait, and it is tried again.
fn finish_by_hand(root: &Path, known: &[Uuid]) -> Vec<Uuid> {
    let mut unfinished = Vec::new();
    for id in known {
        if let Err(error) = finish_one_by_hand(root, *id) {
            warn!(database = %id, error = format!("{error:#}"), "a restore by hand was interrupted, and can't be finished or undone");
            unfinished.push(*id);
        }
    }
    unfinished
}

fn finish_one_by_hand(root: &Path, id: Uuid) -> anyhow::Result<()> {
    let (from, to) = (chosen(root, id), root.join(id.to_string()));
    if !from.is_dir() {
        return Ok(());
    }
    if !to.exists() {
        fs::rename(&from, &to)?;
        File::open(root)?.sync_all()?;
        warn!(database = %id, "a restore by hand was interrupted at its end, and is finished now");
        return Ok(());
    }
    // The restore holds the database for as long as it works, and then this isn't a rest.
    let _held = backup::hold(&to)?;
    remove(&from)?;
    warn!(database = %id, "a restore by hand was interrupted before it changed the database, which stays as it was. What was ready for it is removed");
    Ok(())
}

/// Restores all of them, some at the same time, and waits for the storage as long as that takes. `is_kept` says
/// whether the restored files will outlive the next deploy.
pub async fn bring_back(app: Arc<App>, lost: Vec<Uuid>, is_kept: bool) {
    if lost.is_empty() {
        return;
    }
    warn!(
        databases = lost.len(),
        "databases are without their files, and are restored now"
    );
    let (places, waits) = (Semaphore::new(RESTORES_AT_ONCE), Waits::default());
    let all = lost
        .into_iter()
        .map(|id| bring_back_one(&app, id, is_kept, &places, &waits));
    tokio::select! {
        _ = join_all(all) => {}
        () = waits.tell() => {}
    }
}

/// Which databases wait for their backup, and why. If many do, it is mostly for the same reason, such as a wrong
/// setting, which the log then says once and not for each of them.
#[derive(Default)]
struct Waits(Mutex<BTreeMap<Uuid, Wait>>);

struct Wait {
    /// The same for everything that is wrong in the same way.
    kind: &'static str,
    reason: String,
}

impl Waits {
    fn all(&self) -> MutexGuard<'_, BTreeMap<Uuid, Wait>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Logs every reason that is new, or that many more databases wait for than when it was last told.
    async fn tell(&self) {
        let mut told: BTreeMap<&'static str, (usize, Instant)> = BTreeMap::new();
        loop {
            // So that those that find the same at the same time are told together.
            tokio::time::sleep(TOLD_EVERY).await;
            for (kind, (databases, example, reason)) in self.reasons() {
                let is_known = told.get(kind).is_some_and(|(before, at)| {
                    databases < before * 2 && at.elapsed() < TOLD_AGAIN
                });
                if !is_known {
                    warn!(databases, %example, reason, "databases wait for their backups, and the console keeps trying");
                    told.insert(kind, (databases, Instant::now()));
                }
            }
        }
    }

    /// For each reason how many wait for it, with one of them and what it says there.
    fn reasons(&self) -> BTreeMap<&'static str, (usize, Uuid, String)> {
        let mut reasons = BTreeMap::new();
        for (id, wait) in self.all().iter() {
            let first = || (0, *id, wait.reason.clone());
            reasons.entry(wait.kind).or_insert_with(first).0 += 1;
        }
        reasons
    }
}

/// Since when each backup, by its name, didn't arrive as the storage lists it.
type Doubts = BTreeMap<String, Instant>;

/// `PATIENCE`, which tests can shorten. A program that is built for use can't.
fn patience() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("TEST_PATIENCE_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
    {
        return Duration::from_millis(ms);
    }
    PATIENCE
}

async fn bring_back_one(app: &App, id: Uuid, is_kept: bool, places: &Semaphore, waits: &Waits) {
    let mut usual = FIRST_PAUSE;
    let mut doubts = Doubts::new();
    loop {
        let result = {
            // Only while it works, so that those that wait don't keep others from their turn.
            let _place = places.acquire().await;
            if !app.instances.is_lost(id) {
                waits.all().remove(&id);
                return;
            }
            restore_or_empty(app, id, is_kept, &mut doubts).await
        };
        let Err(problem) = result else { break };
        let obstacle = Obstacle {
            for_people: problem.for_people(),
            reason: problem.to_string(),
        };
        let wait = Wait {
            kind: obstacle.for_people,
            reason: obstacle.reason.clone(),
        };
        waits.all().insert(id, wait);
        app.instances.set_obstacle(id, obstacle);
        pause(app, id, problem.pause(usual)).await;
        usual = (usual * 2).min(LONGEST_PAUSE);
    }
    waits.all().remove(&id);
    // If it doesn't start, that is in the log already, and it is tried again.
    if let Err(error) = start_if_wanted(app, id).await
        && !matches!(app.instances.state(id), State::Failed { .. })
    {
        warn!(database = %id, error = format!("{error:#}"), "a restored database can't be started");
    }
}

/// Waits, but not longer than until somebody settles it: with a backup by hand, by starting it empty, or by deleting it.
async fn pause(app: &App, id: Uuid, time: Duration) {
    let folder = app.instances.root().join(id.to_string());
    let until = Instant::now() + time;
    loop {
        let left = until.saturating_duration_since(Instant::now());
        let is_there = tokio::fs::try_exists(&folder).await.unwrap_or(false);
        if left.is_zero() || is_there || !app.instances.is_lost(id) {
            return;
        }
        tokio::time::sleep(left.min(LOOKS_EVERY)).await;
    }
}

async fn start_if_wanted(app: &App, id: Uuid) -> anyhow::Result<()> {
    let client = app.postgres.get().await?;
    let query = "SELECT is_running FROM databases WHERE id = $1";
    let row = client.query_opt(query, &[&id]).await?;
    drop(client);
    if row.is_some_and(|row| row.get(0)) {
        app.instances.start(id).await?;
    }
    Ok(())
}

async fn restore_or_empty(
    app: &App,
    id: Uuid,
    is_kept: bool,
    doubts: &mut Doubts,
) -> Result<(), Problem> {
    // One that somebody chose by hand comes before the newest.
    let folder = app.instances.root().join(id.to_string());
    if !tokio::fs::try_exists(&folder).await.unwrap_or(false) {
        let root = app.instances.root().to_owned();
        blocking(move || finish_one_by_hand(&root, id)).await?;
    }
    // Somebody has put a backup there by hand meanwhile.
    if tokio::fs::try_exists(&folder).await.unwrap_or(false) {
        app.instances.settle(id, async |_| Ok(())).await?;
        return Ok(());
    }
    let next = if is_kept {
        ""
    } else {
        ", AND THE NEXT DEPLOY WILL LOSE IT AGAIN: there is no volume at DATA_DIR"
    };
    let Some(backups) = &app.config.backups else {
        if had_backup(app, id).await? {
            return Err(Problem::NoSettings);
        }
        if settle_empty(app, id).await? {
            app.activity.tell(id, None, Event::StartedEmpty);
            error!(database = %id, "a database was lost, and starts empty: there are no backups, as BACKUP_URL is not set{next}");
        }
        return Ok(());
    };
    let staging = Staging::new(app.instances.root(), id);
    let result = match newest_readable(app, backups, id, &staging, doubts).await {
        Ok(None) => match had_backup(app, id).await {
            Ok(true) => Err(Problem::Gone),
            Ok(false) => Ok(None),
            Err(error) => Err(error.into()),
        },
        result => result,
    };
    let settled = match result {
        Ok(Some(found)) => {
            let settled = settle_restored(app, id, &found, &staging.unpacked).await;
            if matches!(settled, Ok(true)) {
                app.activity.tell(id, None, Event::Restored);
                let from = &found.stored.name;
                if is_kept {
                    warn!(database = %id, %from, "a database was lost, and restored from its backup");
                } else {
                    error!(database = %id, %from, "a database was lost, and restored from its backup{next}");
                }
            }
            settled
        }
        Ok(None) => {
            let settled = settle_empty(app, id).await.map_err(Problem::from);
            if matches!(settled, Ok(true)) {
                app.activity.tell(id, None, Event::StartedEmpty);
                error!(database = %id, "a database was lost, and starts empty: the storage has no backup of it{next}");
            }
            settled
        }
        Err(problem) => {
            staging.clear().await;
            return Err(problem);
        }
    };
    staging.clear().await;
    settled?;
    Ok(())
}

/// Whether there ever was a backup, as far as anybody knows.
async fn had_backup(app: &App, id: Uuid) -> anyhow::Result<bool> {
    let client = app.postgres.get().await?;
    let query =
        "SELECT backup_at IS NOT NULL OR good_backup_at IS NOT NULL FROM databases WHERE id = $1";
    let row = client.query_opt(query, &[&id]).await?;
    Ok(row.is_some_and(|row| row.get(0)))
}

/// Where a backup is until it is whole. The names can't be taken for a database.
struct Staging {
    folder: PathBuf,
    packed: PathBuf,
    unpacked: PathBuf,
}

impl Staging {
    fn new(root: &Path, id: Uuid) -> Self {
        let folder = root.join(".backups");
        Self {
            packed: folder.join(format!("{id}.restore.nbk")),
            unpacked: folder.join(format!("{id}.restore")),
            folder,
        }
    }

    async fn clear(&self) {
        let (packed, unpacked) = (self.packed.clone(), self.unpacked.clone());
        let cleared = blocking(move || {
            remove(&packed)?;
            remove(&unpacked)
        });
        if let Err(error) = cleared.await {
            warn!(
                error = format!("{error:#}"),
                "what a restore left can't be removed"
            );
        }
    }
}

/// The backup that was unpacked, and the time of a newer one that couldn't be read, if there was one.
struct Found {
    stored: Stored,
    newer: Option<i64>,
}

/// Unpacks the newest backup that can be read into `staging`. Returns `None` if there isn't any backup.
async fn newest_readable(
    app: &App,
    backups: &Backups,
    id: Uuid,
    staging: &Staging,
    doubts: &mut Doubts,
) -> Result<Option<Found>, Problem> {
    let http = &app.http;
    let all = backup::list(http, backups, id).await.map_err(of_storage)?;
    // The bucket can delete them all while this one waits, and then it still must not start empty.
    if let Some(newest) = all.first() {
        backup::note_known(app, id, newest.at).await?;
    }
    let count = all.len();
    let (mut newer, mut is_damaged, mut doubt) = (None, false, None);
    for stored in all {
        staging.clear().await;
        let mut fetched = fetch(http, backups, id, &stored, staging).await?;
        // The way from the storage can have damaged it, and an older one lacks points.
        if let Fetched::Damaged(_) = fetched {
            staging.clear().await;
            fetched = fetch(http, backups, id, &stored, staging).await?;
        }
        match fetched {
            Fetched::Whole => {
                let newer = newer.filter(|at| *at > stored.at);
                return Ok(Some(Found { stored, newer }));
            }
            // If the rules of the bucket deleted it since it was listed, the next list doesn't have it.
            Fetched::Unlike(reason) => {
                let name = stored.name.clone();
                let since = doubts.entry(name).or_insert_with(Instant::now);
                if since.elapsed() < patience() {
                    return Err(Problem::Doubtful(reason));
                }
                newer = newer.max(Some(stored.at));
                warn!(database = %id, backup = stored.name, reason, "the storage never sent a backup as it lists it, so the one before it is tried");
                doubt = Some(reason);
            }
            Fetched::Damaged(error) => {
                is_damaged = true;
                newer = newer.max(Some(stored.at));
                warn!(database = %id, backup = stored.name, error = format!("{error:#}"), "a backup can't be read, so the one before it is tried");
            }
        }
    }
    match doubt {
        _ if is_damaged => Err(Problem::Unreadable(count)),
        // All of them can still arrive once the storage answers rightly, so it is asked as often as before.
        Some(reason) => Err(Problem::Wrong(reason)),
        None => Ok(None),
    }
}

fn of_storage(trouble: Trouble) -> Problem {
    match trouble {
        Trouble::Unreachable(text) => Problem::Unreachable(text),
        Trouble::Wrong(text) => Problem::Wrong(text),
        trouble => Problem::Refused(trouble.to_string()),
    }
}

enum Fetched {
    Whole,
    /// The storage lists it, but doesn't have it, or sends something else. That says nothing about the backup.
    Unlike(String),
    Damaged(anyhow::Error),
}

async fn fetch(
    http: &reqwest::Client,
    backups: &Backups,
    id: Uuid,
    stored: &Stored,
    staging: &Staging,
) -> Result<Fetched, Problem> {
    let folder = staging.folder.clone();
    blocking(move || Ok(fs::create_dir_all(&folder)?)).await?;
    let packed_room = has_room(&staging.folder, stored.bytes)?;
    let name = Backups::name(id, &stored.name);
    match backup::download(http, backups, &name, &staging.packed).await? {
        Ok(bytes) if bytes == stored.bytes => {}
        Ok(bytes) => {
            let (name, expected) = (&stored.name, stored.bytes);
            let text = format!(
                "the storage sent {bytes} bytes for the backup {name}, which has {expected}"
            );
            return Ok(Fetched::Unlike(text));
        }
        Err(Trouble::Missing) => {
            let name = &stored.name;
            let text =
                format!("the storage lists the backup {name}, but says that it doesn't have it");
            return Ok(Fetched::Unlike(text));
        }
        Err(trouble) => return Err(of_storage(trouble)),
    }
    // It is on the disk now, so the free space is without it.
    drop(packed_room);
    // First only read, so that a damaged one is told from a disk that can't take it, and the needed space is known.
    let (packed, key, about) = (staging.packed.clone(), backups.key, stored.about(id));
    let bytes = match blocking(move || backup::check(&packed, &key, &about)).await {
        Ok(bytes) => bytes,
        Err(error) if error.is::<OtherKey>() => return Err(Problem::OtherKey(stored.name.clone())),
        Err(error) if is_of_this_machine(&error) => return Err(error.into()),
        Err(error) => return Ok(Fetched::Damaged(error)),
    };
    let _unpacked = has_room(&staging.folder, bytes)?;
    let (packed, unpacked, key) = (
        staging.packed.clone(),
        staging.unpacked.clone(),
        backups.key,
    );
    blocking(move || {
        backup::unpack(&packed, &unpacked, &key, &about)?;
        // The server that it ran on is another one, and its number belongs to something else here.
        remove(&unpacked.join("pid"))?;
        sync(&unpacked)
    })
    .await?;
    Ok(Fetched::Whole)
}

/// Whether the operating system refused something, rather than the backup being wrong.
fn is_of_this_machine(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<io::Error>())
        .any(|error| error.raw_os_error().is_some())
}

/// Takes room for a backup, or says that there is none.
fn has_room(folder: &Path, needed: u64) -> Result<Taken, Problem> {
    let taken = space::take(folder, needed).map_err(|error| Problem::Other(error.into()))?;
    taken.map_err(Problem::NoRoom)
}

/// Writes a folder to the disk with everything in it, so that it is whole before it gets its name.
fn sync(folder: &Path) -> anyhow::Result<()> {
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            sync(&entry.path())?;
        } else {
            File::open(entry.path())?.sync_all()?;
        }
    }
    File::open(folder)?.sync_all()?;
    Ok(())
}

/// Puts an unpacked backup in the place of a lost database. Returns whether it was still wanted.
async fn settle_restored(
    app: &App,
    id: Uuid,
    found: &Found,
    unpacked: &Path,
) -> Result<bool, Problem> {
    let settled = app.instances.settle(id, async |folder| {
        // Before the folder is there. If the server ends in between, the database is still missing, and this is
        // written again.
        if !record(app, id, Some(found.stored.at), found.newer).await? {
            return Ok(false);
        }
        let (from, to, root) = (
            unpacked.to_owned(),
            folder.to_owned(),
            app.instances.root().to_owned(),
        );
        blocking(move || {
            if to.exists() {
                bail!("{} is there again", to.display());
            }
            fs::rename(&from, &to)?;
            File::open(root)?.sync_all()?;
            Ok(true)
        })
        .await
    });
    Ok(settled.await?.unwrap_or(false))
}

/// Lets a lost database start without its data. Returns whether that was still wanted.
pub async fn settle_empty(app: &App, id: Uuid) -> anyhow::Result<bool> {
    let settled = app.instances.settle(id, async |folder| {
        if !record(app, id, None, None).await? {
            return Ok(false);
        }
        // Also for one that is stopped, or it would be missing again with the next start.
        tokio::fs::create_dir_all(folder).await?;
        Ok(true)
    });
    Ok(settled.await?.unwrap_or(false))
}

/// Notes in Postgres what happened, for the owner. Returns false if the database was deleted.
async fn record(
    app: &App,
    id: Uuid,
    restored_from: Option<i64>,
    newer: Option<i64>,
) -> anyhow::Result<bool> {
    let client = app.postgres.get().await?;
    let query = "UPDATE databases SET lost_at = now(), is_loss_seen = false,
                        restored_from = to_timestamp($2::bigint / 1000.0),
                        newer_backup_at = to_timestamp($3::bigint / 1000.0)
                 WHERE id = $1";
    let changed = client
        .execute(query, &[&id, &restored_from, &newer])
        .await?;
    Ok(changed > 0)
}

/// `nova-console restore <database> <backup>`: puts a backup in place of a database. The console has to be stopped,
/// and keeps the database as it was next to it.
pub async fn by_hand(arguments: &[String]) -> anyhow::Result<()> {
    let [database, backup] = arguments else {
        bail!(
            "use: nova-console restore <database> <backup>, such as \
             nova-console restore 1d3514ef-09fc-45b2-b5ed-5194dcc86139 2026-12-15T03-00-00Z"
        );
    };
    let id: Uuid = database
        .parse()
        .context("the database is named by its id")?;
    let config = crate::config::Config::load()?;
    let backups = config
        .backups
        .as_ref()
        .context("BACKUP_URL is not set, so there are no backups")?;
    let (folder, name) = backup.rsplit_once('/').unwrap_or(("", backup));
    let name = name.trim_end_matches(".nbk");
    if let Some(other) = folder
        .rsplit('/')
        .next()
        .and_then(|id| id.parse::<Uuid>().ok())
        && other != id
    {
        bail!("that is a backup of {other}, and not of {id}");
    }
    Stored::read(name, 0).with_context(|| {
        format!("{name} is not the name of a backup, such as 2026-12-15T03-00-00Z")
    })?;
    let root = &config.data_dir;
    let target = root.join(id.to_string());
    let _held = backup::hold(&target)?;
    let staging = Staging::new(root, id);
    staging.clear().await;
    let http = reqwest::Client::builder()
        .user_agent("nova-console")
        .build()?;
    let all = backup::list(&http, backups, id).await;
    let all = all.map_err(|trouble| anyhow::anyhow!("{trouble}"))?;
    let stored = all.into_iter().find(|stored| stored.name == name);
    let stored = stored.context("the storage doesn't have this backup")?;
    let at = stored.at;
    println!("Downloading {}", Backups::name(id, name));
    let fetched = fetch(&http, backups, id, &stored, &staging).await;
    match fetched {
        Ok(Fetched::Whole) => {}
        Ok(Fetched::Unlike(reason)) => {
            staging.clear().await;
            bail!("{reason}");
        }
        Ok(Fetched::Damaged(error)) => {
            staging.clear().await;
            return Err(error);
        }
        Err(problem) => {
            staging.clear().await;
            bail!("{problem}");
        }
    }
    // Under this name, the next start of the console finds it if this ends in between.
    let chosen = chosen(root, id);
    remove(&chosen)?;
    fs::rename(&staging.unpacked, &chosen)?;
    File::open(root)?.sync_all()?;
    if target.exists() {
        let kept = root.join(format!("{id}.before-{}", stamp(time::now())));
        fs::rename(&target, &kept)?;
        println!("The database as it was is in {}", kept.display());
    }
    if let Err(error) = fs::rename(&chosen, &target) {
        // A console that waits for this database can have done it already.
        if chosen.exists() || !target.is_dir() {
            return Err(error.into());
        }
    }
    File::open(root)?.sync_all()?;
    staging.clear().await;
    // Only so that nobody takes it for an emptied one later.
    let noted = async {
        let postgres =
            db::connect(&config.database_url, config.database_ca_file.as_deref()).await?;
        let query =
            "UPDATE databases SET restored_from = to_timestamp($2::bigint / 1000.0), newer_backup_at = NULL
             WHERE id = $1";
        postgres.get().await?.execute(query, &[&id, &at]).await?;
        anyhow::Ok(())
    };
    if let Err(error) = noted.await {
        println!("Postgres couldn't be told about it, which changes nothing: {error:#}");
    }
    println!("Restored. Start the console again.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_interrupted_restore_by_hand_doesnt_hold_up_the_others() {
        let root = std::env::temp_dir().join(format!("nova-by-hand-{}", Uuid::new_v4()));
        let [finished, untouched, stuck, last] = [(); 4].map(|()| Uuid::new_v4());
        let own = |id: Uuid| root.join(id.to_string());
        let put = |folder: PathBuf, text: &str| {
            fs::create_dir_all(&folder).unwrap();
            fs::write(folder.join("RULES"), text).unwrap();
        };
        for id in [finished, untouched, stuck, last] {
            put(chosen(&root, id), "chosen");
        }
        put(own(untouched), "before");
        // Nothing is there, and still no folder can get this name.
        std::os::unix::fs::symlink(root.join("nowhere"), own(stuck)).unwrap();

        let left = finish_by_hand(&root, &[finished, untouched, stuck, last]);
        assert_eq!(left, [stuck]);
        let read = |id: Uuid| fs::read_to_string(own(id).join("RULES")).unwrap();
        assert_eq!(
            [finished, untouched, last].map(read),
            ["chosen", "before", "chosen"]
        );
        for id in [finished, untouched, last] {
            assert!(!chosen(&root, id).exists());
        }
        // It is still there for the next attempt.
        assert!(chosen(&root, stuck).is_dir());
        fs::remove_file(own(stuck)).unwrap();
        finish_one_by_hand(&root, stuck).unwrap();
        assert_eq!(read(stuck), "chosen");
        fs::remove_dir_all(root).unwrap();
    }
}
