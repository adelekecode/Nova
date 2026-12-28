//! Starts, watches, and stops one Nova server for each database.
//!
//! Every server only listens on this machine and has a password that nobody but the console knows. All
//! requests of users go through the console, which checks whose they are.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    net::TcpListener,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use futures_util::future::join_all;
use nova_client::{Client, Options, SeriesResult};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    net::TcpStream,
    process::{Child, Command},
    sync::{Semaphore, mpsc, oneshot},
    task::JoinHandle,
    time::{sleep, timeout},
};
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::{
    answers::memory_of,
    error::{ApiError, ApiResult, is_not_let_in},
    limits::{Limits, Plan, RateLimit},
    live::Live,
    reports::Reports,
    room::{Held, Share, too_large},
    secret,
    time::{self, DAY},
};

/// The database in which the console stores its own numbers.
pub const SYSTEM: Uuid = Uuid::nil();
/// How long a server can take to read its log before it counts as failed.
const START_TIMEOUT: Duration = Duration::from_secs(60);
/// How many queries each database answers at the same time. Pages don't ask for more at once, as those would only wait.
pub const QUERIES_AT_ONCE: usize = 4;
/// Nova gives clients five seconds to finish, and then writes everything to disk.
const STOP_TIMEOUT: Duration = Duration::from_secs(30);
/// A database that ends more often than this in a short time counts as failed. It is still started again.
const MAX_RESTARTS: u32 = 5;
/// One that ran this long before it ended has nothing to do with earlier failures.
const RAN_WELL: Duration = Duration::from_secs(600);
const FIRST_PAUSE: Duration = Duration::from_millis(250);
/// Of one that didn't even start. What is in the way rarely goes within a second.
const FIRST_PAUSE_WITHOUT_START: Duration = Duration::from_secs(5);
const LONGEST_PAUSE: Duration = Duration::from_secs(900);
/// Whatever stops many databases at once must not make all of them read their files at the same time, again and again.
const RETRIES_AT_ONCE: usize = 4;
/// How many ports a server gets in one start if other programs take them before it can.
const PORTS_TRIED: u32 = 5;
/// Nova refuses shorter ones.
const MIN_PASSWORD_BYTES: usize = 16;
/// Of each run of a database, so that one can't fill the log.
const MAX_ERRORS_TOLD: usize = 20;
/// The same failure is in the log once in this time.
const SAID_AGAIN: Duration = Duration::from_secs(86_400);
/// Half a million points fit with room to spare, which is the most that any plan gets.
const MAX_ANSWER_BYTES: usize = 24 * 1024 * 1024;
/// While an answer is read, it can need so many times its own size: for the text, its words, and what they become.
const READING: usize = 5;
/// Of each database. More wait, as Nova has room for 64 connections, which are for writes as well.
const ANSWERS_AT_ONCE: usize = 16;
const ANSWER_TIMEOUT: Duration = Duration::from_secs(15);
/// Nova ends a question by itself after the time of the plan, and says so. The console waits this much longer for it.
const MARGIN: Duration = Duration::from_secs(5);
/// A database that is just being started again is mostly back after these.
const PAUSES: [Duration; 3] = [
    Duration::from_millis(50),
    Duration::from_millis(200),
    Duration::from_millis(500),
];

pub struct Instance {
    pub client: Client,
    address: String,
    password: String,
    data_dir: PathBuf,
    disk: Mutex<(u64, Option<Instant>)>,
    pub writes: RateLimit,
    pub reads: RateLimit,
    /// The memory that its answers can use, and how many can be on their way at the same time.
    pub answers: Share,
    places: Semaphore,
    /// Of the plan its owner had when it started. A new plan starts it again.
    pub limits: &'static Limits,
    pub live: Live,
    /// Counted since the last time that they were stored.
    pub points_written: AtomicU64,
    pub queries: AtomicU64,
    /// Microseconds of all answers together, and of the slowest one.
    pub answer_us: AtomicU64,
    pub slowest_us: AtomicU64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Stopped,
    Starting,
    Running,
    /// It doesn't run, and is started again and again. `since` is in milliseconds since 1970.
    Failed {
        since: i64,
        why: Why,
    },
    /// Its files are missing, and a backup is on its way. The text says why that takes longer.
    Restoring(Option<String>),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Why {
    DoesNotStart,
    KeepsEnding,
    /// Its folder isn't there. Starting it would make a new and empty one.
    FilesAreMissing,
}

impl Why {
    /// For the owner of the database. The reason itself has paths and can only help the people who run the console.
    pub fn for_people(self) -> &'static str {
        match self {
            Self::DoesNotStart => {
                "The database doesn't start. Nothing of it was deleted. The server keeps trying by itself, so you \
                 don't have to do anything."
            }
            Self::KeepsEnding => {
                "The database keeps stopping by itself. Nothing of it was deleted. The server keeps starting it \
                 again, so you don't have to do anything."
            }
            Self::FilesAreMissing => {
                "The server can't find the data of this database at the moment. The console didn't delete it, and \
                 keeps looking for it."
            }
        }
    }
}

/// What went wrong with a database since it last ran well.
struct Trouble {
    since: i64,
    reason: String,
    said: String,
    said_at: Instant,
    /// How often it was the same since then.
    repeated: u32,
}

impl Trouble {
    /// Remembers a failure in `trouble`, and returns whether the log needs it, with how many were left out before it.
    fn remember(trouble: &mut Option<Self>, reason: &str, now: Instant) -> Option<u32> {
        // Times, ports, and numbers of processes are others each time.
        let said: String = reason.chars().filter(|c| !c.is_ascii_digit()).collect();
        if let Some(before) = trouble
            && before.said == said
            && now.duration_since(before.said_at) < SAID_AGAIN
        {
            before.repeated += 1;
            return None;
        }
        let (since, left_out) = trouble
            .as_ref()
            .map_or((time::now(), 0), |before| (before.since, before.repeated));
        *trouble = Some(Self {
            since,
            reason: reason.to_owned(),
            said,
            said_at: now,
            repeated: 0,
        });
        Some(left_out)
    }
}

struct Slot {
    state: State,
    instance: Option<Arc<Instance>>,
    stop: Option<oneshot::Sender<oneshot::Sender<()>>>,
    /// Which start this is, of all starts of all databases.
    attempt: u64,
    /// Failures in a row.
    restarts: u32,
    started: Instant,
    trouble: Option<Trouble>,
    /// Its first start didn't even make its folder, for example on a full disk. So there is nothing to miss.
    has_no_folder_yet: bool,
}

impl Slot {
    fn starting(attempt: u64) -> Self {
        Self {
            state: State::Starting,
            instance: None,
            stop: None,
            attempt,
            restarts: 0,
            started: Instant::now(),
            trouble: None,
            has_no_folder_yet: false,
        }
    }

    /// Remembers a failure, puts it in the log unless it is there already, and returns since when there are any.
    fn fail(
        &mut self,
        id: Uuid,
        reports: &Reports,
        what: &'static str,
        reason: &str,
        log: &str,
    ) -> i64 {
        self.instance = None;
        self.stop = None;
        self.restarts += 1;
        if let Some(left_out) = Trouble::remember(&mut self.trouble, reason, Instant::now()) {
            warn!(
                database = %id,
                reason,
                log,
                not_logged = left_out,
                "{what}. It is tried again and again, and logged again after a day, or when the reason changes"
            );
            reports.add(id, what, reason);
        }
        self.trouble
            .as_ref()
            .map_or_else(time::now, |trouble| trouble.since)
    }
}

/// How long to wait after so many failures in a row.
fn pause(failures: u32, did_start: bool) -> Duration {
    let pause = FIRST_PAUSE * 2_u32.pow(failures.saturating_sub(1).min(12));
    let shortest = match did_start {
        true => FIRST_PAUSE,
        false => FIRST_PAUSE_WITHOUT_START,
    };
    pause.clamp(shortest, LONGEST_PAUSE)
}

/// A server that doesn't run anymore, or didn't start.
struct Ended {
    id: Uuid,
    attempt: u64,
    /// How it ended and what it said, if it had started.
    crash: Option<(String, String)>,
}

pub struct Instances {
    nova_server: PathBuf,
    root: PathBuf,
    slots: Mutex<HashMap<Uuid, Slot>>,
    /// Databases without their files, and what is in the way of a backup. None of them starts, because what is written
    /// into an empty one would be in the way of its backup.
    lost: Mutex<HashMap<Uuid, Option<Obstacle>>>,
    /// Held while a database starts or stops, so that only one thing happens to it at a time.
    changes: Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>,
    ended: mpsc::UnboundedSender<Ended>,
    attempts: AtomicU64,
    retries: Semaphore,
    pub reports: Arc<Reports>,
    /// Which plan the owner of a database has. Set once, when everything else is ready.
    plans: std::sync::OnceLock<Box<dyn Fn(Uuid) -> Plan + Send + Sync>>,
}

/// What is in the way of a backup that a lost database waits for.
pub struct Obstacle {
    /// For the owner of the database.
    pub for_people: &'static str,
    /// For those who run the console. It names settings, but never their values.
    pub reason: String,
}

impl Instances {
    pub async fn new(nova_server: &Path, root: &Path) -> anyhow::Result<Arc<Self>> {
        let help = Command::new(nova_server)
            .arg("--help")
            .output()
            .await
            .with_context(|| {
                format!(
                    "can't run {}. NOVA_SERVER has to name the program nova-server",
                    nova_server.display()
                )
            })?;
        if !String::from_utf8_lossy(&help.stdout).contains("--password-file") {
            bail!(
                "{} is too old. Build nova-server from the same version as this console",
                nova_server.display()
            );
        }
        tokio::fs::create_dir_all(root).await?;
        let (ended, mut ends) = mpsc::unbounded_channel();
        let instances = Arc::new(Self {
            nova_server: nova_server.canonicalize()?,
            root: root.canonicalize()?,
            slots: Mutex::default(),
            lost: Mutex::default(),
            changes: Mutex::default(),
            ended,
            attempts: AtomicU64::new(1),
            retries: Semaphore::new(RETRIES_AT_ONCE),
            reports: Arc::default(),
            plans: std::sync::OnceLock::new(),
        });
        let supervisor = Arc::downgrade(&instances);
        tokio::spawn(async move {
            while let Some(ended) = ends.recv().await {
                let Some(instances) = supervisor.upgrade() else {
                    return;
                };
                tokio::spawn(async move { instances.restart(ended).await });
            }
        });
        Ok(instances)
    }

    /// Tells how to find the plan of each database. Until then, every database starts with the limits of Free.
    pub fn find_plans_with(&self, plan_of: impl Fn(Uuid) -> Plan + Send + Sync + 'static) {
        let _ = self.plans.set(Box::new(plan_of));
    }

    /// Starts a running database again, so that it gets the limits of its owner's new plan.
    pub async fn take_new_plan(&self, id: Uuid) {
        self.while_still(id, async |_| ()).await;
    }

    pub fn state(&self, id: Uuid) -> State {
        if let Some(obstacle) = lock(&self.lost).get(&id) {
            let problem = obstacle.as_ref().map(|obstacle| obstacle.for_people);
            return State::Restoring(problem.map(str::to_owned));
        }
        self.slots()
            .get(&id)
            .map_or(State::Stopped, |slot| slot.state.clone())
    }

    /// Why a database doesn't run, with paths and everything else that only helps those who run the console.
    pub fn reason(&self, id: Uuid) -> Option<String> {
        if let Some(obstacle) = lock(&self.lost).get(&id) {
            return Some(obstacle.as_ref()?.reason.clone());
        }
        let slots = self.slots();
        Some(slots.get(&id)?.trouble.as_ref()?.reason.clone())
    }

    pub fn get(&self, id: Uuid) -> Option<Arc<Instance>> {
        self.slots().get(&id)?.instance.clone()
    }

    pub fn running(&self) -> Vec<(Uuid, Arc<Instance>)> {
        let slots = self.slots();
        let running = slots
            .iter()
            .filter_map(|(id, slot)| Some((*id, slot.instance.clone()?)));
        running.collect()
    }

    /// Starts a database, or does nothing if it is running. If its folder is missing, it doesn't start.
    pub async fn start(&self, id: Uuid) -> anyhow::Result<Arc<Instance>> {
        self.start_with(id, false).await
    }

    /// The same for one that can be new, so its folder is made if there is none.
    pub async fn start_new(&self, id: Uuid) -> anyhow::Result<Arc<Instance>> {
        self.start_with(id, true).await
    }

    async fn start_with(&self, id: Uuid, can_be_new: bool) -> anyhow::Result<Arc<Instance>> {
        let change = self.change(id);
        let _change = change.lock().await;
        self.slots().entry(id).and_modify(|slot| slot.restarts = 0);
        self.start_locked(id, can_be_new).await
    }

    /// Waits until a database runs, however long that takes.
    pub async fn wait_for(&self, id: Uuid) -> Arc<Instance> {
        loop {
            if let Some(instance) = self.get(id) {
                return instance;
            }
            sleep(Duration::from_secs(1)).await;
        }
    }

    /// Says that databases are about to start, so that nobody is told meanwhile to start them.
    pub fn announce(&self, ids: &[Uuid]) {
        let mut slots = self.slots();
        for id in ids {
            slots.entry(*id).or_insert_with(|| Slot::starting(0));
        }
    }

    /// Keeps a database from starting until it is settled where its data comes from.
    pub fn set_lost(&self, id: Uuid) {
        lock(&self.lost).insert(id, None);
    }

    /// Says what is in the way of a backup, unless the wait is over.
    pub fn set_obstacle(&self, id: Uuid, obstacle: Obstacle) {
        if let Some(found) = lock(&self.lost).get_mut(&id) {
            *found = Some(obstacle);
        }
    }

    pub fn is_lost(&self, id: Uuid) -> bool {
        lock(&self.lost).contains_key(&id)
    }

    /// Runs `work`, which puts the folder of a lost database in place, and lets it start from then on. Returns `None`
    /// if somebody else settled that before, or deleted the database.
    pub async fn settle<T>(
        &self,
        id: Uuid,
        work: impl AsyncFnOnce(&Path) -> anyhow::Result<T>,
    ) -> anyhow::Result<Option<T>> {
        let change = self.change(id);
        let _change = change.lock().await;
        if !self.is_lost(id) {
            return Ok(None);
        }
        let result = work(&self.directory(id)).await?;
        lock(&self.lost).remove(&id);
        Ok(Some(result))
    }

    /// Why nobody can use a database at the moment, for the programs that try.
    pub fn absence(&self, id: Uuid) -> &'static str {
        match self.state(id) {
            State::Restoring(_) => {
                "The database is being restored from its backup. Try again in a minute."
            }
            State::Failed { .. } => {
                "The database isn't running at the moment. Nothing of it was deleted, and the server keeps trying to \
                 start it. This request did nothing, so send it again later."
            }
            State::Starting | State::Running => "The database is starting. Try again in a moment.",
            State::Stopped => "The database isn't running. Start it in the console.",
        }
    }

    async fn start_locked(&self, id: Uuid, can_be_new: bool) -> anyhow::Result<Arc<Instance>> {
        if self.is_lost(id) {
            bail!("{id} is being restored");
        }
        if let Some(instance) = self.get(id) {
            return Ok(instance);
        }
        let attempt = self.attempts.fetch_add(1, Ordering::Relaxed);
        let can_be_new = {
            let mut slots = self.slots();
            let slot = slots.entry(id).or_insert_with(|| Slot::starting(attempt));
            slot.attempt = attempt;
            slot.started = Instant::now();
            // One that failed goes on to say so until it runs.
            if !matches!(slot.state, State::Failed { .. }) {
                slot.state = State::Starting;
            }
            can_be_new || slot.has_no_folder_yet
        };
        let is_missing = !can_be_new
            && !tokio::fs::try_exists(self.directory(id))
                .await
                .unwrap_or(true);
        let launched = match is_missing {
            true => Err(NoStart {
                reason: "its folder is missing".to_owned(),
                log: String::new(),
                is_port_taken: false,
            }),
            false => self.launch(id, attempt).await,
        };
        match launched {
            Ok((instance, stop)) => {
                let mut slots = self.slots();
                if let Some(slot) = slots.get_mut(&id) {
                    if let State::Failed { since, .. } = slot.state {
                        let minutes = (time::now() - since) / time::MINUTE;
                        info!(database = %id, minutes, "a database that had failed runs again");
                    }
                    slot.state = State::Running;
                    slot.has_no_folder_yet = false;
                    slot.instance = Some(Arc::clone(&instance));
                    slot.stop = Some(stop);
                }
                Ok(instance)
            }
            Err(error) => {
                let has_folder = tokio::fs::try_exists(self.directory(id)).await;
                if let Some(slot) = self.slots().get_mut(&id) {
                    slot.has_no_folder_yet = can_be_new && !has_folder.unwrap_or(true);
                    let what = "a database didn't start";
                    let since = slot.fail(id, &self.reports, what, &error.reason, &error.log);
                    let why = match is_missing {
                        true => Why::FilesAreMissing,
                        false => Why::DoesNotStart,
                    };
                    slot.state = State::Failed { since, why };
                }
                let crash = None;
                let _ = self.ended.send(Ended { id, attempt, crash });
                bail!(error.reason)
            }
        }
    }

    /// Stops a database cleanly and waits until it has written everything to disk.
    pub async fn stop(&self, id: Uuid) {
        let change = self.change(id);
        let _change = change.lock().await;
        self.stop_locked(id).await;
    }

    /// Returns whether it was running.
    async fn stop_locked(&self, id: Uuid) -> bool {
        let slot = self.slots().remove(&id);
        let Some(stop) = slot.and_then(|slot| slot.stop) else {
            return false;
        };
        let (done, wait) = oneshot::channel();
        if stop.send(done).is_ok() {
            let _ = wait.await;
        }
        true
    }

    /// Runs `work` while the files of a database don't change. A running database stops for that time and starts
    /// again afterwards, and nobody can start, stop, or delete it meanwhile.
    pub async fn while_still<T>(&self, id: Uuid, work: impl AsyncFnOnce(&Path) -> T) -> T {
        let change = self.change(id);
        let _change = change.lock().await;
        // One that failed stays as it is, so that its next start still comes.
        let was_running = self.get(id).is_some() && self.stop_locked(id).await;
        let result = work(&self.directory(id)).await;
        if was_running {
            let _ = self.start_locked(id, false).await;
        }
        result
    }

    /// The folder that holds every database.
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub async fn stop_all(&self) {
        let ids: Vec<_> = self.slots().keys().copied().collect();
        // They mostly wait for other processes, so one after the other would only take longer.
        join_all(ids.into_iter().map(|id| self.stop(id))).await;
    }

    /// Stops a database and deletes all its data, also what a restore by hand left next to it. If only such a rest can't
    /// be deleted, the database is deleted all the same, and the next start of the console names what is left.
    pub async fn delete(&self, id: Uuid) -> io::Result<()> {
        // So that no backup comes back for it.
        lock(&self.lost).remove(&id);
        self.stop(id).await;
        let (root, own) = (self.root.clone(), format!("{id}."));
        let removed = tokio::task::spawn_blocking(move || {
            for entry in std::fs::read_dir(root)?.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with(&own)
                    && let Err(error) = std::fs::remove_dir_all(entry.path())
                {
                    warn!(folder = name, %error, "a folder that a restore by hand left can't be deleted with its database");
                }
            }
            io::Result::Ok(())
        });
        if let Err(error) = removed
            .await
            .unwrap_or_else(|error| Err(io::Error::other(error)))
        {
            warn!(database = %id, %error, "nobody could look for what a restore by hand left");
        }
        match tokio::fs::remove_dir_all(self.directory(id)).await {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    /// Starts a server again that ended by itself or didn't start, a little later each time.
    async fn restart(&self, Ended { id, attempt, crash }: Ended) {
        let pause = {
            let mut slots = self.slots();
            // It may have been stopped, deleted, or started again in the meantime.
            let Some(slot) = slots.get_mut(&id).filter(|slot| slot.attempt == attempt) else {
                return;
            };
            if let Some((reason, log)) = &crash {
                if slot.started.elapsed() > RAN_WELL {
                    slot.restarts = 0;
                    slot.trouble = None;
                }
                let since = slot.fail(id, &self.reports, "a database ended by itself", reason, log);
                slot.state = match slot.restarts > MAX_RESTARTS {
                    true => State::Failed {
                        since,
                        why: Why::KeepsEnding,
                    },
                    false => State::Starting,
                };
            }
            pause(slot.restarts, crash.is_some())
        };
        sleep(pause).await;
        // Before its turn to change, so that nobody who wants to stop it waits for those of others.
        let _retry = self.retries.acquire().await;
        let change = self.change(id);
        let _change = change.lock().await;
        let is_wanted = self
            .slots()
            .get(&id)
            .is_some_and(|slot| slot.attempt == attempt);
        if is_wanted {
            let _ = self.start_locked(id, false).await;
        }
    }

    /// Starts a server, with another port if a program took the one that was free a moment before.
    async fn launch(&self, id: Uuid, attempt: u64) -> Result<Launched, NoStart> {
        let mut tried = 1;
        loop {
            match self.launch_once(id, attempt).await {
                Err(error) if error.is_port_taken && tried < PORTS_TRIED => {
                    info!(database = %id, reason = error.reason, "a database gets another port");
                    tried += 1;
                }
                launched => return launched,
            }
        }
    }

    async fn launch_once(&self, id: Uuid, attempt: u64) -> Result<Launched, NoStart> {
        let plan = self.plans.get().map_or(Plan::Free, |plan_of| plan_of(id));
        let limits = plan.limits();
        let directory = self.directory(id);
        tokio::fs::create_dir_all(&directory).await?;
        end_leftover(&directory).await;
        let password_file = directory.join("password");
        let found = match tokio::fs::read_to_string(&password_file).await {
            Ok(password) => Some(password),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        // Nova never starts with a shorter one, which can be left from a disk that was full. Only the console and this
        // server know it, so another one is as good.
        let password = match found.filter(|password| password.trim().len() >= MIN_PASSWORD_BYTES) {
            Some(password) => password,
            None => {
                let password = secret::random()?;
                write_private(&password_file, &password).await?;
                password
            }
        };
        // The port could be taken before Nova uses it. Then Nova ends and says so.
        let address = TcpListener::bind("127.0.0.1:0")?.local_addr()?.to_string();
        let data_dir = directory.join("data");
        let mut child = Command::new(&self.nova_server)
            .arg("--no-banner")
            .args(["--listen", &address])
            .arg("--data-dir")
            .arg(&data_dir)
            .arg("--password-file")
            .arg(&password_file)
            .args(["--max-memory-bytes", &limits.memory_bytes.to_string()])
            .args(["--max-segment-points", "250000"])
            .args(["--max-segment-bytes", "16777216"])
            .args(["--max-series", &limits.series.to_string()])
            .args(["--max-series-per-metric", &limits.series.to_string()])
            .args(["--max-values-per-label", &limits.series.to_string()])
            .args(["--retention", &format!("{}d", limits.retention_ms / DAY)])
            .args(["--max-connections", "64"])
            .args(["--max-concurrent-queries", &QUERIES_AT_ONCE.to_string()])
            .args(["--max-query-series", &limits.query_series.to_string()])
            .args([
                "--max-query-scanned-points",
                &limits.query_points_read.to_string(),
            ])
            .args([
                "--max-query-result-points",
                &limits.query_points_returned.to_string(),
            ])
            .args(["--max-query-memory-bytes", "67108864"])
            .args(["--query-timeout-ms", &limits.query_ms.to_string()])
            // The console's own environment holds secrets that a database has no use for.
            .env_clear()
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        if let Some(process) = child.id() {
            tokio::fs::write(directory.join("pid"), process.to_string()).await?;
        }
        let log = Arc::new(Mutex::new(VecDeque::new()));
        let readers = [
            collect_log(id, &self.reports, child.stdout.take(), &log),
            collect_log(id, &self.reports, child.stderr.take(), &log),
        ];

        let client = match timeout(START_TIMEOUT, connect(&mut child, &address, &password)).await {
            Ok(Ok(client)) => client,
            failure => {
                let _ = child.kill().await;
                let end = match failure {
                    Ok(Err(error)) => error.to_string(),
                    _ => "it took too long".to_owned(),
                };
                let (reason, log) = last_words(&end, readers, &log).await;
                return Err(NoStart {
                    is_port_taken: reason
                        .contains(&format!("another program uses {address} already")),
                    reason,
                    log,
                });
            }
        };
        info!(database = %id, %address, "a database is running");
        let instance = Arc::new(Instance::new(client, address, password, data_dir, limits));
        let (stop, stopped) = oneshot::channel();
        tokio::spawn(self.watch(id, attempt, child, stopped, readers, log));
        Ok((instance, stop))
    }

    /// Waits until a server ends by itself, or ends it when asked to.
    fn watch(
        &self,
        id: Uuid,
        attempt: u64,
        mut child: Child,
        stopped: oneshot::Receiver<oneshot::Sender<()>>,
        readers: [Option<JoinHandle<()>>; 2],
        log: Arc<Mutex<VecDeque<String>>>,
    ) -> impl Future<Output = ()> + use<> {
        let ended = self.ended.clone();
        async move {
            tokio::select! {
                status = child.wait() => {
                    let end = match status {
                        Ok(status) => format!("it ended with {status}"),
                        Err(error) => error.to_string(),
                    };
                    let crash = Some(last_words(&end, readers, &log).await);
                    let _ = ended.send(Ended { id, attempt, crash });
                }
                Ok(done) = stopped => {
                    terminate(&child);
                    if timeout(STOP_TIMEOUT, child.wait()).await.is_err() {
                        warn!(database = %id, "a database didn't stop in time");
                        let _ = child.kill().await;
                    }
                    let _ = done.send(());
                }
            }
        }
    }

    fn directory(&self, id: Uuid) -> PathBuf {
        self.root.join(id.to_string())
    }

    fn slots(&self) -> MutexGuard<'_, HashMap<Uuid, Slot>> {
        lock(&self.slots)
    }

    fn change(&self, id: Uuid) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(lock(&self.changes).entry(id).or_default())
    }
}

impl Instance {
    fn new(
        client: Client,
        address: String,
        password: String,
        data_dir: PathBuf,
        limits: &'static Limits,
    ) -> Self {
        Self {
            client,
            address,
            password,
            data_dir,
            disk: Mutex::new((0, None)),
            writes: RateLimit::new(limits.writes_per_second),
            reads: RateLimit::new(limits.reads_per_second),
            answers: Share::default(),
            places: Semaphore::new(ANSWERS_AT_ONCE),
            limits,
            live: Live::default(),
            points_written: AtomicU64::new(0),
            queries: AtomicU64::new(0),
            answer_us: AtomicU64::new(0),
            slowest_us: AtomicU64::new(0),
        }
    }

    /// Sends one line and returns the line that Nova answers. For commands that Nova's client doesn't have.
    pub async fn ask(&self, command: &str) -> Result<String, nova_client::Error> {
        let mut held = Share::of_console().begin();
        self.exchange(command, &mut held)
            .await
            .map_err(|failed| match failed {
                Failed::Nova(error) => error,
                Failed::NoRoom(error) if error.code == "RESULT_LIMIT" => {
                    refused(&error.code, &error.message)
                }
                Failed::NoRoom(_) => nova_client::Error::Busy,
            })
    }

    /// Everything that is sent as text goes through here.
    async fn exchange(&self, command: &str, held: &mut Held) -> Result<String, Failed> {
        // Whatever follows a line break would be a command of its own, with all rights. Nothing that is sent here has one.
        if command.contains(['\n', '\r']) {
            return Err(nova_client::Error::Invalid("a command is one line").into());
        }
        let stream = timeout(ANSWER_TIMEOUT, TcpStream::connect(&self.address));
        let stream = stream.await.map_err(|_| nova_client::Error::Timeout)?;
        let patience = patience(self.limits);
        exchange(
            stream.map_err(lost)?,
            &self.password,
            command,
            patience,
            held,
        )
        .await
    }

    /// The answer to a command that only reads. It takes the memory for it while it arrives, and waits if there is
    /// no room. `held` then has room for the text and for what is read from it.
    pub async fn read(&self, command: &str, held: &mut Held) -> ApiResult<String> {
        let place = timeout(ANSWER_TIMEOUT, self.places.acquire()).await;
        let _place = place.map_err(|_| nova_client::Error::Busy)?;
        let mut pauses = PAUSES.iter();
        loop {
            match self.exchange(command, held).await {
                Err(Failed::Nova(nova_client::Error::Lost(error))) => match pauses.next() {
                    Some(pause) => sleep(*pause).await,
                    None => return Err(nova_client::Error::Lost(error).into()),
                },
                Err(Failed::Nova(error)) => return Err(error.into()),
                Err(Failed::NoRoom(refused)) => return Err(refused),
                Ok(answer) => return Ok(answer),
            }
        }
    }

    /// The series that a `QUERY` finds. From then on, `held` only has the memory that these use.
    pub async fn query(&self, command: &str, held: &mut Held) -> ApiResult<Vec<SeriesResult>> {
        let answer = self.read(command, held).await?;
        let found = nova_protocol::parse_result(&answer)
            .map_err(|_| anyhow::anyhow!("Nova answered QUERY in an unknown form"))?;
        drop(answer);
        held.shrink(memory_of(&found.series));
        Ok(found.series)
    }

    /// The size of all files, measured at most every two seconds.
    pub async fn disk_bytes(&self) -> u64 {
        const MAX_AGE: Duration = Duration::from_secs(2);
        let (bytes, measured) = *lock(&self.disk);
        if measured.is_some_and(|at| at.elapsed() < MAX_AGE) {
            return bytes;
        }
        let directory = self.data_dir.clone();
        let bytes = tokio::task::spawn_blocking(move || size_of(&directory))
            .await
            .unwrap_or(bytes);
        *lock(&self.disk) = (bytes, Some(Instant::now()));
        bytes
    }

    /// What Nova says about itself. Asked every minute, so this is also how a database is found that doesn't let the
    /// console in any more.
    pub async fn status(&self, id: Uuid) -> Option<Vec<(String, String)>> {
        match self.client.info().await {
            Ok(status) => Some(status),
            Err(nova_client::Error::Refused { code, message }) if is_not_let_in(&code) => {
                error!(database = %id, code, message, "a database doesn't let the console in, so nobody reaches it");
                None
            }
            Err(_) => None,
        }
    }

    pub fn count_query(&self, took_us: u64) {
        self.queries.fetch_add(1, Ordering::Relaxed);
        self.answer_us.fetch_add(took_us, Ordering::Relaxed);
        self.slowest_us.fetch_max(took_us, Ordering::Relaxed);
    }
}

fn lost(error: io::Error) -> nova_client::Error {
    nova_client::Error::Lost(Arc::new(error))
}

fn refused(code: &str, message: &str) -> nova_client::Error {
    nova_client::Error::Refused {
        code: code.to_owned(),
        message: message.to_owned(),
    }
}

/// Why there is no answer.
#[derive(Debug)]
enum Failed {
    Nova(nova_client::Error),
    NoRoom(ApiError),
}

impl From<nova_client::Error> for Failed {
    fn from(error: nova_client::Error) -> Self {
        Self::Nova(error)
    }
}

/// How long an answer can take until it begins.
fn patience(limits: &Limits) -> Duration {
    ANSWER_TIMEOUT.max(Duration::from_millis(limits.query_ms) + MARGIN)
}

/// Logs in, sends one line, and returns the answer to it, which has to begin within `patience`.
async fn exchange(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    password: &str,
    command: &str,
    patience: Duration,
    held: &mut Held,
) -> Result<String, Failed> {
    let request = format!("AUTH {password}\n{command}\n");
    // A server without a place for this connection closes it at once, so sending can fail. What it said is still there.
    let sent = stream.write_all(request.as_bytes()).await;
    let mut answers = BufReader::with_capacity(64 * 1024, stream);
    let mut login = match (next_answer(&mut answers, ANSWER_TIMEOUT, held).await, sent) {
        (Ok(login), _) => login,
        (Err(_), Err(error)) => return Err(lost(error).into()),
        (Err(error), Ok(())) => return Err(error),
    };
    nova_protocol::read_first_line(&mut login);
    if let Some(error) = login.strip_prefix("ERR ") {
        let (code, message) = error.split_once(' ').unwrap_or((error, ""));
        if is_not_let_in(code) {
            return Err(refused(code, message).into());
        }
    }
    if login != "OK" {
        // Nothing is wrong with the command, so whoever sent it isn't told this as the answer to it.
        warn!(answer = login, "a database refused the console");
        return Err(lost(io::Error::new(io::ErrorKind::ConnectionRefused, login)).into());
    }
    let answer = next_answer(&mut answers, patience, held).await?;
    match answer.strip_prefix("ERR ") {
        Some(error) => {
            let (code, message) = error.split_once(' ').unwrap_or((error, ""));
            Err(refused(code, message).into())
        }
        None => Ok(answer),
    }
}

/// Reads one line. One without its end isn't an answer: the rest of it could change what it says.
///
/// While there is no room for more of it, the rest stays with Nova, which has limits of its own.
async fn next_answer(
    answers: &mut (impl AsyncBufRead + Unpin),
    mut patience: Duration,
    held: &mut Held,
) -> Result<String, Failed> {
    let mut line = Vec::new();
    loop {
        let part = timeout(patience, answers.fill_buf()).await;
        patience = ANSWER_TIMEOUT;
        let part = part.map_err(|_| nova_client::Error::Timeout)?;
        let part = part.map_err(lost)?;
        if part.is_empty() {
            return Err(lost(io::ErrorKind::UnexpectedEof.into()).into());
        }
        let end = part.iter().position(|byte| *byte == b'\n');
        let (text, read) = end.map_or((part, part.len()), |end| (&part[..end], end + 1));
        let length = line.len() + text.len();
        if length > MAX_ANSWER_BYTES {
            return Err(Failed::NoRoom(too_large()));
        }
        held.hold(length * READING).await.map_err(Failed::NoRoom)?;
        line.extend_from_slice(text);
        answers.consume(read);
        if end.is_some() {
            break;
        }
    }
    line.pop_if(|last| *last == b'\r');
    line.shrink_to_fit();
    let line = String::from_utf8(line);
    Ok(line.map_err(|error| lost(io::Error::new(io::ErrorKind::InvalidData, error)))?)
}

/// Files can disappear while they are counted, because Nova merges them. Those count as nothing.
pub fn size_of(directory: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return 0;
    };
    let sizes = entries.flatten().map(|entry| match entry.metadata() {
        Ok(metadata) if metadata.is_dir() => size_of(&entry.path()),
        Ok(metadata) => metadata.len(),
        Err(_) => 0,
    });
    sizes.sum()
}

async fn connect(child: &mut Child, address: &str, password: &str) -> anyhow::Result<Client> {
    loop {
        if let Some(status) = child.try_wait()? {
            bail!("it ended with {status}");
        }
        let options = Options::new(address)
            .password(password)
            .retries(0)
            .answer_timeout(Duration::from_secs(15));
        if options.connect().await.is_ok() {
            // Points keep the time that the console gave them, so writing one twice changes nothing.
            let options = Options::new(address).password(password).repeat_writes(true);
            return Ok(options
                // An import takes six, and a page that asks many things at once should not wait for it.
                .max_connections(16)
                .answer_timeout(Duration::from_secs(15))
                .connect()
                .await?);
        }
        sleep(Duration::from_millis(20)).await;
    }
}

/// Ends a server that is still running because the console was killed.
async fn end_leftover(directory: &Path) {
    let pid_file = directory.join("pid");
    let Ok(pid) = tokio::fs::read_to_string(&pid_file).await else {
        return;
    };
    let Some(process) = pid
        .trim()
        .parse()
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return;
    };
    let is_ours = async || {
        let arguments = ["-ww", "-o", "command=", "-p", pid.trim()];
        let output = Command::new("ps").args(arguments).output().await;
        // The number may belong to another program by now.
        output.is_ok_and(|output| {
            String::from_utf8_lossy(&output.stdout).contains(&*directory.to_string_lossy())
        })
    };
    if is_ours().await {
        let _ = rustix::process::kill_process(process, rustix::process::Signal::TERM);
        for _ in 0..300 {
            if !is_ours().await {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
    }
}

fn terminate(child: &Child) {
    let process = child.id().and_then(|id| i32::try_from(id).ok());
    if let Some(process) = process.and_then(rustix::process::Pid::from_raw) {
        let _ = rustix::process::kill_process(process, rustix::process::Signal::TERM);
    }
}

/// Reads what a server says, so that it never waits for a reader, and keeps the last lines. Errors go on to the
/// console's own log, as nobody else would hear of them: a database with a damaged file mostly runs, without the
/// points in the damaged part.
fn collect_log(
    id: Uuid,
    reports: &Arc<Reports>,
    output: Option<impl AsyncRead + Unpin + Send + 'static>,
    log: &Arc<Mutex<VecDeque<String>>>,
) -> Option<JoinHandle<()>> {
    let output = output?;
    let (log, reports) = (Arc::clone(log), Arc::clone(reports));
    Some(tokio::spawn(async move {
        let mut lines = BufReader::new(output).lines();
        let mut told = HashSet::new();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(problem) = error_in(&line) {
                // The same one again would only differ in its numbers.
                let kind: String = problem.chars().filter(|c| !c.is_ascii_digit()).collect();
                if told.len() < MAX_ERRORS_TOLD && told.insert(kind) {
                    error!(database = %id, problem, "a database reports an error");
                    reports.add(id, "a database reports an error", problem);
                }
            }
            let mut log = lock(&log);
            if log.len() == 10 {
                log.pop_front();
            }
            log.push_back(line);
        }
    }))
}

/// Whether a line is from Nova's log, which has a time and a level at the beginning of each.
fn is_logged(line: &str) -> bool {
    let mut words = line.split_whitespace();
    words.next().is_some_and(|time| time.ends_with('Z'))
        && matches!(
            words.next(),
            Some("TRACE" | "DEBUG" | "INFO" | "WARN" | "ERROR")
        )
}

/// What an error in Nova's log says, without its time. Other lines have none.
fn error_in(line: &str) -> Option<&str> {
    let (_time, rest) = line.split_once(' ')?;
    rest.trim_start().strip_prefix("ERROR ")
}

/// Why a server didn't start. The log is what it said before.
struct NoStart {
    reason: String,
    log: String,
    is_port_taken: bool,
}

/// A server that runs, and how to stop it.
type Launched = (Arc<Instance>, oneshot::Sender<oneshot::Sender<()>>);

impl From<anyhow::Error> for NoStart {
    fn from(error: anyhow::Error) -> Self {
        Self {
            reason: format!("{error:#}"),
            log: String::new(),
            is_port_taken: false,
        }
    }
}

impl From<io::Error> for NoStart {
    fn from(error: io::Error) -> Self {
        anyhow::Error::from(error).into()
    }
}

/// How a server ended, with the error it named, and all of its last lines.
async fn last_words(
    end: &str,
    readers: [Option<JoinHandle<()>>; 2],
    log: &Mutex<VecDeque<String>>,
) -> (String, String) {
    // What it said last can still be on the way.
    for reader in readers.into_iter().flatten() {
        let _ = timeout(Duration::from_secs(1), reader).await;
    }
    let lines = lock(log);
    // Nova names the error in the end, and what caused it in the lines after that.
    let error = lines.iter().rposition(|line| line.starts_with("Error: "));
    let error = error.map(|at| {
        // What it logged can arrive between those, as that comes another way.
        let error = lines.iter().skip(at).filter(|line| !is_logged(line));
        let error = error.map(|line| line.trim());
        error.filter(|line| !line.is_empty()).collect::<Vec<_>>()
    });
    let reason = match error {
        Some(error) => format!("{end}: {}", error.join(" ")),
        None => end.to_owned(),
    };
    let all: Vec<&str> = lines.iter().map(String::as_str).collect();
    (reason, all.join(" | "))
}

/// Writes a file that only this user can read. It has its name only once all of it is on the disk. The name itself can
/// be gone after a power loss, which does no harm to a password: the next start makes another one.
async fn write_private(path: &Path, text: &str) -> io::Result<()> {
    let unfinished = path.with_extension("new");
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&unfinished)
        .await?;
    file.write_all(text.as_bytes()).await?;
    file.sync_all().await?;
    tokio::fs::rename(unfinished, path).await
}

/// A panic elsewhere can't leave these values half changed.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
    use std::{
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };

    use nova_client::{Client, Error};
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        time::sleep,
    };
    use uuid::Uuid;

    use super::{Failed, refused};
    use crate::room::{Held, Share};

    use crate::{error::ApiError, limits::Plan};

    use super::{
        ANSWER_TIMEOUT, Instance, Instances, LONGEST_PAUSE, MAX_ANSWER_BYTES, MIN_PASSWORD_BYTES,
        SAID_AGAIN, State, Trouble, Why, error_in, exchange, is_logged, lock, patience, pause,
    };

    /// Makes a program in `folder` that answers `--help` as Nova does, and otherwise runs `then`. It can be run once
    /// this returns: a process that another test starts at the same moment has the file open for writing until its own
    /// program runs, and Linux doesn't run a file that is open for writing.
    fn make_program(folder: &Path, then: &str) -> PathBuf {
        let program = folder.join("nova-server");
        let script =
            format!("#!/bin/sh\n[ \"$1\" = --help ] && echo --password-file && exit 0\n{then}");
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match std::process::Command::new(&program).arg("--help").output() {
                Err(error)
                    if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                ran => {
                    assert!(ran.unwrap().status.success());
                    return program;
                }
            }
        }
    }

    #[test]
    fn only_errors_go_on_to_the_log() {
        let line = "2026-12-24T13:09:55.837060Z ERROR nova_engine: a log is damaged";
        assert_eq!(error_in(line), Some("nova_engine: a log is damaged"));
        for line in [
            "",
            "2026-12-24T13:09:55.837060Z  INFO nova_server: no ERROR here",
            "2026-12-24T13:09:55.837060Z  WARN nova_engine: slow",
            "Error: failed to open the database",
            "ERROR",
        ] {
            assert_eq!(error_in(line), None, "{line}");
        }
        assert!(is_logged(line));
        for line in ["Error: failed to open", "    /data/RULES is damaged", ""] {
            assert!(!is_logged(line), "{line}");
        }
    }

    #[test]
    fn pauses_grow_and_have_an_end() {
        assert_eq!(pause(1, true), Duration::from_millis(250));
        assert_eq!(pause(5, true), Duration::from_secs(4));
        assert_eq!(pause(1, false), Duration::from_secs(5));
        assert_eq!(pause(8, false), Duration::from_secs(32));
        for failures in [13, 100, u32::MAX] {
            assert_eq!(pause(failures, true), LONGEST_PAUSE);
            assert_eq!(pause(failures, false), LONGEST_PAUSE);
        }
    }

    #[test]
    fn the_same_failure_is_logged_once_a_day() {
        let (mut trouble, start) = (None, Instant::now());
        let refused = |port: u32| format!("it ended with 1: Error: no space at 127.0.0.1:{port}");
        assert_eq!(
            Trouble::remember(&mut trouble, &refused(50_001), start),
            Some(0)
        );
        let since = trouble.as_ref().unwrap().since;
        for port in 0..95 {
            let now = start + Duration::from_secs(900) * port;
            assert_eq!(Trouble::remember(&mut trouble, &refused(port), now), None);
        }
        // Another reason is news, and the failure goes on since the first one.
        let other = Trouble::remember(&mut trouble, "its folder is missing", start);
        assert_eq!(other, Some(95));
        let tomorrow = start + SAID_AGAIN;
        let again = Trouble::remember(&mut trouble, "its folder is missing", tomorrow);
        assert_eq!(again, Some(0));
        assert_eq!(trouble.unwrap().since, since);
    }

    /// The nightly backup copies the files of one that failed too, and must not make it look stopped.
    #[tokio::test]
    async fn one_that_failed_is_still_that_after_its_files_were_copied() {
        let folder = std::env::temp_dir().join(format!("nova-console-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&folder).unwrap();
        let program = make_program(
            &folder,
            "echo 'Error: it is broken' >&2\necho >&2\necho 'Caused by:' >&2\necho '    a test' >&2\nexit 1\n",
        );
        let instances = Instances::new(&program, &folder.join("databases"))
            .await
            .unwrap();
        let id = Uuid::new_v4();
        let error = instances.start_new(id).await.err().unwrap().to_string();
        assert!(
            error.ends_with("Error: it is broken Caused by: a test"),
            "{error}"
        );
        let failed = instances.state(id);
        assert!(
            matches!(failed, State::Failed { why, .. } if why == Why::DoesNotStart),
            "{failed:?}"
        );
        assert!(instances.absence(id).contains("send it again later"));
        let copied = instances
            .while_still(id, async |folder| folder.is_dir())
            .await;
        assert!(copied);
        assert_eq!(instances.state(id), failed);
        instances.stop(id).await;
        assert_eq!(instances.state(id), State::Stopped);
        std::fs::remove_dir_all(&folder).unwrap();
        let error = instances.start(id).await.err().unwrap().to_string();
        assert_eq!(error, "its folder is missing");
        let failed = instances.state(id);
        assert!(matches!(failed, State::Failed { why, .. } if why == Why::FilesAreMissing));
        assert!(!folder.exists());
    }

    /// Otherwise it would wait for a folder that it never had.
    #[tokio::test]
    async fn a_new_one_without_a_folder_gets_it_later() {
        let folder = std::env::temp_dir().join(format!("nova-console-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&folder).unwrap();
        let program = make_program(&folder, "exit 1\n");
        let root = folder.join("databases");
        let instances = Instances::new(&program, &root).await.unwrap();
        // A link to nowhere: no folder can be made there, and it is certain that there is none.
        std::fs::remove_dir(&root).unwrap();
        std::os::unix::fs::symlink(folder.join("nowhere"), &root).unwrap();
        let id = Uuid::new_v4();
        let why = || match instances.state(id) {
            State::Failed { why, .. } => why,
            state => panic!("{state:?}"),
        };
        assert!(instances.start_new(id).await.is_err());
        assert_eq!(why(), Why::DoesNotStart);
        std::fs::remove_file(&root).unwrap();
        assert!(instances.start(id).await.is_err());
        assert_eq!(why(), Why::DoesNotStart);
        assert!(root.join(id.to_string()).exists());
        // From now on, it has one to miss.
        std::fs::remove_dir_all(&root).unwrap();
        assert!(instances.start(id).await.is_err());
        assert_eq!(why(), Why::FilesAreMissing);
        std::fs::remove_dir_all(&folder).unwrap();
    }

    /// A disk without room can leave an empty file, with which Nova would never start again.
    #[tokio::test]
    async fn a_password_that_was_not_written_is_replaced() {
        let folder = std::env::temp_dir().join(format!("nova-console-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&folder).unwrap();
        let program = make_program(&folder, "exit 1\n");
        let root = folder.join("databases");
        let instances = Instances::new(&program, &root).await.unwrap();
        let id = Uuid::new_v4();
        let file = root.join(id.to_string()).join("password");
        let unfinished = file.with_extension("new");
        assert!(instances.start_new(id).await.is_err());
        let first = std::fs::read_to_string(&file).unwrap();
        assert!(first.len() > MIN_PASSWORD_BYTES);
        for left in ["", "short"] {
            std::fs::write(&file, left).unwrap();
            // As the console leaves it, for nobody else to read.
            std::fs::write(&unfinished, "x".repeat(100)).unwrap();
            std::fs::set_permissions(&unfinished, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert!(instances.start(id).await.is_err());
            let password = std::fs::read_to_string(&file).unwrap();
            assert_eq!(password.len(), first.len());
            assert!(!unfinished.exists());
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            // A whole one stays.
            assert!(instances.start(id).await.is_err());
            assert_eq!(std::fs::read_to_string(&file).unwrap(), password);
        }
        std::fs::remove_dir_all(&folder).unwrap();
    }

    /// Asks a server that sends this and then closes the connection.
    async fn ask(answers: &str) -> Result<String, Error> {
        ask_with(answers, &mut Share::default().begin())
            .await
            .map_err(|failed| match failed {
                Failed::Nova(error) => error,
                Failed::NoRoom(error) => refused(&error.code, &error.message),
            })
    }

    async fn ask_with(answers: &str, held: &mut Held) -> Result<String, Failed> {
        let (console, mut server) = tokio::io::duplex(1024);
        let answers = answers.to_owned();
        let served = tokio::spawn(async move {
            server.write_all(answers.as_bytes()).await.ok();
            let mut asked = String::new();
            server.shutdown().await.ok();
            server.read_to_string(&mut asked).await.ok();
            asked
        });
        let answer = exchange(console, "secret", "LIST METRICS", ANSWER_TIMEOUT, held).await;
        assert_eq!(served.await.unwrap(), "AUTH secret\nLIST METRICS\n");
        answer
    }

    #[tokio::test]
    async fn the_answer_is_that_of_the_command() {
        assert_eq!(ask("OK\nNAMES 1 cpu\n").await.unwrap(), "NAMES 1 cpu");
        assert_eq!(ask("OK\r\nPONG\r\n").await.unwrap(), "PONG");
        let refused = ask("OK\nERR SCAN_LIMIT too much\n").await.unwrap_err();
        let Error::Refused { code, message } = refused else {
            panic!("{refused}");
        };
        assert_eq!((&*code, &*message), ("SCAN_LIMIT", "too much"));
    }

    /// Whatever follows a line break would be a command of its own.
    #[tokio::test]
    async fn only_one_line_is_sent() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&asked);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let seen = Arc::clone(&seen);
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut lines = BufReader::new(read).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let answer = match line.split(' ').next() {
                            Some("AUTH") => "OK\n",
                            Some("HELLO") => "ERR UNKNOWN_COMMAND HELLO\n",
                            _ => "PONG\n",
                        };
                        lock(&seen).push(line);
                        write.write_all(answer.as_bytes()).await.unwrap();
                    }
                });
            }
        });
        let client = Client::connect(&*address).await.unwrap();
        let limits = Plan::Free.limits();
        let instance = Instance::new(client, address, "secret".into(), PathBuf::new(), limits);
        lock(&asked).clear();
        let mut held = Share::default().begin();
        for command in ["PING\nFLUSHALL", "PING\rFLUSHALL", "PING\n"] {
            let refused = instance.read(command, &mut held).await.unwrap_err();
            assert_eq!(refused.status.as_u16(), 400, "{command:?}");
            assert!(instance.ask(command).await.is_err(), "{command:?}");
        }
        assert!(lock(&asked).is_empty());
        assert_eq!(instance.read("PING", &mut held).await.unwrap(), "PONG");
        assert_eq!(*lock(&asked), ["AUTH secret", "PING"]);
    }

    #[tokio::test]
    async fn an_answer_can_begin_as_late_as_the_plan_allows() {
        assert_eq!(patience(Plan::Free.limits()), Duration::from_secs(15));
        assert_eq!(patience(Plan::Pro.limits()), Duration::from_secs(25));
        for (late, is_answered) in [(10, true), (900, false)] {
            let (console, mut server) = tokio::io::duplex(1024);
            let served = tokio::spawn(async move {
                server.write_all(b"OK\n").await.unwrap();
                sleep(Duration::from_millis(late)).await;
                let _ = server.write_all(b"PONG\n").await;
            });
            let (patience, mut held) = (Duration::from_millis(300), Share::default().begin());
            let answer = exchange(console, "secret", "PING", patience, &mut held).await;
            assert_eq!(answer.is_ok(), is_answered, "{late}: {answer:?}");
            served.await.unwrap();
        }
    }

    /// Otherwise what is wrong with the console looks like a mistake in the command.
    #[tokio::test]
    async fn a_refused_login_is_no_answer_to_the_command() {
        for (answers, reason) in [
            (nova_protocol::NO_PLACE, "TOO_MANY_CONNECTIONS"),
            // Something else than Nova.
            ("HTTP/1.1 400 Bad Request\nOK\n", "HTTP/1.1"),
        ] {
            let error = ask(answers).await.unwrap_err();
            assert!(matches!(error, Error::Lost(_)), "{error:?}");
            assert!(format!("{error:?}").contains(reason), "{error:?}");
        }
        for answers in [
            "ERR WRONGPASS no\nERR NOAUTH log in\n",
            "ERR WRONGPASS no\n",
        ] {
            let error = ApiError::from(ask(answers).await.unwrap_err());
            assert_eq!((error.status.as_u16(), &*error.code), (500, "INTERNAL"));
        }
    }

    #[tokio::test]
    async fn a_part_of_an_answer_is_none() {
        for answers in ["", "OK", "OK\n", "OK\nNAMES 2 cpu"] {
            let error = ask(answers).await.unwrap_err();
            assert!(matches!(error, Error::Lost(_)), "{answers}: {error:?}");
        }
        let long = format!("OK\n{}\n", "x".repeat(MAX_ANSWER_BYTES + 1));
        let error = ask(&long).await.unwrap_err();
        let Error::Refused { code, .. } = error else {
            panic!("{error:?}");
        };
        assert_eq!(code, "RESULT_LIMIT");
    }
}
