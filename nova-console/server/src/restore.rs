//! Brings databases back whose files are missing.
//!
//! Postgres knows every database, also after its folder is gone, as it is when a server without a volume is replaced.
//! Starting such a database would make a new and empty one. So it doesn't start: the newest backup that can be read
//! takes the place of its folder first. Without any backup it starts empty, and its owner is told so.
//!
//! Until the last step, a restore only touches the folder `.backups`, which every start empties. The last step gives
//! the finished folder its name, so a server that ends in between finds the database missing again, and starts over.

use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, bail};
use futures_util::future::join_all;
use tokio::sync::Semaphore;
use tracing::{error, warn};
use uuid::Uuid;

use crate::{
    App,
    activity::Event,
    backup::{self, Backups, Stored, Trouble, blocking, remove, stamp},
    db,
    instances::{Obstacle, State},
    time::{self, MINUTE},
};

/// A database gets its folder right after its row in Postgres. A younger one may still be on the way.
const YOUNG: i64 = 10 * MINUTE;
/// Every one is written to the disk as it arrives, so more would mostly wait for each other.
const RESTORES_AT_ONCE: usize = 4;
const FIRST_PAUSE: Duration = Duration::from_secs(5);
const LONGEST_PAUSE: Duration = Duration::from_secs(300);
/// Between attempts that read whole backups each time.
const COSTLY_PAUSE: Duration = Duration::from_secs(3600);
/// Stays free on the disk, for the databases that are running already.
const ROOM: u64 = 64 * 1024 * 1024;

/// What is in the way of a backup.
#[derive(Debug)]
enum Problem {
    Unreachable(String),
    Refused(String),
    /// There are backups, but none can be read. That can be a wrong key as well, so nothing starts empty for it.
    Unreadable(usize),
    NoRoom {
        needed: u64,
        free: u64,
    },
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
            Self::Unreadable(_) => {
                "None of its backups can be read. That doesn't pass by itself: the people who run this console have \
                 to look at it."
            }
            Self::NoRoom { .. } => {
                "The server doesn't have enough free space for its backup. The people who run this console have to \
                 make room."
            }
            Self::Other(_) => "Restoring its backup didn't work. The console keeps trying.",
        }
    }

    fn pause(&self, usual: Duration) -> Duration {
        match self {
            Self::Unreadable(_) | Self::NoRoom { .. } => COSTLY_PAUSE,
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
            Self::Unreadable(count) => write!(
                f,
                "none of its {count} backups can be read: BACKUP_KEY is another one, or they are damaged"
            ),
            Self::NoRoom { needed, free } => {
                write!(f, "it needs {needed} bytes, and the disk has {free} left")
            }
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
    blocking(move || remove(&staging)).await?;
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
    let mut lost = Vec::new();
    for row in rows {
        let (id, created_at): (Uuid, i64) = (row.get(0), row.get(1));
        let (age, is_known): (i64, bool) = (row.get(2), row.get(3));
        let folder = root.join(id.to_string());
        match fs::metadata(&folder) {
            Err(error) if error.kind() == io::ErrorKind::NotFound && age > YOUNG => {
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
    let places = Semaphore::new(RESTORES_AT_ONCE);
    join_all(
        lost.into_iter()
            .map(|id| bring_back_one(&app, id, is_kept, &places)),
    )
    .await;
}

async fn bring_back_one(app: &App, id: Uuid, is_kept: bool, places: &Semaphore) {
    let mut usual = FIRST_PAUSE;
    loop {
        let result = {
            // Only while it works, so that those that wait don't keep others from their turn.
            let _place = places.acquire().await;
            if !app.instances.is_lost(id) {
                return;
            }
            restore_or_empty(app, id, is_kept).await
        };
        let Err(problem) = result else { break };
        let obstacle = Obstacle {
            for_people: problem.for_people(),
            reason: problem.to_string(),
        };
        app.instances.set_obstacle(id, obstacle);
        let pause = problem.pause(usual);
        warn!(database = %id, %problem, next_attempt_in = ?pause, "a database wasn't restored");
        tokio::time::sleep(pause).await;
        usual = (usual * 2).min(LONGEST_PAUSE);
    }
    // If it doesn't start, that is in the log already, and it is tried again.
    if let Err(error) = start_if_wanted(app, id).await
        && !matches!(app.instances.state(id), State::Failed { .. })
    {
        warn!(database = %id, error = format!("{error:#}"), "a restored database can't be started");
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

async fn restore_or_empty(app: &App, id: Uuid, is_kept: bool) -> Result<(), Problem> {
    let next = if is_kept {
        ""
    } else {
        ", AND THE NEXT DEPLOY WILL LOSE IT AGAIN: there is no volume at DATA_DIR"
    };
    let Some(backups) = &app.config.backups else {
        if settle_empty(app, id).await? {
            app.activity.tell(id, None, Event::StartedEmpty);
            error!(database = %id, "a database was lost, and starts empty: there are no backups, as BACKUP_URL is not set{next}");
        }
        return Ok(());
    };
    let staging = Staging::new(app.instances.root(), id);
    let result = newest_readable(&app.http, backups, id, &staging).await;
    let settled = match result {
        Ok(Some(stored)) => {
            let settled = settle_restored(app, id, &stored, &staging.unpacked).await;
            if matches!(settled, Ok(true)) {
                app.activity.tell(id, None, Event::Restored);
                let from = &stored.name;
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

/// Unpacks the newest backup that can be read into `staging`. Returns `None` if there isn't any backup.
async fn newest_readable(
    http: &reqwest::Client,
    backups: &Backups,
    id: Uuid,
    staging: &Staging,
) -> Result<Option<Stored>, Problem> {
    let mut unreadable = 0;
    for stored in backup::list(http, backups, id).await.map_err(of_storage)? {
        staging.clear().await;
        match fetch(http, backups, id, &stored, staging).await? {
            Fetched::Whole => return Ok(Some(stored)),
            // The rules of the bucket deleted it since it was listed.
            Fetched::Missing => {}
            Fetched::Damaged(error) => {
                unreadable += 1;
                warn!(database = %id, backup = stored.name, error = format!("{error:#}"), "a backup can't be read, so the one before it is tried");
            }
        }
    }
    match unreadable {
        0 => Ok(None),
        count => Err(Problem::Unreadable(count)),
    }
}

fn of_storage(trouble: Trouble) -> Problem {
    match trouble {
        Trouble::Unreachable(text) => Problem::Unreachable(text),
        trouble => Problem::Refused(trouble.to_string()),
    }
}

enum Fetched {
    Whole,
    Missing,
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
    has_room(&staging.folder, stored.bytes)?;
    let name = Backups::name(id, &stored.name);
    match backup::download(http, backups, &name, &staging.packed).await? {
        Ok(()) => {}
        Err(Trouble::Missing) => return Ok(Fetched::Missing),
        Err(trouble) => return Err(of_storage(trouble)),
    }
    // First only read, so that a damaged one is told from a disk that can't take it, and the needed space is known.
    let (packed, key) = (staging.packed.clone(), backups.key);
    let bytes = match blocking(move || backup::check(&packed, &key)).await {
        Ok(bytes) => bytes,
        Err(error) if is_of_this_machine(&error) => return Err(error.into()),
        Err(error) => return Ok(Fetched::Damaged(error)),
    };
    has_room(&staging.folder, bytes)?;
    let (packed, unpacked, key) = (
        staging.packed.clone(),
        staging.unpacked.clone(),
        backups.key,
    );
    blocking(move || {
        backup::unpack(&packed, &unpacked, &key)?;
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

/// The bytes that this program can still write.
fn free_bytes(folder: &Path) -> io::Result<u64> {
    // For tests, which can't fill a disk. A program that is built for use doesn't have it.
    #[cfg(debug_assertions)]
    if let Some(free) = std::env::var("TEST_FREE_BYTES")
        .ok()
        .and_then(|free| free.parse().ok())
    {
        return Ok(free);
    }
    let about = rustix::fs::statvfs(folder)?;
    Ok(about.f_bavail.saturating_mul(about.f_frsize))
}

fn has_room(folder: &Path, needed: u64) -> Result<(), Problem> {
    let free = free_bytes(folder).map_err(|error| Problem::Other(error.into()))?;
    if free < needed.saturating_add(ROOM) {
        return Err(Problem::NoRoom { needed, free });
    }
    Ok(())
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
    stored: &Stored,
    unpacked: &Path,
) -> Result<bool, Problem> {
    let settled = app.instances.settle(id, async |folder| {
        // Before the folder is there. If the server ends in between, the database is still missing, and this is
        // written again.
        if !record(app, id, Some(stored.at)).await? {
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
        if !record(app, id, None).await? {
            return Ok(false);
        }
        // Also for one that is stopped, or it would be missing again with the next start.
        tokio::fs::create_dir_all(folder).await?;
        Ok(true)
    });
    Ok(settled.await?.unwrap_or(false))
}

/// Notes in Postgres what happened, for the owner. Returns false if the database was deleted.
async fn record(app: &App, id: Uuid, restored_from: Option<i64>) -> anyhow::Result<bool> {
    let client = app.postgres.get().await?;
    let query = "UPDATE databases SET lost_at = now(), is_loss_seen = false,
                        restored_from = to_timestamp($2::bigint / 1000.0)
                 WHERE id = $1";
    Ok(client.execute(query, &[&id, &restored_from]).await? > 0)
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
    let name = backup.trim_end_matches(".nbk").rsplit('/').next();
    let name = name.unwrap_or(backup);
    let stored = Stored::read(name, 0).with_context(|| {
        format!("{name} is not the name of a backup, such as 2026-12-15T03-00-00Z")
    })?;
    let at = stored.at;
    let root = &config.data_dir;
    let staging = Staging::new(root, id);
    staging.clear().await;
    let http = reqwest::Client::builder()
        .user_agent("nova-console")
        .build()?;
    println!("Downloading {}", Backups::name(id, name));
    let fetched = fetch(&http, backups, id, &stored, &staging).await;
    match fetched {
        Ok(Fetched::Whole) => {}
        Ok(Fetched::Missing) => bail!("the storage doesn't have this backup"),
        Ok(Fetched::Damaged(error)) => {
            staging.clear().await;
            return Err(error);
        }
        Err(problem) => {
            staging.clear().await;
            bail!("{problem}");
        }
    }
    let target = root.join(id.to_string());
    if target.exists() {
        let kept = root.join(format!("{id}.before-{}", stamp(time::now())));
        fs::rename(&target, &kept)?;
        println!("The database as it was is in {}", kept.display());
    }
    fs::rename(&staging.unpacked, &target)?;
    staging.clear().await;
    // Only so that nobody takes it for an emptied one later.
    let noted = async {
        let postgres =
            db::connect(&config.database_url, config.database_ca_file.as_deref()).await?;
        let query =
            "UPDATE databases SET restored_from = to_timestamp($2::bigint / 1000.0) WHERE id = $1";
        postgres.get().await?.execute(query, &[&id, &at]).await?;
        anyhow::Ok(())
    };
    if let Err(error) = noted.await {
        println!("Postgres couldn't be told about it, which changes nothing: {error:#}");
    }
    println!("Restored. Start the console again.");
    Ok(())
}
